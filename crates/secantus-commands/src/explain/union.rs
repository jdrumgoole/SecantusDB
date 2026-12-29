//! A `$unionWith` over a collection as `explain` lists it (RM-426): mongod
//! 8.2.11 explains the sub-pipeline as it explains an aggregate of its own,
//! so the listing's `pipeline` is a `$cursor` holding the sub-query's
//! `queryPlanner` (and `executionStats` above that verbosity), then the
//! stages the cursor did not absorb.

use std::cell::Cell;

use bson::{doc, Bson, Document};

use crate::CommandContext;

use super::Verbosity;

/// `reply`, an aggregate's explain, with each top-level `$unionWith` over
/// a collection listing its sub-pipeline explained.
pub(super) fn explain_unions(
    mut reply: Document,
    inner: &Document,
    verbosity: Verbosity,
    ctx: &mut CommandContext,
) -> Document {
    let fusions = fusion_inputs(inner);
    let written = written_fusion_unions(inner);
    let Ok(stages) = reply.get_array_mut("stages") else {
        return reply;
    };
    explain_union_stages(stages, fusions, written, verbosity, ctx);
    reply
}

/// The `$unionWith`s of a `$facet`'s pipeline over a collection explained
/// as a top-level one is (RM-10012): `stages` is the pipeline as listed,
/// `prepared` the stages it was listed from, a fusion's input pipelines
/// already expanded into the `$unionWith`s they run in.
pub(super) fn explain_facet_unions(
    stages: &mut [Bson],
    prepared: &[Document],
    verbosity: Verbosity,
    ctx: &mut CommandContext,
) {
    let prepared: Vec<Bson> = prepared.iter().cloned().map(Bson::Document).collect();
    let fusions = fusion_inputs_of(&prepared);
    if fusions.iter().all(Option::is_none) {
        return;
    }
    explain_union_stages(stages, fusions, Vec::new(), verbosity, ctx);
}

fn explain_union_stages(
    stages: &mut [Bson],
    fusions: Vec<Option<FusionInput>>,
    written: Vec<Vec<Bson>>,
    verbosity: Verbosity,
    ctx: &mut CommandContext,
) {
    let mut fusions = fusions.into_iter();
    let mut written = written.into_iter();
    for stage in stages.iter_mut() {
        let Some(listed) = stage.as_document_mut() else {
            continue;
        };
        let (coll, pipeline) = match listed.get("$unionWith") {
            Some(Bson::String(c)) => (c.clone(), Vec::new()),
            Some(Bson::Document(spec)) => match spec.get_str("coll") {
                Ok(c) => (
                    c.to_owned(),
                    spec.get_array("pipeline").cloned().unwrap_or_default(),
                ),
                Err(_) => continue,
            },
            _ => continue,
        };
        // The `$unionWith` a `$rankFusion` / `$scoreFusion` input pipeline
        // runs in (RM-696): mongod explains the input pipeline the user
        // wrote under its `$cursor`, then the stages it desugars the
        // fusion into, listed (RM-200), which are not a pipeline the
        // parser takes.
        let fusion = fusions.next().flatten();
        // A `$unionWith` the user wrote with a fusion in its pipeline: mongod
        // explains that pipeline as an aggregate of its own, the fusion and
        // the `$unionWith`s of its inputs included (RM-10010).
        if matches!(fusion, Some((_, _, ref run)) if !is_fusion_input(run)) {
            let Some(user) = written.next() else { continue };
            match explained(&coll, &user, verbosity, ctx) {
                Some(sub) => {
                    let mut out = doc! { "coll": coll };
                    out.insert("pipeline", sub);
                    listed.insert("$unionWith", out);
                }
                None => continue,
            }
            continue;
        }
        let sub = match fusion {
            Some((prefix, listed_len, runnable)) => {
                let Some(mut sub) = explained(&coll, &prefix, verbosity, ctx) else {
                    continue;
                };
                let mut rest: Vec<Bson> = pipeline.iter().skip(listed_len).cloned().collect();
                if verbosity != Verbosity::QueryPlanner {
                    count_fusion_stages(&coll, &runnable, prefix.len(), &mut rest, ctx);
                    if prefix.first().is_some_and(searches) {
                        rest.iter_mut().for_each(list_details_as_parsed);
                    }
                }
                sub.extend(rest);
                sub
            }
            None => {
                if super::hybrid::has_hybrid(&Bson::Array(pipeline.clone())) {
                    continue;
                }
                match explained(&coll, &pipeline, verbosity, ctx) {
                    Some(sub) => sub,
                    None => continue,
                }
            }
        };
        let mut out = doc! { "coll": coll };
        out.insert("pipeline", sub);
        listed.insert("$unionWith", out);
    }
}

fn searches(stage: &Bson) -> bool {
    stage
        .as_document()
        .is_some_and(|s| s.contains_key("$vectorSearch"))
}

/// The empty `details` of a searched fusion input is listed as it was
/// parsed where the pipeline ran, not as the constant the optimizer makes of
/// it (measured 8.2.11, 2026-12-29).
fn list_details_as_parsed(v: &mut Bson) {
    let Bson::Document(d) = v else { return };
    for (name, v) in d.iter_mut() {
        if name == "details" && v.as_document() == Some(&doc! { "$const": [] }) {
            *v = Bson::Array(Vec::new());
        } else {
            list_details_as_parsed(v);
        }
    }
}

/// Whether the pipeline a `$unionWith` runs is a fusion input's: it ends on
/// the stage that closes one input, which no user's pipeline holds.
fn is_fusion_input(runnable: &[Document]) -> bool {
    runnable
        .last()
        .is_some_and(|s| s.contains_key("$_secantusFusePrep"))
}

/// The pipelines of the `$unionWith`s the user wrote with a fusion in
/// them, in order.
fn written_fusion_unions(inner: &Document) -> Vec<Vec<Bson>> {
    let Ok(pipeline) = inner.get_array("pipeline") else {
        return Vec::new();
    };
    pipeline
        .iter()
        .filter_map(Bson::as_document)
        .filter_map(|d| d.get_document("$unionWith").ok())
        .filter(|spec| spec.contains_key("coll"))
        .filter_map(|spec| spec.get_array("pipeline").ok())
        .filter(|sub| crate::hybrid::mentions_hybrid(sub))
        .cloned()
        .collect()
}

/// For each top-level `$unionWith` over a collection, in order: when it is
/// one a fusion input pipeline runs in, the stages of that pipeline the
/// user wrote (those before the first the fusion added) and how many
/// stages they list as.
/// A fusion input's user-written stages, how many stages they list as,
/// and the whole pipeline its `$unionWith` runs.
type FusionInput = (Vec<Bson>, usize, Vec<Document>);

fn fusion_inputs(inner: &Document) -> Vec<Option<FusionInput>> {
    let (Ok(coll), Ok(pipeline)) = (inner.get_str("aggregate"), inner.get_array("pipeline")) else {
        return Vec::new();
    };
    if !crate::hybrid::mentions_hybrid(pipeline) {
        return Vec::new();
    }
    let Ok(prepared) = crate::hybrid::prepare_for_explain(pipeline.clone(), Some(coll), None)
    else {
        return Vec::new();
    };
    fusion_inputs_of(&prepared)
}

/// [`fusion_inputs`] of a pipeline already prepared.
fn fusion_inputs_of(prepared: &[Bson]) -> Vec<Option<FusionInput>> {
    prepared
        .iter()
        .filter_map(Bson::as_document)
        .filter_map(|d| d.get_document("$unionWith").ok())
        .filter(|spec| spec.contains_key("coll"))
        .map(|spec| {
            let sub = spec.get_array("pipeline").ok()?;
            if !super::hybrid::has_hybrid(&Bson::Array(sub.clone())) {
                return None;
            }
            let prefix: Vec<Bson> = sub
                .iter()
                .take_while(|s| s.as_document().is_some_and(super::hybrid::is_user_stage))
                .cloned()
                .collect();
            let listed = prefix
                .iter()
                .filter_map(Bson::as_document)
                .map(|d| super::shape::listed_stage(d, "").len())
                .sum();
            let runnable = sub.iter().filter_map(Bson::as_document).cloned().collect();
            Some((prefix, listed, runnable))
        })
        .collect()
}

/// Stamps the listed stages a fusion input's `$unionWith` runs after its
/// `$cursor` (`listed`, from `runnable[skip..]`) with what each returned
/// and, for a blocking one, its memory and spill counters, as mongod
/// 8.2.11 counts the stages of any pipeline it explains (RM-830).
fn count_fusion_stages(
    coll: &str,
    runnable: &[Document],
    skip: usize,
    listed: &mut [Bson],
    ctx: &mut CommandContext,
) {
    let target = Bson::String(coll.to_owned());
    let options = Document::new();
    let mut before = secantus_core::memlimit::SpillReport::default();
    if skip > 0 {
        let through = super::run_through(runnable, skip - 1);
        before = super::count_and_spills(ctx, &target, &through, &options).1;
    }
    let mut at = 0;
    for i in skip..runnable.len() {
        let through = super::run_through(runnable, i);
        let (n, report) = super::count_and_spills(ctx, &target, &through, &options);
        let spilled = report.less(&before);
        before = report;
        for _ in 0..super::shape::listed_stage(&runnable[i], "").len() {
            let Some(stage) = listed.get_mut(at).and_then(Bson::as_document_mut) else {
                return;
            };
            super::spill_fields(stage, &spilled);
            stage.insert("nReturned", Bson::Int64(n));
            stage.insert("executionTimeMillisEstimate", Bson::Int64(0));
            at += 1;
        }
    }
}

/// The stages mongod lists for `pipeline` over `coll`: its explain's
/// `stages`, which open with the sub-query's `$cursor`.
fn explained(
    coll: &str,
    pipeline: &[Bson],
    verbosity: Verbosity,
    ctx: &mut CommandContext,
) -> Option<Vec<Bson>> {
    let name = match verbosity {
        Verbosity::QueryPlanner => "queryPlanner",
        Verbosity::ExecutionStats => "executionStats",
        Verbosity::AllPlans => "allPlansExecution",
    };
    let cmd = doc! {
        "explain": { "aggregate": coll, "pipeline": pipeline.to_vec(), "cursor": {} },
        "verbosity": name,
    };
    let reply = {
        let _nested = Nested::enter();
        super::explain_reply(&cmd, ctx).ok()?
    };
    reply.get_array("stages").ok().cloned()
}

thread_local! {
    static NESTED: Cell<usize> = const { Cell::new(0) };
}

/// Whether the explain being built is a `$unionWith`'s sub-pipeline, which
/// mongod always runs under a `$cursor` of its own
/// (`DocumentSourceCursor`): never the whole reply a pipeline the query
/// absorbs is at the top level, and saved and restored as a cursor is.
pub(super) fn nested() -> bool {
    NESTED.with(|n| n.get() > 0)
}

struct Nested;

impl Nested {
    fn enter() -> Self {
        NESTED.with(|n| n.set(n.get() + 1));
        Nested
    }
}

impl Drop for Nested {
    fn drop(&mut self) {
        NESTED.with(|n| n.set(n.get() - 1));
    }
}
