//! Reads mongod 8.2.11's recorded answers.

use secantus_icu::{reorder, value, Attribute, Collator, Opened};
use serde_json::Value;

/// The cases of one kind, never none of them.
pub fn cases(kind: &str) -> Vec<Value> {
    let default = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/mongod_recorded/collation.jsonl"
    );
    let path = std::env::var("SECANTUS_ICU_CASES").unwrap_or_else(|_| default.to_owned());
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let all = text
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap());
    let found: Vec<Value> = all.filter(|c| c["kind"] == kind).collect();
    assert!(!found.is_empty(), "{path} has no {kind} cases");
    found
}

/// The collator of a whole mongod collation document.
#[allow(dead_code)]
pub fn collator(options: &Value) -> Collator {
    let locale = options["locale"].as_str().unwrap();
    let Ok(Opened::Collator { mut collator, .. }) = Collator::open(locale) else {
        panic!("{locale} does not open")
    };
    let flag = |name: &str| match options[name].as_bool().unwrap() {
        true => value::ON,
        false => value::OFF,
    };
    let strength = match options["strength"].as_i64().unwrap() {
        5 => value::IDENTICAL,
        n => n as i32 - 1,
    };
    let case_first = match options["caseFirst"].as_str().unwrap() {
        "upper" => value::UPPER_FIRST,
        "lower" => value::LOWER_FIRST,
        _ => value::OFF,
    };
    let alternate = match options["alternate"].as_str().unwrap() {
        "shifted" => value::SHIFTED,
        _ => value::NON_IGNORABLE,
    };
    for (attribute, v) in [
        (Attribute::Strength, strength),
        (Attribute::CaseLevel, flag("caseLevel")),
        (Attribute::CaseFirst, case_first),
        (Attribute::NumericCollation, flag("numericOrdering")),
        (Attribute::AlternateHandling, alternate),
        (Attribute::NormalizationMode, flag("normalization")),
        (Attribute::FrenchCollation, flag("backwards")),
    ] {
        collator.set_attribute(attribute, v).unwrap();
        assert_eq!(collator.attribute(attribute), Ok(v));
    }
    let group = match options["maxVariable"].as_str().unwrap() {
        "space" => reorder::SPACE,
        _ => reorder::PUNCTUATION,
    };
    collator.set_max_variable(group).unwrap();
    assert_eq!(collator.max_variable(), group);
    collator
}
