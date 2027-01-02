//! `$fill` and `$densify` as the stages mongod parses them into, which is how
//! a pipeline runs here: a `$fill` is a `$setWindowFields` of its methods and
//! an `$addFields` of its values, and a `$densify` a `$sort` and the
//! `$_internalDensify` that fills over what it sorted. The sort is then
//! planned, pushed down and counted as any other, and sets the documents'
//! sort key (measured 8.2.11, 2027-01-02).

use bson::{doc, Bson};

/// The name of the stage that fills over a `$densify`'s sort.
pub(crate) const INTERNAL_DENSIFY: &str = "$_internalDensify";

/// Whether a stage of `pipeline`, or of a pipeline one holds, is a `$fill`
/// or a `$densify`.
fn any(pipeline: &[Bson]) -> bool {
    pipeline.iter().any(|stage| {
        matches!(crate::aggregate::stage_name(stage), "$fill" | "$densify")
            || crate::aggregate::sub_pipelines(stage)
                .iter()
                .any(|(_, stages, _)| any(stages))
    })
}

/// `each` on every pipeline `stage` holds.
fn for_each_held(stage: &mut Bson, each: impl Fn(&mut Vec<Bson>)) {
    let Some((name, Bson::Document(spec))) =
        stage.as_document_mut().and_then(|d| d.iter_mut().next())
    else {
        return;
    };
    let held: Vec<&mut Bson> = match name.as_str() {
        "$facet" => spec.iter_mut().map(|(_, p)| p).collect(),
        "$lookup" | "$unionWith" => spec.get_mut("pipeline").into_iter().collect(),
        _ => Vec::new(),
    };
    for pipeline in held {
        if let Bson::Array(stages) = pipeline {
            each(stages);
        }
    }
}

/// `pipeline` with each `$fill` and `$densify` as the stages it is, in the
/// pipelines its stages hold too.
pub(crate) fn expanded(pipeline: Vec<Bson>) -> Vec<Bson> {
    if !any(&pipeline) {
        return pipeline;
    }
    let mut out = Vec::with_capacity(pipeline.len() + 1);
    for mut stage in pipeline {
        let spec = |name: &str| stage.as_document().and_then(|d| d.get_document(name).ok());
        if let Some(spec) = spec("$fill") {
            let (window, values) = secantus_core::fill::fill_stages(spec);
            out.extend(window.map(|w| Bson::Document(doc! { "$setWindowFields": w })));
            out.extend(values.map(|v| Bson::Document(doc! { "$addFields": v })));
            continue;
        }
        if let Some((sort, fill)) =
            spec("$densify").and_then(secantus_core::densify::densify_stages)
        {
            out.push(Bson::Document(doc! { "$sort": sort }));
            out.push(Bson::Document(doc! { INTERNAL_DENSIFY: fill }));
            continue;
        }
        for_each_held(&mut stage, |stages| {
            *stages = expanded(std::mem::take(stages))
        });
        out.push(stage);
    }
    out
}

/// `pipeline` as what its stages refuse is looked for: with the stages each
/// `$fill` is parsed into behind it, in the pipelines its stages hold too.
/// `None` with no `$fill` to parse.
pub(crate) fn parsed_as(pipeline: &[Bson]) -> Option<Vec<Bson>> {
    if !any(pipeline) {
        return None;
    }
    let mut out = Vec::with_capacity(pipeline.len() + 2);
    for stage in pipeline {
        let mut stage = stage.clone();
        if crate::aggregate::stage_name(&stage) == "$fill" {
            out.push(stage.clone());
            out.extend(expanded(vec![stage]));
            continue;
        }
        for_each_held(&mut stage, |stages| {
            if let Some(parsed) = parsed_as(stages) {
                *stages = parsed;
            }
        });
        out.push(stage);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_becomes_the_stages_mongod_runs() {
        let fill = bson::bson!({"$fill": {
            "partitionByFields": ["a.b"], "sortBy": {"t": 1},
            "output": {"x": {"method": "locf"}, "y": {"value": 7}, "z": {}}}});
        let densify = bson::bson!({"$densify": {
            "field": "t", "partitionByFields": ["p"],
            "range": {"step": 1, "bounds": "partition"}}});
        let flat = vec![
            bson::bson!({"$setWindowFields": {
                "partitionBy": {"a": {"b": "$a.b"}}, "sortBy": {"t": 1},
                "output": {"x": {"$locf": "$x"}}}}),
            bson::bson!({"$addFields": {"y": {"$ifNull": ["$y", 7]}}}),
            bson::bson!({"$sort": {"p": 1, "t": 1}}),
            bson::bson!({"$_internalDensify": {
                "field": "t", "partitionByFields": ["p"],
                "range": {"step": 1, "bounds": "partition"}}}),
        ];
        assert_eq!(expanded(vec![fill.clone(), densify.clone()]), flat);
        assert_eq!(
            expanded(vec![
                bson::bson!({"$facet": {"f": [fill.clone(), densify.clone()]}}),
                bson::bson!({"$lookup": {"from": "c", "pipeline": [fill, densify], "as": "r"}}),
            ]),
            vec![
                bson::bson!({"$facet": {"f": flat.clone()}}),
                bson::bson!({"$lookup": {"from": "c", "pipeline": flat, "as": "r"}}),
            ]
        );
    }
}
