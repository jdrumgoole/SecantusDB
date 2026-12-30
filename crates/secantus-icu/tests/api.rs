use secantus_icu::{value, Attribute, Collator, Error, Opened, ICU_VERSION};
use std::cmp::Ordering;

fn open(locale: &str) -> (Collator, String, String) {
    match Collator::open(locale) {
        Ok(Opened::Collator {
            collator,
            name,
            valid,
        }) => (collator, name, valid),
        other => panic!("{locale}: {other:?}"),
    }
}

#[test]
fn names() {
    assert_eq!(ICU_VERSION, "57.1");
    let (_, name, valid) = open("en-us");
    assert_eq!((name.as_str(), valid.as_str()), ("en_US", "en_US"));
    let (_, name, valid) = open("tlh");
    assert_eq!((name.as_str(), valid.as_str()), ("tlh", "root"));
    // A NUL must not open the part before it.
    for bogus in ["currencyNumericCodes", "en\0x"] {
        assert!(
            matches!(Collator::open(bogus), Ok(Opened::Bogus)),
            "{bogus:?}"
        );
    }
    // Too long for a name buffer is an error or bogus, never a cut name.
    let long = format!("en@collation=standard;x={}", "y".repeat(5000));
    assert!(!matches!(
        Collator::open(&long),
        Ok(Opened::Collator { .. })
    ));
}

#[test]
fn attributes() {
    let (mut c, ..) = open("da");
    assert_eq!(c.attribute(Attribute::CaseFirst), Ok(value::UPPER_FIRST));
    assert_eq!(c.compare("a", "A"), Ordering::Greater);
    c.set_attribute(Attribute::Strength, value::PRIMARY)
        .unwrap();
    assert_eq!(c.compare("a", "A"), Ordering::Equal);
    let e = c.set_attribute(Attribute::CaseFirst, 99).unwrap_err();
    assert_eq!(
        (e, e.to_string().as_str()),
        (Error(1), "U_ILLEGAL_ARGUMENT_ERROR")
    );
    assert!(c.set_max_variable(7).is_err());
}

#[test]
fn sort_keys_append_and_grow() {
    let (mut c, ..) = open("en");
    c.set_attribute(Attribute::Strength, value::IDENTICAL)
        .unwrap();
    let mut out = b"x".to_vec();
    c.sort_key_into("ab", &mut out);
    assert_eq!(out[1..], c.sort_key("ab"));
    assert_ne!(out.last(), Some(&0));
    // One character whose key is far longer than the first guess.
    let long = "\u{fdfa}".repeat(1000);
    let key = c.sort_key(&long);
    assert!(key.len() > 2 * long.len() + 16);
    assert!(key > c.sort_key(&"\u{fdfa}".repeat(999)));
}

#[test]
fn threads_share_a_collator() {
    let (shared, ..) = open("sv");
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                for locale in ["sv", "de", "zh", "ja", "en_US", "da"] {
                    let (own, ..) = open(locale);
                    assert_eq!(own.compare("a", "b"), Ordering::Less);
                    assert_eq!(shared.compare("ö", "z"), Ordering::Greater);
                }
            });
        }
    });
}
