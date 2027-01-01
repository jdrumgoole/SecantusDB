//! What mongod refuses of a pipeline's stages as it parses them, after its
//! first pass ([`crate::stage_lite`]), for a command's pipeline, the ones
//! its stages hold and a view's definition alike (measured 8.2.11,
//! 2027-01-01):
//!
//! 1. each stage in order ([`stage`]): what it holds, and the namespace it
//!    may run on. A stage that holds pipelines parses each of them so
//!    ([`nested`]), then refuses what it may not hold, then checks their
//!    order;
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
fn runs_as(name: &str) -> &str {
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
    ) || view && matches!(name, "$search" | "$vectorSearch")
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
        _ => Ok(()),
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

/// What the pipelines `stage` holds are refused for, as it is parsed.
pub(crate) fn nested(stage: &Bson, source: Source) -> Result<(), CommandError> {
    let Some((name, spec)) = parts(stage) else {
        return Ok(());
    };
    if name == "$facet" {
        // The whole spec's shape, then every facet, before any is checked.
        let facets = crate::aggregate::facet_pipelines(Some(spec))?;
        for (_, stages) in &facets {
            parsed(stages, source)?;
        }
        return facets
            .iter()
            .try_for_each(|(_, stages)| facet_problem(stages, source.view));
    }
    for (_, stages, reads) in crate::aggregate::sub_pipelines(stage) {
        let field = if name == "$lookup" { "from" } else { "coll" };
        let given = spec.as_document().and_then(|d| d.get_str(field).ok());
        let source = Source {
            coll: reads.unwrap_or_default().then(|| given.unwrap_or("")),
            ..source
        };
        parsed(stages, source)?;
        let held = stages
            .iter()
            .filter_map(parts)
            .map(|(held, _)| held)
            .find(|held| barred(name, held, source.view));
        if let Some(held) = held {
            let code = if name == "$lookup" { 51047 } else { 31441 };
            return Err(refused(
                code,
                format!(
                    "{} is not allowed within a {name}'s sub-pipeline",
                    runs_as(held)
                ),
            ));
        }
        order(stages, source)?;
        if name == "$unionWith" && stages.iter().skip(1).any(|s| is(s, "$geoNear")) {
            return Err(refused(
                40603,
                "$geoNear was not the first stage in the pipeline after optimization. Is \
                 optimization disabled or inhibited?",
            ));
        }
    }
    Ok(())
}

fn is(stage: &Bson, name: &str) -> bool {
    parts(stage).is_some_and(|(n, _)| n == name)
}

/// A stage `holder`, a `$lookup` or `$unionWith`, may not hold.
fn barred(holder: &str, name: &str, view: bool) -> bool {
    match name {
        "$out" | "$merge" | "$changeStream" | "$queryStats" => true,
        "$listLocalSessions" => holder == "$unionWith",
        "$vectorSearch" => view && holder == "$lookup",
        _ => false,
    }
}

/// Every stage of a nested pipeline, and the pipelines each holds.
fn parsed(stages: &[Bson], source: Source) -> Result<(), CommandError> {
    for held in stages {
        stage(held, source)?;
        nested(held, source)?;
    }
    // mongod knows the Atlas stages, and has nothing to run them with; a
    // view's definition is not run.
    let atlas = stages
        .iter()
        .find(|s| is(s, "$search") || is(s, "$vectorSearch"));
    match atlas.and_then(parts) {
        Some((name, _)) if !source.view => Err(crate::aggregate::atlas_stage_error(name)),
        _ => Ok(()),
    }
}

/// The first stage of a facet's pipeline that may not run inside a `$facet`
/// (40600): one that writes, makes its own documents or reads an index,
/// another `$facet`, or a `$documents` -- named as itself, or as
/// "`$documents` inside of" the `$lookup` / `$unionWith` reading no
/// collection that holds one, however deep (RM-530).
pub(crate) fn facet_problem(stages: &[Bson], view: bool) -> Result<(), CommandError> {
    for held in stages {
        let Some((name, _)) = parts(held) else {
            continue;
        };
        let found = if first_only(name, view)
            || matches!(name, "$out" | "$merge" | "$geoNear" | "$facet")
        {
            runs_as(name).to_string()
        } else if let Some(holder) = crate::aggregate::documents_holder(held) {
            format!("$documents inside of {holder}")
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

/// Where each stage stands: `{aggregate: 1}` needs a first stage that makes
/// its own documents, which must come first (40602), and two of them run
/// over no collection (73).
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
    for (i, stage) in pipeline.iter().enumerate() {
        let Some((name, _)) = parts(stage) else {
            continue;
        };
        let collectionless = matches!(name, "$documents" | "$querySettings");
        if collectionless && source.view && i > 0 {
            return Err(refused(
                73,
                format!("'{name}' cannot be used in a view definition"),
            ));
        }
        if i > 0 && first_only(name, source.view) {
            return Err(not_first(name));
        }
        if collectionless && source.coll.is_some() {
            return Err(refused(
                73,
                format!("'{name}' can only be run with {{aggregate: 1}}"),
            ));
        }
    }
    Ok(())
}

/// A view's definition: its stages, and then their order. A view is read as
/// a collection, whatever it is over.
pub(crate) fn view(pipeline: &[Bson], db: &str, view_on: &str) -> Result<(), CommandError> {
    let source = Source {
        db,
        coll: Some(view_on),
        view: true,
    };
    parsed(pipeline, source)?;
    order(pipeline, source)?;
    for (name, spec) in pipeline.iter().filter_map(parts) {
        if name == "$changeStreamSplitLargeEvent" {
            return Err(refused(
                20,
                "$changeStreamSplitLargeEvent can only be used in a $changeStream pipeline",
            ));
        }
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
