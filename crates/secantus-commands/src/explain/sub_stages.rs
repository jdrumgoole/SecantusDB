//! What mongod 8.2.11's `executionStats` report for the stages a stage runs
//! inside it (RM-539): each stage of a `$facet`'s pipelines its own
//! `nReturned` and memory figures, a `$unionWith` over `$documents` the
//! stages it runs, with theirs, and a `$lookup` what its pipeline examined.
//!
//! Each count is that of a run of the pipeline as far as the stage, as for
//! the stages of the pipeline itself ([`super::count_and_spills`]).

use bson::{doc, Bson, Document};

use crate::{CommandContext, CommandError};

use super::shape;

/// The stage `stage`, listed as `listed`, with what the stages inside it
/// report: `input` is the pipeline that hands it its documents, run over
/// `target` with the command's `options`.
pub(super) fn fill(
    ctx: &mut CommandContext,
    target: &Bson,
    input: &[Document],
    options: &Document,
    stage: &Document,
    listed: &mut Document,
    behind: Option<&Behind>,
) -> Result<(), CommandError> {
    let db = ctx.db_name.clone();
    if let Ok(facets) = stage.get_document("$facet") {
        facet(ctx, target, input, options, facets, listed, &db);
    } else if let Ok(spec) = stage.get_document("$unionWith") {
        union_with(ctx, options, spec, listed, &db);
    } else if let Ok(spec) = stage.get_document("$lookup") {
        lookup(ctx, target, input, options, spec, listed, behind)?;
    }
    // The runs above answer with what they counted: one that `killOp` or
    // `maxTimeMS` stopped is the explain's own failure (#3069).
    secantus_core::deadline::poll_now()?;
    Ok(())
}

/// What the stages behind a `$lookup` whose matches an `$unwind` takes one by
/// one made of it.
pub(super) struct Behind {
    /// The `$unwind` keeps a document that joined with none.
    keeps: bool,
    /// How many documents a `$limit` had it return, if one stopped it.
    stopped: Option<i64>,
    /// How often it was told that no more would be asked of it.
    disposed: i64,
}

impl Behind {
    /// What `after`, which returned `counts`, made of `stage` in front of it.
    pub(super) fn of(stage: &Document, after: &[Document], counts: &[i64]) -> Option<Behind> {
        let joined = stage.get_document("$lookup").ok()?.get_str("as").ok()?;
        let ([first, after @ ..], [returned, counts @ ..]) = (after, counts) else {
            return None;
        };
        let (path, keeps) = match first.get("$unwind")? {
            Bson::String(path) => (path.as_str(), false),
            Bson::Document(spec) => (
                spec.get_str("path").ok()?,
                spec.get_bool("preserveNullAndEmptyArrays").unwrap_or(false),
            ),
            _ => return None,
        };
        if path.strip_prefix('$') != Some(joined) {
            return None;
        }
        let limit = after.iter().take_while(|s| super::streams(s)).count();
        let stopped = after
            .get(limit)
            .and_then(|s| s.get("$limit"))
            .and_then(crate::util::as_i64)
            .is_some_and(|n| counts.get(limit).is_some_and(|got| *got >= n));
        let groups = |s: &Document| {
            ["$group", "$sortByCount", "$count", "$bucket", "$bucketAuto"]
                .iter()
                .any(|name| s.contains_key(name))
        };
        // A stage that groups disposes of its source once it has taken it
        // all in; a `$facet` does, and so does each of its pipelines that
        // groups (measured 8.2.11, 2026-12-29).
        let disposed = after
            .iter()
            .find_map(|s| match s.get_document("$facet") {
                Ok(facets) => {
                    let each = facets
                        .values()
                        .filter_map(Bson::as_array)
                        .filter(|p| p.iter().filter_map(Bson::as_document).any(groups));
                    Some(1 + each.count() as i64)
                }
                Err(_) => groups(s).then_some(1),
            })
            .filter(|_| !stopped);
        Some(Behind {
            keeps,
            stopped: stopped.then_some(*returned),
            disposed: disposed.unwrap_or(0),
        })
    }
}

fn counted(stage: &mut Document, n: i64) {
    stage.insert("nReturned", Bson::Int64(n));
    stage.insert("executionTimeMillisEstimate", Bson::Int64(0));
}

/// The stages of `stages` listed, each with the count and memory of a run
/// of `head` and the stages as far as it. With `pulls`, a `$limit` among them
/// stops the ones before it, and what it has them take of the documents
/// `head` hands over is returned ([`super::pulled_counts`]).
fn listed_runs(
    ctx: &mut CommandContext,
    target: &Bson,
    head: &[Document],
    stages: &[Document],
    options: &Document,
    db: &str,
    pulls: bool,
) -> (Vec<Bson>, Option<i64>) {
    let full = [head, stages].concat();
    let mut before = if head.is_empty() {
        secantus_core::memlimit::SpillReport::default()
    } else {
        super::count_and_spills(ctx, target, head, options).1
    };
    let (mut counts, mut spills) = (Vec::new(), Vec::new());
    for i in 0..stages.len() {
        let through = super::run_through(&full, head.len() + i);
        let (n, report) = super::count_and_spills(ctx, target, &through, options);
        spills.push(report.less(&before));
        before = report;
        counts.push(n);
    }
    let taken = pulls
        .then(|| super::pulled_counts(ctx, target, &full, head.len(), options, &mut counts))
        .flatten();
    let mut out = Vec::new();
    for ((stage, n), spilled) in stages.iter().zip(counts).zip(spills) {
        for mut listed in shape::listed_stage(stage, db) {
            super::spill_fields(&mut listed, &spilled);
            counted(&mut listed, n);
            out.push(Bson::Document(listed));
        }
    }
    (out, taken)
}

/// mongod's tee hands each facet what the stage took, or as much of it as a
/// `$limit` in the facet has it read (measured 8.2.11, 2026-12-29); each
/// stage after it counts what it returned.
fn facet(
    ctx: &mut CommandContext,
    target: &Bson,
    input: &[Document],
    options: &Document,
    facets: &Document,
    listed: &mut Document,
    db: &str,
) {
    let Ok(out) = listed.get_document_mut("$facet") else {
        return;
    };
    let mut filled = Document::new();
    let taken = super::count_through(ctx, target, input, options);
    // A facet's pipelines run in the classic engine, over what the stages
    // in front handed the `$facet`: nothing of theirs is pushed into the
    // query (a `$count` over a collection would be SBE's `$group`).
    let mut head = input.to_vec();
    // The documents hold what all the facets read of them, and no more
    // (measured 8.2.11, 2026-12-29).
    let queried = |stage: &Document| ["$match", "$sort"].iter().any(|n| stage.contains_key(n));
    if input.iter().all(queried) {
        let facet = [doc! { "$facet": facets.clone() }];
        head.extend(super::deps::projection(&facet).map(|p| doc! { "$project": p }));
    }
    head.push(doc! { "$_internalInhibitOptimization": {} });
    for (field, sub) in facets {
        let Bson::Array(stages) = sub else {
            return;
        };
        // As mongod's optimizer leaves the pipeline (RM-538).
        // The `$sort` a `$rankFusion` input ranks by writes the sort key
        // (`outputSortKeyMetadata`): no query layer runs it in a facet.
        let stages: Vec<Document> =
            super::hybrid::rank_sorts(&super::hoist::optimized_sub_pipeline(stages))
                .into_iter()
                .filter_map(|s| match s {
                    Bson::Document(d) => Some(d),
                    _ => None,
                })
                .collect();
        let (listed_stages, pulled) = listed_runs(ctx, target, &head, &stages, options, db, true);
        let mut tee = doc! { "$internalFacetTeeConsumer": {} };
        counted(&mut tee, pulled.unwrap_or(taken));
        let mut pipeline = vec![Bson::Document(tee)];
        pipeline.extend(listed_stages);
        // A fusion input's `$unionWith` is explained as an aggregate of its
        // own, as at the top level (RM-10012).
        super::union::explain_facet_unions(
            &mut pipeline,
            &stages,
            super::Verbosity::ExecutionStats,
            ctx,
        );
        shape::fold_sort_limits(&mut pipeline);
        filled.insert(field.clone(), pipeline);
    }
    *out = filled;
}

/// A `$unionWith` whose pipeline makes its own documents runs it as the
/// stages `$documents` is (`$queue`, `$project`, `$unwind`,
/// `$replaceRoot`), which it lists with the documents' expression as parsed,
/// not folded into one constant (measured 8.2.11). One over a collection is
/// explained as an aggregate of its own (`super::union`, RM-426).
fn union_with(
    ctx: &mut CommandContext,
    options: &Document,
    spec: &Document,
    listed: &mut Document,
    db: &str,
) {
    if spec.contains_key("coll") {
        return;
    }
    let Ok(pipeline) = spec.get_array("pipeline") else {
        return;
    };
    let stages: Vec<Document> = pipeline
        .iter()
        .filter_map(Bson::as_document)
        .cloned()
        .collect();
    let Some(docs) = stages.first().and_then(|s| s.get("$documents")).cloned() else {
        return;
    };
    let Ok(out) = listed.get_document_mut("$unionWith") else {
        return;
    };
    let target = Bson::Int32(1);
    let field = super::DOCUMENTS_FIELD;
    let path = format!("${field}");
    let unwound = vec![
        doc! { "$documents": [{}] },
        doc! { "$addFields": { field: docs.clone() } },
        doc! { "$unwind": { "path": path.clone() } },
    ];
    let mut head = unwound.clone();
    head.push(doc! { "$replaceRoot": { "newRoot": path.clone() } });
    let each = super::count_through(ctx, &target, &unwound, options);
    let mut queue = doc! { "$queue": [] };
    counted(&mut queue, 1);
    let mut project = doc! { "$project": { "_id": true, field: parsed(&docs) } };
    counted(&mut project, 1);
    let mut unwind = doc! { "$unwind": { "path": path.clone() } };
    counted(&mut unwind, each);
    let mut replace = doc! { "$replaceRoot": { "newRoot": path } };
    counted(&mut replace, each);
    let mut listed_pipeline: Vec<Bson> = [queue, project, unwind, replace]
        .into_iter()
        .map(Bson::Document)
        .collect();
    let (after, _) = listed_runs(ctx, &target, &head, &stages[1..], options, db, false);
    listed_pipeline.extend(after);
    out.insert("pipeline", listed_pipeline);
}

/// An expression as mongod's parser leaves it, before the optimizer folds
/// it: an array and an expression object element by element, a field path
/// as written, any other value a `$const`. An operator is listed as
/// [`shape::constified`] lists it.
fn parsed(v: &Bson) -> Bson {
    match v {
        Bson::Array(items) => Bson::Array(items.iter().map(parsed).collect()),
        Bson::Document(d) if d.keys().next().is_none_or(|k| !k.starts_with('$')) => {
            Bson::Document(d.iter().map(|(k, x)| (k.clone(), parsed(x))).collect())
        }
        Bson::String(s) if s.starts_with('$') => v.clone(),
        Bson::Document(_) => shape::constified(v),
        other => Bson::Document(doc! { "$const": other.clone() }),
    }
}

/// A `$lookup` reports what its pipeline examined in the collection it read
/// (`totalDocsExamined`, `totalKeysExamined`, `collectionScans`,
/// `indexesUsed`), summed over the runs of its pipeline (measured 8.2.11):
/// none for a pipeline that makes its own documents. mongod's sub-pipeline
/// cache runs the read of `from` once for every outer document unless the
/// pipeline's first stage is correlated (a `let` variable in it, or the
/// `foreignField` match the join fields put in front), and then at each.
/// The equality form without a pipeline runs in SBE and is RM-683.
fn lookup(
    ctx: &mut CommandContext,
    target: &Bson,
    input: &[Document],
    options: &Document,
    spec: &Document,
    listed: &mut Document,
    behind: Option<&Behind>,
) -> Result<(), CommandError> {
    // The equality form has no pipeline: the join's `$match` is all it runs.
    let no_pipeline = Vec::new();
    let pipeline = match spec.get_array("pipeline") {
        Ok(p) => p,
        Err(_) if spec.contains_key("localField") => &no_pipeline,
        Err(_) => return Ok(()),
    };
    let documents = pipeline
        .first()
        .and_then(Bson::as_document)
        .is_some_and(|s| s.contains_key("$documents"));
    if documents {
        listed.insert("totalDocsExamined", Bson::Int64(0));
        listed.insert("totalKeysExamined", Bson::Int64(0));
        listed.insert("collectionScans", Bson::Int64(0));
        listed.insert("indexesUsed", Bson::Array(Vec::new()));
        return Ok(());
    }
    let Ok(from) = spec.get_str("from") else {
        return Ok(());
    };
    let let_spec = spec.get_document("let").ok();
    let join = match (spec.get_str("localField"), spec.get_str("foreignField")) {
        (Ok(lf), Ok(ff)) => Some((lf, ff)),
        _ => None,
    };
    let correlated = join.is_some()
        || pipeline
            .first()
            .is_some_and(|first| crate::aggregate::uses_variable(first, let_spec));
    let outer = super::documents_through(ctx, target, input, options);
    let runs: Vec<Option<Document>> = if correlated {
        outer
            .iter()
            .filter_map(Bson::as_document)
            .cloned()
            .map(Some)
            .collect()
    } else if outer.is_empty() {
        Vec::new()
    } else if caches(ctx, from, pipeline) {
        vec![None]
    } else {
        vec![None; outer.len()]
    };
    let behind = behind.filter(|_| correlated || runs.len() > 1);
    // The documents the join has made, where the next is asked for only
    // once those are taken.
    let mut made = 0;
    let mut examined = Examined::default();
    let (mut nth, all) = (0, runs.len());
    for run in runs {
        // One run for each outer document, and a nested `$lookup` multiplies.
        secantus_core::deadline::poll_now()?;
        let mut stages = pipeline.clone();
        let mut lets = Document::new();
        if let Some(doc) = &run {
            if let Some((lf, ff)) = join {
                let filter = crate::aggregate::lookup_filter(doc, lf, ff);
                stages.insert(0, Bson::Document(doc! { "$match": filter }));
            }
            for (name, expr) in let_spec.into_iter().flatten() {
                let bound = match secantus_core::expressions::evaluate_field(
                    doc,
                    expr,
                    &Default::default(),
                ) {
                    Ok(secantus_core::expressions::Field::Value(v)) => {
                        Bson::Document(doc! { "$literal": v })
                    }
                    _ => Bson::String("$$REMOVE".into()),
                };
                lets.insert(name.clone(), bound);
            }
        } else if let Some(ls) = let_spec {
            // An uncorrelated first stage reads none of them; the rest run
            // in the classic engine after the cursor, which is not counted.
            for (name, _) in ls {
                lets.insert(name.clone(), Bson::Null);
            }
        }
        let mut inner = doc! { "aggregate": from, "pipeline": stages, "cursor": {} };
        if !lets.is_empty() {
            inner.insert("let", lets);
        }
        if let Some(c) = options.get("collation") {
            inner.insert("collation", c.clone());
        }
        let cmd = doc! { "explain": inner, "verbosity": "executionStats" };
        let Ok(reply) = super::explain_reply(&cmd, ctx) else {
            return Ok(());
        };
        let stats = reply
            .get_array("stages")
            .ok()
            .and_then(|s| s.first())
            .and_then(Bson::as_document)
            .and_then(|s| s.get_document("$cursor").ok())
            .and_then(|c| c.get_document("executionStats").ok())
            .or_else(|| reply.get_document("executionStats").ok());
        let Some(stats) = stats else {
            return Ok(());
        };
        let last = reply.get_array("stages").ok().and_then(|s| s.last());
        let found = last
            .and_then(Bson::as_document)
            .unwrap_or(stats)
            .get("nReturned")
            .and_then(crate::util::as_i64)
            .unwrap_or(0);
        examined.add(stats);
        nth += 1;
        let Some(behind) = behind else {
            continue;
        };
        // An `$unwind` takes the matches one by one, and a `$limit` met
        // leaves the documents after unjoined.
        made += if behind.keeps { found.max(1) } else { found };
        if behind.stopped.is_some_and(|n| made >= n) {
            break;
        }
        // The last search is still open when the stage is told that no more
        // is asked of it, and is counted then once more.
        if nth == all {
            for _ in 0..behind.disposed {
                examined.add(stats);
            }
        }
    }
    listed.insert("totalDocsExamined", Bson::Int64(examined.docs));
    listed.insert("totalKeysExamined", Bson::Int64(examined.keys));
    listed.insert("collectionScans", Bson::Int64(examined.scans));
    listed.insert(
        "indexesUsed",
        Bson::Array(examined.indexes.into_iter().map(Bson::String).collect()),
    );
    Ok(())
}

/// Whether what `pipeline` finds in `from` first is small enough to be kept
/// for every document after (`internalDocumentSourceLookupCacheSizeBytes`,
/// 100 MB); else each reads it again.
fn caches(ctx: &CommandContext, from: &str, pipeline: &[Bson]) -> bool {
    let first = pipeline.first().and_then(Bson::as_document);
    let whole = first.is_none_or(|s| s.contains_key("$sort"));
    let size = || {
        let sizes = ctx.storage().ok()?.collection_sizes(&ctx.db_name, from);
        Some(sizes.ok()?.data_size)
    };
    !whole || size().is_none_or(|bytes| bytes <= 100 << 20)
}

/// What a `$lookup`'s reads examined, summed.
#[derive(Default)]
struct Examined {
    docs: i64,
    keys: i64,
    scans: i64,
    indexes: Vec<String>,
}

impl Examined {
    fn add(&mut self, stats: &Document) {
        let num = |k: &str| stats.get(k).and_then(crate::util::as_i64).unwrap_or(0);
        self.docs += num("totalDocsExamined");
        self.keys += num("totalKeysExamined");
        if let Ok(stages) = stats.get_document("executionStages") {
            self.walk(stages);
        }
    }

    fn walk(&mut self, stage: &Document) {
        match stage.get_str("stage") {
            Ok("COLLSCAN") => self.scans += 1,
            Ok("IXSCAN" | "COUNT_SCAN" | "DISTINCT_SCAN") => {
                if let Ok(name) = stage.get_str("indexName") {
                    if !self.indexes.iter().any(|i| i == name) {
                        self.indexes.push(name.to_string());
                    }
                }
            }
            _ => {}
        }
        for key in [
            "inputStage",
            "innerStage",
            "outerStage",
            "thenStage",
            "elseStage",
        ] {
            if let Ok(child) = stage.get_document(key) {
                self.walk(child);
            }
        }
        if let Ok(children) = stage.get_array("inputStages") {
            for child in children.iter().filter_map(Bson::as_document) {
                self.walk(child);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn examined_sums_runs_and_names_each_index_once() {
        let mut e = Examined::default();
        let ixscan = doc! {
            "totalDocsExamined": 1_i64, "totalKeysExamined": 1_i64,
            "executionStages": { "stage": "FETCH", "inputStage": { "stage": "IXSCAN", "indexName": "b_1" } },
        };
        e.add(&ixscan);
        e.add(&ixscan);
        e.add(&doc! { "totalDocsExamined": 2_i32, "executionStages": { "stage": "COLLSCAN" } });
        assert_eq!((e.docs, e.keys, e.scans), (4, 2, 1));
        assert_eq!(e.indexes, vec!["b_1".to_string()]);
    }
}
