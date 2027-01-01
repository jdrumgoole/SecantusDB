//! A pipeline that begins with a `$text`: its read, and the text score each
//! document carries through the stages behind it.

use bson::{doc, Bson, Document};
use secantus_core::collation::Collation;
use secantus_core::vars::Vars;

use crate::storage::Storage;
use crate::text::{reads_score, replace_score, SCORE};
use crate::util::{command_error, error_code_name};
use crate::CommandError;

/// The stages that end the score: they make documents of their own, or, as
/// `$redact` does, hand on none (measured 8.2.11, 2026-12-29).
const ENDS: &[&str] = &[
    "$group",
    "$bucket",
    "$bucketAuto",
    "$sortByCount",
    "$count",
    "$facet",
    "$redact",
];

/// The stages that make one new document from each, which keeps the score.
pub(crate) const REPLACES: &[&str] = &["$replaceRoot", "$replaceWith"];

pub(crate) fn stage(of: &Bson) -> Option<(&str, &Bson)> {
    of.as_document()?
        .iter()
        .next()
        .map(|(k, v)| (k.as_str(), v))
}

pub(crate) fn err(code: i32, message: impl Into<String>) -> CommandError {
    CommandError::new(code, error_code_name(code), message)
}

/// Whether a pipeline's first stage searches for text.
pub(crate) fn leads(pipeline: &[Bson]) -> bool {
    matches!(pipeline.first().and_then(stage), Some(("$match", Bson::Document(f)))
        if crate::text::holds(f))
}

/// Whether a pipeline's first stage is a search, whose read is
/// [`read`]'s: a `$text`, a `$vectorSearch` or a `$listSearchIndexes`.
pub(crate) fn searches(pipeline: &[Bson]) -> bool {
    leads(pipeline) || crate::vector_pipeline::searches(pipeline)
}

/// The `$facet` pipelines of `stage` that begin with a `$text`: to mongod a
/// read of the score of the documents given to them.
fn faceted(stage: &Bson) -> bool {
    crate::aggregate::sub_pipelines(stage)
        .iter()
        .any(|(name, sub, _)| *name == "$facet" && leads(sub))
}

/// What mongod refuses of a `$text` in the pipelines inside `pipeline`'s
/// stages as it parses them: its argument, a place behind another stage, and
/// a `$facet` of documents that no `$text` found (measured 8.2.11,
/// 2026-12-29).
pub(crate) fn nested_problem(pipeline: &[Bson]) -> Option<(i32, String)> {
    fn walk(pipeline: &[Bson], found: Option<bool>) -> Option<(i32, String)> {
        for s in pipeline {
            for (name, sub, _) in crate::aggregate::sub_pipelines(s) {
                for inner in sub {
                    let Some(("$match", Bson::Document(filter))) = stage(inner) else {
                        continue;
                    };
                    let cut = crate::crud::text_cut(filter);
                    if let Some(problem) =
                        cut.and_then(|(_, arg)| crate::crud::text_arg_problem(&arg))
                    {
                        return Some(problem);
                    }
                }
                // Another collection's documents are searched for when the
                // stage runs.
                let below = found.filter(|_| name == "$facet");
                if let Some(problem) = walk(sub, below) {
                    return Some(problem);
                }
                if sub.iter().skip(1).any(|s| leads(std::slice::from_ref(s))) {
                    return Some((
                        17313,
                        "$match with $text is only allowed as the first pipeline stage".into(),
                    ));
                }
            }
            if found == Some(false) && faceted(s) {
                return Some((40218, UNAVAILABLE.into()));
            }
        }
        None
    }
    walk(pipeline, Some(leads(pipeline)))
}

/// mongod's refusal of a read of the text score by a pipeline that reads
/// another collection with no `$text` of its own.
fn unavailable(ns: &str) -> CommandError {
    err(
        40218,
        format!(
            "Executor error during aggregate command on namespace: {ns} :: caused by :: \
             {UNAVAILABLE}"
        ),
    )
}

const UNAVAILABLE: &str = "query requires text score metadata, but it is not available";

/// `$$ROOT` where a stage reads it whole, without the hidden `field`.
pub(crate) fn hide_from_root(v: &mut Bson, field: &str) {
    match v {
        Bson::String(s) if s == "$$ROOT" || s == "$$CURRENT" => {
            *v = Bson::Document(doc! {
                "$unsetField": { "field": field, "input": "$$ROOT" }
            });
        }
        Bson::Document(d) => {
            if !(d.len() == 1 && (d.contains_key("$literal") || d.contains_key("$const"))) {
                d.iter_mut().for_each(|(_, v)| hide_from_root(v, field));
            }
        }
        Bson::Array(items) => items.iter_mut().for_each(|v| hide_from_root(v, field)),
        _ => {}
    }
}

/// `stages`, which take documents that hold their score under [`SCORE`],
/// with each read of the score a read of the field, and the field off again
/// at the end. `ns`: the collection the command reads.
fn carry(stages: &[Bson], ns: &str) -> Result<Vec<Bson>, CommandError> {
    let mut out: Vec<Bson> = Vec::with_capacity(stages.len() + 1);
    // `united`: documents of another collection are among them, without one.
    let (mut live, mut united) = (true, false);
    for given in stages {
        let Some((name, spec)) = stage(given) else {
            out.push(given.clone());
            continue;
        };
        let name = name.to_string();
        let mut spec = spec.clone();
        // A sub-pipeline over another collection has a score of its own.
        let own_reads = !matches!(name.as_str(), "$lookup" | "$unionWith" | "$facet");
        if own_reads && reads_score(&spec) {
            // A filter reads the metadata its own query supplies (measured
            // 8.2.11).
            if let ("$match", Bson::Document(filter)) = (name.as_str(), &spec) {
                if let Some((code, message)) = crate::agg_meta::filter_problem(filter) {
                    return Err(err(code, message));
                }
            }
            if united {
                return Err(unavailable(ns));
            }
        }
        match (name.as_str(), &mut spec) {
            ("$sort", Bson::Document(by)) => *by = crate::text::sort_by_score(by).0,
            ("$setWindowFields" | "$fill", Bson::Document(window)) => {
                for (part, value) in window.iter_mut() {
                    match value {
                        Bson::Document(by) if part == "sortBy" => {
                            *by = crate::text::sort_by_score(by).0;
                        }
                        value => {
                            replace_score(value);
                            if live {
                                hide_from_root(value, SCORE);
                            }
                        }
                    }
                }
            }
            ("$facet", Bson::Document(facets)) => {
                for (_, facet) in facets.iter_mut() {
                    if let Bson::Array(stages) = facet {
                        *stages = carry(stages, ns)?;
                    }
                }
            }
            ("$lookup", Bson::Document(join)) => {
                if let Some(bound) = join.get_mut("let") {
                    replace_score(bound);
                    hide_from_root(bound, SCORE);
                }
            }
            ("$unionWith", _) => united = true,
            (_, spec) => {
                replace_score(spec);
                if live {
                    hide_from_root(spec, SCORE);
                }
            }
        }
        if let ("$project", true, Bson::Document(fields)) = (name.as_str(), live, &mut spec) {
            if crate::agg_meta::is_inclusion(fields) {
                fields.insert(SCORE, 1);
            }
        }
        let made = Bson::Document(doc! { name.as_str(): spec });
        out.push(if live && REPLACES.contains(&name.as_str()) {
            Bson::Document(doc! { "$_secantusCarry": { "stage": made, "fields": [SCORE] } })
        } else {
            made
        });
        if live && name == "$redact" {
            out.push(Bson::Document(doc! { "$unset": SCORE }));
        }
        live &= !ENDS.contains(&name.as_str());
    }
    if live {
        // Off before a closing `$out` / `$merge`, which would store it.
        let at = match out.last().and_then(stage) {
            Some(("$out" | "$merge", _)) => out.len() - 1,
            _ => out.len(),
        };
        out.insert(at, Bson::Document(doc! { "$unset": SCORE }));
    }
    Ok(out)
}

/// The read of a pipeline that begins with a search.
pub(crate) struct TextRead {
    /// What the search found, each document with its score under [`SCORE`]
    /// when a stage reads it.
    pub docs: Vec<Document>,
    /// The stages behind the read.
    pub rest: Vec<Bson>,
    /// The query of the read.
    pub filter: Document,
    /// The sort the read took, by the field that holds the score.
    pub sort: Option<Document>,
}

/// mongod's failure of a sort by the score whose documents need no more than
/// some of their fields: it makes a projection of them out of the sort's
/// made-up field name (measured 8.2.11, 2026-12-29).
fn sort_field_problem(front: &crate::explain::PipelineQuery) -> Option<CommandError> {
    let by_score = |sort: &Document| crate::text::sort_by_score(sort).1;
    let part = front
        .projection
        .as_ref()
        .is_some_and(|p| !p.is_empty() && !p.values().any(reads_score));
    let made_up = front
        .sort
        .as_ref()?
        .iter()
        .position(|(_, by)| matches!(by, Bson::Document(_)) && reads_score(by))?;
    (front.limit == 0
        && part
        && by_score(front.sort.as_ref()?)
        && !front.rest.iter().any(reads_score))
    .then(|| {
        err(
            16410,
            format!(
                "Consider using $getField or $setField for a field path with '.' or '$'. :: \
                 caused by :: FieldPath field names may not start with '$', given \
                 '$computed{made_up}'."
            ),
        )
    })
}

/// Read `coll` for `pipeline` (a view's stages in front), when it begins
/// with a search. `ns`: the collection the command names.
#[allow(clippy::too_many_arguments)]
pub(crate) fn read(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    ns: &str,
    pipeline: &[Bson],
    hint: Option<&Bson>,
    vars: &Vars,
    collation: Option<&Collation>,
) -> Result<Option<TextRead>, CommandError> {
    if crate::vector_pipeline::searches(pipeline) {
        return crate::vector_pipeline::read(storage, db, coll, ns, pipeline).map(Some);
    }
    let Some(("$match", Bson::Document(asked))) = pipeline.first().and_then(stage) else {
        return Ok(None);
    };
    if !crate::text::holds(asked) {
        return Ok(None);
    }
    if let Some((code, message)) = crate::text::read_problem(asked, hint, None, false) {
        return Err(err(code, message));
    }
    let front = crate::explain::pipeline_canonical(coll, pipeline);
    if let Some(problem) = sort_field_problem(&front) {
        return Err(problem);
    }
    let hoisted = crate::explain::hoist::hoist_runnable(pipeline);
    let scored = crate::explain::text::reads_text_score(&hoisted[1..]);
    let Some(("$match", Bson::Document(written))) = hoisted.first().and_then(stage) else {
        return Ok(None);
    };
    let filter = crate::text::bind(storage, db, coll, written, scored).map_err(command_error)?;
    let sort = match hoisted.get(1).and_then(stage) {
        Some(("$sort", Bson::Document(by))) => Some(by),
        _ => None,
    };
    // Rows cut only where the plan's own `LIMIT` cuts them.
    let limit = if front.limit > 0 && front.sort.is_some() == sort.is_some() {
        front.skip.saturating_add(front.limit)
    } else {
        0
    };
    let rows = crate::explain::order::find(
        storage,
        &crate::explain::order::Ask {
            db,
            coll,
            filter: &filter,
            sort,
            hint: None,
            collation,
            vars,
            limit,
            asked: crate::near::Asked {
                skip: front.skip,
                limit: front.limit,
                sort,
                projection: front.projection.as_ref(),
                cached: true,
                distinct: None,
                sbe: false,
                with_stages: false,
                pipeline: true,
                no_fields: false,
            },
        },
    )
    .map_err(|e| crate::util::read_error_on_namespace(e, "aggregate", ns))?;
    // A `{$meta: "recordId"}` mongod answers.
    let mut rest = hoisted[1..].to_vec();
    let metas = crate::agg_meta::rewrite(&hoisted, &mut rest);
    let record_ids = if metas.record_id {
        let refs: Vec<&[u8]> = rows.iter().map(Vec::as_slice).collect();
        storage
            .record_ids_of(db, coll, &refs)
            .map_err(command_error)?
    } else {
        None
    };
    let mut docs = crate::util::decode_docs(rows)?;
    crate::agg_meta::attach(&mut docs, record_ids.as_deref(), None);
    let rest = if scored {
        for d in &mut docs {
            crate::text::attach_score(&filter, d, vars, collation);
        }
        carry(&rest, ns)?
    } else if rest.iter().any(reads_score) {
        // The reads that are left find none.
        carry(&rest, ns)?
    } else {
        rest
    };
    let sort = sort.map(|by| crate::text::sort_by_score(by).0);
    Ok(Some(TextRead {
        docs,
        rest,
        filter,
        sort,
    }))
}

/// [`read`] for a pipeline inside a stage of another, over `coll` or the
/// collection a view of that name reads. A sub-pipeline that reads a text
/// score with no `$text` of its own is refused.
pub(crate) fn read_nested(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    ns: &str,
    stages: &[Bson],
    vars: &Vars,
    collation: Option<&Collation>,
) -> Result<Option<TextRead>, CommandError> {
    // The indexes are those of the name it is given, a view's too.
    if crate::vector_pipeline::searches(stages) {
        return read(storage, db, coll, ns, stages, None, vars, collation);
    }
    let (base, whole) = crate::aggregate::resolve_view(storage, db, coll, stages.to_vec())?;
    if crate::vector_pipeline::searches(&whole) {
        return read(storage, db, &base, ns, &whole, None, vars, collation);
    }
    if !leads(&whole) {
        if let Some((code, message)) = crate::agg_meta::unavailable_read(&whole) {
            return Err(err(
                code,
                format!(
                    "Executor error during aggregate command on namespace: {ns} :: caused by :: \
                     {message}"
                ),
            ));
        }
        if whole.iter().any(faceted) {
            return Err(unavailable(ns));
        }
        // The query layer plans the sub-pipeline as it does the command's.
        crate::aggregate::nested_meta_sort_problem(storage, db, &base, &whole, Some(ns))?;
        return Ok(None);
    }
    if let Some((code, message)) = crate::aggregate::text_match_problem(storage, db, &base, &whole)?
    {
        return Err(err(
            code,
            format!(
                "Executor error during aggregate command on namespace: {ns} :: caused by :: \
                 {message}"
            ),
        ));
    }
    read(storage, db, &base, ns, &whole, None, vars, collation).map_err(|e| match e.code {
        // A query no plan answers is found so as the stage runs.
        291 => err(
            291,
            format!(
                "Executor error during aggregate command on namespace: {ns} :: caused by :: {}",
                e.errmsg
            ),
        ),
        _ => e,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stages(list: Vec<Document>) -> Vec<Bson> {
        list.into_iter().map(Bson::Document).collect()
    }

    #[test]
    fn the_score_goes_through_a_projection_and_ends_at_a_group() {
        let meta = doc! { "$meta": "textScore" };
        let read = format!("${SCORE}");
        let got = carry(
            &stages(vec![
                doc! { "$sort": { "x": meta.clone() } },
                doc! { "$project": { "n": 1 } },
                doc! { "$group": { "_id": meta.clone() } },
                doc! { "$addFields": { "s": meta.clone() } },
            ]),
            "d.c",
        )
        .ok()
        .unwrap();
        assert_eq!(
            got,
            stages(vec![
                doc! { "$sort": { SCORE: -1 } },
                doc! { "$project": { "n": 1, SCORE: 1 } },
                doc! { "$group": { "_id": &read } },
                doc! { "$addFields": { "s": &read } },
            ])
        );
        // It is taken off ahead of what stores the documents.
        let got = carry(&stages(vec![doc! { "$out": "o" }]), "d.c")
            .ok()
            .unwrap();
        assert_eq!(
            got,
            stages(vec![doc! { "$unset": SCORE }, doc! { "$out": "o" }])
        );
        // A later filter does not read it.
        let refused = carry(
            &stages(vec![doc! { "$match": { "$expr": { "$gt": [meta, 1] } } }]),
            "d.c",
        );
        assert_eq!(refused.err().map(|e| e.code), Some(40218));
    }
}
