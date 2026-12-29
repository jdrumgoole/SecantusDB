//! The documents a query with a `$text` finds, in the order mongod reads
//! them: what its plan scans of the text index, and beside it the scans of
//! the other branches of an `$or`.

use std::collections::{HashMap, HashSet};

use bson::{Bson, Document};
use secantus_core::fts::Clause;

use super::exec::Env;
use super::node::{Node, Stats};
use super::order::{self, Ask, Rows, Selection};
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
        sort: ask.sort,
        projection: ask.asked.projection.filter(|p| !p.is_empty()),
        skip: ask.asked.skip,
        limit: ask.asked.limit,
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
        projected: false,
        read_behind: false,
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

/// The rows of the `$text`'s own clauses, in the order its plan hands them
/// over, and the keys and documents its scans examined. `met`: every document
/// the scans meet, matching or not.
fn searched(
    storage: &dyn Storage,
    ask: &Ask,
    access: &crate::text::Access,
    max: Option<usize>,
    met: bool,
) -> Result<(Vec<Found>, i64, i64), StorageError> {
    let clause = Clause::read(&access.argument)
        .ok_or_else(|| failed("a $text whose index this server does not read"))?;
    let terms: Vec<String> = clause.query.index_terms.iter().cloned().collect();
    let prefix: Vec<Bson> = access.prefix.iter().map(|(_, v)| v.clone()).collect();
    let all = |parts: Vec<Document>| plan::assemble(parts).unwrap_or_default();
    let on_keys = all(access.on_keys.clone());
    let mut rest = access.rest.clone();
    if !met && !clause.query.found_is_match() {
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
    let (keys, docs) = (found.keys, found.docs);
    if !access.scored {
        let found = found.rows.into_iter();
        return Ok((found.map(|r| (r.rid, r.blob, None)).collect(), keys, docs));
    }
    let mut found = text_or_order(found.rows);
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
    if !met {
        crate::text::keep_scores(
            &access.argument,
            found
                .iter()
                .map(|(_, blob, s)| (&blob[..], s.unwrap_or(0.0))),
        );
    }
    Ok((found, keys, docs))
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
        for (rid, blob, _) in searched(storage, ask, &access, None, true)?.0 {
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

pub(crate) use super::deps::reads_text_score;

/// What is left of `filter` when its `$text` decides nothing.
pub(crate) fn without_search(filter: &Document) -> Option<Document> {
    let parsed = parsed::parsed_query(filter);
    let decides = crate::text::holds(&parsed) || parsed.contains_key("$alwaysFalse");
    (!decides).then(|| super::node::without_twins(&parsed))
}

/// What a plan with a `$text` read.
struct Ran {
    rows: Rows,
    keys: i64,
    docs: i64,
    plan: Node,
    /// What each stage counted, worked out for a profiled operation.
    stats: Option<Stats>,
}

/// The documents `ask`'s filter, with a `$text`, matches, in the order
/// mongod's plan returns them. A write's read under no sort stops at
/// `ask.limit` documents. `first_only`: the plan is worked to its first.
fn ran(storage: &dyn Storage, ask: &Ask, first_only: bool) -> Result<Option<Ran>, StorageError> {
    let canonical = parsed::parsed_query_under(ask.filter, ask.collation);
    if !crate::text::holds(&canonical) {
        // A filter nothing passes.
        return Ok(None);
    }
    if crate::text::is_dry(ask.coll) {
        return Ok(None);
    }
    let node = planned(storage, ask, &canonical)?;
    if !storage.collection_exists(ask.db, ask.coll)? {
        return Ok(None);
    }
    let implied = |partial: &Document| storage.query_implies_partial(ask.filter, partial);
    let access = match crate::text::access(&plan::clauses(&canonical), &implied) {
        Some(Ok(access)) => Some(access),
        _ => None,
    };
    // One search whose reads the store counts as the plan's stages do: every
    // document found is fetched once, and once more to test the rest of the
    // query on.
    let refetched = access.as_ref().and_then(|a| {
        let whole = Clause::read(&a.argument).is_some_and(|c| c.query.found_is_match());
        (a.on_keys.is_empty() && (a.rest.is_empty() || whole)).then_some(!a.rest.is_empty())
    });
    let front = (ask.limit > 0 && ask.sort.is_none()).then_some(ask.limit as usize);
    let profiled = crate::profiler::profiled();
    let mut out = Ran {
        rows: Vec::new(),
        keys: 0,
        docs: 0,
        plan: node,
        stats: None,
    };
    let mut found = None;
    if let Some(access) = &access {
        let (rows, keys, docs) = searched(storage, ask, access, front, false)?;
        out.keys = keys;
        out.docs = docs * if refetched == Some(true) { 2 } else { 1 };
        found = Some(rows);
    }
    if refetched.is_none() || profiled {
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
            ends: (None, None),
            rids: ids.as_deref(),
            whole: None,
            failed: None,
            vars: Some(ask.vars),
            docs: &docs,
            collation: ask.collation,
            skip: ask.asked.skip,
            limit: ask.asked.limit,
            multi: true,
            upsert: false,
            returns: false,
            upsert_returns: false,
            known: None,
            query: Some(ask.filter),
            clustered: ids.is_none(),
        };
        let need = match front {
            // A LIMIT ends by itself.
            Some(front) if ask.asked.limit == 0 => front as i64,
            _ if first_only => 1,
            _ => i64::MAX,
        };
        if let Some(stats) = super::trial::worked_until(&out.plan, &env, need, 0) {
            (out.keys, out.docs) = stats.totals();
            out.stats = Some(stats);
        }
        if found.is_none() {
            let mut slots: Vec<Option<(RecordId, Vec<u8>)>> = rows.into_iter().map(Some).collect();
            let mut seen = HashSet::new();
            let mut read = Vec::new();
            for at in order::reached(unsorted(&out.plan), &env, docs.len()) {
                if !seen.insert(at) {
                    continue;
                }
                if let Some((rid, blob)) = slots[at].take() {
                    read.push((
                        rid,
                        blob,
                        crate::text::score(ask.filter, &docs[at], ask.vars, ask.collation),
                    ));
                }
            }
            found = Some(read);
        }
    }
    out.rows = sorted(storage, found.unwrap_or_default(), ask)?;
    Ok(Some(out))
}

/// The part of a plan that reads: below its sort, paging and projection.
fn unsorted(plan: &Node) -> &Node {
    match plan {
        Node::Sort { input, .. }
        | Node::Projection { input, .. }
        | Node::Skip(_, input)
        | Node::Limit(_, input)
        | Node::SortKeyGenerator(input) => unsorted(input),
        other => other,
    }
}

/// Whether a plan sorts in memory.
fn sorts(plan: &Node) -> bool {
    match plan {
        Node::Sort { .. } => true,
        Node::Projection { input, .. }
        | Node::Skip(_, input)
        | Node::Limit(_, input)
        | Node::SortKeyGenerator(input) => sorts(input),
        _ => false,
    }
}

/// What [`order::ordered_rows`] gives, for a filter with a `$text`; what it
/// examined is noted for the command.
pub(super) fn ordered(storage: &dyn Storage, ask: &Ask) -> Result<Option<Rows>, StorageError> {
    let Some(ran) = ran(storage, ask, false)? else {
        return Ok(Some(Vec::new()));
    };
    crate::opdebug::note_whole_read(crate::ExecStats {
        keys_examined: ran.keys,
        docs_examined: ran.docs,
        has_sort_stage: sorts(&ran.plan),
        plan_summary: super::summary::summary_of_plan(&ran.plan, storage, ask.db, ask.coll),
        // An aggregate's profile entry has no `execStats`.
        exec_stages: ran
            .stats
            .filter(|_| !ask.asked.pipeline)
            .map(|stats| super::stream::exec_stats_doc(&ran.plan, &stats)),
        ..Default::default()
    });
    Ok(Some(ran.rows))
}

/// How many documents a `count` of a filter with a `$text` counts, before
/// its `skip` and `limit` are taken off.
pub(crate) fn counted(
    storage: &dyn Storage,
    ask: &Ask,
    skip: i64,
    limit: i64,
) -> Result<i64, StorageError> {
    let ask = Ask {
        limit: if limit > 0 { skip + limit } else { 0 },
        ..copy(ask)
    };
    let Some(ran) = ran(storage, &ask, false)? else {
        return Ok(0);
    };
    let n = ran.rows.len() as i64;
    let summary = super::summary::summary_of_plan(&ran.plan, storage, ask.db, ask.coll);
    let plan = Node::Count(Box::new(ran.plan));
    crate::opdebug::note_whole_read(crate::ExecStats {
        keys_examined: ran.keys,
        docs_examined: ran.docs,
        plan_summary: summary,
        exec_stages: ran.stats.map(|read| {
            super::stream::exec_stats_doc(&plan, &super::trial::count_over(read, n, skip, limit))
        }),
        ..Default::default()
    });
    Ok(n)
}

fn copy<'a>(ask: &Ask<'a>) -> Ask<'a> {
    Ask {
        db: ask.db,
        coll: ask.coll,
        filter: ask.filter,
        sort: ask.sort,
        hint: None,
        collation: ask.collation,
        vars: ask.vars,
        limit: ask.limit,
        asked: ask.asked,
    }
}

/// [`order::write_selection`] for a filter with a `$text`.
pub(super) fn selection(
    storage: &dyn Storage,
    ask: &Ask,
    delete: bool,
    multi: bool,
    upsert: bool,
) -> Result<Selection, StorageError> {
    let started_ms = super::stream::clock_ms();
    let fields = ask.asked.projection.filter(|p| !multi && !p.is_empty());
    let sorted = ask.sort.is_some_and(|s| !s.is_empty());
    let ask = Ask {
        sort: ask.sort.filter(|_| sorted),
        limit: i64::from(!multi),
        asked: crate::near::Asked {
            limit: i64::from(sorted),
            sort: ask.sort.filter(|_| sorted),
            projection: None,
            ..ask.asked
        },
        ..copy(ask)
    };
    let ran = ran(storage, &ask, !multi)?;
    let rows = ran.as_ref().map(|r| r.rows.clone()).unwrap_or_default();
    let summary = ran
        .as_ref()
        .and_then(|r| super::summary::summary_of_plan(&r.plan, storage, ask.db, ask.coll))
        .unwrap_or_else(|| "EOF".into());
    let (keys_examined, docs_examined) = ran.as_ref().map_or((0, 0), |r| (r.keys, r.docs));
    Ok(Selection {
        rids: rows.iter().map(|(rid, _)| rid.clone()).collect(),
        first: rows.first().map(|(_, blob)| blob.clone()),
        missed: rows.is_empty() && !upsert,
        matched: rows,
        keys_examined,
        docs_examined,
        summary,
        run: ran.and_then(|ran| {
            let read = super::stream::Report::of_run(ran.stats?);
            let input = Box::new(ran.plan);
            let write = if delete {
                Node::Delete {
                    batched: multi,
                    input,
                }
            } else {
                Node::Update(input)
            };
            Some(super::stream::WriteRun {
                plan: match fields {
                    Some(fields) => Node::Projection {
                        name: "PROJECTION_DEFAULT",
                        spec: fields.clone(),
                        input: Box::new(write),
                    },
                    None => write,
                },
                read: Some(read),
                examined: 0,
                started_ms,
                delete_batch_docs: storage.batched_delete_targets().batch_docs,
                tried: None,
            })
        }),
        pending: None,
    })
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
        sort: Some(&by),
        ..copy(ask)
    };
    Ok(order::sorted_over(storage, with_scores, &ask)?
        .into_iter()
        .filter_map(|(rid, _)| held.remove(&rid).map(|blob| (rid, blob)))
        .collect())
}
