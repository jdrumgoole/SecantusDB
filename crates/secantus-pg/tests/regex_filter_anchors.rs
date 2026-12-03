//! A regex match lowered to a `$regex` scan filter keeps PostgreSQL's end
//! anchors (RP-1235).
//!
//! `secantus-core` compiles the filter as mongod's PCRE, whose `$` also
//! matches before a final newline; PostgreSQL's matches only at the end of
//! the text unless the regex is newline-sensitive. Each answer was measured
//! on PostgreSQL 15.20 as `select <subject> ~ <pattern>`.

use bson::{doc, Document};
use secantus_pgplan::regex_flavour::{compile_source, ReFlags};

fn filter_matches(pattern: &str, insensitive: bool, subject: &str) -> bool {
    let mut spec = doc! { "$regex": compile_source(pattern, ReFlags::operator(insensitive)) };
    if insensitive {
        spec.insert("$options", "i");
    }
    let filter: Document = doc! { "x": spec };
    let row = doc! { "x": subject };
    secantus_core::query::matches(&row, &filter, &secantus_core::vars::Vars::new(), None)
        .expect("the filter compiles")
}

#[test]
fn a_lowered_regex_ends_where_postgresql_s_does() {
    for (pattern, insensitive, subject, want) in [
        ("a$", false, "a\n", false),
        ("a$", false, "a", true),
        ("A$", true, "a\n", false),
        ("(?n)a$", false, "a\nb", true),
        ("(?w)a$", false, "a\n", true),
        ("(?p)a$", false, "a\n", false),
        ("a\\Z", false, "a\n", false),
        ("a\\Z", false, "a", true),
        ("(?n)a\\Z", false, "a\nb", false),
        ("a[$]", false, "a$", true),
        ("a\\$", false, "a$", true),
        ("(?b)^a$", false, "a\n", false),
    ] {
        assert_eq!(
            filter_matches(pattern, insensitive, subject),
            want,
            "{subject:?} ~ {pattern:?}"
        );
    }
}
