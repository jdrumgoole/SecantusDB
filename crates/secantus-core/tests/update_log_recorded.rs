//! Every recorded answer in `cases.jsonl`, compared byte for byte.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};

use bson::{doc, Bson, Document};
use secantus_core::update_log::{describe, event_fields, how_logged, Logged, Plain};
use serde_json::{json, Value};

/// Why a case says nothing about this module.
type Skip = &'static str;

const UNREPRESENTABLE: Skip = "OPEN: repeated field names or odd item names, no `Document` for it";

fn error_reason(code: i64) -> Option<Skip> {
    Some(match code {
        15 => "section 6: the server refuses a result nested too deep",
        10334 => "section 6: the server refuses a result that is too large",
        66 => "section 2: the server refuses another _id",
        4770500..=4770521 => "section 5: the server fails on a whole document that looks logged",
        7693400 => "OPEN: repeated field names",
        _ => return None,
    })
}

struct Case {
    json: Value,
    fill: Option<(String, String)>,
}

impl Case {
    fn read(line: &str) -> Case {
        let json: Value = serde_json::from_str(line).unwrap();
        let fill = json.get("fill").map(|fill| {
            let count = fill[2].as_u64().unwrap() as usize;
            let text = fill[1].as_str().unwrap().repeat(count);
            (fill[0].as_str().unwrap().to_owned(), text)
        });
        Case { json, fill }
    }

    fn text(&self, field: &str) -> &str {
        self.json[field].as_str().unwrap_or_default()
    }

    /// The document in a field, and whether a `Document` holds it exactly.
    fn document(&self, field: &str) -> (Document, bool) {
        if let Some(base64) = self.json["bytes"].get(field) {
            let binary = json!({ "$binary": { "base64": base64, "subType": "00" } });
            let Ok(Bson::Binary(raw)) = Bson::try_from(binary) else {
                panic!("not base64: {base64}");
            };
            let document = Document::from_reader(raw.bytes.as_slice()).unwrap();
            let exact = encode(&document) == raw.bytes;
            return (document, exact);
        }
        let mut value = Bson::try_from(self.json[field].clone()).unwrap();
        if let Some((token, text)) = &self.fill {
            replace(&mut value, token, text);
        }
        match value {
            Bson::Document(document) => (document, true),
            other => panic!("{field} is {other}"),
        }
    }
}

fn replace(value: &mut Bson, token: &str, text: &str) {
    match value {
        Bson::String(s) if s == token => *s = text.to_owned(),
        Bson::Array(items) => items.iter_mut().for_each(|v| replace(v, token, text)),
        Bson::Document(fields) => fields.iter_mut().for_each(|(_, v)| replace(v, token, text)),
        _ => {}
    }
}

fn encode(document: &Document) -> Vec<u8> {
    bson::to_vec(document).unwrap()
}

fn expect(what: &str, got: &Document, wanted: &Document) -> Result<(), String> {
    if encode(got) == encode(wanted) {
        return Ok(());
    }
    let cut = |d: &Document| d.to_string().chars().take(600).collect::<String>();
    Err(format!("{what}: got {} wanted {}", cut(got), cut(wanted)))
}

/// `Ok(Some(..))`: skipped. `repeats` counts events with a name twice, see [`event_fields`].
fn check(case: &Case, repeats: &mut usize) -> Result<Option<Skip>, String> {
    let kind = case.text("kind");
    if kind == "error" {
        let code = case.json["error"]["code"].as_i64().unwrap();
        let reason = error_reason(code).ok_or(format!("unexpected code {code}"))?;
        // What fails there is the whole document, so that much can still be checked.
        let ((old, true), (new, true)) = (case.document("old"), case.document("new")) else {
            return Ok(Some(reason));
        };
        if (4770500..=4770521).contains(&code) && how_logged(&old, &new, &Plain) != Logged::Whole {
            return Err("this only fails when logged whole".into());
        }
        return Ok(Some(reason));
    }
    let (old, old_exact) = case.document("old");
    let (new, new_exact) = case.document("new");
    if !(old_exact && new_exact) {
        return Ok(Some(UNREPRESENTABLE));
    }
    let logged = how_logged(&old, &new, &Plain);
    if kind == "none" {
        return match logged {
            Logged::Nothing => Ok(None),
            other => Err(format!("expected no entry, got {other:?}")),
        };
    }
    let (o, o_exact) = case.document("o");
    if !o_exact {
        return Ok(Some(UNREPRESENTABLE));
    }
    match (kind, logged) {
        ("whole", Logged::Whole) => {
            let mut whole = Document::new();
            if let (false, Some(id)) = (new.contains_key("_id"), old.get("_id")) {
                whole.insert("_id", id.clone());
            }
            whole.extend(new);
            expect("o", &whole, &o)?;
            if case.text("operationType") != "replace" {
                return Err("not a replace event".into());
            }
        }
        ("diff", Logged::Description(d)) => {
            expect("describe", &describe(&old, &new, &Plain), &d)?;
            let event = event_fields(&d).ok_or("no event")?;
            expect("o", &doc! { "$v": 2, "diff": d }, &o)?;
            // A name that is there twice is read as the crate reads it: the last one counts.
            let (wanted, exact) = case.document("updateDescription");
            *repeats += usize::from(!exact);
            expect("event", &event, &wanted)?;
            if case.text("operationType") != "update" {
                return Err("not an update event".into());
            }
        }
        (_, other) => return Err(format!("expected {kind}, got {other:?}")),
    }
    Ok(None)
}

fn check_all() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/mongod_recorded/update_log.jsonl"
    );
    let file = BufReader::new(std::fs::File::open(path).unwrap());
    let (mut total, mut right, mut repeats) = (0, 0, 0);
    let mut skipped: BTreeMap<Skip, Vec<String>> = BTreeMap::new();
    let mut wrong = Vec::new();
    for line in file.lines() {
        let line = line.unwrap();
        if line.trim().is_empty() {
            continue;
        }
        total += 1;
        let case = Case::read(&line);
        let id = case.text("id").to_owned();
        match check(&case, &mut repeats) {
            Ok(None) => right += 1,
            Ok(Some(reason)) => skipped.entry(reason).or_default().push(id),
            Err(why) => wrong.push(format!(
                "{id}: {}",
                why.chars().take(1500).collect::<String>()
            )),
        }
    }
    let skips: usize = skipped.values().map(Vec::len).sum();
    println!(
        "{total} cases: {right} right, {} wrong, {skips} skipped",
        wrong.len()
    );
    println!("{repeats} of the right ones have a name twice in the event; the last was compared");
    for (reason, ids) in &skipped {
        println!("skipped {}: {reason}: {}", ids.len(), ids.join(" "));
    }
    for why in wrong.iter().take(20) {
        println!("WRONG {why}");
    }
    assert!(wrong.is_empty(), "{} wrong", wrong.len());
    assert_eq!((right, skips), (total, 0));
}

#[test]
fn recorded_answers() {
    check_all();
}
