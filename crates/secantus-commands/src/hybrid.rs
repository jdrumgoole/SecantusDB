//! `$score`, `$rankFusion` and `$scoreFusion` in an `aggregate`: parsed and
//! refused with mongod 8.2.11's codes and words, then desugared as mongod
//! desugars them (its `explain` shows the stages, measured 2026-10-20) into
//! stages this server runs, with the score in hidden fields
//! (`secantus_core::hybrid`).
//!
//! Each fusion input pipeline runs over the collection: the first one in
//! place, the rest as `$unionWith`s, each ending on `$_secantusFusePrep`;
//! `$_secantusFuse` then makes one document per `_id`, sorted by score
//! descending and `_id` ascending. `{$meta: "score"}` and `{$meta:
//! "scoreDetails"}` become reads of the hidden fields from the stage that
//! sets them to the stage where the metadata ends.

use bson::{doc, Bson, Document};
use secantus_core::hybrid::{expression_text, SCORE, SCORE_DETAILS};

use crate::CommandError;

const NOT_FIRST: &str =
    "$rankFusion/$scoreFusion can only be the first stage of an aggregation pipeline.";
const NO_PIPELINES: &str = "A hybrid scoring stage should be run with at least one pipeline.";

fn err(code: i32, msg: impl Into<String>) -> CommandError {
    CommandError::new(code, crate::util::error_code_name(code), msg)
}

fn stage_name(stage: &Bson) -> &str {
    stage
        .as_document()
        .and_then(|d| d.keys().next())
        .map_or("", String::as_str)
}

fn is_number(v: &Bson) -> bool {
    matches!(
        v,
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
    )
}

fn as_f64(v: &Bson) -> f64 {
    match v {
        Bson::Int32(i) => f64::from(*i),
        Bson::Int64(i) => *i as f64,
        Bson::Double(d) => *d,
        Bson::Decimal128(d) => d.to_string().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// A number as mongod echoes it in these messages: `2`, `-0.5`.
fn number_text(v: &Bson) -> String {
    match v {
        Bson::Int32(i) => i.to_string(),
        Bson::Int64(i) => i.to_string(),
        Bson::Double(d) => {
            if d.fract() == 0.0 && d.is_finite() {
                format!("{}", *d as i64)
            } else {
                d.to_string()
            }
        }
        other => other.to_string(),
    }
}

fn unknown_field(path: &str, key: &str) -> CommandError {
    err(
        40415,
        format!("BSON field '{path}.{key}' is an unknown field."),
    )
}

fn missing_field(path: &str) -> CommandError {
    err(
        40414,
        format!("BSON field '{path}' is missing but a required field"),
    )
}

fn enumeration(value: &Bson, path: &str) -> CommandError {
    let text = value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_string);
    err(
        2,
        format!("Enumeration value '{text}' for field '{path}' is not a valid value."),
    )
}

const NORMALIZATIONS: [&str; 3] = ["none", "sigmoid", "minMaxScaler"];

fn normalization(
    v: Option<&Bson>,
    path: &str,
    default: Option<&str>,
) -> Result<String, CommandError> {
    match v {
        None => default
            .map(str::to_string)
            .ok_or_else(|| missing_field(path)),
        Some(Bson::String(s)) if NORMALIZATIONS.contains(&s.as_str()) => Ok(s.clone()),
        Some(other) => Err(enumeration(other, path)),
    }
}

/// `$score` as the internal stage that runs it.
fn score_stage(spec: &Bson) -> Result<Bson, CommandError> {
    let Bson::Document(spec) = spec else {
        return Err(err(
            9,
            format!(
                "The $score stage specification must be an object, found {}",
                secantus_core::query::bson_type_name(spec)
            ),
        ));
    };
    for key in spec.keys() {
        if !matches!(
            key.as_str(),
            "score" | "normalization" | "weight" | "scoreDetails"
        ) {
            return Err(unknown_field("$score", key));
        }
    }
    let score = spec
        .get("score")
        .ok_or_else(|| missing_field("$score.score"))?;
    let normalization = normalization(
        spec.get("normalization"),
        "$score.normalization",
        Some("none"),
    )?;
    let weight = match spec.get("weight") {
        None => 1.0,
        Some(w) if is_number(w) => {
            let v = as_f64(w);
            if v > 1.0 {
                return Err(err(
                    2,
                    format!(
                        "BSON field 'weight' value must be <= 1, actual value '{}'",
                        number_text(w)
                    ),
                ));
            }
            if v < 0.0 {
                return Err(err(
                    2,
                    format!(
                        "BSON field 'weight' value must be >= 0, actual value '{}'",
                        number_text(w)
                    ),
                ));
            }
            v
        }
        Some(w) => {
            return Err(err(
                14,
                format!(
                    "BSON field '$score.weight' is the wrong type '{}', expected types '[double, \
                     long, int, decimal]'",
                    secantus_core::query::bson_type_name(w)
                ),
            ))
        }
    };
    let details = matches!(spec.get("scoreDetails"), Some(Bson::Boolean(true)));
    Ok(Bson::Document(doc! {
        "$_secantusScore": {
            "score": score.clone(),
            "normalization": normalization,
            "weight": weight,
            "details": details,
            "text": expression_text(score),
        }
    }))
}

/// A fusion stage's input pipelines, checked: in the order written.
fn input_pipelines(
    stage: &str,
    pipelines: &Bson,
) -> Result<Vec<(String, Vec<Bson>)>, CommandError> {
    let Bson::Document(pipelines) = pipelines else {
        return Err(err(
            14,
            format!(
                "BSON field '{stage}.input.pipelines' is the wrong type '{}', expected type \
                 'object'",
                secantus_core::query::bson_type_name(pipelines)
            ),
        ));
    };
    // Each is an array of objects, before any name is looked at; the message
    // names `$rankFusion` whichever stage it is (measured 8.2.11, 2026-12-29).
    let not_stages = |what| {
        let message = format!("Error parsing $rankFusion.input.pipelines :: caused by :: {what}");
        Err(err(14, message))
    };
    for (_, p) in pipelines {
        let Bson::Array(stages) = p else {
            return not_stages("A pipeline must be an array of objects");
        };
        if stages.iter().any(|s| !matches!(s, Bson::Document(_))) {
            return not_stages("Each element of the 'pipeline' array must be an object");
        }
    }
    let mut out = Vec::new();
    for (name, p) in pipelines {
        if name.starts_with('$') {
            return Err(err(
                16410,
                format!(
                    "{stage} pipeline names must follow the naming rules of field path \
                     expressions. :: caused by :: FieldPath field names may not start with '$', \
                     given '{name}'."
                ),
            ));
        }
        let Bson::Array(stages) = p else {
            continue;
        };
        out.push((name.clone(), stages.clone()));
    }
    if out.is_empty() {
        return Err(err(2, NO_PIPELINES));
    }
    Ok(out)
}

/// The stages a fusion input pipeline may hold: the ones that "retrieve,
/// limit, or order documents".
const SELECTION_STAGES: [&str; 8] = [
    "$match",
    "$sort",
    "$limit",
    "$skip",
    "$geoNear",
    "$sample",
    "$search",
    "$vectorSearch",
];

/// What mongod refuses of the stages of every input pipeline before it
/// looks at any one pipeline: a stage it does not know, and a fusion that is
/// not first (measured 8.2.11, 2026-12-29).
fn stage_names_problem(pipelines: &[(String, Vec<Bson>)]) -> Option<CommandError> {
    let mut stages = pipelines.iter().flat_map(|(_, p)| p.iter().enumerate());
    stages.find_map(|(at, stage)| match stage_name(stage) {
        "$rankFusion" | "$scoreFusion" if at > 0 => Some(err(10170100, NOT_FIRST)),
        "$rankFusion" | "$scoreFusion" | "$score" => None,
        name if crate::aggregate::recognized_stage(name) => None,
        name => Some(err(
            40324,
            format!("Unrecognized pipeline stage name: '{name}'"),
        )),
    })
}

/// What an input pipeline may not be. The order is mongod's (measured
/// 8.2.11, 2026-12-29).
fn check_input(stage: &str, stages: &[Bson], bound: Option<&[String]>) -> Result<(), CommandError> {
    let rank = stage == "$rankFusion";
    let begins = if rank {
        "must begin with one of $search, $vectorSearch, $geoNear, or have a custom $sort in the \
         pipeline."
    } else {
        "must begin with one of $search, $vectorSearch, or have a custom $score in the pipeline."
    };
    let Some(first) = stages.first().map(stage_name) else {
        return Err(err(
            if rank { 9834300 } else { 9402503 },
            format!(
                "{stage} input pipeline cannot be empty. All subpipelines to the {stage} stage \
                 {begins}"
            ),
        ));
    };
    if matches!(first, "$rankFusion" | "$scoreFusion") {
        return Err(err(
            if rank { 10473002 } else { 10473003 },
            format!(
                "{stage} input pipeline has a nested hybrid search stage \
                 ($rankFusion/$scoreFusion). All subpipelines to the {stage} stage {begins}"
            ),
        ));
    }
    let holds = |name: &str| stages.iter().any(|s| stage_name(s) == name);
    if rank && holds("$score") {
        return Err(err(
            10614800,
            "$rankFusion input pipelines must not contain a $score stage.",
        ));
    }
    if rank && !matches!(first, "$geoNear" | "$vectorSearch") && !holds("$sort") {
        return Err(err(
            9191100,
            format!(
                "Pipeline did not begin with a ranked stage and did not contain an explicit \
                 $sort stage. All subpipelines to the $rankFusion stage {begins}"
            ),
        ));
    }
    if !rank && first != "$vectorSearch" && !holds("$score") {
        return Err(err(
            9402500,
            format!(
                "All subpipelines to the $scoreFusion stage {begins} Pipeline did not begin with \
                 a scored stage and did not contain an explicit $score stage."
            ),
        ));
    }
    let selects = |name: &&str| *name == "$score" || SELECTION_STAGES.contains(name);
    if let Some(name) = stages.iter().map(stage_name).find(|name| !selects(name)) {
        return Err(err(
            if rank { 9191103 } else { 9402502 },
            format!(
                "{name} is not a selection stage because it modifies or transforms the input \
                 documents. Only stages that retrieve, limit, or order documents are allowed."
            ),
        ));
    }
    // Its stages are parsed before the next pipeline is looked at.
    stages.iter().try_for_each(|s| parse_input(s, bound))
}

/// Parses one stage of a fusion's input. `bound`: the variables in scope,
/// where they are known.
fn parse_input(written: &Bson, bound: Option<&[String]>) -> Result<(), CommandError> {
    use crate::argtypes::{expression_problem, sort_spec_problem, stage_spec_error};
    let spec = written
        .as_document()
        .and_then(|d| d.get(stage_name(written)));
    let problem = match (stage_name(written), spec) {
        ("$score", Some(spec)) => {
            score_stage(spec)?;
            let score = spec.as_document().and_then(|d| d.get("score"));
            if let Some(Err(e)) = score.map(secantus_core::expr_parse::operand) {
                return Err(crate::aggregate::parse_error(None, &e));
            }
            score
                .zip(bound)
                .and_then(|(score, bound)| expression_problem(score, bound))
        }
        ("$sort", Some(Bson::Document(sort))) => sort_spec_problem(sort),
        _ => stage_spec_error(std::slice::from_ref(written)),
    };
    match problem {
        Some((code, message)) => Err(err(code, message)),
        None => Ok(()),
    }
}

/// The per-pipeline weights, 1 where none is given.
fn weights(
    stage: &str,
    names: &[String],
    given: Option<&Bson>,
) -> Result<(Vec<f64>, bool), CommandError> {
    let mut out = vec![1.0; names.len()];
    let Some(given) = given else {
        return Ok((out, false));
    };
    let Bson::Document(given) = given else {
        return Err(err(
            14,
            format!(
                "BSON field '{stage}.combination.weights' is the wrong type '{}', expected type \
                 'object'",
                secantus_core::query::bson_type_name(given)
            ),
        ));
    };
    let unknown: Vec<&String> = given.keys().filter(|k| !names.contains(k)).collect();
    if given.len() > names.len() {
        let listed: Vec<&str> = unknown.iter().map(|s| s.as_str()).collect();
        return Err(err(
            9460301,
            format!(
                "{stage} input has more weights ({}) than pipelines ({}). If \
                 'combination.weights' is specified, there must be a less or equal number of \
                 weights as pipelines, each of which is unique and existing. Possible extraneous \
                 specified weights = [{}]",
                given.len(),
                names.len(),
                listed.join(", ")
            ),
        ));
    }
    for (name, w) in given {
        if !is_number(w) {
            return Err(err(
                13118,
                format!(
                    "expected {name} to have a numeric type, but it is a {}",
                    secantus_core::query::bson_type_name(w)
                ),
            ));
        }
    }
    if !unknown.is_empty() {
        let suggestions: Vec<String> = unknown
            .iter()
            .map(|u| match closest(u, names).as_slice() {
                [one] => format!("(provided: '{u}' -> suggested: '{one}')"),
                more => format!("(provided: '{u}' -> suggestions: [{}])", more.join(", ")),
            })
            .collect();
        return Err(err(
            9967500,
            format!(
                "{stage} stage contained ({}) weight(s) in 'combination.weights' that did not \
                 reference valid pipeline names. Suggestions for valid pipeline names: {}",
                unknown.len(),
                suggestions.join(", ")
            ),
        ));
    }
    let short = stage.trim_start_matches('$');
    for (name, w) in given {
        let v = as_f64(w);
        if v < 0.0 {
            return Err(err(
                9460300,
                format!(
                    "{short}'s pipeline weight must be non-negative, but given {} for pipeline \
                     '{name}'.",
                    number_text(w)
                ),
            ));
        }
        if let Some(at) = names.iter().position(|n| n == name) {
            out[at] = v;
        }
    }
    Ok((out, true))
}

/// The pipeline names nearest `to` by edit distance.
fn closest<'a>(to: &str, names: &'a [String]) -> Vec<&'a str> {
    fn distance(a: &str, b: &str) -> usize {
        let b: Vec<char> = b.chars().collect();
        let mut row: Vec<usize> = (0..=b.len()).collect();
        for (i, ca) in a.chars().enumerate() {
            let mut prev = row[0];
            row[0] = i + 1;
            for (j, cb) in b.iter().enumerate() {
                let cur = row[j + 1];
                row[j + 1] = (prev + usize::from(ca != *cb)).min(row[j] + 1).min(cur + 1);
                prev = cur;
            }
        }
        row[b.len()]
    }
    let nearest = names.iter().map(|n| distance(to, n)).min();
    (names.iter().map(String::as_str))
        .filter(|n| Some(distance(to, n)) == nearest)
        .collect()
}

fn fcv_refusal(name: &str) -> Option<CommandError> {
    if !secantus_core::expressions::fcv_before_82() {
        return None;
    }
    let msg = match name {
        "$rankFusion" => "'featureFlagRankFusionBasic' must be enabled to use rankFusion".to_string(),
        "$scoreFusion" => "$scoreFusion is not allowed in the current feature compatibility \
                           version. See \
                           https://docs.mongodb.com/master/release-notes/8.0-compatibility/#feature-compatibility \
                           for more information."
            .to_string(),
        "$score" => "$score is not allowed in the current configuration. You may need to enable \
                     the corresponding feature flag"
            .to_string(),
        _ => return None,
    };
    Some(err(224, msg))
}

/// What mongod refuses of a fusion stage as it first reads the pipeline: the
/// fields it has and their types, then its input pipelines' stages. What the
/// inputs must begin with, and the weights, wait (`stage_lite`).
pub(crate) fn lite_parse(name: &str, spec: &Bson, db: &str) -> Result<(), CommandError> {
    if let Err(e) = fusion(name, spec, "", None) {
        if matches!(e.code, 2 | 9 | 14 | 40414 | 40415) {
            return Err(e);
        }
    }
    let inputs = spec
        .as_document()
        .and_then(|d| d.get_document("input").ok())
        .and_then(|d| d.get_document("pipelines").ok());
    inputs
        .into_iter()
        .flat_map(Document::values)
        .filter_map(Bson::as_array)
        .try_for_each(|stages| crate::aggregate::lite_parse_pipeline(stages, db))
}

/// A `$rankFusion` or `$scoreFusion` anywhere but first, or over no
/// collection.
pub(crate) fn place_problem(pipeline: &[Bson], coll: Option<&str>) -> Result<(), CommandError> {
    let misplaced = pipeline.iter().enumerate().any(|(i, stage)| {
        matches!(stage_name(stage), "$rankFusion" | "$scoreFusion") && (i > 0 || coll.is_none())
    });
    if misplaced {
        return Err(err(10170100, NOT_FIRST));
    }
    Ok(())
}

/// A fusion stage as the stages that run it, its input pipelines reading
/// `coll`.
fn fusion(
    name: &str,
    spec: &Bson,
    coll: &str,
    bound: Option<&[String]>,
) -> Result<Vec<Bson>, CommandError> {
    let Bson::Document(spec) = spec else {
        return Err(err(
            9,
            format!("{name} must take a nested object but found: {name}: {spec}"),
        ));
    };
    let rank = name == "$rankFusion";
    for key in spec.keys() {
        if !matches!(key.as_str(), "input" | "combination" | "scoreDetails") {
            return Err(unknown_field(name, key));
        }
    }
    let input = match spec.get("input") {
        None => return Err(missing_field(&format!("{name}.input"))),
        Some(Bson::Document(d)) => d,
        Some(other) => {
            return Err(err(
                14,
                format!(
                    "BSON field '{name}.input' is the wrong type '{}', expected type 'object'",
                    secantus_core::query::bson_type_name(other)
                ),
            ))
        }
    };
    for key in input.keys() {
        let known = key == "pipelines" || (!rank && key == "normalization");
        if !known {
            return Err(unknown_field(&format!("{name}.input"), key));
        }
    }
    let pipelines = input
        .get("pipelines")
        .ok_or_else(|| missing_field(&format!("{name}.input.pipelines")))?;
    let mut pipelines = input_pipelines(name, pipelines)?;
    let norm = if rank {
        None
    } else {
        Some(normalization(
            input.get("normalization"),
            &format!("{name}.input.normalization"),
            None,
        )?)
    };
    let combination = match spec.get("combination") {
        None => Document::new(),
        Some(Bson::Document(d)) => d.clone(),
        Some(other) => {
            return Err(err(
                14,
                format!(
                    "BSON field '{name}.combination' is the wrong type '{}', expected type \
                     'object'",
                    secantus_core::query::bson_type_name(other)
                ),
            ))
        }
    };
    for key in combination.keys() {
        let known = key == "weights" || (!rank && matches!(key.as_str(), "method" | "expression"));
        if !known {
            return Err(unknown_field(&format!("{name}.combination"), key));
        }
    }
    let method = match combination.get("method") {
        // mongod 8.2.11's IDL enum is `avg` / `expression`; "average" is only
        // the method's name in `scoreDetails` (RM-553).
        None => "avg".to_string(),
        Some(Bson::String(m)) if m == "avg" || m == "expression" => m.clone(),
        Some(other) => return Err(enumeration(other, &format!("{name}.combination.method"))),
    };
    let expression = combination.get("expression");
    if expression.is_some() != (method == "expression") {
        return Err(err(
            10017300,
            "combination.expression should only be specified when combination.method has the \
             value \"expression\"",
        ));
    }
    if expression.is_some() && combination.contains_key("weights") {
        return Err(err(
            10017301,
            "both combination.expression and combination.weights cannot be specified",
        ));
    }
    if let Some(problem) = stage_names_problem(&pipelines) {
        return Err(problem);
    }
    for (_, stages) in &pipelines {
        check_input(name, stages, bound)?;
    }
    // They run, and are listed, in the order of their names (measured
    // 8.2.11, 2026-12-29).
    pipelines.sort_by(|a, b| a.0.cmp(&b.0));
    let names: Vec<String> = pipelines.iter().map(|(n, _)| n.clone()).collect();
    let (weights, _) = weights(name, &names, combination.get("weights"))?;
    let names_written = &names;
    let details = match spec.get("scoreDetails") {
        None | Some(Bson::Null) => false,
        Some(Bson::Boolean(details)) => *details,
        Some(other) => {
            return Err(err(
                14,
                format!(
                    "BSON field '{name}.scoreDetails' is the wrong type '{}', expected type \
                     'bool'",
                    secantus_core::query::bson_type_name(other)
                ),
            ))
        }
    };

    let mut out: Vec<Bson> = Vec::new();
    for (i, (_, stages)) in pipelines.iter().enumerate() {
        let mut p: Vec<Bson> = Vec::with_capacity(stages.len() + 1);
        for s in stages {
            if stage_name(s) == "$score" {
                let spec = s.as_document().and_then(|d| d.get("$score")).cloned();
                p.push(score_stage(&spec.unwrap_or(Bson::Null))?);
            } else {
                p.push(s.clone());
            }
        }
        // What explain lists for it: mongod's desugaring names the pipeline
        // and prints its weight (RM-200).
        let mut prep = doc! {
            "pipe": i as i32,
            "kind": if rank { "rank" } else { "score" },
            "name": names_written[i].clone(),
            "weight": weights[i],
            "details": details,
            "subDetails": stages.iter().any(|s| {
                stage_name(s) == "$score"
                    && s.as_document()
                        .and_then(|d| d.get_document("$score").ok())
                        .is_some_and(|d| matches!(d.get("scoreDetails"), Some(Bson::Boolean(true))))
            }),
        };
        // The rank is the input's `$rank` over its sort key.
        if let Some(by) = stages
            .iter()
            .rev()
            .find_map(|s| s.as_document().and_then(|d| d.get("$sort")))
        {
            prep.insert("by", by.clone());
        }
        // Without one, a search ranks by its score; what it scored is the
        // input's score where no `$score` sets another.
        if crate::vector_pipeline::leads(stages) {
            if !prep.contains_key("by") {
                prep.insert("by", doc! { crate::vector_pipeline::SCORE: -1 });
            }
            prep.insert("search", !stages.iter().any(|s| stage_name(s) == "$score"));
        }
        if let Some(n) = &norm {
            prep.insert("normalization", n.clone());
        }
        p.push(Bson::Document(doc! { "$_secantusFusePrep": prep }));
        if i == 0 {
            out.extend(p);
        } else {
            out.push(Bson::Document(
                doc! { "$unionWith": { "coll": coll, "pipeline": p } },
            ));
        }
    }
    let mut fuse = doc! {
        "kind": if rank { "rank" } else { "score" },
        "names": names,
        "weights": weights,
        "details": details,
    };
    if let Some(n) = norm {
        fuse.insert("normalization", n);
    }
    if let Some(e) = expression {
        fuse.insert("expression", e.clone());
        fuse.insert("text", expression_text(e));
    }
    out.push(Bson::Document(doc! { "$_secantusFuse": fuse }));
    Ok(out)
}

/// Whether `pipeline` has a stage this module desugars, or reads the score
/// metadata they set.
pub(crate) fn mentions_hybrid(pipeline: &[Bson]) -> bool {
    fn names_stage(v: &Bson) -> bool {
        match v {
            Bson::Document(d) => d.iter().any(|(k, v)| {
                matches!(k.as_str(), "$score" | "$rankFusion" | "$scoreFusion") || names_stage(v)
            }),
            Bson::Array(items) => items.iter().any(names_stage),
            _ => false,
        }
    }
    pipeline
        .iter()
        .any(|s| names_stage(s) || mentions(s, "score") || mentions(s, "scoreDetails"))
}

/// Whether `pipeline`, or one it holds, has one of `names`.
pub(crate) fn holds(pipeline: &[Bson], names: &[&str]) -> bool {
    pipeline.iter().any(|stage| {
        names.contains(&stage_name(stage))
            || crate::aggregate::sub_pipelines(stage)
                .iter()
                .any(|(_, held, _)| holds(held, names))
    })
}

/// What a pipeline is prepared for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// To run.
    Run,
    /// To be listed by `explain`, which shows a `$lookup` sub-pipeline as it
    /// was written (mongod 8.2.11) and runs it through [`prepare`] again.
    Explain,
}

/// Parse and desugar the hybrid stages of `pipeline`, an `aggregate` on
/// `coll`, and rewrite the score metadata reads. Preparing a prepared
/// pipeline again leaves it as it is. `bound`: the variables in scope, where
/// they are known.
pub(crate) fn prepare(
    pipeline: Vec<Bson>,
    coll: Option<&str>,
    bound: Option<&[String]>,
) -> Result<Vec<Bson>, CommandError> {
    prepared_as(pipeline, coll, Mode::Run, bound)
}

/// [`prepare`] for `explain`: the stages mongod desugars, desugared, and a
/// `$lookup` sub-pipeline as written.
pub(crate) fn prepare_for_explain(
    pipeline: Vec<Bson>,
    coll: Option<&str>,
    bound: Option<&[String]>,
) -> Result<Vec<Bson>, CommandError> {
    prepared_as(pipeline, coll, Mode::Explain, bound)
}

fn prepared_as(
    pipeline: Vec<Bson>,
    coll: Option<&str>,
    mode: Mode,
    bound: Option<&[String]>,
) -> Result<Vec<Bson>, CommandError> {
    let mut out: Vec<Bson> = Vec::with_capacity(pipeline.len());
    for (i, stage) in pipeline.into_iter().enumerate() {
        let name = stage_name(&stage).to_string();
        let spec = stage.as_document().and_then(|d| d.get(&name)).cloned();
        match name.as_str() {
            "$rankFusion" | "$scoreFusion" => {
                if let Some(e) = fcv_refusal(&name) {
                    return Err(e);
                }
                if i != 0 {
                    return Err(err(10170100, NOT_FIRST));
                }
                let coll = coll.ok_or_else(|| err(10170100, NOT_FIRST))?;
                out.extend(fusion(&name, &spec.unwrap_or(Bson::Null), coll, bound)?);
            }
            "$score" => {
                if let Some(e) = fcv_refusal(&name) {
                    return Err(e);
                }
                out.push(score_stage(&spec.unwrap_or(Bson::Null))?);
            }
            _ => out.push(sub_pipelines(stage, coll, mode, bound)?),
        }
    }
    rewrite_metadata(&mut out)?;
    Ok(out)
}

/// The stages of a `$rankFusion` as mongod runs them, for the two stages of
/// [`prepare`]'s that stand for them (RM-830): the end of an input pipeline
/// that ranks by a `$sort` (`$replaceRoot`, `$_internalSetWindowFields`,
/// `$addFields`) and the fusion's end (`$group`, `$addFields`, `$setMetadata`,
/// `$sort` on `{score: -1, _id: 1}` and `$replaceRoot` of the first
/// document). `apply_pipeline` runs them as it runs any pipeline, so their
/// documents are the storages mongod's stages hold and their windows, group
/// and sort report as mongod's do, which the stages that stand for them in
/// `secantus_core::hybrid` could not (they ran in code of their own, outside
/// the storage model). The score is still the hidden field the metadata
/// stands for, set by `$_secantusSetMetadata`, and the closing
/// `$replaceRoot` is carried past it. Called on the pipeline a command runs,
/// not the one `explain` lists (which hands the optimizer these stages when a
/// `$match` follows, RM-10009). An input with no `$sort` (one that starts on
/// `$geoNear`) ranks by position, and keeps the stages of
/// `secantus_core::hybrid` that run in code of their own. A `$facet`'s
/// sub-pipelines are expanded too, the `$sort` a rank reads its key from
/// writing it ([`in_facet`]).
pub(crate) fn expand(pipeline: Vec<Bson>) -> Vec<Bson> {
    let mut out = Vec::with_capacity(pipeline.len());
    for mut stage in pipeline {
        let Some((name, spec)) = stage
            .as_document()
            .and_then(|d| d.iter().next())
            .map(|(n, s)| (n.clone(), s.clone()))
        else {
            out.push(stage);
            continue;
        };
        match (name.as_str(), &spec) {
            ("$_secantusFusePrep", Bson::Document(prep))
                if prep.get_str("kind") == Ok("rank") && prep.contains_key("by") =>
            {
                // The sort of an input that searches sets the key its
                // documents are ranked by, and keep.
                let sort = out.iter().rposition(|s| stage_name(s) == "$sort");
                if let Some(at) = sort.filter(|_| crate::vector_pipeline::leads(&out)) {
                    let by = out[at].as_document().and_then(|d| d.get("$sort"));
                    let key = doc! { "into": crate::agg_meta::SORT_KEY, "by": by.cloned() };
                    out.insert(at + 1, Bson::Document(doc! { "$_secantusSortKey": key }));
                }
                out.extend(
                    crate::explain::hybrid::rank_prep(prep)
                        .into_iter()
                        .map(Bson::Document),
                );
            }
            ("$_secantusFuse", Bson::Document(fuse)) if fuse.get_str("kind") == Ok("rank") => {
                for s in crate::explain::hybrid::rank_fuse(fuse) {
                    out.push(Bson::Document(as_run(s, true)));
                }
            }
            ("$_secantusScore", Bson::Document(spec)) => {
                let mut stages = crate::explain::hybrid::score(spec);
                // What runs is the expression as the user wrote it, not
                // the constant-folded one `explain` lists.
                if let (Some(first), Some(expr)) = (stages.first_mut(), spec.get("score")) {
                    if let Some(Bson::Document(m)) = first.get_mut("$setMetadata") {
                        m.insert("score", expr.clone());
                    }
                }
                // The expression reads the score of the search in front.
                let mut stages = stages.into_iter().map(|s| as_run(s, true));
                out.extend(stages.next().map(Bson::Document));
                out.extend(stages.map(hide_metadata).map(Bson::Document));
            }
            ("$_secantusFusePrep", Bson::Document(prep)) if prep.get_str("kind") == Ok("score") => {
                // The score is in the documents' metadata as far as the
                // wrapping `$replaceRoot`, which carries it past (and takes
                // it out of the `$$ROOT` it wraps). A search's is made so.
                if prep.get_bool("search") == Ok(true) {
                    let score = doc! { "score": { "$meta": "score" } };
                    out.push(Bson::Document(doc! { "$_secantusSetMetadata": score }));
                }
                for s in crate::explain::hybrid::score_prep(prep) {
                    out.push(Bson::Document(hide_metadata(as_run(s, true))));
                }
            }
            ("$_secantusFuse", Bson::Document(fuse)) if fuse.get_str("kind") == Ok("score") => {
                // The `$group` ahead of these dropped the metadata: only
                // what `$setMetadata` sets after it is carried.
                for s in crate::explain::hybrid::score_fuse(fuse) {
                    out.push(Bson::Document(hide_metadata(as_run(s, false))));
                }
            }
            ("$unionWith", Bson::Document(u)) => {
                if let Some(Bson::Array(p)) = u.get("pipeline") {
                    let mut u = u.clone();
                    u.insert("pipeline", expand(p.clone()));
                    stage = Bson::Document(doc! { "$unionWith": u });
                }
                out.push(stage);
            }
            ("$facet", Bson::Document(facets)) => {
                let mut facets = facets.clone();
                for (_, sub) in facets.iter_mut() {
                    if let Bson::Array(p) = sub {
                        *p = in_facet(p.clone());
                    }
                }
                out.push(Bson::Document(doc! { "$facet": facets }));
            }
            ("$lookup", Bson::Document(l)) => {
                if let Some(Bson::Array(p)) = l.get("pipeline") {
                    let mut l = l.clone();
                    l.insert("pipeline", expand(p.clone()));
                    stage = Bson::Document(doc! { "$lookup": l });
                }
                out.push(stage);
            }
            _ => out.push(stage),
        }
    }
    out
}

/// A `$facet`'s sub-pipeline with its fusion expanded. The `$sort` a rank
/// reads its key from is made to write it, as mongod builds it with
/// `outputSortKeyMetadata` (explain lists it so): in a facet no query layer
/// runs it.
fn in_facet(pipeline: Vec<Bson>) -> Vec<Bson> {
    let mut stages = expand(pipeline);
    let first_rank = stages
        .iter()
        .position(|s| stage_name(s) == "$_internalSetWindowFields");
    let sort = first_rank.and_then(|r| {
        stages[..r]
            .iter()
            .rev()
            .find_map(|s| s.as_document().and_then(|d| d.get_document("$sort").ok()))
            .cloned()
    });
    if sort.is_some() {
        crate::agg_meta::rewrite_sort_metadata(&mut stages, || sort);
    }
    stages
}

/// A stage of the fusion's end as `explain` lists it, as it runs: the
/// `$group` without the flag `explain` adds, the sort as its pattern, the
/// metadata stage as the engine's, and the closing `$replaceRoot` carrying
/// the score metadata past it.
fn as_run(mut stage: Document, carry: bool) -> Document {
    let Some(name) = stage.keys().next().cloned() else {
        return stage;
    };
    match name.as_str() {
        "$group" => {
            if let Some(Bson::Document(g)) = stage.get_mut("$group") {
                g.remove("$willBeMerged");
            }
            stage
        }
        "$sort" => match stage
            .get_document("$sort")
            .ok()
            .and_then(|s| s.get_document("sortKey").ok())
        {
            Some(key) => doc! { "$sort": key.clone() },
            None => stage,
        },
        "$setMetadata" => {
            let spec = stage.remove("$setMetadata").unwrap_or(Bson::Null);
            doc! { "$_secantusSetMetadata": spec }
        }
        "$replaceRoot" if carry => doc! { "$_secantusCarry": { "stage": stage } },
        _ => stage,
    }
}

thread_local! {
    static PREPARED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f`, an `aggregate` of a pipeline [`prepare`] made: its internal
/// stages pass the stage-name check, as they do when the command prepares
/// them itself. Only `explain`'s per-stage counts run one.
pub(crate) fn as_prepared<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            PREPARED.with(|p| p.set(self.0));
        }
    }
    let _restore = Restore(PREPARED.with(|p| p.replace(true)));
    f()
}

/// Whether `name` is a stage [`prepare`] made, in a pipeline it made.
pub(crate) fn is_prepared_stage(name: &str) -> bool {
    name.starts_with("$_secantus") && PREPARED.with(std::cell::Cell::get)
}

/// Whether a stage of `pipeline`, or of a pipeline inside one, is a stage
/// [`prepare`] made.
pub(crate) fn has_prepared_stage(pipeline: &[Document]) -> bool {
    fn internal(v: &Bson) -> bool {
        match v {
            Bson::Document(d) => d
                .iter()
                .any(|(k, v)| k.starts_with("$_secantus") || internal(v)),
            Bson::Array(items) => items.iter().any(internal),
            _ => false,
        }
    }
    pipeline
        .iter()
        .any(|d| internal(&Bson::Document(d.clone())))
}

/// `stage` with the hybrid stages of its sub-pipelines desugared, each over
/// the collection it reads: a `$unionWith`'s `coll` and a `$lookup`'s
/// `from`. A `$facet` sub-pipeline reads the stage's input, and a fusion
/// there reads `outer`, the collection the aggregate does (mongod 8.2.11).
/// Each has its own score metadata, out of the outer pipeline's reach.
fn sub_pipelines(
    mut stage: Bson,
    outer: Option<&str>,
    mode: Mode,
    bound: Option<&[String]>,
) -> Result<Bson, CommandError> {
    let name = stage_name(&stage).to_string();
    let Some(Bson::Document(spec)) = stage.as_document_mut().and_then(|d| d.get_mut(&name)) else {
        return Ok(stage);
    };
    // A `$lookup`'s pipeline sees its own variables too.
    let own = spec.get_document("let").ok().filter(|_| name == "$lookup");
    let bound: Option<Vec<String>> = bound.map(|outer| {
        let own = own.into_iter().flat_map(Document::keys);
        outer.iter().chain(own).cloned().collect()
    });
    let prepared = |p: &Bson, coll: Option<&str>| -> Result<Option<Bson>, CommandError> {
        match p {
            Bson::Array(stages) if mentions_hybrid(stages) => {
                let done = prepared_as(stages.clone(), coll, mode, bound.as_deref())?;
                Ok(Some(Bson::Array(done)))
            }
            _ => Ok(None),
        }
    };
    match name.as_str() {
        "$lookup" if mode == Mode::Explain => {}
        "$unionWith" | "$lookup" => {
            let coll = spec
                .get_str(if name == "$lookup" { "from" } else { "coll" })
                .ok()
                .map(str::to_string);
            if let Some(p) = spec.get("pipeline") {
                if let Some(done) = prepared(p, coll.as_deref())? {
                    spec.insert("pipeline", done);
                }
            }
        }
        "$facet" => {
            // mongod 8.2.11 sets no score inside a `$facet` but a
            // `$rankFusion`'s, which may be its first stage: a `$score`
            // there, a `$scoreFusion` (made of them) or a read of a score no
            // `$rankFusion` set is 40218 (measured).
            let names: Vec<String> = spec.keys().cloned().collect();
            for facet in names {
                if let Bson::Array(stages) = &spec[facet.as_str()] {
                    for (i, s) in stages.iter().enumerate() {
                        let fusion = matches!(stage_name(s), "$rankFusion" | "$scoreFusion");
                        if fusion && i != 0 {
                            return Err(err(10170100, NOT_FIRST));
                        }
                        if matches!(stage_name(s), "$score" | "$scoreFusion") {
                            return Err(unavailable("score"));
                        }
                    }
                }
                if let Some(done) = prepared(&spec[facet.as_str()], outer)? {
                    spec.insert(facet, done);
                }
            }
        }
        _ => {}
    }
    Ok(stage)
}

/// Whether a stage of this name, as written or as [`prepare`] makes it, sets
/// the score.
pub(crate) fn sets_score(name: &str) -> bool {
    matches!(
        name,
        "$score" | "$rankFusion" | "$scoreFusion" | "$_secantusScore" | "$_secantusFuse"
    )
}

/// Whether `pipeline` is an input of a fusion, as [`expand`] makes it: it
/// hands its documents on inside others, which no later stage of it makes
/// the root again.
pub(crate) fn is_input(pipeline: &[Bson]) -> bool {
    let wraps = |s: &Bson| {
        let spec = s
            .as_document()
            .and_then(|d| d.get_document("$replaceRoot").ok());
        let root = spec.and_then(|r| r.get_document("newRoot").ok());
        let whole = |root: &Document| root.len() == 1 && root.get_str("docs") == Ok("$$ROOT");
        stage_name(s) == "$_secantusFusePrep" || root.is_some_and(whole)
    };
    let ends = |s: &Bson| stage_name(s) == "$_secantusFuse" || crate::vector_pipeline::unwraps(s);
    let wrapped = pipeline.iter().rposition(wraps);
    wrapped.is_some_and(|at| !pipeline[at..].iter().any(ends))
}

/// The stages that end the score metadata: they make documents of their
/// own (measured 8.2.11: `$lookup`, `$unwind`, `$replaceRoot` and the
/// projections keep it; `$group` reads it and drops it).
const ENDS: &[&str] = &[
    "$group",
    "$bucket",
    "$bucketAuto",
    "$sortByCount",
    "$count",
    "$facet",
    "$_secantusFusePrep",
];

/// The stages that make one new document from each, which keep the
/// metadata only when run through `$_secantusCarry`.
const REPLACES: &[&str] = &["$replaceRoot", "$replaceWith"];

fn mentions(v: &Bson, kind: &str) -> bool {
    match v {
        Bson::Document(d) => {
            if d.len() == 1 {
                if let Some(Bson::String(k)) = d.get("$meta") {
                    return k == kind;
                }
                if d.contains_key("$literal") || d.contains_key("$const") {
                    return false;
                }
            }
            d.values().any(|x| mentions(x, kind))
        }
        Bson::Array(items) => items.iter().any(|x| mentions(x, kind)),
        _ => false,
    }
}

/// `$sort: {f: {$meta: "score"}}` -- now `{f: "$<SCORE>"}` -- sorts by the
/// score, highest first.
fn sort_by_score(stage: &mut Bson) {
    if let Some(Bson::Document(spec)) = stage.as_document_mut().and_then(|d| d.get_mut("$sort")) {
        let read = Bson::String(format!("${SCORE}"));
        let rewritten: Document = spec
            .iter()
            .map(|(k, v)| {
                if *v == read {
                    (SCORE.to_string(), Bson::Int32(-1))
                } else {
                    (k.clone(), v.clone())
                }
            })
            .collect();
        *spec = rewritten;
    }
}

/// A stage of a `$scoreFusion`'s expansion, which reads the score and its
/// details as metadata, as a read of the hidden fields that stand for them.
fn hide_metadata(stage: Document) -> Document {
    let mut stage = Bson::Document(stage);
    crate::agg_meta::replace(&mut stage, "score", SCORE);
    crate::agg_meta::replace(&mut stage, "scoreDetails", SCORE_DETAILS);
    if stage_name(&stage) == "$sort" {
        sort_by_score(&mut stage);
    }
    match stage {
        Bson::Document(d) => d,
        _ => Document::new(),
    }
}

/// The stage that takes the hidden fields off where the metadata ends.
fn hidden_off() -> Document {
    doc! { "$unset": [SCORE, SCORE_DETAILS] }
}

/// What a stage of `stages`, as [`expand`] made them, left the documents
/// they end with: a score, and its details.
fn left_score(stages: &[Bson]) -> (bool, bool) {
    let mut left = (false, false);
    for s in stages {
        if ENDS.contains(&stage_name(s)) {
            left = (false, false);
        }
        let set = s.as_document().and_then(|d| d.iter().next());
        match set {
            Some((name, Bson::Document(set))) if name == "$_secantusSetMetadata" => {
                left.0 |= set.contains_key("score");
                left.1 |= set.contains_key("scoreDetails");
            }
            _ => {}
        }
    }
    left
}

/// Has the documents of `sub`, a `$unionWith`'s pipeline, keep the score
/// they end with, theirs or one a `$unionWith` in it added them with.
fn keep_score(sub: &mut Vec<Bson>) -> Result<(), CommandError> {
    let off = Bson::Document(hidden_off());
    let is_end = |s: &Bson| ENDS.contains(&stage_name(s));
    if sub.last() == Some(&off) {
        sub.pop();
        return Ok(());
    }
    let search = crate::vector_pipeline::leads(sub) || crate::text_pipeline::leads(sub);
    if search && !sub.iter().any(is_end) {
        // Ahead of the documents a `$unionWith` in it adds, with their own.
        let union = sub.iter().position(|s| stage_name(s) == "$unionWith");
        sub.insert(union.unwrap_or(sub.len()), Bson::Document(searched_score()));
    }
    let from = sub.iter().rposition(is_end).map_or(0, |at| at + 1);
    let mut first = None;
    for (at, s) in sub.iter_mut().enumerate().skip(from) {
        if let Some(inner) = union_stages(s) {
            keep_score(inner)?;
            first.get_or_insert(at);
        }
    }
    if let Some(at) = first {
        let mut rest = sub.split_off(at + 1);
        rewrite_from(&mut rest, true, true)?;
        if rest.last() == Some(&off) {
            rest.pop();
        }
        sub.append(&mut rest);
    }
    Ok(())
}

/// The stage that has the documents a search found carry its score.
fn searched_score() -> Document {
    doc! { "$set": { SCORE: { "$meta": "score" } } }
}

/// The pipeline of a `$unionWith`.
fn union_stages(stage: &mut Bson) -> Option<&mut Vec<Bson>> {
    let union = stage.as_document_mut()?.get_mut("$unionWith")?;
    union.as_document_mut()?.get_array_mut("pipeline").ok()
}

/// Has the documents a `$unionWith` adds behind a stage that sets a score,
/// in `stages` as [`expand`] made them, come with the one their own pipeline
/// set, and refuses a read of the score that mongod runs over them alone,
/// where that pipeline sets none (measured 8.2.11, 2026-12-29). `ns`: the
/// collection the command reads.
pub(crate) fn unite(stages: &mut [Bson], ns: &str) -> Result<(), CommandError> {
    keep_scores(stages)?;
    refuse_unscored(stages, ns)
}

fn keep_scores(stages: &mut [Bson]) -> Result<(), CommandError> {
    for at in 0..stages.len() {
        let live = left_score(&stages[..at]).0;
        if let Some(sub) = union_stages(&mut stages[at]) {
            keep_scores(sub)?;
            if live {
                keep_score(sub)?;
            }
        }
    }
    Ok(())
}

fn refuse_unscored(stages: &mut [Bson], ns: &str) -> Result<(), CommandError> {
    fn reads(v: &Bson, field: &str) -> bool {
        match v {
            Bson::String(s) => s.strip_prefix('$') == Some(field),
            Bson::Document(d) => d.values().any(|v| reads(v, field)),
            Bson::Array(items) => items.iter().any(|v| reads(v, field)),
            _ => false,
        }
    }
    let mut lacking = (false, false);
    for at in 0..stages.len() {
        let live = left_score(&stages[..at]).0
            || stages[..at]
                .iter()
                .any(|s| s.as_document() == Some(&searched_score()));
        let stage = &mut stages[at];
        let mut has = (false, false);
        if let Some(sub) = union_stages(stage) {
            refuse_unscored(sub, ns)?;
            has = left_score(sub);
            let vector = crate::vector_pipeline::leads(sub);
            has.0 |= vector || crate::text_pipeline::leads(sub);
            // Its documents have none, and reading them is not refused.
            has.1 |= vector;
        }
        let swaps = crate::vector_pipeline::SWAPS_WITH_UNION.contains(&stage_name(stage));
        if stage_name(stage) == "$unionWith" {
            if live {
                lacking = (lacking.0 || !has.0, lacking.1 || !has.1);
            }
            continue;
        }
        if !swaps {
            lacking = (false, false);
        }
        let problem = [
            (lacking.0, SCORE, "score"),
            (lacking.1, SCORE_DETAILS, "scoreDetails"),
        ]
        .into_iter()
        .find(|(lacks, field, _)| *lacks && reads(stage, field));
        if let Some((_, _, kind)) = problem {
            let mut problem = unavailable(kind);
            problem.errmsg = format!(
                "Executor error during aggregate command on namespace: {ns} :: caused by :: {}",
                problem.errmsg
            );
            return Err(problem);
        }
    }
    Ok(())
}

fn unavailable(kind: &str) -> CommandError {
    err(
        40218,
        format!("query requires {kind} metadata, but it is not available"),
    )
}

/// `{$meta: "score"}` / `"scoreDetails"` into reads of the hidden fields,
/// from the stage that sets them to the stage the metadata ends at, where
/// the fields come off again. A read with no score in reach is mongod's
/// parse error, 40218.
fn rewrite_metadata(stages: &mut Vec<Bson>) -> Result<(), CommandError> {
    if !stages.iter().any(|s| sets_score(stage_name(s))) {
        // Refused once the pipeline has parsed (`agg_meta::unavailable_read`).
        return Ok(());
    }
    rewrite_from(stages, false, false)
}

/// [`rewrite_metadata`], of documents that come with a score a stage set
/// (`live`), and with its details.
fn rewrite_from(
    stages: &mut Vec<Bson>,
    mut live: bool,
    mut details_live: bool,
) -> Result<(), CommandError> {
    let mut out: Vec<Bson> = Vec::with_capacity(stages.len() + 2);
    // Behind a search, `{$meta: "score"}` is the search's until a stage sets
    // another (measured 8.2.11, 2026-12-29); the search's own rewrite reads
    // it.
    let mut found = crate::text_pipeline::leads(stages) || crate::vector_pipeline::leads(stages);
    for mut stage in std::mem::take(stages) {
        let name = stage_name(&stage).to_string();
        // A prepared pipeline's own `$unset` of the hidden fields ends them.
        let ends = ENDS.contains(&name.as_str()) || stage.as_document() == Some(&hidden_off());
        // A `$match` reads no score, with one set before it or not: its
        // `$expr` is checked against the metadata a query can supply, which
        // has none (40218; measured 8.2.11, also in a `$facet`, a `$lookup`
        // and a `$unionWith`). `$addFields` and the rest read the score a
        // fusion set.
        if name == "$match" {
            if mentions(&stage, "score") {
                return Err(unavailable("score"));
            }
            if mentions(&stage, "scoreDetails") {
                return Err(unavailable("scoreDetails"));
            }
        }
        // No sort is by the details: left as given, it is refused with the
        // other checks of the stages (31138, measured 8.2.11, 2026-12-29).
        let spec = stage.as_document().and_then(|d| d.values().next());
        let by = match name.as_str() {
            "$sort" => spec,
            "$setWindowFields" => spec
                .and_then(Bson::as_document)
                .and_then(|d| d.get("sortBy")),
            _ => None,
        };
        if by.is_some_and(|by| mentions(by, "scoreDetails")) {
            out.push(stage);
            continue;
        }
        if mentions(&stage, "score") && !live && !found {
            return Err(unavailable("score"));
        }
        if mentions(&stage, "scoreDetails") && !details_live {
            return Err(unavailable("scoreDetails"));
        }
        if live && name == "$facet" {
            // Each of its pipelines reads the metadata, and ends it.
            let facets = stage.as_document_mut().and_then(|d| d.get_mut("$facet"));
            let facets = facets.and_then(Bson::as_document_mut);
            for (_, facet) in facets.into_iter().flat_map(Document::iter_mut) {
                if let Bson::Array(stages) = facet {
                    rewrite_from(stages, live, details_live)?;
                }
            }
        } else if live {
            crate::agg_meta::replace(&mut stage, "score", SCORE);
            crate::agg_meta::replace(&mut stage, "scoreDetails", SCORE_DETAILS);
        }
        if name == "$sort" {
            sort_by_score(&mut stage);
        }
        if live && ends {
            // `$group` reads the metadata and drops it with the documents.
            live = false;
            details_live = false;
        } else if live && REPLACES.contains(&name.as_str()) {
            stage = Bson::Document(doc! { "$_secantusCarry": { "stage": stage } });
        } else if live && name == "$project" {
            if let Some(Bson::Document(spec)) =
                stage.as_document_mut().and_then(|d| d.get_mut("$project"))
            {
                let inclusion = spec.iter().any(|(k, v)| {
                    k != "_id"
                        && !matches!(v, Bson::Int32(0) | Bson::Int64(0) | Bson::Boolean(false))
                        && !matches!(v, Bson::Double(d) if *d == 0.0)
                });
                if inclusion {
                    spec.insert(SCORE, 1);
                    spec.insert(SCORE_DETAILS, 1);
                }
            }
        }
        let sets = |key: &str| {
            stage
                .as_document()
                .and_then(|d| d.get_document(key).ok())
                .map(|s| s.get_bool("details").unwrap_or(false))
        };
        if let Some(details) = sets("$_secantusScore") {
            live = true;
            details_live |= details;
        } else if let Some(details) = sets("$_secantusFuse") {
            live = true;
            details_live = details;
        }
        found &= !live && !ends;
        out.push(stage);
    }
    if live {
        // Off before a closing `$out` / `$merge`, which would store them.
        let at = match out.last().map(stage_name) {
            Some("$out" | "$merge") => out.len() - 1,
            _ => out.len(),
        };
        out.insert(at, Bson::Document(hidden_off()));
    }
    *stages = out;
    Ok(())
}
