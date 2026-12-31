//! Reads and writes the recorded columns in `tests/fixtures/mongod_recorded/columns.jsonl`, and compares with what the server gave.

use std::collections::BTreeMap;

use base64::prelude::{Engine, BASE64_STANDARD};
use bson::{Bson, Document};
use secantus_core::column::{read_all, Error, Reader, Value, Writer};
use serde_json::Value as Json;

/// Extended JSON as `Bson`. The recording has `{"$bsonNull": true}` for a null among the entries.
fn to_bson(v: &Json) -> Bson {
    match v {
        Json::Object(o) if o.contains_key("$bsonNull") => Bson::Null,
        Json::Object(o) if !o.keys().any(|k| k.starts_with('$')) => {
            Bson::Document(o.iter().map(|(k, v)| (k.clone(), to_bson(v))).collect())
        }
        Json::Array(a) => Bson::Array(a.iter().map(to_bson).collect()),
        _ => Bson::try_from(v.clone()).expect("extended JSON"),
    }
}

fn to_value(v: Bson) -> Value {
    let mut document = Document::new();
    document.insert("", v);
    let bytes = bson::to_vec(&document).unwrap();
    Value {
        ty: bytes[4],
        payload: bytes[6..bytes.len() - 1].to_vec(),
    }
}

/// The entries of a case; JSON null is a missing one.
fn entries(list: &Json) -> Vec<Option<Value>> {
    let entry = |v: &Json| (!v.is_null()).then(|| to_value(to_bson(v)));
    list.as_array().unwrap().iter().map(entry).collect()
}

fn bytes(v: &Json) -> Vec<u8> {
    BASE64_STANDARD.decode(v.as_str().unwrap()).unwrap()
}

fn push_all(writer: &mut Writer, entries: &[Option<Value>]) {
    for entry in entries {
        match entry {
            Some(v) => writer.push(v.element()),
            None => writer.push_missing(),
        }
    }
}

/// The column of `entries`, taken up again once after `at` of them.
fn write_in_two(entries: &[Option<Value>], at: usize) -> Vec<u8> {
    let mut writer = Writer::new();
    push_all(&mut writer, &entries[..at]);
    let mut writer = Writer::resume(&writer.finish()).unwrap();
    push_all(&mut writer, &entries[at..]);
    writer.finish()
}

/// What a find of a bucket with `count` measurements answers.
fn read_count(column: &[u8], count: usize) -> Result<Vec<Option<Value>>, Error> {
    let read: Vec<_> = Reader::new(column)?.take(count).collect::<Result<_, _>>()?;
    if read.len() < count {
        // The count is in the bucket, not in the column, so the caller of `Reader` compares it.
        return Err(Error {
            code: 6_067_601,
            message: "Bucket unexpectedly contained fewer values than count".to_string(),
        });
    }
    Ok(read)
}

#[derive(Default)]
struct Tally {
    right: usize,
    wrong: Vec<String>,
    not_checked: BTreeMap<&'static str, usize>,
}

impl Tally {
    fn check(&mut self, id: &str, right: bool) {
        if right {
            self.right += 1;
        } else {
            self.wrong.push(id.to_string());
        }
    }

    fn skip(&mut self, why: &'static str) {
        *self.not_checked.entry(why).or_default() += 1;
    }

    fn print(&self, name: &str) {
        println!(
            "{name}: {} right, {} wrong, {} not checked",
            self.right,
            self.wrong.len(),
            self.not_checked.values().sum::<usize>()
        );
        for (why, count) in &self.not_checked {
            println!("    {count} not checked: {why}");
        }
        for id in &self.wrong {
            println!("    wrong: {id}");
        }
    }
}

#[test]
fn every_recorded_column() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/mongod_recorded/columns.jsonl"
    );
    let text = std::fs::read_to_string(path).unwrap();
    let mut reading = Tally::default();
    let mut writing = Tally::default();
    let mut messages = Tally::default();
    let mut cases = 0;
    for line in text.lines() {
        cases += 1;
        let case: Json = serde_json::from_str(line).unwrap();
        let id = case["id"].as_str().unwrap();
        let how = case["how"].as_str().unwrap();
        let column = bytes(&case["column"]);

        if how == "hand-made" {
            let count = case["count"].as_u64().unwrap() as usize;
            let read = read_count(&column, count);
            if case["answer"].is_array() {
                reading.check(id, read == Ok(entries(&case["answer"])));
            } else {
                let code = case["answer"]["code"].as_i64().unwrap();
                let error = read.err();
                reading.check(id, error.as_ref().map(|e| i64::from(e.code)) == Some(code));
                if code == 378 {
                    messages.skip("378 names the field, which a column does not know");
                } else {
                    let message = case["answer"]["message"].as_str();
                    messages.check(id, error.as_ref().map(|e| e.message.as_str()) == message);
                }
            }
            writing.skip("made by hand, the server did not write it");
            continue;
        }

        let values = entries(&case["values"]);
        reading.check(id, read_all(&column).as_ref() == Ok(&values));
        if how == "foreign" {
            let before = bytes(&case["before"]);
            let first = read_all(&before).unwrap();
            assert_eq!(first, values[..first.len()], "{id}");
            let mut writer = Writer::resume(&before).unwrap();
            push_all(&mut writer, &values[first.len()..]);
            writing.check(id, writer.finish() == column);
        } else if let Some(at) = how.strip_prefix("reopened at ") {
            writing.check(id, write_in_two(&values, at.parse().unwrap()) == column);
        } else {
            let mut writer = Writer::new();
            push_all(&mut writer, &values);
            writing.check(id, writer.bytes() == column && writer.finish() == column);
        }
    }
    println!("{cases} cases");
    reading.print("reading");
    writing.print("writing");
    messages.print("messages of errors");
    println!("not checked at all: control, counts, min and max of a bucket, which are no part of a column");
    assert!(reading.wrong.is_empty() && writing.wrong.is_empty() && messages.wrong.is_empty());
}

/// Taking a column up after any of its entries gives the same bytes as going on. Only a double column
/// may lose a control byte: the start of a new one is not remembered when its blocks are still to come.
#[test]
fn taken_up_after_every_entry() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/mongod_recorded/columns.jsonl"
    );
    let text = std::fs::read_to_string(path).unwrap();
    let (mut same, mut other) = (0, 0);
    for line in text.lines() {
        let case: Json = serde_json::from_str(line).unwrap();
        let how = case["how"].as_str().unwrap();
        if how == "hand-made" || how == "foreign" || how.starts_with("reopened") {
            continue;
        }
        let column = bytes(&case["column"]);
        let values = entries(&case["values"]);
        for at in 0..=values.len().min(200) {
            let again = write_in_two(&values, at);
            if again == column {
                same += 1;
                continue;
            }
            other += 1;
            let id = &case["id"];
            assert!(id.as_str().unwrap().contains("double"), "{id} at {at}");
            assert_eq!(read_all(&again).as_ref(), Ok(&values), "{id} at {at}");
        }
    }
    println!("taken up {same} times with the same bytes, {other} times with a control byte less");
}
