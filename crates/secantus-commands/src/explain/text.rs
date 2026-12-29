//! The documents a query with a `$text` finds, in the order mongod reads
//! them: what its plan scans of the text index, and beside it the scans of
//! the other branches of an `$or`.

use std::collections::{HashMap, HashSet};

use bson::{Bson, Document};
use secantus_core::fts::Clause;

use super::exec::Env;
use super::node::Node;
use super::order::{self, Ask, Rows};
use super::plan::{self, Query};
use super::{catalog, parsed, resolve_hint, CanonicalQuery};
use crate::storage::{RecordId, Storage, StorageError, TextAsk, TextRow};
use crate::text::SCORE;

/// A document found, with its score where one was added up.
type Found = (RecordId, Vec<u8>, Option<f64>);

fn failed(e: impl std::fmt::Display) -> StorageError {
    StorageError::Internal(e.to_string())
}

/// `ask`'s plan, or mongod's refusal of a `$text` it has none for.
pub(crate) fn planned(
    storage: &dyn Storage,
    ask: &Ask,
    canonical: &Document,
) -> Result<Node, StorageError> {
    let catalog = catalog(storage, ask.db, ask.coll, None)?;
    let implied = |partial: &Document| storage.query_implies_partial(ask.filter, partial);
    let q = Query {
        canonical,
        sort: None,
        projection: None,
        skip: 0,
        limit: 0,
        spent: false,
        hint: resolve_hint(ask.hint, &catalog).unwrap_or(super::Hint::None),
        collation: ask.collation,
        min_max: false,
        clustered_ends: None,
        return_key: false,
        show_record_id: false,
        batch_size: false,
        keys_only: false,
        no_fields: false,
        wanted: None,
        sbe: false,
        implies: &implied,
        oplog: plan::OplogRead::No,
        trial: None,
    };
    let node = plan::plan(&q, &catalog);
    match plan::text_refusal(&q, &node) {
        Some(why) => Err(refused(ask, why)),
        None => Ok(node),
    }
}

/// mongod's 291 for `ask`, for the reason `why`.
fn refused(ask: &Ask, why: &str) -> StorageError {
    super::refused_plan();
    let simple = bson::doc! {"locale": "simple"};
    StorageError::Planner {
        code: 291,
        errmsg: CanonicalQuery {
            ns: format!("{}.{}", ask.db, ask.coll),
            filter: ask.filter,
            sort: ask.asked.sort,
            projection: ask.asked.projection,
            skip: Some(ask.asked.skip),
            limit: Some(ask.asked.limit),
            collation: ask
                .collation
                .map(|c| c.spec())
                .or(ask.asked.pipeline.then_some(&simple)),
            batch_size: None,
        }
        .planner_error(why),
    }
}

/// The rows of the `$text`'s own clauses: `(rows, the ones that match)`,
/// every document its scans hand over, which the order of a TEXT_OR is made
/// of, and which of them match all of `access`.
fn searched(
    storage: &dyn Storage,
    ask: &Ask,
    access: &crate::text::Access,
    max: Option<usize>,
) -> Result<Vec<Found>, StorageError> {
    let clause = Clause::read(&access.argument)
        .ok_or_else(|| failed("a $text whose index this server does not read"))?;
    let terms: Vec<String> = clause.query.index_terms.iter().cloned().collect();
    let prefix: Vec<Bson> = access.prefix.iter().map(|(_, v)| v.clone()).collect();
    let all = |parts: Vec<Document>| plan::assemble(parts).unwrap_or_default();
    let on_keys = all(access.on_keys.clone());
    let mut rest = access.rest.clone();
    if !clause.query.found_is_match() {
        rest.push(bson::doc! { "$text": access.argument.clone() });
    }
    // A TEXT_OR adds up what every scan hands it before anything is tested,
    // so the whole of it is read first.
    let filter = if access.scored {
        on_keys
    } else {
        rest.splice(0..0, access.on_keys.iter().cloned());
        all(std::mem::take(&mut rest))
    };
    let filter = super::stream::expr_last(&filter);
    let found = storage
        .text_rows(
            ask.db,
            ask.coll,
            &TextAsk {
                index: &access.name,
                prefix: &prefix,
                terms: &terms,
                filter: &filter,
                vars: ask.vars,
                collation: ask.collation,
                max: max.filter(|_| !access.scored),
            },
        )?
        .ok_or_else(|| failed("the store has no text index to search"))?;
    if !access.scored {
        return Ok(found.into_iter().map(|r| (r.rid, r.blob, None)).collect());
    }
    let mut found = text_or_order(found);
    let rest = all(rest);
    if !rest.is_empty() {
        let rest = super::stream::expr_last(&rest);
        let mut kept = Vec::with_capacity(found.len());
        for row in found {
            if order::row_matches(&row.1, &rest, ask)? {
                kept.push(row);
            }
        }
        found = kept;
    }
    Ok(found)
}

/// `rows` as they come out of the hash map a TEXT_OR adds the scores up in.
fn text_or_order(rows: Vec<TextRow>) -> Vec<Found> {
    let ids: Option<Vec<i64>> = rows.iter().map(|r| r.rid.as_long()).collect();
    let mut rows: Vec<Option<Found>> = rows
        .into_iter()
        .map(|r| Some((r.rid, r.blob, Some(r.score))))
        .collect();
    match ids {
        Some(ids) => secantus_core::absl_hash::record_id_map_order(&ids)
            .into_iter()
            .filter_map(|at| rows[at].take())
            .collect(),
        // A clustered collection's records have no number to hash: they stay
        // in the order they were met.
        None => rows.into_iter().flatten().collect(),
    }
}

/// Every document that can match `filter`, whose `$text` stands in a branch
/// of an `$or`, and every one the plan's scans of the text index meet.
fn reachable(
    storage: &dyn Storage,
    ask: &Ask,
    filter: &Document,
    implied: &dyn Fn(&Document) -> bool,
    out: &mut HashMap<RecordId, Vec<u8>>,
) -> Result<(), StorageError> {
    let parts = plan::clauses(filter);
    if let Some(Ok(mut access)) = crate::text::access(&parts, implied) {
        access.rest.clear();
        access.scored = true;
        for (rid, blob, _) in searched(storage, ask, &access, None)? {
            out.insert(rid, blob);
        }
        return Ok(());
    }
    if let Some(branches) = parts
        .iter()
        .filter(|p| crate::text::holds(p))
        .find_map(|p| p.get_array("$or").ok())
    {
        for branch in branches.iter().filter_map(Bson::as_document) {
            reachable(storage, ask, branch, implied, out)?;
        }
        return Ok(());
    }
    let filter = super::stream::expr_last(filter);
    if let Some(found) =
        storage.matching_rows(ask.db, ask.coll, &filter, None, ask.collation, ask.vars)?
    {
        out.extend(found.rows);
    }
    Ok(())
}

/// What [`order::ordered_rows`] gives, for a filter with a `$text`.
pub(super) fn ordered(storage: &dyn Storage, ask: &Ask) -> Result<Option<Rows>, StorageError> {
    let canonical = parsed::parsed_query_under(ask.filter, ask.collation);
    if !crate::text::holds(&canonical) {
        // A filter nothing passes.
        return Ok(Some(Vec::new()));
    }
    let node = planned(storage, ask, &canonical)?;
    if !storage.collection_exists(ask.db, ask.coll)? {
        return Ok(Some(Vec::new()));
    }
    let implied = |partial: &Document| storage.query_implies_partial(ask.filter, partial);
    let found = match crate::text::access(&plan::clauses(&canonical), &implied) {
        Some(Ok(access)) => {
            let front = (ask.limit > 0 && ask.sort.is_none()).then_some(ask.limit as usize);
            searched(storage, ask, &access, front)?
        }
        _ => {
            let mut met = HashMap::new();
            reachable(storage, ask, &canonical, &implied, &mut met)?;
            let mut rows: Vec<(RecordId, Vec<u8>)> = met.into_iter().collect();
            rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            let docs = rows
                .iter()
                .map(|(_, blob)| secantus_core::bsondoc::from_bytes(blob).map_err(failed))
                .collect::<Result<Vec<Document>, _>>()?;
            let ids: Option<Vec<i64>> = rows.iter().map(|(rid, _)| rid.as_long()).collect();
            let env = Env {
                rids: ids.as_deref(),
                failed: None,
                vars: Some(ask.vars),
                docs: &docs,
                collation: ask.collation,
                skip: 0,
                limit: 0,
                multi: true,
                upsert: false,
                returns: false,
                upsert_returns: false,
                known: None,
                query: None,
                clustered: ids.is_none(),
            };
            let mut slots: Vec<Option<(RecordId, Vec<u8>)>> = rows.into_iter().map(Some).collect();
            let mut seen = HashSet::new();
            let mut found = Vec::new();
            for at in order::reached(&node, &env, docs.len()) {
                if !seen.insert(at) {
                    continue;
                }
                if let Some((rid, blob)) = slots[at].take() {
                    found.push((rid, blob, crate::text::score(ask.filter, &docs[at])));
                }
            }
            found
        }
    };
    sorted(storage, found, ask).map(Some)
}

/// `found` sorted as `ask` asks, by the score among its fields.
fn sorted(storage: &dyn Storage, found: Vec<Found>, ask: &Ask) -> Result<Rows, StorageError> {
    let bare = |found: Vec<Found>| found.into_iter().map(|(r, b, _)| (r, b)).collect::<Rows>();
    let Some(sort) = ask.sort else {
        return Ok(bare(found));
    };
    let (by, scored) = crate::text::sort_by_score(sort);
    if !scored {
        return order::sorted_over(storage, bare(found), ask);
    }
    let with_scores = found
        .iter()
        .map(|(rid, blob, score)| {
            let mut doc = secantus_core::bsondoc::from_bytes(blob).map_err(failed)?;
            if let Some(score) = score {
                doc.insert(SCORE, *score);
            }
            Ok((rid.clone(), bson::to_vec(&doc).map_err(failed)?))
        })
        .collect::<Result<Rows, StorageError>>()?;
    let mut held: HashMap<RecordId, Vec<u8>> = bare(found).into_iter().collect();
    let ask = Ask {
        db: ask.db,
        coll: ask.coll,
        filter: ask.filter,
        sort: Some(&by),
        hint: None,
        collation: ask.collation,
        vars: ask.vars,
        limit: ask.limit,
        asked: ask.asked,
    };
    Ok(order::sorted_over(storage, with_scores, &ask)?
        .into_iter()
        .filter_map(|(rid, _)| held.remove(&rid).map(|blob| (rid, blob)))
        .collect())
}
