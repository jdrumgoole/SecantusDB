//! What an `explain` adds to the plan cache's `skipped` count
//! (`serverStatus.metrics.query.planCache.classic`): one for each time the
//! explained command would look for a plan there, since mongod keeps an
//! explained query out of its cache (measured 8.2.11, 2026-12-31).

use bson::{Bson, Document};
use secantus_core::vars::Vars;

use super::order::{found_in_cache, Ask, Uses};
use super::plan_cache::{note_found, Found};
use crate::storage::Storage;
use crate::util::{as_i64, truthy};

/// The explained command `inner` has been answered.
pub(super) fn note(storage: &dyn Storage, db: &str, inner: &Document) {
    for _ in 0..looks(storage, db, inner) {
        note_found(Found::Skipped);
    }
}

fn looks(storage: &dyn Storage, db: &str, inner: &Document) -> usize {
    let Some((name, target)) = inner.iter().next() else {
        return 0;
    };
    let Some(coll) = target.as_str() else {
        return 0;
    };
    let name = name.to_ascii_lowercase();
    if name == "aggregate" {
        return inner
            .get_array("pipeline")
            .map_or(0, |p| pipeline(storage, db, coll, p, inner));
    }
    // A view's read is an aggregate's.
    if crate::views::is_view(storage, db, coll) {
        return 1;
    }
    let first = |field: &str| inner.get_array(field).ok()?.first()?.as_document();
    let (statement, filter, uses) = match name.as_str() {
        "find" => {
            let bounded = ["min", "max"]
                .iter()
                .any(|k| inner.get_document(k).is_ok_and(|d| !d.is_empty()));
            let uses = if bounded || inner.get("tailable").is_some_and(truthy) {
                Uses::Uncached
            } else {
                Uses::Find
            };
            (inner, "filter", uses)
        }
        "count" => (inner, "query", Uses::Count),
        "distinct" => match inner.get_str("key") {
            Ok(key) => (inner, "query", Uses::Distinct(key)),
            Err(_) => return 0,
        },
        "findandmodify" => {
            let flag = |k: &str| inner.get(k).is_some_and(truthy);
            let uses = write(flag("remove"), false, flag("upsert"), true);
            (inner, "query", uses)
        }
        "update" => match first("updates") {
            Some(u) => {
                let flag = |k: &str| u.get(k).is_some_and(truthy);
                (u, "q", write(false, flag("multi"), flag("upsert"), false))
            }
            None => return 0,
        },
        "delete" => match first("deletes") {
            Some(d) => {
                let one = d.get("limit").and_then(as_i64) == Some(1);
                (d, "q", write(true, !one, false, false))
            }
            None => return 0,
        },
        _ => return 0,
    };
    let filter = statement.get_document(filter).cloned().unwrap_or_default();
    read(storage, db, coll, &filter, statement, uses)
}

fn write<'a>(delete: bool, multi: bool, upsert: bool, returns: bool) -> Uses<'a> {
    Uses::Write {
        delete,
        multi,
        upsert,
        returns,
    }
}

/// How often the read of `filter`, with `statement`'s sort, hint, skip,
/// limit and collation, looks.
fn read(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    filter: &Document,
    statement: &Document,
    uses: Uses,
) -> usize {
    let collation = crate::util::effective_collation(storage, db, coll, statement)
        .ok()
        .flatten();
    let number = |k: &str| statement.get(k).and_then(as_i64).unwrap_or(0);
    let ask = Ask {
        db,
        coll,
        filter,
        sort: statement.get_document("sort").ok(),
        hint: crate::argtypes::given_hint(statement),
        collation: collation.as_ref(),
        vars: &Vars::new(),
        limit: 0,
        asked: crate::near::Asked {
            skip: number("skip"),
            limit: number("limit"),
            projection: statement.get_document("projection").ok(),
            ..Default::default()
        },
    };
    found_in_cache(storage, &ask, uses, false).len()
}

/// A pipeline's front, and each `$unionWith`'s own.
fn pipeline(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    stages: &[Bson],
    inner: &Document,
) -> usize {
    let first = stages
        .first()
        .and_then(Bson::as_document)
        .and_then(|s| s.keys().next())
        .map_or("", String::as_str);
    // A stage that makes its own documents reads no collection.
    let reads = !matches!(
        first,
        "$collStats"
            | "$currentOp"
            | "$documents"
            | "$indexStats"
            | "$listLocalSessions"
            | "$listSessions"
            | "$planCacheStats"
            | "$queryStats"
            | "$changeStream"
    );
    let mut looked = 0;
    if reads {
        let Ok((coll, stages)) = crate::aggregate::resolve_view(storage, db, coll, stages.to_vec())
        else {
            return 0;
        };
        let (coll, stages) = (coll.as_str(), stages.as_slice());
        let hoisted = super::hoist::hoist_runnable(stages);
        let query = super::pipeline_canonical(coll, &hoisted);
        let hint = crate::argtypes::given_hint(inner);
        let collation = crate::util::effective_collation(storage, db, coll, inner)
            .ok()
            .flatten();
        let uses = front(storage, db, coll, &hoisted, hint, collation.as_ref());
        let mut statement = Document::new();
        for field in ["hint", "collation"] {
            if let Some(v) = inner.get(field) {
                statement.insert(field, v.clone());
            }
        }
        if let Some(sort) = query.sort {
            statement.insert("sort", sort);
        }
        looked += read(storage, db, coll, &query.filter, &statement, uses);
    }
    for stage in stages.iter().filter_map(Bson::as_document) {
        let none = Document::new();
        looked += match stage.get("$unionWith") {
            Some(Bson::String(other)) => pipeline(storage, db, other, &[], &none),
            Some(Bson::Document(spec)) => match spec.get_str("coll") {
                Ok(other) => {
                    let own = spec.get_array("pipeline").map_or(&[][..], Vec::as_slice);
                    pipeline(storage, db, other, own, &none)
                }
                Err(_) => 0,
            },
            _ => 0,
        };
    }
    looked
}

/// How the front of `hoisted`, a pipeline over `db.coll`, looks for its plan.
pub(crate) fn front<'a>(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    hoisted: &[Bson],
    hint: Option<&Bson>,
    collation: Option<&secantus_core::collation::Collation>,
) -> Uses<'a> {
    Uses::Front {
        sbe: super::sbe_pushdown(storage, db, coll, hoisted, hint, collation).is_some(),
        grouped: super::tries_distinct_group(storage, db, coll, hoisted),
    }
}
