//! What mongod refuses of a pipeline's stages as it parses them, after its
//! first pass ([`crate::stage_lite`]), for a command's pipeline, the ones
//! its stages hold and a view's definition alike (measured 8.2.11,
//! 2027-01-01):
//!
//! 1. each stage in order ([`stage`]): what it holds, and the namespace it
//!    may run on. A stage that holds pipelines parses each of them so
//!    ([`nested`]), then refuses what it may not hold, then checks their
//!    order. The first refused ends it ([`until_refused`]);
//! 2. the order of the stages ([`order`]): which may come first, and which
//!    must.
//!
//! A nested source stage used to run where mongod refuses it: a `$facet` of
//! `$indexStats`, a `$currentOp` over a `$lookup`'s collection.

use crate::util::error_code_name;
use crate::CommandError;
use bson::{Bson, Document};

fn refused(code: i32, message: impl Into<String>) -> CommandError {
    CommandError::new(code, error_code_name(code), message)
}

/// What a pipeline runs over.
#[derive(Clone, Copy)]
pub(crate) struct Source<'a> {
    pub(crate) db: &'a str,
    /// The collection it reads, `None` under `{aggregate: 1}`.
    pub(crate) coll: Option<&'a str>,
    /// The pipeline defines a view.
    pub(crate) view: bool,
}

fn parts(stage: &Bson) -> Option<(&str, &Bson)> {
    let (name, spec) = stage.as_document()?.iter().next()?;
    Some((name.as_str(), spec))
}

/// The stage mongod runs `name` as, which it names in the refusals below.
pub(crate) fn runs_as(name: &str) -> &str {
    match name {
        "$changeStream" => "$_internalChangeStreamOplogMatch",
        crate::cluster_catalog::STAGE => "$_internalListCollections",
        other => other,
    }
}

/// A stage that makes its own documents, and so must come first.
fn first_only(name: &str, view: bool) -> bool {
    matches!(
        name,
        "$collStats"
            | "$indexStats"
            | "$planCacheStats"
            | "$currentOp"
            | "$listLocalSessions"
            | "$listSessions"
            | "$listSampledQueries"
            | "$queryStats"
            | "$querySettings"
            | "$listCatalog"
            | "$documents"
            | "$changeStream"
            | crate::cluster_catalog::STAGE
            | crate::vector_pipeline::STAGE
            | crate::vector_pipeline::LIST_STAGE
    ) || view && name == "$search"
}

/// What `spec` holds and where it may run, refused as the stage is parsed.
pub(crate) fn stage(stage: &Bson, source: Source) -> Result<(), CommandError> {
    let Some((name, spec)) = parts(stage) else {
        return Ok(());
    };
    let Source { db, coll, .. } = source;
    let invalid = |message: &str| Err(refused(73, message));
    let empty = matches!(spec, Bson::Document(d) if d.is_empty());
    match name {
        crate::cluster_catalog::STAGE | "$shardedDataDistribution" => {
            crate::cluster_catalog::problem(stage, coll.is_some())
        }
        "$listSampledQueries" => crate::aggregate::list_sampled_queries_problem(spec, db, coll),
        "$querySettings" => crate::query_settings::validate_stage(Some(spec)).map(drop),
        "$queryStats" if db != "admin" || coll.is_some() => {
            invalid("$queryStats must be run against the 'admin' database with {aggregate: 1}")
        }
        "$currentOp" if db != "admin" || coll.is_some() => {
            invalid("$currentOp must be run against the 'admin' database with {aggregate: 1}")
        }
        "$currentOp" => current_op(spec),
        "$listLocalSessions" if coll.is_some() => invalid(
            "$listLocalSessions must be run against the database with {aggregate: 1}, not a \
             collection",
        ),
        "$listSessions" if (db, coll) != ("config", Some("system.sessions")) => {
            invalid("$listSessions may only be run against config.system.sessions")
        }
        "$listCatalog" if !empty => Err(refused(
            6200600,
            "The $listCatalog stage specification must be an empty object",
        )),
        "$listCatalog" if coll.is_none() && db != "admin" => invalid(
            "Collectionless $listCatalog must be run against the 'admin' database with \
             {aggregate: 1}",
        ),
        "$indexStats" if !empty => Err(refused(
            28803,
            "The $indexStats stage specification must be an empty object",
        )),
        "$planCacheStats" => crate::explain::plan_cache::check_spec(spec),
        "$documents" if empty => Err(refused(
            51270,
            "Invalid $documents :: caused by :: Invalid empty sub-projection: _tempDocumentsField",
        )),
        "$changeStream" => crate::changestream::stage_problem(spec, db, coll),
        "$out" => crate::aggregate::out_target(Some(spec), db).map(drop),
        "$merge" => crate::aggregate::merge_problem(spec, db),
        // mongod parses `mongot`'s stages and has nothing to run them with
        // (measured without one); a view's definition is not run.
        name if !source.view && crate::aggregate::ATLAS_STAGES.contains(&name) => {
            Err(crate::aggregate::search_stage_error())
        }
        name => crate::vector_pipeline::stage_problem(name, spec),
    }
}

/// `$currentOp`'s options, each a boolean.
fn current_op(spec: &Bson) -> Result<(), CommandError> {
    const KNOWN: &[&str] = &[
        "allUsers",
        "idleConnections",
        "idleCursors",
        "idleSessions",
        "localOps",
        "truncateOps",
        "targetAllNodes",
    ];
    for (option, value) in spec.as_document().into_iter().flatten() {
        if !KNOWN.contains(&option.as_str()) {
            return Err(refused(
                40415,
                format!("BSON field '$currentOp.{option}' is an unknown field."),
            ));
        }
        if !matches!(value, Bson::Boolean(_)) {
            return Err(refused(
                14,
                format!(
                    "The '{option}' parameter of the $currentOp stage must be a boolean value, \
                     but found: {}",
                    secantus_core::query::bson_type_name(value)
                ),
            ));
        }
    }
    Ok(())
}

/// The stages mongod parses of `stages`, and what it then refuses: a stage
/// may not run where it is, or what it holds may not. What those parsed hold
/// is refused before that ([`crate::aggregate::contents_problem`]), and
/// nothing behind them is looked at (measured 8.2.11, 2027-01-01).
pub(crate) fn until_refused(
    stages: &[Bson],
    source: Source,
) -> (Vec<Bson>, Result<(), CommandError>) {
    let mut parsed = Vec::with_capacity(stages.len());
    for held in stages {
        if let Err(e) = stage(held, source) {
            return (parsed, Err(e));
        }
        if let Err(refused) = holds(held, source) {
            let (held, e) = *refused;
            parsed.push(held);
            return (parsed, Err(e));
        }
        parsed.push(held.clone());
    }
    (parsed, Ok(()))
}

/// What the pipelines `stage` holds are refused for, as it is parsed.
pub(crate) fn nested(stage: &Bson, source: Source) -> Result<(), CommandError> {
    holds(stage, source).map_err(|refused| refused.1)
}

/// [`nested`], with as much of `stage` as was parsed by then.
fn holds(stage: &Bson, source: Source) -> Result<(), Box<(Bson, CommandError)>> {
    let Some((name, spec)) = parts(stage) else {
        return Ok(());
    };
    let whole = |e| Box::new((stage.clone(), e));
    if name == "$facet" {
        // The whole spec's shape, and then each facet in turn.
        let facets = crate::aggregate::facet_pipelines(Some(spec)).map_err(whole)?;
        let mut parsed = Document::new();
        for (facet, stages) in facets {
            let (held, then) = until_refused(stages, source);
            parsed.insert(facet, held);
            then.and_then(|()| facet_problem(stages, source.view))
                .map_err(|e| Box::new((bson::bson!({ "$facet": parsed.clone() }), e)))?;
        }
        return Ok(());
    }
    for (_, stages, reads) in crate::aggregate::sub_pipelines(stage) {
        let field = if name == "$lookup" { "from" } else { "coll" };
        let given = spec.as_document().and_then(|d| d.get_str(field).ok());
        let source = Source {
            coll: reads.unwrap_or_default().then(|| given.unwrap_or("")),
            ..source
        };
        let (held, then) = until_refused(stages, source);
        then.map_err(|e| {
            let makes = stages.first().is_some_and(|s| is(s, "$documents"));
            if name == "$unionWith" && given.is_none() && held.is_empty() && makes {
                // A union of no stages would be another fault.
                return Box::new((bson::bson!({ "$match": {} }), e));
            }
            let mut spec = spec.as_document().cloned().unwrap_or_default();
            spec.insert("pipeline", held);
            Box::new((bson::bson!({ name: spec }), e))
        })?;
        streams(stages, source).map_err(whole)?;
        let held = stages
            .iter()
            .find(|held| barred(name, held))
            .and_then(parts)
            .map(|(held, _)| held);
        if let Some(held) = held {
            let code = if name == "$lookup" { 51047 } else { 31441 };
            return Err(whole(not_within(code, held, name)));
        }
        order(stages, source).map_err(whole)?;
        if name == "$unionWith" && stages.iter().skip(1).any(|s| is(s, "$geoNear")) {
            return Err(whole(refused(
                40603,
                "$geoNear was not the first stage in the pipeline after optimization. Is \
                 optimization disabled or inhibited?",
            )));
        }
    }
    Ok(())
}

fn not_within(code: i32, held: &str, holder: &str) -> CommandError {
    refused(
        code,
        format!(
            "{} is not allowed within a {holder}'s sub-pipeline",
            runs_as(held)
        ),
    )
}

fn is(stage: &Bson, name: &str) -> bool {
    parts(stage).is_some_and(|(n, _)| n == name)
}

/// A stage `holder`, a `$lookup` or `$unionWith`, may not hold.
fn barred(holder: &str, held: &Bson) -> bool {
    match parts(held).map_or("", |(name, _)| name) {
        "$out" | "$merge" | "$changeStream" | "$queryStats" => true,
        "$listLocalSessions" => holder == "$unionWith",
        _ => holder == "$lookup" && searches(held),
    }
}

/// Whether a stage of a `$lookup`'s pipeline runs a `$vectorSearch`, itself
/// or in a `$unionWith`: mongod refuses it by the name of the stage there
/// (measured 8.2.11, 2026-12-29).
fn searches(stage: &Bson) -> bool {
    match parts(stage) {
        Some((crate::vector_pipeline::STAGE, _)) => true,
        Some(("$unionWith", _)) => crate::aggregate::sub_pipelines(stage)
            .iter()
            .any(|(_, stages, _)| stages.iter().any(searches)),
        _ => false,
    }
}

/// The first stage of a facet's pipeline that may not run inside a `$facet`
/// (40600): one that writes, makes its own documents or reads an index,
/// or another `$facet` -- named as itself, or as "inside of" the
/// `$lookup` / `$unionWith` that holds it, however deep (RM-530).
pub(crate) fn facet_problem(stages: &[Bson], view: bool) -> Result<(), CommandError> {
    for held in stages {
        let Some((name, _)) = parts(held) else {
            continue;
        };
        let found = if first_only(name, view)
            || matches!(
                name,
                "$out" | "$merge" | "$geoNear" | "$facet" | "$changeStreamSplitLargeEvent"
            ) {
            runs_as(name).to_string()
        } else if let Some((found, holder)) = source_holder(held, view) {
            format!("{} inside of {holder}", runs_as(found))
        } else {
            continue;
        };
        return Err(refused(
            40600,
            format!("{found} is not allowed to be used within a $facet stage"),
        ));
    }
    Ok(())
}

/// The first stage that reads an index, a catalog or a search of its own in
/// the pipelines `stage` holds, and the `$lookup` or `$unionWith` that runs
/// it: the outermost one that holds such a stage itself (measured 8.2.11,
/// 2027-01-01).
fn source_holder(stage: &Bson, view: bool) -> Option<(&str, &str)> {
    crate::aggregate::sub_pipelines(stage)
        .into_iter()
        .filter(|(kind, _, _)| *kind != "$facet")
        .find_map(|(kind, stages, _)| {
            stages
                .iter()
                .filter_map(parts)
                .map(|(name, _)| name)
                .find(|name| first_only(name, view) || *name == "$geoNear")
                .map(|found| (found, kind))
                .or_else(|| stages.iter().find_map(|held| source_holder(held, view)))
        })
}

/// The refusal of a stage that must come first and does not.
pub(crate) fn not_first(name: &str) -> CommandError {
    refused(
        40602,
        format!(
            "{} is only valid as the first stage in a pipeline",
            runs_as(name)
        ),
    )
}

/// What is refused of a whole pipeline before where any stage of it stands: a
/// first stage that makes its own documents over a collection (73), and then
/// [`crate::changestream::not_permitted`] (measured 8.2.11, 2027-01-02).
pub(crate) fn streams(pipeline: &[Bson], source: Source) -> Result<(), CommandError> {
    if let Some((name, _)) = pipeline.first().and_then(parts) {
        over_nothing(name, source)?;
    }
    crate::changestream::not_permitted(pipeline).map_or(Ok(()), Err)
}

/// Whether the stage reads no collection, and may not stand over one.
fn collectionless(name: &str) -> bool {
    matches!(name, "$documents" | "$querySettings")
}

fn over_nothing(name: &str, source: Source) -> Result<(), CommandError> {
    if collectionless(name) && source.coll.is_some() {
        return Err(refused(
            73,
            format!("'{name}' can only be run with {{aggregate: 1}}"),
        ));
    }
    Ok(())
}

/// How many stages mongod runs the stage as, which its messages count
/// (measured 8.2.11, 2027-01-02).
fn runs_as_many(name: &str, spec: &Bson) -> usize {
    let spec = spec.as_document();
    let has = |key: &str| spec.is_some_and(|d| d.contains_key(key));
    // A `$setWindowFields`: a partition by an expression is computed ahead
    // of it and taken away behind, and a `$sort` puts the rows in order.
    let windows = || {
        let by = spec.and_then(|d| d.get("partitionBy"));
        match by {
            Some(Bson::Document(_)) => 4,
            _ if has("partitionByFields") => 4,
            _ => 1 + usize::from(by.is_some() || has("sortBy")),
        }
    };
    match name {
        "$count" | "$sortByCount" | "$bucket" | "$densify" => 2,
        "$setWindowFields" => windows(),
        "$fill" => {
            let output = spec.and_then(|d| d.get_document("output").ok());
            let sets = |how: &str| {
                let mut fields = output.into_iter().flat_map(Document::values);
                fields.any(|f| f.as_document().is_some_and(|f| f.contains_key(how)))
            };
            usize::from(sets("value")) + if sets("method") { windows() } else { 0 }
        }
        "$documents" => 4,
        "$changeStream" => {
            let wants = |key: &str| {
                let asked = spec.and_then(|d| d.get_str(key).ok());
                usize::from(asked.is_some_and(|how| !matches!(how, "default" | "off")))
            };
            let expanded = spec.is_some_and(|d| d.get_bool("showExpandedEvents") == Ok(true));
            6 - usize::from(expanded) + wants("fullDocument") + wants("fullDocumentBeforeChange")
        }
        _ => 1,
    }
}

/// Where each stage stands: `{aggregate: 1}` needs a first stage that makes
/// its own documents, and two of those run over no collection (73). What must
/// come first (40602, and 17313 of a `$match` with a `$text`) or last (40601)
/// is refused at the first stage that stands wrong (measured 8.2.11,
/// 2027-01-02).
pub(crate) fn order(pipeline: &[Bson], source: Source) -> Result<(), CommandError> {
    if source.coll.is_none() {
        let first = pipeline.first().and_then(parts).map(|(name, _)| name);
        match first {
            None => {
                return Err(refused(
                    73,
                    "{aggregate: 1} is not valid for an empty pipeline.",
                ))
            }
            Some(
                "$currentOp"
                | "$listLocalSessions"
                | "$documents"
                | "$changeStream"
                | "$listCatalog"
                | crate::cluster_catalog::STAGE
                | "$queryStats"
                | "$querySettings"
                | "$listSampledQueries",
            ) => {}
            Some(other) => {
                return Err(refused(
                    73,
                    format!(
                        "{{aggregate: 1}} is not valid for '{other}'; a collection is required."
                    ),
                ))
            }
        }
    }
    let last = pipeline.len().saturating_sub(1);
    let split = pipeline
        .iter()
        .position(|s| is(s, "$changeStreamSplitLargeEvent"));
    if split.is_some_and(|at| at != last) {
        return Err(refused(
            7182802,
            "$changeStreamSplitLargeEvent must be the last stage in the pipeline",
        ));
    }
    let behind = pipeline.iter().skip(1).filter_map(parts);
    let found = behind
        .map(|(name, _)| name)
        .find(|name| source.view && collectionless(name));
    if let Some(name) = found {
        return Err(refused(
            73,
            format!("'{name}' cannot be used in a view definition"),
        ));
    }
    for (i, stage) in pipeline.iter().enumerate() {
        let Some((name, spec)) = parts(stage) else {
            continue;
        };
        if i > 0 && first_only(name, source.view) {
            return Err(not_first(name));
        }
        let filter = spec.as_document().filter(|_| i > 0 && name == "$match");
        if filter.is_some_and(crate::aggregate::filter_has_text) {
            return Err(refused(
                17313,
                "$match with $text is only allowed as the first pipeline stage",
            ));
        }
        if i < last && matches!(name, "$out" | "$merge") {
            return Err(refused(
                40601,
                format!("{name} can only be the final stage in the pipeline"),
            ));
        }
        over_nothing(name, source)?;
    }
    Ok(())
}

/// A view's definition: its stages, those no view may have, and then their
/// order. A view is read as a collection, whatever it is over. `ns` is its
/// own.
pub(crate) fn view(
    pipeline: &[Bson],
    (db, ns): (&str, &str),
    view_on: &str,
) -> Result<(), CommandError> {
    let source = Source {
        db,
        coll: Some(view_on),
        view: true,
    };
    let (parsed, then) = until_refused(pipeline, source);
    crate::aggregate::contents_problem(&parsed, &[])?;
    then?;
    streams(pipeline, source)?;
    let mut location = 0;
    for (i, (name, spec)) in pipeline.iter().filter_map(parts).enumerate() {
        let here = location;
        location += runs_as_many(name, spec);
        let why = match name {
            "$out" | "$merge" => format!(
                "The aggregation stage {name} in location {here} of the pipeline cannot be used in \
                 the view definition of {ns} because it writes to disk"
            ),
            "$changeStream" if i == 0 => {
                "$changeStream cannot be used in a view definition".to_string()
            }
            _ => continue,
        };
        return Err(CommandError::new(167, "OptionNotSupportedOnView", why));
    }
    order(pipeline, source)?;
    for (name, spec) in pipeline.iter().filter_map(parts) {
        let Some(fields) = spec.as_document().filter(|_| name == "$group") else {
            continue;
        };
        let problem = fields
            .iter()
            .filter(|(field, _)| *field != "_id")
            .find_map(|(field, value)| secantus_core::accumulator_refusal(field, value));
        if let Some((code, message)) = problem {
            return Err(refused(code, message));
        }
    }
    Ok(())
}

/// What `$collStats` refuses of `section`, one of its fields.
pub(crate) fn coll_stats_section(name: &str, section: &Document) -> Result<(), CommandError> {
    let flags: &[&str] = match name {
        "latencyStats" => &["histograms"],
        "storageStats" => &["verbose", "waitForLock", "numericOnly"],
        "count" | "queryExecStats" if !section.is_empty() => {
            return Err(refused(
                31170,
                format!(
                    "expected an empty object, but got {}",
                    secantus_core::query::bson_value_repr(&Bson::Document(section.clone()))
                ),
            ))
        }
        _ => return Ok(()),
    };
    for (field, value) in section {
        if !flags.contains(&field.as_str()) {
            if name == "storageStats" {
                continue;
            }
            return Err(refused(
                40415,
                format!("BSON field '$collStats.{name}.{field}' is an unknown field."),
            ));
        }
        if !matches!(value, Bson::Boolean(_)) {
            return Err(refused(
                14,
                format!(
                    "Field '{field}' should be a boolean value, but found: {}",
                    secantus_core::query::bson_type_name(value)
                ),
            ));
        }
    }
    Ok(())
}
