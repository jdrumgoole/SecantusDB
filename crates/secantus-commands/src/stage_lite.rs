//! What mongod refuses of a stage's contents as it first reads a pipeline.
//!
//! A pipeline is read twice. The first pass takes the stages in order and
//! checks the contents of the stages that name other collections, run
//! pipelines of their own or read the server's state; the collation, `let`,
//! the namespace and where a stage may stand are checked after it, and the
//! contents of every other stage after those (measured 8.2.11, 2027-01-01,
//! by sending each refusal with a bad `let`, with a later unknown stage and
//! with `{aggregate: 1}`).

use crate::argtypes::stage_spec_error;
use crate::util::error_code_name;
use crate::CommandError;
use bson::{doc, Bson, Document};
use secantus_core::query::bson_type_name;

fn refused(code: i32, message: impl Into<String>) -> CommandError {
    CommandError::new(code, error_code_name(code), message)
}

/// The first pass over one stage. The stages of its sub-pipelines are passes
/// of their own, made by the caller.
pub(crate) fn check(name: &str, spec: &Bson, db: &str) -> Result<(), CommandError> {
    match name {
        "$merge" | "$out" => output(name, spec, db),
        "$graphLookup" => graph_lookup(spec, db),
        "$lookup" if !matches!(spec, Bson::Document(_)) => whole_spec(name, spec),
        "$unionWith" => union_with(spec),
        "$changeStream" if !matches!(spec, Bson::Document(_)) => Err(refused(
            6188500,
            format!(
                "$changeStream must take a nested object but found: $changeStream: {}",
                crate::argtypes::render_stage_value(spec)
            ),
        )),
        "$collStats" => crate::aggregate::coll_stats_spec(Some(spec)).map(|_| ()),
        "$currentOp" => current_op(spec),
        "$listLocalSessions" | "$listSessions" => sessions(name, spec),
        "$listSampledQueries" if !matches!(spec, Bson::Document(_)) => Err(refused(
            6876000,
            format!(
                "$listSampledQueries must take a nested object but found: $listSampledQueries: {}",
                crate::argtypes::render_stage_value(spec)
            ),
        )),
        "$querySettings" if !matches!(spec, Bson::Document(_)) => {
            crate::query_settings::validate_stage(Some(spec)).map(|_| ())
        }
        "$rankFusion" | "$scoreFusion" => crate::hybrid::lite_parse(name, spec, db),
        "$search" | "$vectorSearch" if !matches!(spec, Bson::Document(_) | Bson::Array(_)) => {
            Err(refused(
                10065,
                format!("invalid parameter: expected an object ({name})"),
            ))
        }
        "$listMqlEntities" => Err(refused(
            224,
            "$listMqlEntities is not allowed with the current configuration. You may need to \
             enable the corresponding feature flag",
        )),
        _ => Ok(()),
    }
}

/// What [`stage_spec_error`] refuses of the whole stage.
fn whole_spec(name: &str, spec: &Bson) -> Result<(), CommandError> {
    match stage_spec_error(&[Bson::Document(doc! { name: spec.clone() })]) {
        Some((code, message)) => Err(refused(code, message)),
        None => Ok(()),
    }
}

/// The codes `$merge` and `$out` are refused with in the first pass.
const FIRST_PASS: &[i32] = &[
    2, 14, 73, 16990, 40414, 40415, 51178, 51186, 51187, 5786800, 5786801,
];

fn output(name: &str, spec: &Bson, db: &str) -> Result<(), CommandError> {
    if matches!(spec, Bson::String(s) if s.is_empty()) {
        return Err(refused(
            73,
            if name == "$merge" {
                format!("Invalid $merge target namespace: '{db}'")
            } else {
                format!("Invalid $out target namespace, {db}")
            },
        ));
    }
    let whole = if name == "$merge" {
        crate::aggregate::merge_problem(spec, db)
    } else {
        whole_spec(name, spec)
    };
    match whole {
        // The fields' names and types. What `on`'s paths spell, and a `let`
        // beside a `whenMatched` that is no pipeline, wait.
        Err(e) if !FIRST_PASS.contains(&e.code) => {}
        other => other?,
    }
    if name == "$out" {
        let coll = match spec {
            Bson::String(coll) => Some(coll.as_str()),
            Bson::Document(d) => d.get_str("coll").ok(),
            _ => None,
        };
        coll.map_or(Ok(()), crate::aggregate::target_name)?;
        if coll == Some("") {
            crate::aggregate::out_target(Some(spec), db)?;
        }
    }
    let Bson::Document(spec) = spec else {
        return Ok(());
    };
    if let (Some(given), "$out") = (spec.get("timeseries"), name) {
        crate::timeseries::check_options_at(given, "$out.timeseries")?;
    }
    if let (Some(Bson::Array(stages)), "$merge") = (spec.get("whenMatched"), name) {
        crate::aggregate::lite_parse_pipeline(stages, db)?;
    }
    Ok(())
}

fn graph_lookup(spec: &Bson, db: &str) -> Result<(), CommandError> {
    let Bson::Document(fields) = spec else {
        return whole_spec("$graphLookup", spec);
    };
    match fields.get("from") {
        None => whole_spec("$graphLookup", spec),
        Some(Bson::String(from)) if from.is_empty() => {
            Err(refused(73, format!("invalid $graphLookup namespace: {db}")))
        }
        Some(Bson::String(_)) => Ok(()),
        Some(other) => Err(refused(
            9,
            format!(
                "$graphLookup 'from' field must be a string, but found {}",
                bson_type_name(other)
            ),
        )),
    }
}

fn union_with(spec: &Bson) -> Result<(), CommandError> {
    let fields = match spec {
        Bson::Document(fields) => fields,
        Bson::String(_) => return Ok(()),
        _ => return whole_spec("$unionWith", spec),
    };
    for (field, value) in fields {
        match (field.as_str(), value) {
            ("coll", Bson::String(_) | Bson::Null) | ("pipeline", _) => {}
            ("coll", other) => {
                return Err(crate::umc::wrong_type(
                    "$unionWith.coll",
                    other,
                    "type 'string'",
                ))
            }
            _ => {
                return Err(refused(
                    40415,
                    format!("BSON field '$unionWith.{field}' is an unknown field."),
                ))
            }
        }
        if field == "pipeline" {
            crate::aggregate::union_with_lite_parse(Some(spec))?;
        }
    }
    let makes_documents = fields
        .get_array("pipeline")
        .ok()
        .and_then(|stages| stages.first())
        .and_then(Bson::as_document)
        .is_some_and(|first| first.contains_key("$documents"));
    if matches!(fields.get("coll"), None | Some(Bson::Null)) && !makes_documents {
        return Err(refused(
            9,
            "$unionWith stage without explicit collection must have a pipeline with $documents \
             as first stage",
        ));
    }
    Ok(())
}

/// A stage whose options are fields of an object.
fn options<'a>(name: &str, spec: &'a Bson) -> Result<&'a Document, CommandError> {
    spec.as_document().ok_or_else(|| {
        refused(
            14,
            format!(
                "{name} options must be specified in an object, but found: {}",
                bson_type_name(spec)
            ),
        )
    })
}

/// `$currentOp`'s `allUsers`, which decides what privilege it needs; its
/// other options wait.
fn current_op(spec: &Bson) -> Result<(), CommandError> {
    match options("$currentOp", spec)?.get("allUsers") {
        None | Some(Bson::Boolean(_)) => Ok(()),
        Some(other) => Err(refused(
            14,
            format!(
                "The 'allUsers' parameter of the $currentOp stage must be a boolean value, but \
                 found: {}",
                bson_type_name(other)
            ),
        )),
    }
}

fn sessions(name: &str, spec: &Bson) -> Result<(), CommandError> {
    let given = options(name, spec)?;
    for field in given.keys() {
        if !["allUsers", "users", "$_internalPredicate"].contains(&field.as_str()) {
            return Err(refused(
                40415,
                format!("BSON field '{name}.{field}' is an unknown field."),
            ));
        }
    }
    crate::aggregate::check_session_spec(name, given)
}
