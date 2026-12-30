//! Every token in `token-cases.jsonl` and the answer to it, and damaged copies of the tokens,
//! which must be answered in some way but never panic. Set `TOKEN_CASES` to use another file.

mod recorded;

use bson::spec::BinarySubtype;
use bson::{Binary, Bson, Document};
use recorded::{from_json, parse_json};
use secantus_core::resume_token::{for_stream, read, Refused};
use serde_json::Value as Json;
use std::collections::BTreeMap;

fn cases() -> Vec<Json> {
    let here = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/mongod_recorded/resume_tokens.jsonl"
    )
    .to_string();
    let all = std::fs::read_to_string(std::env::var("TOKEN_CASES").unwrap_or(here)).unwrap();
    all.lines().map(parse_json).collect()
}

fn answer(case: &Json, token: &Document) -> Result<(), Refused> {
    let token = read(token, &|_| None)?;
    for_stream(
        &token,
        case["scope"] == "coll",
        case["option"] == "resumeAfter",
        case.get("split").is_some_and(|s| s == true),
    )
}

#[test]
fn recorded_answers() {
    let (mut good, mut bad) = (0, Vec::new());
    let mut skipped: BTreeMap<&str, usize> = BTreeMap::new();
    let mut wrong: BTreeMap<String, usize> = BTreeMap::new();
    let cases = cases();
    for case in &cases {
        // The caller sees to a token that is no document.
        let Bson::Document(token) = from_json(&case["token"]) else {
            *skipped.entry("not a document").or_default() += 1;
            continue;
        };
        let expected = &case["answer"];
        let expected = if expected["readable"] == true {
            Ok(())
        } else {
            Err(Refused {
                code: expected["code"].as_i64().unwrap() as i32,
                name: expected["codeName"].as_str().unwrap().to_string().into(),
                message: expected["message"].as_str().unwrap().into(),
            })
        };
        let found = answer(case, &token);
        if found == expected {
            good += 1;
        } else {
            *wrong.entry(case["group"].to_string()).or_default() += 1;
            let line = format!("{}: {found:?}, not {expected:?}", case["id"]);
            bad.push(format!("{line:.700}\n  {:.300}", case["token"].to_string()));
        }
    }
    println!("{} tokens: {good} right, {} wrong", cases.len(), bad.len());
    println!("skipped {skipped:?}, wrong {wrong:?}");
    let sample = bad[..bad.len().min(25)].join("\n");
    assert!(bad.is_empty(), "{} wrong, such as\n{sample}", bad.len());
}

#[test]
fn damaged_tokens_never_panic() {
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut random = move |below: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % below as u64) as usize
    };
    let mut good = 0;
    for case in cases() {
        let Bson::Document(token) = from_json(&case["token"]) else {
            continue;
        };
        let Ok(data) = token.get_str("_data") else {
            continue;
        };
        let note = token.get_binary_generic("_typeBits").cloned();
        for _ in 0..8 {
            let mut data = data.as_bytes().to_vec();
            let mut note = note.clone().unwrap_or_default();
            for _ in 0..=random(3) {
                if !data.is_empty() {
                    let at = random(data.len());
                    data[at] = b"0123456789abcdefABCDEF"[random(22)];
                }
                if !note.is_empty() {
                    let at = random(note.len());
                    note[at] = random(256) as u8;
                } else if random(2) == 0 {
                    note.push(random(256) as u8);
                }
            }
            if random(3) == 0 {
                data.truncate(random(data.len() + 1) & !1);
            }
            let mut token = Document::new();
            token.insert("_data", String::from_utf8_lossy(&data).into_owned());
            let subtype = BinarySubtype::Generic;
            let bytes = note;
            token.insert("_typeBits", Binary { subtype, bytes });
            good += answer(&case, &token).is_ok() as usize;
        }
    }
    println!("{good} damaged tokens are still good ones");
}
