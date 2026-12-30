//! Order and sort keys against what mongod answered.

mod common;

use common::{cases, collator};
use secantus_icu::Collator;
use serde_json::Value;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    let byte = |i| u8::from_str_radix(&text[i..i + 2], 16).unwrap();
    (0..text.len()).step_by(2).map(byte).collect()
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap()
}

fn assert_none(wrong: &[String], checked: usize) {
    let some = wrong
        .iter()
        .take(20)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        wrong.is_empty(),
        "{} of {checked} differ:\n{some}",
        wrong.len()
    );
}

#[test]
fn sorted_strings_have_mongods_keys_and_order() {
    let (mut wrong, mut keys, mut pairs) = (Vec::new(), 0, 0);
    for case in cases("sort") {
        let options = &case["options"];
        let c = collator(options);
        let rows = case["rows"].as_array().unwrap();
        for (i, row) in rows.iter().enumerate() {
            let (s, key) = (text(&row[0]), text(&row[1]));
            keys += 1;
            let ours = hex(&c.sort_key(s));
            if ours != key {
                wrong.push(format!("{options} {s:?}: key {ours}, mongod {key}"));
            }
            for later in &rows[i..] {
                pairs += 1;
                let (t, later_key) = (text(&later[0]), text(&later[1]));
                let want = key.cmp(later_key);
                if c.compare(s, t) != want || c.compare(t, s) != want.reverse() {
                    wrong.push(format!("{options} {s:?} {t:?}: not {want:?}"));
                }
            }
        }
    }
    println!("{keys} keys, {pairs} pairs");
    assert!(pairs > 5_000);
    assert_none(&wrong, pairs);
}

#[test]
fn invalid_utf8_sorts_as_in_mongod() {
    let (mut wrong, mut pairs) = (Vec::new(), 0);
    for case in cases("bytes") {
        let options = &case["options"];
        let c = collator(options);
        let rows = case["rows"].as_array().unwrap();
        for a in rows {
            for b in rows {
                pairs += 1;
                let want = a[1].as_i64().cmp(&b[1].as_i64());
                let got = c.compare_bytes(&unhex(text(&a[0])), &unhex(text(&b[0])));
                if got != want {
                    wrong.push(format!(
                        "{options} {} {}: {got:?}, mongod {want:?}",
                        a[0], b[0]
                    ));
                }
            }
        }
    }
    assert_none(&wrong, pairs);
}

#[test]
fn index_keys_are_mongods() {
    let (mut wrong, all) = (Vec::new(), cases("index"));
    for case in &all {
        let c = collator(&case["options"]);
        let strings = case["strings"].as_array().unwrap();
        let mut ours: Vec<_> = strings.iter().map(|s| hex(&c.sort_key(text(s)))).collect();
        ours.sort();
        if ours
            != case["keys"]
                .as_array()
                .unwrap()
                .iter()
                .map(text)
                .collect::<Vec<_>>()
        {
            wrong.push(case["options"].to_string());
        }
    }
    assert_none(&wrong, all.len());
}

// The strings whose keys each `digest` case sums up.
fn strings(cjk: bool) -> Vec<String> {
    let mut code_points: Vec<u32> = (0..if cjk { 0x10000 } else { 0x3400 }).collect();
    if !cjk {
        code_points.extend((0xa000..0xac00).chain(0xf900..0x10000));
    }
    let mut all: Vec<String> = code_points
        .into_iter()
        .filter_map(char::from_u32)
        .map(String::from)
        .collect();
    for a in 'a'..='z' {
        let upper = a.to_ascii_uppercase();
        for b in 'a'..='z' {
            all.push(format!("{a}{b}"));
            all.push(format!("{upper}{}", b.to_ascii_uppercase()));
            all.push(format!("{upper}{b}"));
        }
        for mark in '\u{300}'..'\u{330}' {
            all.push(format!("{a}{mark}"));
            all.push(format!("{upper}{mark}"));
        }
    }
    all
}

fn crc32(table: &[u32; 256], crc: u32, bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!crc, |c, b| {
        (c >> 8) ^ table[((c ^ u32::from(*b)) & 0xff) as usize]
    })
}

fn digest(c: &Collator, strings: &[String]) -> u32 {
    let table = std::array::from_fn(|i| {
        (0..8).fold(i as u32, |c, _| {
            (c >> 1) ^ if c & 1 == 1 { 0xedb8_8320 } else { 0 }
        })
    });
    let mut keys: Vec<_> = (0u32..)
        .zip(strings)
        .map(|(i, s)| (c.sort_key(s), i))
        .collect();
    keys.sort();
    let one =
        |crc, (key, i): &(Vec<u8>, u32)| crc32(&table, crc32(&table, crc, key), &i.to_le_bytes());
    keys.iter().fold(0, one)
}

#[test]
fn every_character_has_mongods_key_in_every_locale() {
    let lists = [strings(false), strings(true)];
    let (mut wrong, all) = (Vec::new(), cases("digest"));
    for case in &all {
        let list = &lists[usize::from(case["cjk"].as_bool().unwrap())];
        assert_eq!(case["count"].as_u64(), Some(list.len() as u64));
        if Some(u64::from(digest(&collator(&case["options"]), list))) != case["crc"].as_u64() {
            wrong.push(format!("{} cjk {}", case["options"]["locale"], case["cjk"]));
        }
    }
    assert_none(&wrong, all.len());
}
