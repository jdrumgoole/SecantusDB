//! When a partial index may serve a query, against what mongod 8.2.11 did.
//!
//! Each line of `fixtures/partial_index_use.jsonl` is a query, an index's
//! `partialFilterExpression`, and whether `explain` showed that index among the
//! plans of the query. Recorded 2026-12-30.

use bson::{Bson, Document};
use secantus_storage::query_implies_partial;

/// Where this server keeps to a scan although mongod reads the index.
///
/// mongod compares two regions without looking at which field each is about, and lets
/// "within Q" stand for "intersects F" when the two only overlap. Its answers are then
/// missing documents the query matches.
fn mongod_reads_too_much(query: &Document, filter: &Document) -> bool {
    let (query, filter) = (query.to_string(), filter.to_string());
    query.contains("$geoWithin")
        && (filter.contains("$geoIntersects") || filter.contains("$geoWithin"))
}

/// Safe index reads mongod passes over: a region that shares an edge with the filter's.
const READ_HERE_ONLY: &[&str] = &["g57782", "g57814"];

#[test]
fn a_partial_index_is_used_as_recorded() {
    let mut wrong = Vec::new();
    let (mut run, mut kept_to_a_scan) = (0, 0);
    for line in include_str!("fixtures/partial_index_use.jsonl").lines() {
        let case: serde_json::Value = serde_json::from_str(line).unwrap();
        let doc = |key: &str| match Bson::try_from(case[key].clone()).unwrap() {
            Bson::Document(doc) => doc,
            other => panic!("{key} is {other}"),
        };
        let (query, filter) = (doc("query"), doc("filter"));
        let id = case["id"].as_str().unwrap();
        let recorded = case["used"].as_bool().unwrap();
        let ours = query_implies_partial(&query, &filter);
        run += 1;
        match (ours, recorded) {
            _ if ours == recorded => {}
            (false, true) if mongod_reads_too_much(&query, &filter) => kept_to_a_scan += 1,
            (true, false) if READ_HERE_ONLY.contains(&id) => {}
            _ => wrong.push(format!("{id}: ours {ours}: {line}")),
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(run > 900, "only {run} cases ran");
    assert!(
        kept_to_a_scan > 0,
        "the deliberate difference was not covered"
    );
}
