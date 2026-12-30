//! Every recorded case that these functions can answer. What they cannot is counted by reason.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};

use base64::{engine::general_purpose::STANDARD, Engine};
use bson::spec::BinarySubtype;
use bson::{Binary, Bson, Document};
use secantus_core::hashed_key::{array_on_path, index_number, operator_number, Text};
use serde_json::Value;

/// Starts a binary that stands for a value held raw: type byte and payload follow.
const HELD: &[u8] = b"\0held\0";
/// Starts a name that is not UTF-8: its bytes in hex follow.
const ESCAPE: char = '\u{10FFFF}';

#[derive(Default)]
struct Holder {
    /// Sort keys by string; `None` without a collation.
    keys: Option<HashMap<Vec<u8>, Vec<u8>>>,
    /// A string was collated that the case has no key for.
    unknown: Cell<bool>,
}

impl Text for Holder {
    fn string_bytes<'a>(&self, v: &'a Bson) -> Option<&'a [u8]> {
        match v {
            Bson::String(s) => Some(s.as_bytes()),
            Bson::Binary(b) => match b.bytes.strip_prefix(HELD)?.split_first()? {
                (0x02, payload) => Some(&payload[4..payload.len() - 1]),
                _ => None,
            },
            _ => None,
        }
    }
    fn name_bytes<'a>(&self, name: &'a str) -> Cow<'a, [u8]> {
        match name.strip_prefix(ESCAPE) {
            Some(hex) => Cow::Owned(unhex(hex)),
            None => Cow::Borrowed(name.as_bytes()),
        }
    }
    fn raw_value<'a>(&self, v: &'a Bson) -> Option<(u8, &'a [u8])> {
        let Bson::Binary(b) = v else { return None };
        let (kind, payload) = b.bytes.strip_prefix(HELD)?.split_first()?;
        Some((*kind, payload))
    }
    fn collate(&self, s: &[u8]) -> Option<Vec<u8>> {
        let key = self.keys.as_ref()?.get(s);
        self.unknown.set(self.unknown.get() || key.is_none());
        key.cloned()
    }
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

fn len(b: &[u8]) -> usize {
    i32::from_le_bytes(b[..4].try_into().unwrap()) as usize
}

fn held(kind: u8, payload: &[u8]) -> Bson {
    Bson::Binary(Binary {
        subtype: BinarySubtype::UserDefined(0x80),
        bytes: [HELD, &[kind], payload].concat(),
    })
}

/// Reads BSON bytes without losing what the crate would refuse or change.
#[derive(Default)]
struct Reader {
    /// Hold every regex, code, symbol, code with scope and DBPointer raw.
    all_raw: bool,
    /// Why `bson` types cannot hold the document as recorded.
    lost: Option<&'static str>,
    /// A DBPointer whose string has a NUL, outside documents.
    cut_pointer: bool,
}

impl Reader {
    /// `rebuilt`: the operator renames the members of an array here.
    fn members(&mut self, b: &[u8], rebuilt: bool, array: bool) -> Vec<(String, Bson)> {
        let (mut at, mut out) = (4, Vec::new());
        while b[at] != 0 {
            let kind = b[at];
            let end = at + 1 + b[at + 1..].iter().position(|c| *c == 0).unwrap();
            let raw_name = &b[at + 1..end];
            if array && !rebuilt && raw_name != out.len().to_string().as_bytes() {
                self.lost = Some("array with other names than 0, 1, .. below a document");
            }
            let name = String::from_utf8(raw_name.to_vec()).unwrap_or_else(|_| {
                let hex: String = raw_name.iter().map(|c| format!("{c:02x}")).collect();
                format!("{ESCAPE}{hex}")
            });
            let rest = &b[end + 1..];
            let zero = |from: usize| from + rest[from..].iter().position(|c| *c == 0).unwrap() + 1;
            let size = match kind {
                0x06 | 0x0A | 0x7F | 0xFF => 0,
                0x08 => 1,
                0x10 => 4,
                0x01 | 0x09 | 0x11 | 0x12 => 8,
                0x07 => 12,
                0x13 => 16,
                0x02 | 0x0D | 0x0E => 4 + len(rest),
                0x05 => 5 + len(rest),
                0x0C => 16 + len(rest),
                0x03 | 0x04 | 0x0F => len(rest),
                0x0B => zero(zero(0)),
                _ => panic!("type {kind}"),
            };
            out.push((name, self.value(kind, &rest[..size], rebuilt)));
            at = end + 1 + size;
        }
        assert_eq!(at + 1, b.len());
        out
    }

    fn document(&mut self, b: &[u8], rebuilt: bool) -> Document {
        let mut doc = Document::new();
        for (name, v) in self.members(b, rebuilt, false) {
            if doc.contains_key(&name) {
                self.lost = Some("a name twice in one document");
            } else {
                doc.insert(name, v);
            }
        }
        doc
    }

    fn value(&mut self, kind: u8, p: &[u8], rebuilt: bool) -> Bson {
        match kind {
            0x03 => return self.document(p, false).into(),
            0x04 => {
                let members = self.members(p, rebuilt, true);
                return Bson::Array(members.into_iter().map(|(_, v)| v).collect());
            }
            0x0B if !self.all_raw => {
                // The crate sorts the options when it reads; built by hand they stay as they are.
                let mut parts = p.split(|c| *c == 0).map(|s| String::from_utf8(s.to_vec()));
                if let (Some(Ok(pattern)), Some(Ok(options))) = (parts.next(), parts.next()) {
                    return Bson::RegularExpression(bson::Regex { pattern, options });
                }
            }
            0x0C if rebuilt => self.cut_pointer |= p[4..3 + len(p)].contains(&0),
            0x0F if !self.all_raw => {
                let code_len = len(&p[4..]);
                if let Ok(code) = String::from_utf8(p[8..7 + code_len].to_vec()) {
                    let scope = self.document(&p[8 + code_len..], false);
                    return bson::JavaScriptCodeWithScope { code, scope }.into();
                }
            }
            _ => {}
        }
        if self.all_raw && (0x0B..=0x0F).contains(&kind) {
            return held(kind, p);
        }
        // The rest is read by the crate. What it refuses is held raw: text that is not UTF-8, and
        // a binary of subtype 2 whose inner length is wrong.
        let size = (p.len() + 7) as i32;
        let bytes = [&size.to_le_bytes()[..], &[kind, 0], p, &[0]].concat();
        match Document::from_reader(&bytes[..]) {
            Ok(mut doc) => doc.remove("").unwrap(),
            Err(e) => {
                assert!(
                    matches!(kind, 0x02 | 0x05 | 0x0B..=0x0F),
                    "type {kind}: {e}"
                );
                held(kind, p)
            }
        }
    }
}

fn base64(v: &Value) -> Vec<u8> {
    STANDARD.decode(v.as_str().unwrap()).unwrap()
}

fn find<'a>(doc: &'a Document, path: &str) -> Option<&'a Bson> {
    let (first, rest) = path
        .split_once('.')
        .map_or((path, None), |(f, r)| (f, Some(r)));
    match (doc.get(first)?, rest) {
        (v, None) => Some(v),
        (Bson::Document(d), Some(rest)) => find(d, rest),
        _ => None,
    }
}

#[derive(Default)]
struct Tally {
    right: usize,
    wrong: Vec<String>,
    unchecked: BTreeMap<&'static str, Vec<String>>,
}

fn run() -> Tally {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/mongod_recorded/hashed_keys.jsonl"
    );
    let mut tally = Tally::default();
    for line in std::fs::read_to_string(path).unwrap().lines() {
        let case: Value = serde_json::from_str(line).unwrap();
        let id = case["id"].as_str().unwrap().to_owned();
        // Raw cases are checked twice, the second time with the rare types held raw.
        let twice = case.get("raw").or(case.get("rawdoc")).is_some();
        let result =
            check(&case, false).and_then(|()| if twice { check(&case, true) } else { Ok(()) });
        match result {
            Ok(()) => tally.right += 1,
            Err(Not::Checked(why)) => tally.unchecked.entry(why).or_default().push(id),
            Err(Not::Right(what)) => tally.wrong.push(format!("{id}: {what}")),
        }
    }
    tally
}

enum Not {
    Checked(&'static str),
    Right(String),
}

fn same<T: PartialEq + std::fmt::Debug>(got: T, want: T) -> Result<(), Not> {
    if got == want {
        Ok(())
    } else {
        Err(Not::Right(format!("got {got:?}, recorded {want:?}")))
    }
}

fn check(case: &Value, all_raw: bool) -> Result<(), Not> {
    let operator = case["kind"] == "operator";
    let mut reader = Reader {
        all_raw,
        ..Reader::default()
    };
    let json = |v: &Value| Bson::try_from(v.clone()).unwrap();
    let error = case.get("error");
    if operator && error.is_some() {
        return Err(Not::Checked(
            "operator error: the server refuses the input before it is numbered",
        ));
    }

    let mut text = Holder::default();
    if let Some(collation) = case.get("collation") {
        if collation["locale"] != "simple" {
            let strings = case
                .get("strings")
                .and_then(Value::as_array)
                .into_iter()
                .flatten();
            let keys = strings.map(|s| (base64(&s[0]), unhex(s[1].as_str().unwrap())));
            text.keys = Some(keys.collect());
        }
    }

    // The value itself, given to the operator or looked up by a find.
    let value = if let Some(raw) = case.get("raw") {
        reader.document(&base64(raw), operator).remove("")
    } else {
        case.get("value").map(json)
    };
    let hash = case
        .get("hash")
        .and_then(Value::as_str)
        .map(|s| s.parse::<i64>().unwrap());

    if operator {
        // The key of a case without a value says how it went missing.
        let mut value = value.filter(|_| case.get("given").is_none_or(|g| g == "null"));
        if case.get("made").is_some() {
            if reader.cut_pointer {
                return Err(Not::Checked(
                    "made document: the expression cuts the pointer first",
                ));
            }
            assert_eq!(case["made"], "{d: value}");
            value = value.map(|v| bson::doc! {"d": v}.into());
        }
        if let Some(why) = reader.lost {
            return Err(Not::Checked(why));
        }
        return same(Some(operator_number(value.as_ref(), &text)), hash);
    }

    let parts: Vec<_> = case["index"].as_array().unwrap().iter().collect();
    let doc = if let Some(raw) = case.get("rawdoc") {
        Some(reader.document(&base64(raw), false))
    } else {
        let doc = case.get("doc").or(case.get("stored").map(|s| &s[0]));
        doc.map(|d| bson::to_document(&json(d)).unwrap())
    };
    if let Some(doc) = &doc {
        // An error for an array names it; every other document has none on its paths.
        let got = parts
            .iter()
            .find_map(|p| array_on_path(doc, p[0].as_str().unwrap()));
        let message = error.map_or("", |e| e["message"].as_str().unwrap());
        let want = message
            .split_once("Found array at path: ")
            .map(|(_, p)| p.to_owned());
        let refused = want.is_some();
        same(got, want)?;
        if refused {
            return Ok(());
        }
    }
    if let Some(error) = error {
        return Err(Not::Checked(match error["code"].as_i64() {
            Some(201) => {
                "symbol in a collated index: code 201 is the caller's (no array found: right)"
            }
            Some(16766) => unreachable!("answered above"),
            _ => "index options or document refused: the caller's",
        }));
    }
    let Some(want) = hash else {
        return Err(Not::Checked(
            "no number recorded: an index made, or no entry in a sparse one",
        ));
    };
    if let Some(why) = reader.lost {
        return Err(Not::Checked(why));
    }
    let got = match &doc {
        Some(doc) => {
            let part = parts.iter().find(|p| p[1] == "hashed").unwrap();
            index_number(find(doc, part[0].as_str().unwrap()), &text)
        }
        None => index_number(value.as_ref(), &text),
    };
    if text.unknown.get() {
        return Err(Not::Right(
            "collated a string the case has no key for".into(),
        ));
    }
    same(got, want)?;
    match case.get("bounds") {
        Some(bounds) => same(bounds[0].as_str().unwrap(), &format!("[{got}, {got}]")),
        None => Ok(()),
    }
}

#[test]
fn recorded() {
    let tally = run();
    println!("right {}, wrong {}", tally.right, tally.wrong.len());
    for (why, ids) in &tally.unchecked {
        println!("not checked {}: {why} [{} ..]", ids.len(), ids.join(", "));
    }
    println!(
        "of find-* the number and bounds are checked, not `scan` and `indexed` (a query's results)"
    );
    for wrong in tally.wrong.iter().take(20) {
        println!("WRONG {}", &wrong[..wrong.len().min(300)]);
    }
    assert!(tally.wrong.is_empty());
    assert!(tally.right > 0 && tally.unchecked.is_empty());
}
