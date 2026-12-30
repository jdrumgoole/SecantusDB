//! mongod's bounds on the size of an aggregation pipeline.
//!
//! Three refusals, each measured against mongod 8.2.11 on 2026-12-28:
//!
//! - 7749501: a pipeline, or one inside a stage, of more than
//!   [`MAX_STAGES`] stages as the client wrote it. Every stage's name has
//!   been read by then, and no stage's argument. Also a view whose chain
//!   holds more, and a stage's own pipeline with its view's in front
//!   ([`check_views`]; measured 8.2.12, 2026-12-30).
//! - 232: pipelines nested more than [`MAX_NESTED`] deep in `$lookup` and
//!   `$unionWith`.
//! - 5054701: more than [`MAX_STAGES`] once a view's pipeline is in front of
//!   it and the stages mongod writes as several are ([`parsed_stages`]).

use bson::Bson;

use crate::aggregate::sub_pipelines;
use crate::CommandError;

/// mongod's `internalPipelineLengthLimit`.
pub const MAX_STAGES: usize = 1000;
/// mongod's `kMaxSubPipelineViewDepth`.
pub const MAX_NESTED: usize = 20;

/// Refuse a pipeline too long, or nested too deeply, as the client wrote it.
pub(crate) fn check(pipeline: &[Bson]) -> Result<(), CommandError> {
    check_at(pipeline, 0)
}

/// Bounded recursion: past [`MAX_NESTED`] it returns.
fn check_at(pipeline: &[Bson], depth: usize) -> Result<(), CommandError> {
    if depth > MAX_NESTED {
        return Err(CommandError::new(
            232,
            "MaxSubPipelineDepthExceeded",
            format!("Maximum number of nested sub-pipelines exceeded. Limit is {MAX_NESTED}"),
        ));
    }
    check_written(pipeline.len())?;
    for (name, inner, _) in pipeline.iter().flat_map(sub_pipelines) {
        // A `$facet` holds no `$facet`, and is not a level.
        check_at(inner, depth + usize::from(name != "$facet"))?;
    }
    Ok(())
}

/// Refuse a pipeline written with `stages` stages, when that is too many.
pub(crate) fn check_written(stages: usize) -> Result<(), CommandError> {
    if stages > MAX_STAGES {
        return Err(CommandError::new(
            7_749_501,
            "Location7749501",
            format!("Pipeline length must be no longer than {MAX_STAGES} stages."),
        ));
    }
    Ok(())
}

/// Refuse the views `pipeline`'s stages read when one resolves to too many
/// stages, alone or in front of the pipeline a stage runs over it. A command
/// that reads such a view itself is refused as the view is resolved.
pub(crate) fn check_views(
    storage: &dyn crate::storage::Storage,
    db: &str,
    pipeline: &[Bson],
) -> Result<(), CommandError> {
    let views = crate::opdebug::resolved_views(storage, db, None, pipeline);
    let length = |view: &str| {
        let stages = views.get(view)?.get_array("resolvedPipeline").ok()?;
        Some(stages.len())
    };
    for view in views.keys() {
        check_written(length(view).unwrap_or(0))?;
    }
    if views.is_empty() {
        return Ok(());
    }
    check_over_views(pipeline, &length)
}

/// Bounded recursion: [`check`] has refused deeper nesting.
fn check_over_views(
    pipeline: &[Bson],
    length: &dyn Fn(&str) -> Option<usize>,
) -> Result<(), CommandError> {
    for stage in pipeline {
        let view = stage
            .as_document()
            .and_then(|d| d.iter().next())
            .and_then(|(name, spec)| {
                let source = if name == "$lookup" { "from" } else { "coll" };
                length(spec.as_document()?.get_str(source).ok()?)
            });
        for (_, inner, _) in sub_pipelines(stage) {
            check_written(view.unwrap_or(0) + inner.len())?;
            check_over_views(inner, length)?;
        }
    }
    Ok(())
}

/// Refuse a pipeline too long as mongod runs it: `pipeline` has its view's
/// stages in front.
pub(crate) fn check_parsed(pipeline: &[Bson]) -> Result<(), CommandError> {
    if pipeline.iter().map(parsed_stages).sum::<usize>() > MAX_STAGES {
        return Err(CommandError::new(
            5_054_701,
            "Location5054701",
            format!("Pipeline length must be no longer than {MAX_STAGES} stages"),
        ));
    }
    pipeline
        .iter()
        .flat_map(sub_pipelines)
        .try_for_each(|(_, inner, _)| check_parsed(inner))
}

/// How many stages mongod parses this one into. Each count is measured, by
/// how many copies of the stage fit the limit.
fn parsed_stages(stage: &Bson) -> usize {
    let Some((name, spec)) = stage.as_document().and_then(|d| d.iter().next()) else {
        return 1;
    };
    match name.as_str() {
        "$count" | "$sortByCount" | "$bucket" | "$densify" => 2,
        "$setWindowFields" => spec.as_document().map_or(1, |s| {
            window_stages(s.get("partitionBy"), s.contains_key("sortBy"))
        }),
        "$fill" => spec.as_document().map_or(1, |s| {
            let output = s.get_document("output").ok();
            let has = |key| {
                output.is_some_and(|o| {
                    o.values()
                        .any(|f| f.as_document().is_some_and(|f| f.contains_key(key)))
                })
            };
            let partitioned = s.contains_key("partitionBy") || s.contains_key("partitionByFields");
            // A `$setWindowFields` over a document of the partition's fields
            // for the methods, and an `$addFields` for the values.
            let methods = match (has("method"), partitioned) {
                (false, _) => 0,
                (true, false) => 2,
                (true, true) => 4,
            };
            (methods + usize::from(has("value"))).max(1)
        }),
        _ => 1,
    }
}

/// A partition that is not a field path is computed into a field of its own
/// before the sort, and taken out after.
fn window_stages(partition: Option<&Bson>, sorted: bool) -> usize {
    match partition {
        None | Some(Bson::Null) => 1 + usize::from(sorted),
        Some(Bson::String(_)) => 2,
        Some(_) => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::{bson, doc, Document};

    fn code(r: Result<(), CommandError>) -> i32 {
        r.err().map_or(0, |e| e.code)
    }

    fn nested(levels: usize) -> Vec<Bson> {
        let mut pipeline: Vec<Bson> = Vec::new();
        for _ in 0..levels {
            pipeline = vec![Bson::Document(
                doc! {"$lookup": {"from": "c", "as": "x", "pipeline": pipeline}},
            )];
        }
        pipeline
    }

    #[test]
    fn a_thousand_stages_and_twenty_levels_are_the_most() {
        let stages = |n| vec![bson!({"$match": {}}); n];
        assert_eq!(code(check(&stages(1000))), 0);
        assert_eq!(code(check(&stages(1001))), 7_749_501);
        let inner = |n| vec![bson!({"$facet": {"x": stages(n)}})];
        assert_eq!(code(check(&inner(1000))), 0);
        assert_eq!(code(check(&inner(1001))), 7_749_501);
        assert_eq!(code(check(&nested(20))), 0);
        assert_eq!(code(check(&nested(21))), 232);
    }

    #[test]
    fn a_stage_counts_as_mongod_parses_it() {
        let most = |stage: Document| {
            let stage = Bson::Document(stage);
            (1..=1001)
                .rev()
                .find(|n| check_parsed(&vec![stage.clone(); *n]).is_ok())
                .unwrap_or(0)
        };
        assert_eq!(most(doc! {"$match": {}}), 1000);
        assert_eq!(most(doc! {"$count": "x"}), 500);
        assert_eq!(
            most(
                doc! {"$fill": {"sortBy": {"a": 1}, "output": {"q": {"method": "locf"}, "r": {"value": 1}}}}
            ),
            333
        );
        assert_eq!(
            most(doc! {"$setWindowFields": {"partitionBy": {"$add": ["$p"]}, "output": {}}}),
            250
        );
    }
}
