//! Every locale name mongod was asked about, in the order it was asked. Alone in its process:
//! ICU shares cached collators between names, so the order decides some of the valid names.

mod common;

use secantus_icu::{Collator, Error, Opened};

#[test]
fn every_name_opens_as_in_mongod() {
    let mut wrong = Vec::new();
    for case in common::cases("open") {
        let locale = case["locale"].as_str().unwrap();
        let answer = case["answer"].as_str().unwrap();
        let got = Collator::open(locale);
        // mongod takes a name only when it is the name of the locale ICU has data for.
        let ours = match &got {
            Err(Error(2)) => "missing".to_owned(),
            Err(e) => e.to_string(),
            Ok(Opened::Bogus) => "bogus".to_owned(),
            Ok(Opened::Collator { valid, .. }) if valid == locale => "ok".to_owned(),
            Ok(Opened::Collator { valid, .. }) if valid.is_empty() || valid == "root" => {
                "refused".to_owned()
            }
            Ok(Opened::Collator { valid, .. }) => format!("mean:{valid}"),
        };
        // mongod's own check, before it asks ICU.
        if ours != answer && !locale.is_empty() {
            wrong.push(format!("{locale:?}: {ours}, mongod {answer}"));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} differ:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}
