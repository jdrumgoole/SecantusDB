//! The `aggregate` command — runs an aggregation pipeline and opens a cursor.
//!
//! A port of `commands.py::_aggregate`'s storage-independent path. The Rust
//! pipeline engine (`secantus_core::aggregate::apply_pipeline`) covers the
//! storage-free stages (`$match` / `$project` / `$group` / `$sort` / `$unwind` /
//! `$bucket` / `$facet` / `$densify` / `$count` / …). The flow:
//!
//! 1. Fetch the input documents from storage (lifting a leading `$match` into
//!    the fetch filter so the index planner can use it, and dropping that stage
//!    from the pipeline — exactly as `_aggregate` does).
//! 2. Run the pipeline via [`run_segmented`], which interleaves the storage-free
//!    core engine with the storage-backed stages handled here.
//! 3. Split the result into `firstBatch` + a cursor (`cursor.batchSize`).
//!
//! **Storage-backed stages handled at this layer** (the core engine is
//! storage-free): `$lookup` (simple + `let`/`pipeline` forms), `$graphLookup`
//! (recursive BFS over a foreign collection — `maxDepth` / `depthField` /
//! `restrictSearchWithMatch`), `$sample`, `$collStats`, `$indexStats`,
//! `$unionWith`, `$out`, `$merge` (including the pipeline-form `whenMatched` with
//! `$$new` bound, and non-`_id` `on`-field unique-index validation). A
//! `run_segmented` flushes the buffered run of storage-free stages through
//! `apply_pipeline`, then applies the storage-backed stage, repeating — and
//! `$facet` sub-pipelines run through `run_segmented` too, so a storage-backed
//! stage (`$lookup` / `$graphLookup`) nested inside a `$facet` works.
//!
//! **Source stages** (`$currentOp` / `$listLocalSessions` / `$listSessions`)
//! also run here: they ignore their input and emit a single synthetic "op" row
//! (port of `aggregate._stage_current_op`), since SecantusDB runs commands
//! synchronously and keeps no per-op registry. They're what makes a
//! database-level `aggregate: 1` pipeline (which has no source collection) work.
//!
//! `$geoNear` runs here too (distance from each doc's `key` to `near` via
//! `secantus_core::geo::point_distance`, min/max filter, ascending sort,
//! `distanceField`/`includeLocs` attach; `key` is explicit or inferred from the
//! lone geo index). A leading **bounded** `$geoNear` (with a `maxDistance` and a
//! matching `2d`/`2dsphere` index) rides that index via a conservative
//! `$geoWithin` candidate fetch (`geo_near_index_filter`) instead of a full
//! COLLSCAN — the stage is kept and re-applies the exact distance filter, so the
//! output is identical; only the fetched set shrinks. Mirrors the Python lift.
//!
//! `$changeStream` is handled separately (`changestream::open_change_stream`);
//! the standalone-rejection (40573) is honoured here.
//!
//! `$lookup`'s simple form drives a per-outer-doc index probe (`Storage::find`)
//! when the foreign collection has a leading-field index on `foreignField` —
//! matching the Python server's result and `as`-array order (index order) — and
//! otherwise materialises the foreign collection and hash-joins (also the
//! `let`/`pipeline` form).
//!
//! **`collation`** is threaded through `$match` / `$sort` (the storage-free core)
//! and the lifted-`$match` fetch (COLLSCAN-forced); a collation the engine can't
//! reproduce (non-ASCII / numericOrdering) surfaces as `BadValue`.

use bson::{doc, Bson, Document};
use secantus_core::vars::Vars;

use crate::argtypes;
use crate::find::split_docs_into_cursor_checked;
use crate::util::{as_i64, bool_field, command_error, decode_docs, decode_docs_minimal};
use crate::{CommandContext, CommandError, HandlerResult, DEFAULT_BATCH_SIZE};
use secantus_core::collation::Collation;
use secantus_core::fallback::Fallback;

/// Refuse a pipeline that reads or writes a view whose collation is not the
/// one the command runs under (`crate::views::involved_view_collation_problem`).
/// A malformed collation, or one the command's own view refuses, is left to
/// the check that reports it later, so its error keeps its place.
pub(crate) fn involved_view_collation(
    doc: &Document,
    ctx: &CommandContext,
    coll: Option<&str>,
    pipeline: &[Bson],
) -> Result<(), CommandError> {
    let Ok(storage) = ctx.storage() else {
        return Ok(());
    };
    let collation = match coll {
        Some(c) => crate::util::effective_collation(storage, &ctx.db_name, c, doc),
        None => crate::util::requested_collation(doc).map(|r| r.named().flatten()),
    };
    let Ok(collation) = collation else {
        return Ok(());
    };
    match crate::views::involved_view_collation_problem(
        storage,
        &ctx.db_name,
        pipeline,
        collation.as_ref(),
    ) {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// The fields mongod's `aggregate` takes beside the generic arguments.
pub(crate) const AGGREGATE_FIELDS: &[&str] = &[
    "aggregate",
    "pipeline",
    "explain",
    "allowDiskUse",
    "cursor",
    "bypassDocumentValidation",
    "collation",
    "hint",
    "let",
    "needsMerge",
    "fromMongos",
    "fromRouter",
    "isMapReduceCommand",
    "collectionUUID",
    "exchange",
    "runtimeConstants",
    "legacyRuntimeConstants",
    "querySettings",
    "passthroughToShard",
    "encryptionInformation",
    "sampleId",
    "use44SortKeys",
    "useNewUpsert",
    "isClusterQueryWithoutShardKeyCmd",
    "includeQueryStatsMetrics",
    "requestReshardingResumeToken",
    "requestResumeToken",
    "resumeAfter",
    "startAt",
    "rawData",
    "translatedForViewlessTimeseries",
    "mirrored",
];

/// `aggregate` as mongod parses it before it runs: the command's fields in
/// one pass, the required `pipeline`, the namespace, `cursor`, and the
/// pipeline as `LiteParsedPipeline` reads it (`lite_parse_pipeline`). A
/// command refused here never ran -- no `Slow query` line, no profile entry,
/// not a connection's first command, and a transaction it was a statement
/// of goes on (RM-386, measured 8.2.11). The collection it names, `None`
/// for `aggregate: 1`. An `explain` of the aggregate (`explained`) takes no
/// `cursor`.
pub(crate) fn parse(
    doc: &Document,
    db: &str,
    explained: bool,
) -> Result<Option<String>, CommandError> {
    // mongod parses the command as its IDL does: ONE pass over the fields in
    // document order, each checked as it is met and an unknown one refused
    // there, so the first bad field wins. Only after the pass does it find a
    // required field missing, then resolve the namespace, then ask for
    // `cursor` (measured 8.2.11, 2026-11-09).
    for key in doc.keys() {
        match key.as_str() {
            "explain" => {
                if !matches!(doc.get("explain"), Some(Bson::Boolean(_))) {
                    return Err(CommandError::new(
                        14,
                        "TypeMismatch",
                        "explain must be a boolean",
                    ));
                }
            }
            // "missing or an object" literally: an explicit `cursor: null` is
            // rejected where an absent one is fine.
            "cursor" => {
                argtypes::require_cursor_object(doc)?;
                argtypes::require_cursor_options(doc, "cursor")?;
            }
            "let" => argtypes::require_object(doc, "let", "aggregate.let")?,
            "collation" => argtypes::require_object(doc, "collation", "aggregate.collation")?,
            "readConcern" => argtypes::require_object(doc, "readConcern", "aggregate.readConcern")?,
            // Both are part of the field pass on mongod, whatever the pipeline
            // writes (RM-463): `writeConcern` is parsed as a whole
            // `WriteConcernOptions` here, its inner fields included, and
            // `bypassDocumentValidation` takes a bool or any number. Both
            // used to be ignored, and a mistyped one answered ok.
            "writeConcern" => {
                if let Some(e) = crate::validate_write_concern(doc, "aggregate") {
                    return Err(e);
                }
            }
            "bypassDocumentValidation" => argtypes::require_bool_or_number_listing(
                doc,
                "bypassDocumentValidation",
                "aggregate.bypassDocumentValidation",
                "'[decimal, bool, double, long, int]'",
            )?,
            "hint" => argtypes::require_hint(doc, "hint")?,
            // The `Field '<name>' should be a boolean value` family, which
            // rejects an explicit null -- not the BSON-field family above.
            "allowDiskUse" => argtypes::require_bool_value(doc, "allowDiskUse")?,
            // `pipeline` is checked before it is READ: the read below falls
            // back to an empty pipeline for a non-array, which silently ran
            // the whole collection through no stages and answered ok. Its
            // elements are part of the field's parse; a malformed stage is not.
            "pipeline" => match doc.get("pipeline") {
                Some(Bson::Array(stages)) => {
                    if !stages.iter().all(|s| matches!(s, Bson::Document(_))) {
                        return Err(CommandError::new(14, "TypeMismatch", PIPELINE_ELEMENT_MSG));
                    }
                }
                _ => {
                    return Err(CommandError::new(
                        14,
                        "TypeMismatch",
                        "A pipeline must be an array of objects",
                    ))
                }
            },
            k if !k.starts_with('$')
                && !AGGREGATE_FIELDS.contains(&k)
                && !argtypes::is_generic_field(k) =>
            {
                return Err(CommandError::new(
                    40415,
                    "IDLUnknownField",
                    format!("BSON field 'aggregate.{k}' is an unknown field."),
                ));
            }
            _ => {}
        }
    }
    // `pipeline` is required: without one mongod refuses the command before it
    // looks at the namespace or the cursor (RM-431); it used to ask for the
    // cursor, and given one ran an empty pipeline.
    if !doc.contains_key("pipeline") {
        return Err(CommandError::new(
            40414,
            "IDLFailedToParse",
            "BSON field 'aggregate.pipeline' is missing but a required field",
        ));
    }
    // `aggregate: <coll>` (string) or `aggregate: 1` (collectionless). A
    // number is the collectionless form only when it EQUALS 1 (`1.0` and
    // Decimal128 `1.0` do, `1.5` does not), and any other number is BadValue;
    // a value that is neither a string nor a number is InvalidNamespace,
    // naming its type (RM-464, measured 8.2.11 across every BSON type).
    let coll = match doc.get("aggregate") {
        Some(Bson::String(s)) if s.is_empty() => {
            return Err(CommandError::new(
                73,
                "InvalidNamespace",
                format!("Invalid namespace specified: {db}"),
            ))
        }
        Some(Bson::String(s)) => Some(s.clone()),
        // Compared by value, not truncated: `as_i64` read `1.5` as 1.
        Some(v @ (Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)))
            if secantus_core::order::cmp(v, &Bson::Int32(1)) == std::cmp::Ordering::Equal =>
        {
            None
        }
        Some(uuid) if crate::is_uuid(uuid) => {
            return Err(CommandError::new(
                73,
                "InvalidNamespace",
                crate::NOT_BY_UUID,
            ))
        }
        Some(other)
            if !matches!(
                other,
                Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
            ) =>
        {
            return Err(CommandError::new(
                73,
                "InvalidNamespace",
                format!(
                    "Collection name has invalid type {}",
                    secantus_core::query::bson_type_name(other)
                ),
            ))
        }
        _ => {
            return Err(CommandError::new(
                2,
                "BadValue",
                "Invalid command format: the 'aggregate' field must specify a collection name \
                 or 1",
            ))
        }
    };
    // `cursor` is required unless the command is an inline explain (measured
    // 8.2.11, 2026-10-01); an aggregate without one used to run and return a
    // cursor anyway.
    if !explained && !doc.contains_key("cursor") && doc.get("explain") != Some(&Bson::Boolean(true))
    {
        return Err(CommandError::new(
            9,
            "FailedToParse",
            "The 'cursor' option is required, except for aggregate with the explain argument",
        ));
    }
    if let Some(Bson::Array(pipeline)) = doc.get("pipeline") {
        lite_parse_pipeline(pipeline, db)?;
        crate::pipeline_limits::check(pipeline)?;
    }
    Ok(coll)
}

/// `aggregate` — run a pipeline and return a cursor over the results.
pub fn aggregate(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    // The stages the engine ran for an earlier command on this thread, whose
    // pipeline took none of them to count (a `$group` over a `$lookup` counts
    // its own), are not this command's.
    let _ = secantus_core::sbe::take_ran();
    let coll = parse(doc, &ctx.db_name, false)?;
    let pipeline: Vec<Bson> = match doc.get("pipeline") {
        Some(Bson::Array(a)) => a.clone(),
        _ => Vec::new(),
    };
    // mongod parses a pipeline a stage at a time, and a `$facet` refuses
    // what its facets hold (40600 and the rest of `nested_stage_problem`)
    // as it parses, so no later stage is parsed at all:
    // `[{$facet: {a: [<$documents>]}}, {$project: {}}]` is 40600, not
    // 51272 (RM-652, 8.2.11). Every parse check below then sees only the
    // stages up to that `$facet`, and the facet's refusal is answered once
    // they have parsed.
    let facet_cutoff = pipeline.iter().position(|stage| {
        stage_name(stage) == "$facet" && nested_stage_problem(std::slice::from_ref(stage)).is_some()
    });
    let pipeline = match facet_cutoff {
        Some(k) => pipeline[..=k].to_vec(),
        None => pipeline,
    };

    // Validate stage names up-front (mongod parses before running): an
    // unrecognised stage is Location40324, an Atlas-only stage is
    // CommandNotSupported (115) — not the generic "unsupported" BadValue.
    if let Err(e) = validate_stage_names(&pipeline, &ctx.db_name) {
        return Ok(e.into_reply());
    }
    // mongod resolves the namespaces the stages read once it knows the
    // stages, before it parses their expressions (RM-362).
    if let Ok(storage) = ctx.storage() {
        crate::opdebug::note_resolved_views(storage, &ctx.db_name, coll.as_deref(), &pipeline);
        crate::pipeline_limits::check_views(storage, &ctx.db_name, &pipeline)?;
    }
    // Its accesses end before it runs (`topstats`); its `explain` counts
    // them itself.
    let accesses = match ctx.storage() {
        Ok(storage) => crate::topstats::reads(|| {
            let mut namespaces =
                crate::opdebug::read_namespaces(storage, &ctx.db_name, coll.as_deref(), &pipeline);
            // A change stream's `aggregate` also reads the oplog, which
            // mongod 8.2.11 counts once (its getMores do not), whatever the
            // stream's scope (RM-1082).
            if first_stage_has(&pipeline, "$changeStream") {
                namespaces.push("local.oplog.rs".to_string());
            }
            namespaces
        }),
        Err(_) => crate::topstats::reads(Vec::new),
    };
    // `$score`, `$rankFusion` and `$scoreFusion`, as the stages that run them.
    let mut pipeline = pipeline;
    crate::vector_pipeline::hand_on_scores(&mut pipeline, false);
    let let_names: Vec<String> = match doc.get("let") {
        Some(Bson::Document(d)) => d.keys().cloned().collect(),
        _ => Vec::new(),
    };
    let pipeline = if crate::hybrid::mentions_hybrid(&pipeline) {
        match crate::hybrid::prepare(pipeline, coll.as_deref(), Some(&let_names)) {
            Ok(p) => p,
            Err(e) => return Ok(e.into_reply()),
        }
    } else {
        pipeline
    };
    if let Err(e) = crate::list_catalog::spec_problem(&pipeline) {
        return Ok(e.into_reply());
    }
    // The stages have names: the collation and then `let` are read before
    // what the stages hold, save the collections two of them name (mongod
    // 8.2.11).
    for stage in &pipeline {
        if matches!(stage_name(stage), "$merge" | "$graphLookup") {
            if let Some((code, m)) = argtypes::stage_spec_error(std::slice::from_ref(stage)) {
                if m.contains("into' is missing") || m.starts_with("missing 'from' option") {
                    let name = crate::util::error_code_name(code);
                    return Ok(CommandError::new(code, name, m).into_reply());
                }
            }
        }
    }
    crate::util::requested_collation(doc)?;
    argtypes::require_let(doc)?;
    if let Err(e) = source_stage_problem(&pipeline, &ctx.db_name, coll.as_deref()) {
        return Ok(e.into_reply());
    }
    if let Err(e) = crate::list_catalog::place_problem(&pipeline, &ctx.db_name, coll.as_deref()) {
        return Ok(e.into_reply());
    }
    crate::list_catalog::set_member(ctx.replica_set_name.is_some());
    let seen = ctx
        .server_params
        .as_ref()
        .map(|p| p.sessions())
        .unwrap_or_default();
    let caller = crate::session::user_digest(&crate::session::authenticated(ctx));
    SESSIONS.with(|sessions| *sessions.borrow_mut() = (seen, caller));
    crate::cluster_params::set_current(ctx.cluster_params.clone());
    crate::query_stats::set_current(ctx.server_params.as_ref().map(|p| p.query_stats().clone()));
    // `$where` in a `$match` is refused with the aggregation-context code on
    // every mongod, script engine or not -- and it must be refused before the
    // leading-`$match` lift hands the filter to the query matcher.
    if let Err(e) = validate_no_where_in_match(&pipeline) {
        return Ok(e.into_reply());
    }
    // A missing REQUIRED argument is a parse error too, and mongod names the
    // stage the same way. Must precede the check below, which only knows about
    // unknown operator names.
    // Every expression and projection is parsed as mongod parses it, before
    // any document is read; the checks after this one are narrower.
    if let Err(e) = validate_parse_in(&pipeline, Some(&let_names)) {
        return Ok(e.into_reply());
    }
    if let Err(e) = validate_stage_expr_args(&pipeline) {
        return Ok(e.into_reply());
    }
    let asked_ns = format!(
        "{}.{}",
        ctx.db_name,
        coll.as_deref().unwrap_or("$cmd.aggregate")
    );
    if let Some(e) = pushed_project_sort_key_problem(&asked_ns, &pipeline) {
        return Ok(e.into_reply());
    }
    // A genuinely unknown expression operator inside a `$project` spec is
    // mongod's stage-specific Location31325, not the generic BadValue the
    // engine fallback produces. Parse-time, like the stage-name check.
    if let Err(e) = validate_project_exprs(&pipeline) {
        return Ok(e.into_reply());
    }
    // Everywhere the projection parser does NOT own, an unknown operator is
    // mongod's 168 with that position's envelope -- not the blanket "not
    // supported by the Rust server", which told the client the server cannot do
    // `$addFields` when the operator inside it was the problem.
    if let Err(e) = validate_unknown_exprs(&pipeline) {
        return Ok(e.into_reply());
    }
    // An undefined `$$variable` is a PARSE error for mongod: it fires on an
    // EMPTY collection, where nothing is ever evaluated, so no amount of engine
    // work could produce it. Checked here, once, before the pipeline runs.
    {
        let bound: Vec<String> = match doc.get("let") {
            Some(Bson::Document(d)) => d.keys().cloned().collect(),
            _ => Vec::new(),
        };
        if let Some((code, msg, stage)) =
            argtypes::expression_problem_in_pipeline(&pipeline, &bound)
        {
            let errmsg = argtypes::wrap_expression_problem(&msg, &stage);
            return Ok(
                CommandError::new(code, crate::util::error_code_name(code), errmsg).into_reply(),
            );
        }
    }
    // A wrong-TYPED stage spec: name it with mongod's own code rather than
    // letting the engine's generic `Fallback` surface as BadValue (2). Seven
    // stages, seven codes -- see `crate::argtypes::stage_spec_error`.
    if let Some((code, errmsg)) = argtypes::stage_spec_error(&pipeline) {
        // `error_code_name` knows 9 is FailedToParse; the rest are mongod's
        // anonymous `Location<n>` codes.
        let code_name = crate::util::error_code_name(code);
        return Ok(CommandError::new(code, code_name, errmsg).into_reply());
    }
    // Every `$sort` spec is valid by now; hand the engine plain 1 / -1, which
    // is all it reads (a decimal or fractional direction was "unsupported").
    if let Some((code, errmsg)) = argtypes::nested_sort_problem(&pipeline) {
        let code_name = crate::util::error_code_name(code);
        return Ok(CommandError::new(code, code_name, errmsg).into_reply());
    }
    // Every stage has parsed; a `$queryStats` nested in one is refused now.
    if let Some(e) = nested_query_stats_problem(&pipeline, &ctx.db_name, coll.is_some()) {
        return Ok(e.into_reply());
    }
    // A `$facet` refused as it parsed: nothing after it was parsed, and
    // nothing is optimized or run (RM-652).
    if facet_cutoff.is_some() {
        if let Some(problem) = nested_stage_problem(&pipeline) {
            return Ok(problem.into_reply());
        }
    }
    // An `explain` counts what it explains itself.
    let explained =
        crate::explain::order::is_uncounted() || doc.get("explain") == Some(&Bson::Boolean(true));
    let misplaced = pipeline
        .iter()
        .rev()
        .skip(1)
        .any(|s| matches!(stage_name(s), "$out" | "$merge"));
    let counted = !explained && !misplaced && nested_stage_problem(&pipeline).is_none();
    let mut pipeline = pipeline;
    argtypes::normalise_pipeline_sorts(&mut pipeline);
    // Every `$sort` has parsed: one a later `$sort` overrides goes, as
    // mongod's optimizer erases it (RM-524).
    match (ctx.storage(), coll.as_deref()) {
        (Ok(storage), Some(c)) => {
            drop_overridden_sorts_of(storage, &ctx.db_name, c, &mut pipeline);
        }
        _ => crate::explain::hoist::drop_overridden_sorts_everywhere(&mut pipeline),
    }
    // A time-series `$group` on the meta field that only counts sums each
    // bucket's `control.count` on mongod (RM-719).
    let mut plain = true;
    if let (Ok(storage), Some(c)) = (ctx.storage(), coll.as_deref()) {
        crate::agg_stream::count_bucket_controls(storage, &ctx.db_name, c, &mut pipeline);
        let options = storage.get_collection_options(&ctx.db_name, c).ok();
        plain = options
            .as_ref()
            .is_none_or(crate::operator_counters::is_plain);
        if let Some(fields) = options.and_then(|o| crate::timeseries::Fields::of(&o)) {
            crate::explain::ts_engine::absorb_sort(&mut pipeline, &fields);
        }
    }
    if let (true, Ok(written)) = (counted, doc.get_array("pipeline")) {
        let storage = ctx.storage().ok().filter(|_| !plain);
        crate::operator_counters::aggregation(storage, &ctx.db_name, coll.as_deref(), written);
    }
    // A `$geoNear` over a time-series collection must name its `key`:
    // mongod refuses it while it optimizes, 5892921 (RM-1045).
    if let (Ok(storage), Some(c)) = (ctx.storage(), coll.as_deref()) {
        let no_key = pipeline.iter().filter_map(Bson::as_document).any(
            |s| matches!(s.get("$geoNear"), Some(Bson::Document(g)) if !g.contains_key("key")),
        );
        if no_key
            && storage
                .get_collection_options(&ctx.db_name, c)
                .is_ok_and(|o| o.contains_key("timeseries"))
        {
            return Err(CommandError::new(
                5892921,
                crate::util::error_code_name(5892921),
                "Failed to optimize pipeline :: caused by :: Must specify 'key' option for \
                 $geoNear on a time-series collection",
            ));
        }
    }
    if let Some((code, message)) = crate::text_pipeline::nested_problem(&pipeline) {
        return Err(CommandError::new(
            code,
            crate::util::error_code_name(code),
            message,
        ));
    }
    // A read of metadata no stage sets is refused when mongod has parsed the
    // pipeline, before a document is read and when explained too (40218;
    // measured 8.2.11, RM-1072).
    let whole = match (ctx.storage(), coll.as_deref()) {
        (Ok(storage), Some(c))
            if crate::views::is_view(storage, &ctx.db_name, c)
                && !crate::vector_pipeline::searches(&pipeline) =>
        {
            resolve_view(storage, &ctx.db_name, c, pipeline.clone())?.1
        }
        _ => pipeline.clone(),
    };
    if let Some((code, message)) = crate::agg_meta::unavailable_read(&whole) {
        return Err(CommandError::new(
            code,
            crate::util::error_code_name(code),
            message,
        ));
    }
    crate::agg_meta::settle_missing(&mut pipeline, &whole);
    // The command's `let`, which mongod substitutes before it folds.
    let fold_vars = crate::util::command_let_vars(doc.get("let"), ctx);
    for stage in pipeline.iter().filter_map(Bson::as_document) {
        if let Some(Bson::Document(filter)) = stage.get("$match") {
            // A constant `$expr` sub-expression that fails is refused before
            // a document is read (RM-176).
            if let Some((code, msg)) =
                secantus_core::expr_rewrite::constant_expr_error_in_filter_with(filter, &fold_vars)
            {
                return Err(CommandError::new(
                    code,
                    crate::util::error_code_name(code),
                    format!("Failed to optimize pipeline :: caused by :: {msg}"),
                ));
            }
        }
        // mongod folds every constant sub-expression while it optimizes, so
        // one that fails is refused before a document is read, over an empty
        // collection too: `{$switch: {branches: [{case: false, then: 1}]}}`
        // is 40069 (RM-242), `{$cond: [true, 1, {$divide: [1, 0]}]}` is 2
        // (RM-251).
        if let Some((code, msg)) = stage_fold_error(stage, &fold_vars) {
            return Err(CommandError::new(
                code,
                crate::util::error_code_name(code),
                format!("Failed to optimize pipeline :: caused by :: {msg}"),
            ));
        }
    }
    // The pipeline has parsed and been optimized: mongod has its plan now,
    // and its profile entry names it if the command fails as it runs (RM-986).
    crate::opdebug::note_pipeline_optimized();

    // Inline `explain: true` on the aggregate command (the legacy flag, distinct
    // from the top-level `explain` wrapper): return the plan instead of running
    // the pipeline, and crucially do NOT execute `$out` / `$merge`. Delegate to
    // the explain handler before any write stage runs; default verbosity is
    // `queryPlanner`. Mirrors `commands.py::_aggregate`.
    if doc.get("explain") == Some(&Bson::Boolean(true)) {
        involved_view_collation(doc, ctx, coll.as_deref(), &pipeline)?;
        let verbosity = doc
            .get_str("verbosity")
            .unwrap_or("queryPlanner")
            .to_string();
        // `$inline` tells the handler the flag came from the aggregate itself.
        let wrapped = doc! { "explain": doc.clone(), "verbosity": verbosity, "$inline": true };
        return crate::explain::explain(&wrapped, ctx);
    }
    // The stages a `$rankFusion` stands for, as mongod runs them (RM-830);
    // `explain` above lists the stages it made of them.
    let mut pipeline = crate::hybrid::expand(pipeline);
    crate::hybrid::unite(&mut pipeline, &asked_ns)?;
    let pipeline = crate::vector_pipeline::united(pipeline, &asked_ns)?;

    // The stages that hold pipelines are parsed, and refuse what those
    // pipelines hold, before the pipeline itself is checked as a whole
    // (mongod 8.2.11: `[{$out: "x"}, {$facet: {a: [{$out: "y"}]}}]` is 40600).
    if let Some(problem) = nested_stage_problem(&pipeline) {
        return Ok(problem.into_reply());
    }

    // `$out` / `$merge` may only be the final pipeline stage — mongod rejects a
    // non-terminal write stage with Location40601 before executing anything
    // (mongo-cxx-driver "out fails when not last").
    if !pipeline.is_empty() {
        let last = pipeline.len() - 1;
        for (i, s) in pipeline.iter().enumerate() {
            let name = stage_name(s);
            if (name == "$out" || name == "$merge") && i != last {
                return Ok(CommandError::new(
                    40601,
                    "Location40601",
                    format!("{name} can only be the final stage in the pipeline"),
                )
                .into_reply());
            }
        }
    }

    // `$geoNear` reads the index itself: nothing may come before it.
    if pipeline
        .iter()
        .skip(1)
        .any(|stage| stage_name(stage) == "$geoNear")
    {
        return Err(CommandError::new(
            40603,
            "Location40603",
            "$geoNear was not the first stage in the pipeline after optimization. Is \
             optimization disabled or inhibited?",
        ));
    }
    involved_view_collation(doc, ctx, coll.as_deref(), &pipeline)?;

    // `$out` / `$merge` are incompatible with readConcern level "linearizable"
    // (the only level mongod rejects here — local / available / majority all
    // run an output-stage aggregate fine). InvalidOptions (72).
    if let Some(level) = doc
        .get("readConcern")
        .and_then(Bson::as_document)
        .and_then(|rc| rc.get_str("level").ok())
    {
        let has_output_stage = pipeline
            .iter()
            .any(|s| matches!(stage_name(s), "$out" | "$merge"));
        if level == "linearizable" && has_output_stage {
            let stage = pipeline.last().map(stage_name).unwrap_or("$out");
            return Ok(CommandError::new(
                72,
                "InvalidOptions",
                format!(
                    "Command aggregate does not support {{ readConcern: {{ level: \
                     \"linearizable\", provenance: \"clientSupplied\" }} }} :: caused by :: \
                     {stage} cannot be used with a 'linearizable' read concern level"
                ),
            )
            .into_reply());
        }
    }

    if let Some(problem) = crate::vector_pipeline::read_concern_problem(doc, &pipeline) {
        return Err(problem);
    }

    if let Some(problem) = crate::changestream::not_permitted(&pipeline) {
        return Err(problem);
    }

    // `$changeStream` anywhere but first, and the split stage without it.
    for (i, stage) in pipeline.iter().enumerate() {
        let Some(d) = stage.as_document() else {
            continue;
        };
        if let Some(spec) = d.get("$planCacheStats") {
            if let Err(e) = crate::explain::plan_cache::check_spec(spec) {
                return Ok(e.into_reply());
            }
        }
        const FIRST_ONLY: [&str; 6] = [
            "$documents",
            "$collStats",
            "$indexStats",
            "$planCacheStats",
            crate::vector_pipeline::STAGE,
            crate::vector_pipeline::LIST_STAGE,
        ];
        if let Some(first_only) = FIRST_ONLY
            .iter()
            .find(|name| i > 0 && d.contains_key(**name))
        {
            return Ok(CommandError::new(
                40602,
                "Location40602",
                format!("{first_only} is only valid as the first stage in a pipeline"),
            )
            .into_reply());
        }
        // A `$text` anywhere in a later `$match`, under `$and` / `$or`
        // included (measured 8.2.11, 2026-10-22).
        if i > 0 && matches!(d.get("$match"), Some(Bson::Document(m)) if filter_has_text(m)) {
            return Ok(CommandError::new(
                17313,
                "Location17313",
                "$match with $text is only allowed as the first pipeline stage",
            )
            .into_reply());
        }
        if i > 0 && d.contains_key("$changeStream") {
            return Ok(CommandError::new(
                40602,
                "Location40602",
                "$_internalChangeStreamOplogMatch is only valid as the first stage in a pipeline",
            )
            .into_reply());
        }
        if d.contains_key("$changeStreamSplitLargeEvent")
            && !first_stage_has(&pipeline, "$changeStream")
        {
            return Ok(CommandError::new(
                20,
                "IllegalOperation",
                "$changeStreamSplitLargeEvent can only be used in a $changeStream pipeline",
            )
            .into_reply());
        }
    }
    // A change stream cannot be opened on a time-series collection.
    if first_stage_has(&pipeline, "$changeStream") {
        if let (Some(c), Ok(storage)) = (&coll, ctx.storage()) {
            if storage
                .get_collection_options(&ctx.db_name, c)
                .is_ok_and(|o| o.contains_key("timeseries"))
            {
                return Ok(CommandError::new(
                    166,
                    "CommandNotSupportedOnView",
                    format!(
                        "Cannot run aggregation on timeseries with namespace {}.{c}",
                        ctx.db_name
                    ),
                )
                .into_reply());
            }
        }
    }
    // $changeStream gate (must come before storage access). On a standalone
    // (no replica-set name) mongod rejects with IllegalOperation (40573).
    if first_stage_has(&pipeline, "$changeStream") {
        if ctx.replica_set_name.is_none() {
            return Ok(CommandError::new(
                40573,
                "IllegalOperation",
                "The $changeStream stage is only supported on replica sets",
            )
            .into_reply());
        }
        return crate::changestream::open_change_stream(doc, ctx);
    }

    let storage = ctx.storage()?;
    let cursors = ctx.cursors()?;
    let hint = doc.get("hint");
    // Each stage over its memory budget spills, or refuses, as the command
    // allows; mongod's `allowDiskUseByDefault` is true (RM-211).
    let _disk_use =
        secantus_core::memlimit::allow_disk_use(doc.get_bool("allowDiskUse").unwrap_or(true));
    let _budgets = secantus_core::memlimit::with_budgets(budgets_of(ctx));
    let _spill = secantus_core::spill_table::with_tables(storage.spill_tables());
    // A standalone has no cluster time for `$$CLUSTER_TIME` to read.
    if let Some(e) =
        crate::util::cluster_time_unavailable(ctx.replica_set_name.is_none(), &pipeline)
    {
        return Err(e);
    }
    if let Some(c) = &coll {
        if let Some((code, errmsg)) = text_match_problem(storage, &ctx.db_name, c, &pipeline)? {
            return Err(CommandError::new(
                code,
                crate::util::error_code_name(code),
                errmsg,
            ));
        }
    }
    let batch_size = doc
        .get("cursor")
        .and_then(Bson::as_document)
        .and_then(|c| c.get("batchSize"))
        .and_then(as_i64)
        .unwrap_or(DEFAULT_BATCH_SIZE as i64);
    // Command `let` → resolved query vars ($$NOW seeded, values evaluated),
    // visible to `$expr` in `$match` and to pipeline expressions.
    let vars = crate::util::command_let_vars(doc.get("let"), ctx);
    let _constant_vars = secantus_core::expr_rewrite::constant_vars(&vars);
    // The collation the command names, else the default of the namespace it
    // names -- a VIEW's own, never its base collection's.
    let collation = match &coll {
        Some(c) => crate::util::effective_collation(storage, &ctx.db_name, c, doc)?,
        None => crate::util::requested_collation(doc)?.named().flatten(),
    };
    let _active = secantus_core::collation::activate(collation.as_ref());
    if let Some(c) = &coll {
        let filter = crate::explain::pipeline_canonical(c, &pipeline).filter;
        crate::timeseries::check_hint(storage, &ctx.db_name, c, &filter, hint)?;
    }

    // `$indexStats` through a view reports the indexes of the collection
    // beneath it (measured 8.2.11).
    let mut index_stats_base: Option<String> = None;
    // The pipeline's first read of its collection itself (not through a
    // view): its filter, sort and limit, for the indexes its plan uses.
    let mut first_read_of_coll: Option<(Document, Option<Document>, i64)> = None;
    // The indexes of the plan that read ran, where several were contested.
    let mut first_read_ran: Option<Vec<String>> = None;
    // The stages of the pipeline, a view's in front.
    let mut read_pipeline: Vec<Bson> = Vec::new();
    // Whether the leading `$sort` blocks, for the pipeline run below.
    let mut leading_guard: Option<secantus_core::aggregate::LeadingSort> = None;
    // The same for a pipeline that pulls its input, and that input, kept for
    // one whose stages can make several documents of one.
    let mut led = None;
    let mut raw_input = None;
    // The pipeline's front runs in mongod's slot-based engine (RM-355).
    let mut sbe_front = false;
    // The pipeline's last stage reads what mongod's slot-based engine
    // ran through its cursor stage: a `$sort` after a `$group`, or the
    // `$sort` or `$project` of a `$bucket`, `$sortByCount` or `$count`
    // (RM-360).
    let mut sorted_after_sbe: Option<AfterCursorStage> = None;
    // The number of stages after a `$group` mongod's slot-based engine
    // runs, when each passes on one document for each (RM-1101).
    let mut projected_after_sbe: Option<ProjectedAfterSbe> = None;
    // A leading `$sample` mongod reads through the record store's random
    // cursor: its size and the stages after it (RM-1101).
    let mut sampled_at_random: Option<(usize, usize)> = None;
    // A `$facet` closing stages that pass one document on for each, read
    // through the cursor stage: its shape (RM-1101).
    let mut faceted: Option<FacetShape> = None;
    // A `$unionWith` of a collection that closes the pipeline: the
    // collection it reads (RM-1101).
    let mut unioned: Option<String> = None;
    // The pipeline is mongod's EOF plan whole (see [`reads_or_writes_beside`]).
    let mut over_nothing = false;
    drop(accesses);
    // A view and a time-series collection read on without the option.
    if let Some(c) = &coll {
        if !crate::views::is_view(storage, &ctx.db_name, c)
            && crate::ts_store::layout_of(storage, &ctx.db_name, c).is_none()
        {
            crate::collection_uuid::sample_id_problem(doc)?;
        }
    } else {
        crate::collection_uuid::sample_id_problem(doc)?;
    }
    // Fetch the input documents + decide the remaining pipeline.
    let (ns, input, working_pipeline): (String, Vec<Document>, Vec<Bson>) = match &coll {
        Some(c) => {
            let ns = format!("{}.{}", ctx.db_name, c);
            // Resolve a view to its base collection + prepended view pipeline
            // (recursively for a view-on-a-view). The reply ns keeps the queried
            // (view) name; only the fetch reads the base collection. Mirrors
            // commands._resolve_view.
            // `$listCatalog` reads the catalog, not the documents: a
            // namespace this server derives (`system.views`, a time-series
            // collection's buckets) is listed as the collection mongod
            // keeps, not read as the view it is here.
            // A `$collStats` of a view reports the view's own namespace, never
            // resolved to the collection beneath it (RM-590, measured 8.2.11).
            // A search reads the indexes of the name it is given.
            let derived = first_stage_has(&pipeline, "$collStats")
                || crate::vector_pipeline::searches(&pipeline)
                || first_stage_has(&pipeline, crate::list_catalog::STAGE)
                    && (c == "system.views"
                        || crate::ts_buckets::bucketed(storage, &ctx.db_name, c).is_some());
            let asked: &str = c;
            let (base_coll, mut pipeline) = if derived {
                (c.clone(), pipeline)
            } else {
                resolve_view(storage, &ctx.db_name, c, pipeline)?
            };
            // A view's last `$sort` is overridden by the caller's first, as
            // any other (RM-524).
            drop_overridden_sorts_of(storage, &ctx.db_name, &base_coll, &mut pipeline);
            let c = base_coll.as_str();
            // A view's own stages go in front of the caller's, so a
            // `$indexStats` through a view with a pipeline is no longer the
            // first stage: mongod answers 40602 (measured 8.2.11).
            if pipeline
                .iter()
                .skip(1)
                .filter_map(Bson::as_document)
                .any(|d| d.contains_key("$indexStats"))
            {
                return Err(CommandError::new(
                    40602,
                    "Location40602",
                    "$indexStats is only valid as the first stage in a pipeline",
                ));
            }
            if base_coll != asked && first_stage_has(&pipeline, "$indexStats") {
                index_stats_base = Some(base_coll.clone());
            }
            // A view's stages go in front of a `$listCatalog`.
            crate::list_catalog::place_problem(&pipeline, &ctx.db_name, Some(c))?;
            // Stages that generate / read their own input start from no docs.
            if first_stage_has_any(
                &pipeline,
                &[
                    "$collStats",
                    "$indexStats",
                    "$documents",
                    crate::ts_buckets::BUCKETS_STAGE,
                    crate::ts_buckets::VIEWS_STAGE,
                ],
            ) {
                (ns, Vec::new(), pipeline)
            } else if first_stage_has(&pipeline, "$planCacheStats") {
                // mongod's plan cache for the collection. The stage absorbs
                // the `$match` right after it, and in its place each later
                // `$match` a stage swaps ahead of itself (RM-554), as
                // `explain` lists it.
                let taken = crate::explain::plan_cache::absorb_matches(
                    crate::explain::shape::desugared(&pipeline[1..]),
                );
                let absorbed = taken
                    .run
                    .as_ref()
                    .and_then(|m| m.get_document("$match").ok());
                let port = ctx.server_address.as_ref().map_or(27017, |(_, p)| *p);
                let host = format!("{}:{port}", crate::dbhash::host_name());
                let matched =
                    |entry: &Document| match absorbed {
                        None => Ok(true),
                        Some(q) => secantus_core::query::matches(entry, q, &Vars::new(), None)
                            .map_err(|f| match f {
                                secantus_core::fallback::Fallback::Mongo {
                                    code, message, ..
                                } => CommandError::new(
                                    code,
                                    crate::util::error_code_name(code),
                                    message,
                                ),
                                _ => CommandError::new(2, "BadValue", "unsupported $match"),
                            }),
                    };
                let entries = crate::explain::plan_cache::stats_stage(
                    storage,
                    &ctx.db_name,
                    c,
                    &host,
                    &matched,
                )?;
                (ns, entries, taken.rest)
            } else if first_stage_has(&pipeline, crate::list_catalog::STAGE) {
                // Through a view, the entry of the collection beneath it.
                let entries = crate::list_catalog::entries(storage, &ctx.db_name, Some(c))?;
                (ns, entries, pipeline[1..].to_vec())
            } else if let Some(found) = crate::text_pipeline::read(
                storage,
                &ctx.db_name,
                c,
                &format!("{}.{asked}", ctx.db_name),
                &pipeline,
                hint,
                &vars,
                collation.as_ref(),
            )? {
                read_pipeline = vec![Bson::Document(doc! { "$match": found.filter })];
                read_pipeline.extend(found.rest.iter().cloned());
                let mut rest = found.rest;
                crate::agg_meta::rewrite_sort_metadata(&mut rest, || found.sort);
                (ns, found.docs, rest)
            } else {
                // A `$natural` hint's direction, which a `$geoNear` refuses
                // with its own words and its own checks first (RM-918).
                if !first_stage_has(&pipeline, "$geoNear") {
                    argtypes::require_natural_hint(hint)?;
                }
                if hint.is_some() || crate::notablescan::enabled(ctx) {
                    let q = crate::explain::pipeline_canonical(c, &pipeline);
                    let read = crate::notablescan::Read {
                        coll: c,
                        filter: &q.filter,
                        sort: q.sort.as_ref(),
                        hint,
                        collation: collation.as_ref(),
                        shown: crate::notablescan::Shown {
                            projection: q.projection.as_ref(),
                            skip: Some(q.skip),
                            limit: Some(q.limit),
                            ..crate::notablescan::Shown::aggregate(collation.as_ref())
                        },
                    };
                    // A leading `$geoNear`'s hint is checked below, against
                    // the query the stage makes.
                    if !first_stage_has(&pipeline, "$geoNear") {
                        read.check_hint(storage, &ctx.db_name)?;
                    }
                    crate::notablescan::check(ctx, &read)?;
                }
                // Lift a leading $match into the fetch filter (dropping it from
                // the pipeline). A leading bounded $geoNear instead rides its geo
                // index via a conservative $geoWithin candidate fetch — the stage
                // is kept (it re-applies the exact distance filter, so the output
                // is identical; only the fetched set shrinks). Mirrors the Python
                // `_geo_near_index_filter` lift.
                // A hint must name an index the leading `$geoNear` reads.
                if let (Some(spec), Some(hint)) = (
                    pipeline
                        .first()
                        .and_then(Bson::as_document)
                        .and_then(|d| d.get("$geoNear")),
                    // A collection that is not there has no index to check.
                    hint.filter(|_| storage.collection_exists(&ctx.db_name, c).unwrap_or(true)),
                ) {
                    check_geo_near_hint(spec, hint, &ctx.db_name, c, storage)?;
                } else if let Some(spec) = pipeline
                    .first()
                    .and_then(Bson::as_document)
                    .and_then(|d| d.get("$geoNear"))
                {
                    check_geo_near_plan(spec, &ctx.db_name, c, storage)?;
                }
                read_pipeline = pipeline.clone();
                let geonear_candidate = pipeline
                    .first()
                    .and_then(Bson::as_document)
                    .and_then(|d| d.get("$geoNear"))
                    .and_then(|spec| geo_near_index_filter(spec, &ctx.db_name, Some(c), storage));
                // The stages mongod runs in its slot-based engine (RM-280):
                // the read, when its filter is part of what is pushed down,
                // and the stages between the markers.
                let mut sbe_read = false;
                let mut grouped = false;
                let geonear_candidate_none = geonear_candidate.is_none();
                let (filter, rest) = match geonear_candidate {
                    Some(cand) => (cand, pipeline),
                    None => {
                        let hoisted = crate::explain::hoist::hoist_runnable(&pipeline);
                        let (filter, rest) = lift_leading_match(&hoisted);
                        grouped = crate::explain::tries_distinct_group(
                            storage,
                            &ctx.db_name,
                            c,
                            &hoisted,
                        );
                        match crate::explain::sbe_pushdown(
                            storage,
                            &ctx.db_name,
                            c,
                            &hoisted,
                            hint,
                            collation.as_ref(),
                        ) {
                            Some(n) => {
                                // Built before any document is read; a
                                // collection that does not exist builds
                                // nothing.
                                if storage.collection_exists(&ctx.db_name, c).unwrap_or(false) {
                                    secantus_core::sbe::build_check(&hoisted[..n], &vars)
                                        .map_err(|f| parse_error(None, &f))?;
                                }
                                sbe_read = true;
                                sbe_front = true;
                                let end = n - (hoisted.len() - rest.len());
                                (filter, mark_sbe(rest, end))
                            }
                            None => (filter, rest),
                        }
                    }
                };
                // A `$sort` at the front is still run by the pipeline, which
                // keeps equal documents in the order they arrive: reading them
                // in the order mongod's plan returns them is what puts its
                // ties in mongod's order. mongod moves a `$match` that follows
                // the `$sort` ahead of it, so that filter is read here too.
                if crate::near::misplaced_near(&filter).is_some() {
                    return Err(CommandError::new(
                        5626500,
                        "Location5626500",
                        "$geoNear, $near, and $nearSphere are not allowed in this context, as \
                         these operators require sorting geospatial data. If you do not need \
                         sort, consider using $geoWithin instead. Check out \
                         https://dochub.mongodb.org/core/near-sort-operation and \
                         https://dochub.mongodb.org/core/nearSphere-sort-operationfor more \
                         details.",
                    ));
                }
                // A pipeline whose stages pass documents on as they arrive
                // reads on as `getMore` asks (RM-080), as mongod's does,
                // through a view and under a collation too.
                // A leading `$geoNear` is its ring search, read as `getMore`
                // asks (RM-347).
                let leads_geo_near = read_pipeline
                    .first()
                    .and_then(Bson::as_document)
                    .is_some_and(|d| d.contains_key("$geoNear"));
                // A collection that is not there is read by mongod's EOF
                // plan, which it builds without its planner's checks
                // (RM-360), as a `find`'s.
                if !crate::stats_admin::has_stats(storage, &ctx.db_name, c) {
                    crate::explain::plans_nothing();
                    over_nothing = !crate::explain::order::is_uncounted()
                        && !doc.contains_key("autocommit")
                        && !reads_or_writes_beside(&read_pipeline);
                } else if let Some(e) = pushed_meta_sort_projection_problem(c, &read_pipeline) {
                    return Err(e);
                } else if !crate::explain::order::is_uncounted()
                    && !doc.contains_key("autocommit")
                    && crate::ts_buckets::bucketed(storage, &ctx.db_name, c).is_none()
                {
                    // A `$sample` that leads the optimized pipeline, of at
                    // most the cutoff's share of the records, is read
                    // through the random cursor, which no planner builds a
                    // plan for (`PipelineD::buildInnerQueryExecutorSample`):
                    // it makes none of the planner's checks.
                    sampled_at_random = random_cursor_sample(
                        storage,
                        &ctx.db_name,
                        c,
                        &read_pipeline,
                        hint,
                        collation.as_ref(),
                    );
                    if sampled_at_random.is_some() {
                        crate::explain::plans_nothing();
                    }
                }
                let checks_before_planning = secantus_core::deadline::interrupt_checks();
                if (geonear_candidate_none || leads_geo_near) && !over_nothing {
                    let ask = crate::agg_stream::Ask {
                        db: &ctx.db_name,
                        coll: c,
                        ns: &ns,
                        pipeline: &read_pipeline,
                        hint,
                        vars: &vars,
                        batch_size,
                        command: doc,
                        collation: collation.as_ref(),
                        direct: c == asked,
                        kept: 0,
                        in_union: false,
                    };
                    if let Some(opened) = crate::agg_stream::open(ctx, &ask)? {
                        ctx.pending_batch = Some(crate::PendingBatch {
                            batch_field: "firstBatch",
                            batch: opened.batch,
                        });
                        ctx.exec_stats = Some(opened.stats);
                        return Ok(opened.reply);
                    }
                }
                // Asked for a first batch of none, mongod runs nothing until
                // the first `getMore` (measured 8.2.11, 2026-10-25).
                if batch_size == 0 && over_nothing {
                    plan_checked_unless_express(doc, ctx, checks_before_planning);
                } else if batch_size == 0 {
                    // It still plans the pipeline's front, and so makes its
                    // planner's checks: a pipeline its query layer takes
                    // whole counts them as a `find` of no batch does (5, one
                    // more per index scan, measured 8.2.11 2026-11-18;
                    // RM-360). Its `getMore` reruns and counts its own.
                    if crate::explain::query_layer_takes_whole(
                        storage,
                        &ctx.db_name,
                        c,
                        &read_pipeline,
                        hint,
                        collation.as_ref(),
                    ) {
                        if sbe_read {
                            crate::explain::front_planned_unread(
                                storage,
                                &ctx.db_name,
                                c,
                                &read_pipeline,
                                hint,
                                collation.as_ref(),
                            );
                        }
                        plan_checked_unless_express(doc, ctx, checks_before_planning);
                        secantus_core::deadline::pipeline_counted();
                    }
                    // A `$sort` after an SBE `$group`, or after stages that
                    // pass one document on for each, plans its front and
                    // counts the same 5; its `getMore` takes no lock of its
                    // own, the cursor stage taking a global IS per buffer
                    // (RM-360, measured 8.2.11 2026-11-18).
                    let sorted_after_sbe = !crate::explain::order::is_uncounted()
                        && !doc.contains_key("autocommit")
                        && crate::ts_buckets::bucketed(storage, &ctx.db_name, c).is_none()
                        && sort_after_cursor_stage(
                            storage,
                            &ctx.db_name,
                            c,
                            &read_pipeline,
                            hint,
                            collation.as_ref(),
                        )
                        .is_some();
                    if sorted_after_sbe {
                        crate::explain::front_planned_unread(
                            storage,
                            &ctx.db_name,
                            c,
                            &read_pipeline,
                            hint,
                            collation.as_ref(),
                        );
                        plan_checked_unless_express(doc, ctx, checks_before_planning);
                        secantus_core::deadline::pipeline_counted();
                    }
                    // Stages behind an SBE `$group` that pass a document on
                    // for each they take, or drop or multiply them, plan the
                    // same front: the command's own checks are the planner's
                    // 5 (measured 8.2.11 2026-12-16).
                    let projected_after_group = !sorted_after_sbe
                        && !crate::explain::order::is_uncounted()
                        && !doc.contains_key("autocommit")
                        && crate::ts_buckets::bucketed(storage, &ctx.db_name, c).is_none()
                        && projected_after_sbe_group(
                            storage,
                            &ctx.db_name,
                            c,
                            &read_pipeline,
                            hint,
                            collation.as_ref(),
                        )
                        .is_some();
                    if projected_after_group {
                        crate::explain::front_planned_unread(
                            storage,
                            &ctx.db_name,
                            c,
                            &read_pipeline,
                            hint,
                            collation.as_ref(),
                        );
                        plan_checked_unless_express(doc, ctx, checks_before_planning);
                        secantus_core::deadline::pipeline_counted();
                    }
                    let deferred = crate::agg_stream::Deferred {
                        command: doc.clone(),
                    };
                    let id = cursors
                        .register_stream(&ns, Box::new(deferred))
                        .map_err(|e| {
                            CommandError::new(1, "InternalError", format!("cursor registry: {e:?}"))
                        })?;
                    if sorted_after_sbe || projected_after_group {
                        cursors.set_locks_internally(id);
                    }
                    return Ok(doc! {
                        "cursor": { "firstBatch": [], "id": Bson::Int64(id), "ns": ns },
                        "ok": 1.0,
                    });
                }
                let lead = leading_sort(&rest, filter.is_empty());
                // A leading `$setWindowFields` sorts in the query's plan too,
                // so what compares equal comes in that plan's order (measured
                // 8.2.11, 2026-12-31). The stage sorts for itself, so it is
                // handed what that plan's sort took in: mongod's sorter is
                // not stable, and sorting twice moves the ties again.
                let window = window_sort(&rest)
                    .flatten()
                    .filter(crate::explain::order::plain_sort);
                // The query mongod plans for the pipeline's front, as its
                // plan cache keys it: the projection of what the stages
                // read, the skip and limit it takes in.
                let front = crate::explain::pipeline_canonical(c, &read_pipeline);
                // A leading `$sort` counts what mongod's sorter does over
                // what the plan hands it, in that order: which documents a
                // top-k sorter keeps (RM-399), which a spilled run holds
                // (RM-395), and every key a sorter of one saw (RM-468). The
                // read keeps that for it.
                let keep_input = lead.sort.is_some() || window.is_some();
                let mut sort_input: Option<Vec<Vec<u8>>> = None;
                // The projection below the sort the read runs.
                let mut below_sort = None;
                // The read outgrew what is held whole: what was read, and
                // the stream that goes on.
                let mut large = None;
                let mut read_sorts: Option<bool> = None;
                let mut refused = false;
                // The documents read are still to be sorted.
                let mut unsorted = false;
                // A group that reads no field is read from index keys (RM-494).
                let no_fields = crate::explain::pipeline_reads_no_field(
                    storage,
                    &ctx.db_name,
                    c,
                    &read_pipeline,
                    hint,
                    collation.as_ref(),
                );
                let mut read = |sort: Option<&Document>, limit: i64| {
                    let moved = lead.filter.as_ref().filter(|_| sort.is_some());
                    // Read as mongod's plan reads, counting what it examines
                    // (RM-023), when a stream can run the plan.
                    let counted = crate::explain::order::find_counted(
                        storage,
                        &crate::explain::order::Ask {
                            db: &ctx.db_name,
                            coll: c,
                            filter: moved.unwrap_or(&filter),
                            sort,
                            hint,
                            collation: collation.as_ref(),
                            vars: &vars,
                            limit,
                            asked: crate::near::Asked {
                                skip: front.skip,
                                limit: front.limit,
                                sort,
                                projection: front.projection.as_ref(),
                                // A front SBE runs is tried through the
                                // plan cache too (RM-363), its trial bounded
                                // by the front's skip and limit.
                                cached: true,
                                with_stages: sbe_read,
                                distinct: None,
                                sbe: sbe_read,
                                pipeline: true,
                                no_fields,
                            },
                        },
                        front.projection.as_ref(),
                        keep_input && sort.is_some(),
                        // Metadata of the read a stage asks for, and a
                        // time-series collection's buckets, are given to the
                        // documents held whole.
                        !read_pipeline.iter().any(|s| {
                            crate::agg_meta::mentions(s, "recordId")
                                || crate::agg_meta::mentions(s, "indexKey")
                        }) && crate::ts_store::layout_of(storage, &ctx.db_name, c).is_none()
                            && crate::ts_buckets::bucketed(storage, &ctx.db_name, c).is_none(),
                    )?;
                    if let Some(mut counted) = counted {
                        if let Some(stream) = counted.rest.take() {
                            large = Some((stream, counted, sort.is_some()));
                            return Ok(Vec::new());
                        }
                        // A `$sort` on the time field alone and a `$limit`
                        // behind it make `$_internalBoundedSort`, which
                        // reads the buckets up to its bound (96 of 300,
                        // measured 8.2.11, 2026-12-14, beside a `$match` on
                        // measurements): not modelled here, so no count
                        // rather than a read of every bucket.
                        let bounded = limit > 0
                            && sort.is_some_and(|by| {
                                crate::ts_store::layout_of(storage, &ctx.db_name, c).is_some_and(
                                    |l| by.len() == 1 && by.keys().all(|k| *k == l.time),
                                )
                            });
                        if !bounded {
                            crate::opdebug::note_examined(
                                counted.keys_examined,
                                counted.docs_examined,
                                counted.summary,
                            );
                        }
                        unsorted = counted.unsorted;
                        sort_input = counted.sort_input;
                        below_sort = counted.project;
                        read_sorts = Some(counted.sorts);
                        return Ok(counted.docs);
                    }
                    // A time-series sort on the meta field reads the
                    // buckets through their plan, which counts what it
                    // examined (RM-363).
                    if let Some((keys, docs)) = crate::ts_store::meta_sort_counted(
                        storage,
                        &crate::explain::order::Ask {
                            db: &ctx.db_name,
                            coll: c,
                            filter: moved.unwrap_or(&filter),
                            sort,
                            hint,
                            collation: collation.as_ref(),
                            vars: &vars,
                            limit,
                            asked: Default::default(),
                        },
                        // (Where the user's pipeline began with the
                        // `$sort`; the optimizer's hoist has moved its
                        // `$match` ahead.)
                        moved.is_some()
                            || read_pipeline
                                .first()
                                .is_some_and(|s| stage_name(s) == "$sort"),
                    )? {
                        crate::opdebug::note_examined(keys, docs, None);
                    }
                    let sort = sort.filter(|_| window.is_none());
                    crate::explain::order::find(
                        storage,
                        &crate::explain::order::Ask {
                            db: &ctx.db_name,
                            coll: c,
                            filter: moved.unwrap_or(&filter),
                            sort,
                            hint,
                            collation: collation.as_ref(),
                            vars: &vars,
                            limit,
                            asked: crate::near::Asked {
                                skip: front.skip,
                                limit: front.limit,
                                sort,
                                projection: front.projection.as_ref(),
                                cached: true,
                                with_stages: sbe_read,
                                distinct: None,
                                sbe: sbe_read,
                                pipeline: true,
                                no_fields,
                            },
                        },
                    )
                };
                let engine = secantus_core::sbe::enter(sbe_read);
                let bytes = match lead.sort.as_ref().or(window.as_ref()) {
                    // A sort or filter the read refuses is the pipeline's
                    // to report: read as if neither had been moved.
                    // One that failed as its plan was chosen is mongod's answer.
                    Some(sort) => read(Some(sort), lead.limit).or_else(|e| match e {
                        crate::storage::StorageError::Planner { .. } => Err(e),
                        _ => {
                            refused = true;
                            read(None, 0)
                        }
                    }),
                    // A front that limits what an unsorted read hands on
                    // bounds the read, as mongod's plan stops at its LIMIT
                    // (RM-363); the pipeline's own stages still skip and
                    // limit what it returns.
                    None if front.sort.is_none() && front.limit > 0 => {
                        read(None, front.skip.saturating_add(front.limit))
                    }
                    None => read(None, 0),
                }
                .map_err(|e| {
                    crate::util::read_error_on_namespace(
                        e,
                        "aggregate",
                        &format!("{}.{c}", ctx.db_name),
                    )
                })?;
                drop(engine);
                if let Some((stream, mut counted, sorted)) = large {
                    // A window's sort takes in whole documents.
                    if lead.sort.is_none() {
                        counted.project = None;
                    }
                    let mut rest = rest;
                    crate::agg_meta::rewrite_sort_metadata(&mut rest, || {
                        crate::agg_meta::query_sort(c, &read_pipeline)
                    });
                    let db = ctx.db_name.clone();
                    let first_read = crate::explain::order::Ask {
                        db: &db,
                        coll: c,
                        filter: lead.filter.as_ref().filter(|_| sorted).unwrap_or(&filter),
                        sort: lead.sort.as_ref().or(window.as_ref()).filter(|_| sorted),
                        hint,
                        collation: collation.as_ref(),
                        vars: &vars,
                        limit: lead.limit,
                        asked: Default::default(),
                    };
                    let leading = match (sorted, window_sort(&rest)) {
                        // The sort, a window's among them, is the
                        // pipeline's to run, unless an index gave the order.
                        (true, _) => Some((counted.unsorted, sbe_read)),
                        (false, Some(Some(sort))) => Some((
                            crate::explain::order::sorts_in_memory(
                                storage,
                                &crate::explain::order::Ask {
                                    sort: Some(&sort),
                                    limit: 0,
                                    ..first_read
                                },
                            ),
                            sbe_read,
                        )),
                        (false, Some(None)) => Some((true, sbe_read)),
                        (false, None) => None,
                    };
                    return crate::pipe::open(
                        ctx,
                        crate::pipe::Large {
                            command: doc,
                            ns: &ns,
                            asked,
                            read: &first_read,
                            stream,
                            counted,
                            sbe: sbe_read,
                            uses: front_uses(sampled_at_random.is_some(), sbe_read, grouped),
                            stages: &rest,
                            leading,
                            batch_size,
                        },
                    );
                }
                // Read again without its sort, which is still the pipeline's to
                // do, and to refuse.
                if refused {
                    read_sorts = None;
                    unsorted = false;
                }
                // A sort of index keys keeps no documents to hand on: the
                // stage's come sorted, and it is told so.
                let window_sorted = window.is_some() && sort_input.is_none() && !unsorted;
                let bytes = match sort_input.take_if(|_| window.is_some()) {
                    Some(input) => input,
                    None => bytes,
                };
                // A pipeline mongod's query layer runs whole checks as its
                // `find` does, which this read has counted (RM-360).
                if crate::explain::query_layer_takes_whole(
                    storage,
                    &ctx.db_name,
                    c,
                    &read_pipeline,
                    hint,
                    collation.as_ref(),
                ) {
                    // A time-series collection is a view of its buckets:
                    // mongod runs the view's pipeline, which no `find` of
                    // the collection counts (RM-1101).
                    if !storage
                        .get_collection_options(&ctx.db_name, c)
                        .is_ok_and(|o| o.contains_key("timeseries"))
                    {
                        secantus_core::deadline::pipeline_counted();
                    }
                } else if !over_nothing
                    && crate::ts_buckets::bucketed(storage, &ctx.db_name, c).is_none()
                {
                    sorted_after_sbe = sort_after_cursor_stage(
                        storage,
                        &ctx.db_name,
                        c,
                        &read_pipeline,
                        hint,
                        collation.as_ref(),
                    );
                    if sorted_after_sbe.is_none() {
                        projected_after_sbe = projected_after_sbe_group(
                            storage,
                            &ctx.db_name,
                            c,
                            &read_pipeline,
                            hint,
                            collation.as_ref(),
                        );
                    }
                    if sorted_after_sbe.is_none()
                        && projected_after_sbe.is_none()
                        && !crate::explain::order::is_uncounted()
                    {
                        faceted = facet_after_cursor_stage(
                            storage,
                            &ctx.db_name,
                            c,
                            &read_pipeline,
                            hint,
                            collation.as_ref(),
                        );
                        if faceted.is_none() {
                            unioned = union_after_cursor_stage(
                                storage,
                                &ctx.db_name,
                                c,
                                &read_pipeline,
                                hint,
                                collation.as_ref(),
                            );
                        }
                    }
                }
                // The plan the pipeline's first read runs uses its indexes
                // once; a `$lookup`'s or `$unionWith`'s own reads count
                // theirs where they read (RM-966).
                let first_read = crate::explain::order::Ask {
                    db: &ctx.db_name,
                    coll: c,
                    filter: lead
                        .filter
                        .as_ref()
                        .filter(|_| lead.sort.is_some())
                        .unwrap_or(&filter),
                    sort: lead.sort.as_ref(),
                    hint,
                    collation: collation.as_ref(),
                    vars: &vars,
                    limit: lead.limit,
                    asked: Default::default(),
                };
                // The sort in front of a window is its plan's too.
                first_read_ran = crate::explain::order::count_index_use(
                    storage,
                    &crate::explain::order::Ask {
                        sort: first_read.sort.or(window.as_ref()),
                        ..first_read
                    },
                    front_uses(sampled_at_random.is_some(), sbe_read, grouped),
                );
                // Whether the pipeline's leading `$sort` is a blocking sort
                // in mongod's plan, which its budget holds (RM-315): as the
                // plan that was read says, since a trial may have chosen an
                // index that gives the order, whose ties a second sort would
                // move (measured 8.2.11, 2026-12-31).
                let read_sorts = read_sorts
                    .filter(|_| crate::ts_store::layout_of(storage, &ctx.db_name, c).is_none());
                if first_read.sort.is_some() {
                    let input = match sort_input.take() {
                        Some(found) => Some(decode_docs(crate::ts_buckets::as_read(
                            storage,
                            &ctx.db_name,
                            c,
                            found,
                            false,
                        )?)?),
                        // A time-series sort on the meta field sorted the
                        // buckets, which the read did (RM-1043): its order
                        // stands.
                        None if crate::ts_store::layout_of(storage, &ctx.db_name, c)
                            .zip(first_read.sort)
                            .is_some_and(|(l, s)| {
                                crate::ts_store::meta_sort(&l, s).is_some()
                                    && crate::agg_stream::matches_meta_only(
                                        &Bson::Document(
                                            doc! { "$match": first_read.filter.clone() },
                                        ),
                                        l.meta.as_deref(),
                                    )
                            }) =>
                        {
                            Some(decode_docs(bytes.clone())?)
                        }
                        // A sort of index keys, below the FETCH: what it
                        // read stands in its order.
                        None if read_sorts == Some(true) && !unsorted => {
                            Some(decode_docs(bytes.clone())?)
                        }
                        None => None,
                    };
                    // What a projection below the sort leaves of them is
                    // what it holds.
                    let input = match (input, &below_sort) {
                        (Some(docs), Some(below)) => {
                            let (spec, query) = below.as_ref();
                            let project = |d| {
                                secantus_core::projection::apply_projection(d, spec, query.as_ref())
                            };
                            docs.iter().map(project).collect::<Result<_, _>>().ok()
                        }
                        (input, _) => input,
                    };
                    // The documents are in its order, unless its sort is to run.
                    led = Some((unsorted, sbe_read));
                    leading_guard = Some(
                        secantus_core::aggregate::leading_sort(
                            if let Some(sorts) = read_sorts {
                                sorts
                            } else if read_pipeline
                                .first()
                                .is_some_and(|s| stage_name(s) == "$sort")
                            {
                                crate::explain::order::pushed_meta_sort_in_memory(
                                    storage,
                                    &first_read,
                                )
                            } else {
                                crate::explain::order::sorts_in_memory(storage, &first_read)
                            } && storage
                                .collection_exists(first_read.db, first_read.coll)
                                .unwrap_or(true),
                            sbe_read,
                        )
                        .with_input(input),
                    );
                } else if let Some(sort) = window_sort(&rest) {
                    // A leading `$setWindowFields` sorts as a leading `$sort`
                    // would: from an index if one gives the order.
                    let blocking = match &sort {
                        None => true,
                        Some(_) if read_sorts.is_some() => read_sorts == Some(true),
                        Some(sort) => crate::explain::order::sorts_in_memory(
                            storage,
                            &crate::explain::order::Ask {
                                sort: Some(sort),
                                limit: 0,
                                ..first_read
                            },
                        ),
                    };
                    let sorted = window_sorted && read_sorts == Some(true);
                    led = Some((blocking && !sorted, sbe_read));
                    leading_guard = Some(
                        secantus_core::aggregate::leading_sort(blocking, sbe_read)
                            .with_input(sorted.then(Vec::new)),
                    );
                }
                // A cursor left open over that read is killed when one of its
                // indexes is dropped, as a `find` cursor is (mongod 8.2.11:
                // 175 on the `getMore`). Only when the cursor's namespace is
                // the collection the index belongs to: through a view the
                // cursor names the view.
                if c == asked {
                    first_read_of_coll = Some((
                        first_read.filter.clone(),
                        first_read.sort.cloned(),
                        first_read.limit,
                    ));
                }
                // A time-series collection scans bucket by bucket.
                let bytes = crate::ts_buckets::as_read(storage, &ctx.db_name, c, bytes, false)?;
                // Reduce the leading $skip/$limit/$match prefix over raw BSON so
                // only the survivors that reach the first heavier stage are
                // decoded (tasks/rust-perf-findings.md).
                let read_whole = bytes.len();
                let (reduced, remaining) =
                    reduce_raw_prefix(bytes, &rest, &vars, collation.as_ref());
                // Stages behind the plan read it through a cursor stage,
                // which loads buffers of 32 results, then twice as many, and
                // starts the plan executor's yield tracker again at the end
                // of each (`releaseAllAcquiredResources`, r8.2.11): this read
                // took the whole result at once, so with more than one
                // iteration its pings are not split into loads, and its
                // `numYields` is not known past the first buffer (RM-355).
                if !remaining.is_empty()
                    && !sbe_read
                    && read_whole >= CURSOR_STAGE_FIRST_BUFFER
                    && secantus_core::deadline::yield_iterations() > 1
                    && !crate::explain::query_layer_takes_whole(
                        storage,
                        &ctx.db_name,
                        c,
                        &read_pipeline,
                        hint,
                        collation.as_ref(),
                    )
                {
                    secantus_core::deadline::yields_unmodelled();
                }
                // `{$meta: "recordId"}` / `{$meta: "indexKey"}` where mongod
                // answers them: read from fields the documents are given here.
                let mut remaining = remaining;
                let metas = crate::agg_meta::rewrite(&read_pipeline, &mut remaining);
                // `{$meta: "sortKey"}` and the `$geoNear` metadata, from the
                // stage that sets them: the sort key from the `$sort` mongod's
                // query layer runs (RM-523).
                crate::agg_meta::rewrite_sort_metadata(&mut remaining, || {
                    crate::agg_meta::query_sort(c, &read_pipeline)
                });
                let record_ids = if metas.record_id {
                    let refs: Vec<&[u8]> = reduced.iter().map(Vec::as_slice).collect();
                    storage
                        .record_ids_of(&ctx.db_name, c, &refs)
                        .map_err(command_error)?
                } else {
                    None
                };
                let index_keys = if metas.index_key {
                    let full = decode_docs(reduced.clone())?;
                    crate::explain::order::index_keys(storage, &first_read, &full)
                } else {
                    None
                };
                // If the pipeline reaches a `$group` / `$count` through stages
                // that only pass documents along (`$unwind`, `$sort`, ...),
                // decode only the top-level fields those stages read from each
                // survivor, not the whole (often wide) document
                // (tasks/rust-phase6-streaming-agg-scoping.md, 6a). Any shape
                // the collector can't bound falls back to a full decode.
                let group_fields = secantus_core::pipeline_prefix_fields(&remaining);
                if remaining.iter().any(crate::pipe::multiplies)
                    && !(metas.record_id || metas.index_key)
                {
                    raw_input = Some(reduced.clone());
                }
                let mut input = match group_fields {
                    Some(fields) => decode_docs_minimal(reduced, &fields)?,
                    None => decode_docs(reduced)?,
                };
                if metas.record_id || metas.index_key {
                    crate::agg_meta::attach(
                        &mut input,
                        record_ids.as_deref(),
                        index_keys.as_deref(),
                    );
                }
                (ns, input, remaining)
            }
        }
        // Collectionless aggregate (e.g. `{aggregate: 1, pipeline: [{$documents: …}]}`).
        // A `$sort` here writes no sort key (RM-523) and `$documents` gives
        // none, so a rank behind them is refused as on mongod 8.2.11
        // (RM-626); the rewrite marks the documents keyless.
        None => {
            let mut pipeline = pipeline;
            if pipeline.iter().any(crate::agg_meta::reads_sort_key)
                || crate::agg_meta::ranks_with_no_sort_key(&pipeline)
            {
                crate::agg_meta::rewrite_sort_metadata(&mut pipeline, || None);
            }
            (
                format!("{}.$cmd.aggregate", ctx.db_name),
                Vec::new(),
                pipeline,
            )
        }
    };

    // A stage that reads another collection is held to `notablescan` too.
    let _notablescan = crate::notablescan::aggregate(ctx, &ns);
    // The connection's handshake `client` doc, for `$currentOp`'s appName /
    // clientMetadata (read before the borrow of `ctx` below).
    let client_metadata: Option<Document> = ctx
        .conn_auth
        .as_ref()
        .and_then(|a| a.lock().ok())
        .and_then(|g| g.client_metadata.clone());
    let _command = InCommand::enter(&ns);
    // The pipeline's engine markers switch to SBE and back; whatever they
    // leave, the command ends in the classic engine.
    let _engine = secantus_core::sbe::enter(false);
    // Whatever an earlier run on this thread left unread.
    secantus_core::memlimit::take_cursor_read();
    let input_len = input.len();
    // What a `$facet` is fed, for the stages of its pipelines to be run
    // one at a time (see [`FacetShape::ticks`]).
    let facet_input = faceted
        .as_ref()
        .map(|_| secantus_core::aggregate::copied(&input))
        .transpose()?;
    // The stages after a closing `$group` tick by how many groups it
    // passes on, and a `$match`, `$redact` or `$unwind` among them by what
    // it passes on for each (RM-360): the run keeps both.
    let watch = sorted_after_sbe
        .as_ref()
        .and_then(|a| Some((a.after_group?, &a.many, &a.front)))
        .filter(|(after, _, front)| after + front.len() < working_pipeline.len())
        .map(|(after, many, front)| {
            let start = working_pipeline.len() - after;
            // The stages before the blocking one, which stands at
            // `start - 1`: all of them where they were planned, or none.
            let before = planned_places(&working_pipeline[..start - 1], front).unwrap_or_default();
            // Only a stage that runs where it was planned is kept.
            let (totals, stages): (Vec<_>, Vec<_>) = many
                .iter()
                .filter(|(j, planned)| {
                    working_pipeline
                        .get(start + j)
                        .is_some_and(|s| stage_name(s) == planned)
                })
                .partition(|(_, name)| matches!(name.as_str(), "$group" | "$count"));
            let places = |of: Vec<&(usize, String)>| -> Vec<usize> {
                of.iter().map(|(j, _)| start + j).collect()
            };
            let totals = before.into_iter().chain(places(totals)).collect();
            secantus_core::passed::watch(start, places(stages), totals)
        })
        // A `$skip` or `$limit` after a `$group` and its `$project`: how
        // many groups reach the first of them is how many the cursor stage
        // is pulled for (RM-1101).
        .or_else(|| {
            let (stages, written, many) = projected_after_sbe.as_ref()?;
            let stops = stages.iter().any(|t| *t != crate::cursors::TailStage::One);
            let start = working_pipeline.len().checked_sub(*written)?;
            // A `$match`, `$redact` or `$unwind` among them passes on as many
            // as it makes of each group, which sets how many the cursor stage
            // is pulled for; only a stage that runs where it was planned is
            // kept.
            let places: Vec<usize> = many
                .iter()
                .filter(|(j, planned)| {
                    working_pipeline
                        .get(start + j)
                        .is_some_and(|s| stage_name(s) == planned)
                })
                .map(|(j, _)| start + j)
                .collect();
            (stops && places.len() == many.len())
                .then(|| secantus_core::passed::watch(start, places, Vec::new()))
        });
    // Once the stages make too much of their input to hold, they are given it
    // a part at a time.
    let limit = raw_input
        .is_some()
        .then(|| secantus_core::memlimit::limit_made(crate::explain::stream::LARGE));
    let before = crate::foreign_reads::so_far();
    let result = run_segmented(
        input,
        &working_pipeline,
        &ctx.db_name,
        index_stats_base.as_deref().or(coll.as_deref()),
        &vars,
        storage,
        collation.as_ref(),
        doc,
        client_metadata.as_ref(),
    );
    let hit = limit.as_ref().is_some_and(|limit| limit.hit());
    drop(limit);
    if let (Err(_), true, Some(docs)) = (&result, hit, raw_input) {
        crate::foreign_reads::back_to(before);
        return crate::pipe::open_held(
            ctx,
            crate::pipe::Expanded {
                command: doc,
                ns: &ns,
                coll: index_stats_base
                    .as_deref()
                    .or(coll.as_deref())
                    .unwrap_or_default(),
                vars: vars.clone(),
                collation: collation.clone(),
                docs,
                stages: &working_pipeline,
                leading: led,
                batch_size,
            },
        );
    }
    let result = result.map_err(|mut e| {
        // A `$out` / `$merge` refused by a user write block is the
        // executor's error, as on mongod (8.2.11), and so is a measurement
        // that no column holds (8.2.12).
        if matches!(e.code, 364 | 371) && !e.errmsg.starts_with("Executor error") {
            e.errmsg = format!(
                "Executor error during aggregate command on namespace: {ns} :: caused by :: {}",
                e.errmsg
            );
        }
        e
    })?;

    let mut passed = watch.as_ref().and_then(|_| secantus_core::passed::take());
    drop(watch);
    if let Some(a) = sorted_after_sbe
        .as_ref()
        .filter(|a| a.after_group.is_some())
    {
        // A run that kept less than was asked is not counted.
        if passed
            .as_ref()
            .is_none_or(|p| p.each.len() != a.front.len() + a.many.len())
        {
            sorted_after_sbe = None;
        }
    }
    // What each stage before the blocking one passed on, when one of them
    // drops documents or makes several of one; the rest of what was kept is
    // of the stages after it.
    let mut front_passed = Vec::new();
    if let (Some(a), Some(p)) = (sorted_after_sbe.as_ref(), passed.as_mut()) {
        for _ in 0..a.front.len() {
            if let Some((_, each)) = p.each.pop_first() {
                front_passed.push(each.iter().sum::<usize>());
            }
        }
    }
    // The pipeline result is already decoded `Document`s. Send the `firstBatch`
    // straight to the wire as `Bson` and encode only the cursor remainder for the
    // registry — no encode→decode round-trip on the docs the client gets now.
    // The pipeline has read its leading-sort verdict, or never will.
    drop(leading_guard);
    let prefix = format!("Executor error during aggregate command on namespace: {ns}");
    let total = result.len();
    crate::util::check_results(&result, &ns)?;
    let (first_batch, mut cursor_id) =
        split_docs_into_cursor_checked(result, batch_size, &ns, cursors, false, Some(&prefix))?;
    let mut sbe_groups = None;
    let mut loads_pinged = false;
    if sbe_front {
        let carried;
        (sbe_groups, carried, loads_pinged) =
            settle_sbe_yields(&working_pipeline, first_batch.len(), cursor_id, batch_size)?;
        if cursor_id != 0 {
            cursors.update_counts(cursor_id, |c| match carried {
                Some((pings, quiet)) => {
                    c.sbe_pings = Some(pings);
                    c.sbe_quiet = quiet;
                }
                None => c.yields_unmodelled = true,
            });
        }
    }
    // A query-layer sort is reported once for each buffer the cursor stage
    // loaded from it for this batch (RM-326): in the operation's own counts,
    // never in what `explain` says of its stages. A cursor left open loads
    // on at each `getMore` (RM-400).
    let read = secantus_core::memlimit::take_cursor_read()
        .filter(|_| !crate::explain::order::is_uncounted());
    let mut loads = None;
    if let Some(read) = read {
        let wanted = if batch_size < 0 {
            DEFAULT_BATCH_SIZE as usize
        } else {
            batch_size as usize
        };
        // A batch that came up short asked the pipeline for one more.
        let pulls = first_batch.len() + usize::from(first_batch.len() == total && total < wanted);
        let downstream = working_pipeline.get(read.at..).unwrap_or_default();
        if !downstream.is_empty() {
            let mut stage = crate::cursors::CursorLoads {
                sort: read.sort,
                downstream: downstream.to_vec(),
                sizes: read.sizes,
                limited: read.limited,
                reads: read.reads,
                pulled: 0,
                loaded: 1,
            };
            if let Some(more) = stage.pull(pulls).filter(|n| *n > 0) {
                secantus_core::memlimit::add_sort_counts(&stage.sort, more);
            }
            loads = Some(stage);
        }
    }
    // A `$sort` after a `$group` mongod's slot-based engine runs, or after
    // stages that pass on one document for each they take, reads its input
    // through the cursor stage, which takes the global lock
    // for each buffer it loads (32 documents, then twice as many each time,
    // until one comes back short); the `$sort` pulls every document through
    // the cursor stage and one more that finds the end, then passes each on
    // with a `getNext`, and one more finds its end when the batch is not
    // filled -- each `getNext` a tick of the pipeline's interrupt checker
    // (RM-360, measured 8.2.11 2026-11-17). Each classic stage between the
    // cursor stage and the `$sort` is pulled once for each document and once
    // more for the end, as the cursor stage is (measured 2026-11-18:
    // `[{$addFields}, {$sort}]` over 300 documents ticks 703 times).
    let other_loader = over_nothing
        || sorted_after_sbe.is_some()
        || projected_after_sbe.is_some()
        || faceted.is_some()
        || unioned.is_some()
        || sampled_at_random.is_some();
    // Under the query's own limit the first buffer takes it all, whatever
    // the stages behind it make of it (measured 8.2.11, 2027-01-01).
    let first_buffer = match coll.as_deref() {
        Some(c) if crate::explain::pipeline_canonical(c, &read_pipeline).limit > 0 => {
            usize::MAX / 2
        }
        _ => CURSOR_STAGE_FIRST_BUFFER,
    };
    let mut ticks_left = None;
    let mut tail: Option<crate::cursors::TickTail> = None;
    if let Some(AfterCursorStage {
        between,
        limited,
        held,
        passing,
        ..
    }) = sorted_after_sbe
        .clone()
        .filter(|_| !crate::explain::order::is_uncounted())
    {
        // A `$sort` that took in a `$limit` pulls every document it is
        // given, however few it passes on.
        // The stages after a `$group` pull its every group, whatever a
        // `$sort` that took in a `$limit`, or a `$skip` or `$limit` after
        // them, passes on.
        let groups = passed.as_ref().map_or(total, |p| p.reaching);
        // The last `$sort`, `$group` or `$count` after the `$group` drains
        // the stages before it: each is pulled once per document it passes
        // on, which a `$redact`, `$unwind`, `$group` or `$count` makes fewer
        // or more, and once more for the end.
        let (mut sorted, mut held_ticks) = (groups, 0);
        for j in 0..held {
            held_ticks += sorted + 1;
            let many = sorted_after_sbe
                .as_ref()
                .and_then(|a| a.many.iter().position(|(at, _)| *at == j));
            if let Some(k) = many {
                if let Some(each) = passed.as_ref().and_then(|p| p.each.values().nth(k)) {
                    sorted = each.iter().sum();
                }
                // A `$count` is a `$group` and a `$project`, pulled too; the
                // last one's `$project` is among the stages passing on.
                let counts = sorted_after_sbe
                    .as_ref()
                    .is_some_and(|a| a.many[k].1 == "$count");
                if counts && j + 1 < held {
                    held_ticks += sorted + 1;
                }
            }
        }
        tail = sorted_after_sbe
            .as_ref()
            .and_then(|a| Some((a.tail.clone()?, a.kept)))
            .map(|(stages, kept)| crate::cursors::TickTail {
                stages,
                left: kept.map_or(sorted, |k| sorted.min(k)),
                pulled: 0,
                each: passed
                    .iter()
                    .flat_map(|p| p.each.values())
                    .map(|each| (each.clone(), 0))
                    .collect(),
            });
        let total = if limited { input_len } else { total };
        let (mut loaded, mut asked) = (0usize, first_buffer);
        // A transaction's statement holds its global lock to the end: each
        // buffer the cursor stage loads takes it again recursively, which
        // is no grant and so no check (`Locker::_lockBegin`), and its ticket
        // is the transaction's (measured 8.2.11, 2026-12-11).
        while !doc.contains_key("autocommit") {
            crate::lock_manager::let_statement_ticket_go();
            crate::lock_manager::global_read()?;
            loaded = loaded.saturating_add(asked);
            if loaded > total {
                break;
            }
            asked = asked.saturating_mul(2);
        }
        let wanted = if batch_size < 0 {
            DEFAULT_BATCH_SIZE as usize
        } else {
            batch_size as usize
        };
        let found_end = first_batch.len() < wanted;
        // A `$skip` or `$limit` after them ticks as it pulls: the stages
        // under it are asked for more, or fewer, than the batch returns.
        let passed = match tail.as_mut() {
            Some(t) => t.batch(Some(wanted)).0 as usize,
            None => (passing + 1) * (first_batch.len() + usize::from(found_end)),
        };
        secantus_core::deadline::resume_ticks(secantus_core::deadline::FRESH_TICKS);
        // Each stage under the blocking one is pulled once for each document
        // it passes on and once more for the end.
        let pulled = if front_passed.is_empty() {
            (between + 1) * (total + 1)
        } else {
            total + 1 + front_passed.iter().map(|n| n + 1).sum::<usize>()
        };
        secantus_core::deadline::tick_stages((pulled + held_ticks + passed) as u64)?;
        secantus_core::deadline::pipeline_counted();
        ticks_left = Some(secantus_core::deadline::ticks_to_check());
    }
    // A `$group` mongod's slot-based engine runs, with stages after it
    // that pass on one document for each (`$project`, `$addFields`, ...),
    // reads its groups through the cursor stage, which takes the global
    // lock for each buffer it loads (32 groups, then twice as many each
    // time) as the stages after it pull; each of them and the cursor stage
    // is a tick of the pipeline's interrupt checker for each group and once
    // more for the end (RM-1101, measured 8.2.11 2026-12-10:
    // `[{$group}, {$project}]` of 3 groups 5, of 31 groups 5, of 33 6;
    // with an `$addFields` too, 3 groups 5). Counted when the first batch
    // returns every group: outside a transaction a `getMore` loads on,
    // which is not modelled.
    // In a transaction the statement holds its global lock to the end, so
    // the buffers take it again with no grant and no check; the ticks are
    // the same (measured 8.2.11, 2026-12-13: 10, then 5 for a second
    // statement, as the `$group` alone). A cursor left open there is
    // counted too (RM-1101, 2026-12-14): the first batch pulls each of its
    // groups through the cursor stage and the stages behind it and no
    // more, since it never meets the end; each `getMore` goes on from the
    // ticks to the next check, and the one that returns the last group
    // makes one pull more, which finds the end (`getFirstBatch`,
    // `PlanExecutorPipeline::getNext`: 12 then 5 for 101 groups, 12 then 8
    // for 300, 11 then 6 ... 5 for batches of 10, where a check falls in
    // every 128th tick and the cursor's check-in makes the sixth of each
    // `getMore` that leaves it open).
    let in_txn = doc.contains_key("autocommit");
    let mut group_streams = None;
    let mut group_loads = None;
    let mut group_tail = None;
    if let Some((stages, _, _)) = projected_after_sbe
        .filter(|_| !crate::explain::order::is_uncounted())
        // What the stages that make several of a group, or none, passed on
        // is kept by the run; without it their pulls are not known.
        .filter(|(_, _, many)| {
            many.is_empty() || passed.as_ref().is_some_and(|p| p.each.len() == many.len())
        })
    {
        secantus_core::deadline::resume_ticks(secantus_core::deadline::FRESH_TICKS);
        // A `$skip` or `$limit` changes what the stages pull, and when:
        // the groups are pulled through the stages that tick as they go
        // (measured 8.2.11, 2026-12-14).
        let stops = stages.iter().any(|t| *t != crate::cursors::TailStage::One);
        let wanted = if batch_size < 0 {
            DEFAULT_BATCH_SIZE as usize
        } else {
            batch_size as usize
        };
        // The groups the cursor stage holds, which a `$skip` or `$limit`
        // may return fewer of.
        let groups = passed.as_ref().map_or(total, |p| p.reaching);
        let (pulls, ticks) = if stops {
            let mut t = crate::cursors::TickTail {
                stages: stages.clone(),
                left: groups,
                each: passed
                    .iter()
                    .flat_map(|p| p.each.values())
                    .map(|each| (each.clone(), 0))
                    .collect(),
                pulled: 0,
            };
            let (ticks, _) = t.batch(Some(wanted));
            let pulls = t.pulled;
            group_tail = Some(t);
            (pulls, ticks)
        } else {
            let pulls = if cursor_id == 0 {
                total + 1
            } else {
                first_batch.len()
            };
            (pulls, ((stages.len() + 1) * pulls) as u64)
        };
        // Outside a transaction each buffer the stages need takes the global
        // lock (the first batch of a cursor that stays open loads only as
        // many as it pulls, and its `getMore`s load on).
        // The buffers' pings go over the tracker the batch's own left, and
        // are kept for the `getMore`s (a plain tail: nothing that stops the
        // pulls early, which this does not model).
        let pinging = loads_pinged;
        if !in_txn || pinging {
            let mut loads = crate::cursors::GroupLoads::new(groups, first_buffer);
            loads.grants = !in_txn;
            loads.pings = pinging;
            loads.pull(pulls)?;
            if pinging {
                if cursor_id != 0 {
                    let left = secantus_core::deadline::yield_pings();
                    cursors.update_counts(cursor_id, |c| c.sbe_pings = Some(left));
                }
                loads_pinged = false;
            }
            if cursor_id != 0 {
                group_loads = Some(loads);
            }
        }
        secantus_core::deadline::tick_stages(ticks)?;
        secantus_core::deadline::pipeline_counted();
        if cursor_id != 0 {
            ticks_left = Some(secantus_core::deadline::ticks_to_check());
            group_streams = Some(stages.len() + 1);
        }
    }
    // Buffers that had pings to make and were not loaded here: not counted.
    if loads_pinged && cursor_id != 0 {
        secantus_core::deadline::yields_unmodelled();
        cursors.update_counts(cursor_id, |c| c.yields_unmodelled = true);
    }
    // A `$facet` pulls every document through its tee buffer, which loads
    // them from the cursor stage (taking the global lock for each buffer of
    // it) and asks again for more when its consumers have each had them
    // all; its pipelines share the command's interrupt checker, so every
    // `getNext` of every stage is a tick of the one (RM-1101, measured
    // 8.2.11 2026-12-10).
    if let (Some(shape), Some(fed), 0) = (faceted.as_ref(), facet_input, cursor_id) {
        let wanted = if batch_size < 0 {
            DEFAULT_BATCH_SIZE as usize
        } else {
            batch_size as usize
        };
        let found_end = first_batch.len() < wanted;
        let (mut loaded, mut asked) = (0usize, CURSOR_STAGE_FIRST_BUFFER);
        loop {
            crate::lock_manager::let_statement_ticket_go();
            crate::lock_manager::global_read()?;
            loaded += asked;
            if loaded > input_len {
                break;
            }
            asked *= 2;
        }
        // The stages are run here only to count their calls: the facet's
        // own run, which the response comes from, is the one whose sorts
        // the operation reports, so this one's are kept out of its report.
        let ticks = secantus_core::memlimit::rehearsed(|| {
            shape.ticks(
                fed,
                usize::from(found_end),
                &ctx.db_name,
                coll.as_deref(),
                &vars,
                storage,
                collation.as_ref(),
                doc,
            )
        });
        if let Some(ticks) = ticks? {
            secantus_core::deadline::resume_ticks(secantus_core::deadline::FRESH_TICKS);
            secantus_core::deadline::tick_stages(ticks)?;
            secantus_core::deadline::pipeline_counted();
        }
    }
    // A `$unionWith` that returned every document in the first batch: the
    // cursor stage loads the collection's buffers as the stage pulls it
    // (taking the global lock for each); at its end the stage prepares the
    // sub-pipeline, which locks the collection again, plans it and reads it
    // through a cursor stage of its own. The sub-pipeline has an expression
    // context of its own, so its `getNext`s are ticks of a checker of its
    // own (RM-1101, measured 8.2.11 2026-12-10).
    if let (Some(from), 0) = (unioned.as_deref(), cursor_id) {
        let wanted = if batch_size < 0 {
            DEFAULT_BATCH_SIZE as usize
        } else {
            batch_size as usize
        };
        let found_end = usize::from(first_batch.len() < wanted);
        let sub = total.saturating_sub(input_len);
        let loads = |docs: usize| -> Result<(), CommandError> {
            let (mut loaded, mut asked) = (0usize, CURSOR_STAGE_FIRST_BUFFER);
            loop {
                crate::lock_manager::let_statement_ticket_go();
                crate::lock_manager::global_read()?;
                loaded += asked;
                if loaded > docs {
                    return Ok(());
                }
                asked *= 2;
            }
        };
        loads(input_len)?;
        // The sub-pipeline's own lock.
        crate::lock_manager::let_statement_ticket_go();
        crate::lock_manager::global_read()?;
        let _ = from;
        loads(sub)?;
        secantus_core::deadline::resume_ticks(secantus_core::deadline::FRESH_TICKS);
        secantus_core::deadline::tick_stages((input_len + 1 + total + found_end) as u64)?;
        secantus_core::deadline::resume_ticks(secantus_core::deadline::FRESH_TICKS);
        secantus_core::deadline::tick_stages((sub + 1) as u64)?;
        secantus_core::deadline::pipeline_counted();
    }
    // A `$sample` read through the random cursor: the cursor stage loads a
    // buffer (32 documents, then twice as many) from it each time the
    // sample has used the last, taking the global lock; the sample pulls
    // one document for each it returns, and once more finds its end when
    // the batch is not filled, as does each stage after it -- each
    // `getNext` a tick of the pipeline's interrupt checker (RM-1101,
    // measured 8.2.11 2026-12-10). A duplicate the cursor draws is one pull
    // more, which no count here can know.
    if let Some((_, after)) = sampled_at_random.filter(|_| {
        cursor_id == 0 && !crate::explain::order::is_uncounted() && !doc.contains_key("autocommit")
    }) {
        let wanted = if batch_size < 0 {
            DEFAULT_BATCH_SIZE as usize
        } else {
            batch_size as usize
        };
        let found_end = first_batch.len() < wanted;
        let (mut loaded, mut asked) = (0usize, CURSOR_STAGE_FIRST_BUFFER);
        while loaded < total.max(1) {
            crate::lock_manager::let_statement_ticket_go();
            crate::lock_manager::global_read()?;
            loaded += asked;
            asked *= 2;
        }
        secantus_core::deadline::resume_ticks(secantus_core::deadline::FRESH_TICKS);
        secantus_core::deadline::tick_stages(
            (total + (after + 1) * (first_batch.len() + usize::from(found_end))) as u64,
        )?;
        secantus_core::deadline::pipeline_counted();
    }
    // Classic stages behind a `$group` (or its kin) the slot-based engine
    // ran read the groups through the cursor stage: its buffers of 32 documents, then
    // twice as many, each a global lock and an execution admission, whatever
    // the stages are, so long as the first batch took everything (RM-355,
    // measured 8.2.11, 2026-12-16: `[{$group}, {$unwind}]` over 5, 40 and 100
    // groups 3, 4 and 5 admissions). The stages that count their interrupt
    // checks took theirs above; these print none.
    if cursor_id == 0
        && !doc.contains_key("autocommit")
        && !crate::explain::order::is_uncounted()
        && !other_loader
    {
        let tail: Vec<&Bson> = {
            let mut t: Vec<&Bson> = working_pipeline
                .iter()
                .rev()
                .take_while(|s| stage_name(s) != secantus_core::sbe::ENGINE_STAGE)
                .collect();
            t.reverse();
            t
        };
        let one_for_one = |s: &Bson| {
            matches!(
                stage_name(s),
                "$project" | "$unset" | "$addFields" | "$set" | "$replaceRoot" | "$replaceWith"
            ) && !crate::agg_stream::mentions_meta(s)
        };
        let reading =
            |s: &Bson| one_for_one(s) || matches!(stage_name(s), "$unwind" | "$match" | "$redact");
        let small_limit = |s: &Bson| {
            stage_name(s) == "$limit"
                && s.as_document()
                    .and_then(|d| d.values().next())
                    .and_then(crate::util::as_i64)
                    .is_some_and(|n| (0..CURSOR_STAGE_FIRST_BUFFER as i64).contains(&n))
        };
        let groups = if let Some(n) = sbe_groups {
            if tail.iter().all(|s| reading(s)) {
                Some(n + 1)
            } else if tail.iter().all(|s| reading(s) || small_limit(s))
                && tail.iter().any(|s| small_limit(s))
            {
                Some(1)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(pulls) = groups {
            let mut loads =
                crate::cursors::GroupLoads::new(pulls.saturating_sub(1), CURSOR_STAGE_FIRST_BUFFER);
            loads.pull(pulls)?;
        }
    }
    // Every document was read for the first batch: the cursor's `getMore`s
    // name the command that opened it and repeat its plan (RM-400).
    if cursor_id != 0 {
        let has_sort_stage = secantus_core::memlimit::report().has_sort_stage;
        let plan_summary = crate::explain::summary::plan_summary(doc, ctx);
        let counted_checks = secantus_core::deadline::is_pipeline_counted();
        ctx.cursors()?.update_counts(cursor_id, |c| {
            c.origin = Some(doc.clone());
            c.sbe_counted = c.sbe_pings.is_some() && counted_checks;
            c.plan_summary = plan_summary;
            c.has_sort_stage = has_sort_stage;
            c.loads = loads;
            c.ticks = ticks_left;
            c.tick_streams = group_streams
                .unwrap_or_else(|| sorted_after_sbe.as_ref().map_or(1, |a| a.passing + 1));
            c.tail = tail.or(group_tail);
            c.group_loads = group_loads;
        });
        // Its `getMore`s read the documents the cursor stage loaded, and
        // take no lock of their own (RM-360).
        if ticks_left.is_some() {
            ctx.cursors()?.set_locks_internally(cursor_id);
        }
    }
    // `batchSize: 0` asks for the cursor and no documents, and mongod opens
    // one even over nothing -- a missing collection included.
    if batch_size == 0 && cursor_id == 0 {
        cursor_id = crate::find::open_cursor(cursors, &ns, Vec::new(), false)?;
    }
    if over_nothing {
        secantus_core::deadline::pipeline_counted();
        // Its `getMore` locks nothing either.
        if cursor_id != 0 {
            let origin = doc.clone();
            cursors.update_counts(cursor_id, |c| {
                c.origin = Some(origin);
                c.ticks = Some(secantus_core::deadline::FRESH_TICKS);
            });
            cursors.set_locks_internally(cursor_id);
        }
    }
    // A cursor that still holds the executor of the pipeline's first read
    // ends when an index that read uses is dropped (mongod 8.2.11: 175 on
    // the `getMore`); one whose executor was read to the end does not.
    if let (true, Some((filter, sort, limit)), Some(c)) =
        (cursor_id != 0, first_read_of_coll.as_ref(), coll.as_deref())
    {
        let untried = || {
            crate::explain::order::plan_indexes(
                storage,
                &crate::explain::order::Ask {
                    db: &ctx.db_name,
                    coll: c,
                    filter,
                    sort: sort.as_ref(),
                    hint,
                    collation: collation.as_ref(),
                    vars: &vars,
                    limit: *limit,
                    asked: Default::default(),
                },
            )
        };
        let plan_indexes = first_read_ran.unwrap_or_else(untried);
        if !plan_indexes.is_empty()
            && crate::agg_executor::holds_executor(ctx, doc, c, &read_pipeline)
        {
            ctx.cursors()?.set_plan_indexes(cursor_id, plan_indexes);
        }
    }
    Ok(doc! {
        "cursor": {
            "firstBatch": first_batch,
            // Cursor `id` MUST be int64 — the Go driver hard-fails int32 here.
            "id": Bson::Int64(cursor_id),
            "ns": ns,
        },
        "ok": 1.0,
    })
}

/// Whether a stage of `pipeline`, or of a `$facet` of it, reads another
/// collection whatever it is given, or writes one. Without one, a pipeline
/// over a collection that is not there is mongod's EOF plan whole: no cursor
/// stage loads a buffer, no stage ticks, and a `getMore` takes no lock
/// (measured 8.2.11, 2027-01-01: 3 checks and one global lock whatever the
/// stages, or under `batchSize: 0` 4, then 2 and none).
fn reads_or_writes_beside(pipeline: &[Bson]) -> bool {
    pipeline.iter().filter_map(Bson::as_document).any(|stage| {
        stage.iter().any(|(name, spec)| match name.as_str() {
            "$unionWith" | "$out" | "$merge" => true,
            "$facet" => spec.as_document().is_some_and(|facets| {
                facets
                    .values()
                    .filter_map(Bson::as_array)
                    .any(|p| reads_or_writes_beside(p))
            }),
            _ => false,
        })
    })
}

/// Plan `doc`'s front for its planner's interrupt checks, as a `batchSize:
/// 0` aggregate does, except an `_id` point query's express executor, which
/// mongod builds when its first `getNext` asks, in the `getMore` that
/// [`express_get_more_check`] makes it in (measured 8.2.11, 2026-12-11: 4
/// then 5, not 5 then 4).
fn plan_checked_unless_express(doc: &Document, ctx: &CommandContext, before: i64) {
    let summary = crate::explain::summary::plan_summary(doc, ctx);
    if summary
        .as_deref()
        .is_some_and(|s| s.starts_with("EXPRESS_IXSCAN"))
    {
        secantus_core::deadline::count_checks(before - secantus_core::deadline::interrupt_checks());
    }
}

/// The express executor's planning check, made by the first `getMore` of a
/// `batchSize: 0` aggregate over an `_id` point query.
pub(crate) fn express_get_more_check(doc: &Document, ctx: &CommandContext) {
    let before = secantus_core::deadline::interrupt_checks();
    let summary = crate::explain::summary::plan_summary(doc, ctx);
    secantus_core::deadline::count_checks(before - secantus_core::deadline::interrupt_checks());
    if summary.is_some_and(|s| s.starts_with("EXPRESS_IXSCAN")) {
        let _ = secantus_core::deadline::check_for_interrupt();
    }
}

/// What [`settle_sbe_yields`] leaves: the groups the engine's last stage hands
/// the cursor stage behind it, for a cursor left open the tracker's pings and
/// whether its `getMore`s ping nothing, and whether the buffers the cursor
/// stage loads from the groups still have their pings to make (the caller's
/// loads do, over the tracker kept).
type SbeSettled = (Option<usize>, Option<(i32, bool)>, bool);

/// `aggregate` run for its first batch inside another command: a streamed
/// batch, which the reply would carry beside it, put back in the reply.
/// The yield policy's pings of a pipeline whose front mongod runs in its
/// slot-based engine, past those the read made (RM-355; `plan_executor_
/// sbe.cpp`'s executor pings none of its own, the stages do:
/// `checkForInterruptAndYield` at the top of a `ScanStage`'s, an index
/// scan's, a sort's and a `HashAggStage`'s `getNext`). A hash aggregation
/// is called once for each group it returns and once more for its end, by
/// whatever reads it: the next `$group` pushed down, or the cursor stage.
///
/// Counted when the first batch took the whole result and nothing behind
/// the pushed stages stops pulling early (a `$limit`), so each stage was
/// pulled to its end. Anything else, a stage this does not model, or a read
/// that did not ping as the slot-based engine does, leaves the operation's
/// `numYields` unknown: its line prints none.
fn settle_sbe_yields(
    pipeline: &[Bson],
    returned: usize,
    cursor_id: i64,
    batch_size: i64,
) -> Result<SbeSettled, CommandError> {
    use secantus_core::deadline;
    let ran = secantus_core::sbe::take_ran();
    // The groups the engine's last stage hands the cursor stage behind it,
    // whose buffers the caller loads (RM-355).
    let after_engine = pipeline
        .iter()
        .rev()
        .take_while(|s| stage_name(s) != secantus_core::sbe::ENGINE_STAGE)
        .count();
    let groups = ran
        .last()
        .filter(|_| after_engine > 0)
        .filter(|(name, _)| {
            matches!(
                name.as_str(),
                "$group" | "$count" | "$sortByCount" | "$bucket"
            )
        })
        .map(|(_, out)| *out);
    // With no iterations set the period decides and nothing is counted: a
    // cursor left open prints its `numYields` as a read does, the clock's.
    if deadline::yield_iterations() < 0 {
        return Ok((groups, Some((0, false)), false));
    }
    let wanted = if batch_size < 0 {
        DEFAULT_BATCH_SIZE as usize
    } else {
        batch_size as usize
    };
    let drained = cursor_id == 0 && returned < wanted;
    // Stages behind the pushed ones read them through the cursor stage,
    // which loads its buffers of 32 documents, then twice as many, until
    // one is not filled (`DocumentSourceCursor::pullDataFromExecutor`):
    // fewer than 32 results are all read, and the end found, whatever the
    // stages behind them take (a `$limit` among them, measured 8.2.11). The
    // plan executor's tracker starts again at each load (`restoreState`),
    // which this does not model: so, at more than one iteration (at one,
    // every ping yields, restarted or not), no count from 32.
    let behind = pipeline
        .iter()
        .rev()
        .take_while(|s| stage_name(s) != secantus_core::sbe::ENGINE_STAGE)
        .count();
    let results = ran.last().map_or(usize::MAX, |(_, out)| *out);
    // The stages behind take every group, and nothing that stops the pulls
    // early (a `$limit`, a `$skip`, a `$sort`): each buffer the cursor stage
    // loads is pulled to its end.
    let tail: Vec<&Bson> = pipeline
        .iter()
        .rev()
        .take_while(|s| stage_name(s) != secantus_core::sbe::ENGINE_STAGE)
        .collect();
    let plain_tail = tail.iter().all(|s| {
        matches!(
            stage_name(s),
            "$project" | "$unset" | "$addFields" | "$set" | "$replaceRoot" | "$replaceWith"
        )
    });
    let reading_tail = plain_tail
        || tail.iter().all(|s| {
            matches!(stage_name(s), "$unwind" | "$match" | "$redact") || {
                matches!(
                    stage_name(s),
                    "$project" | "$unset" | "$addFields" | "$set" | "$replaceRoot" | "$replaceWith"
                )
            }
        });
    // Stages that drop, make several of a group or stop (`$skip`, `$limit`)
    // pull the cursor stage for as many groups as the run found, which the
    // caller's loads take from the stages themselves
    // (`projected_after_sbe_group`).
    let counted_tail = reading_tail
        || tail.iter().all(|s| {
            matches!(stage_name(s), "$skip" | "$limit")
                || matches!(stage_name(s), "$unwind" | "$match" | "$redact")
                || matches!(
                    stage_name(s),
                    "$project" | "$unset" | "$addFields" | "$set" | "$replaceRoot" | "$replaceWith"
                )
        });
    let limiting = tail.iter().any(|s| stage_name(s) == "$limit");
    // Behind the pushed stages the cursor stage's buffers of 32 groups, then
    // twice as many, are loaded as the stages pull: every load's pings go
    // over the one tracker, which counts on between loads and operations
    // (measured 8.2.11, 2026-12-16: 2g + 2 pings yield as many times
    // whatever the buffers, and 133, 0, 0, 64, 0, 0, 0, 0, 0, 5 over 100
    // groups in batches of ten at one iteration). A tail that stops pulling
    // early is not modelled.
    let loads_again =
        behind > 0 && results >= CURSOR_STAGE_FIRST_BUFFER && !(counted_tail && !limiting);
    // A `$limit` among them may stop the pulls before the last buffer is
    // loaded, and a buffer never loaded pings nothing.
    let loads_some = loads_again && counted_tail;
    // The stages between the engine's markers, which the run noted if it
    // ran them: a `$lookup` among them is run apart and noted by no one.
    let mut inside = false;
    let mut modelled = true;
    for s in pipeline {
        let name = stage_name(s);
        if name == secantus_core::sbe::ENGINE_STAGE {
            inside = s
                .as_document()
                .and_then(|d| d.get(name))
                .is_some_and(|v| *v == Bson::Boolean(true));
        } else if inside
            && !matches!(
                name,
                "$group" | "$count" | "$sortByCount" | "$bucket" | "$project" | "$unset"
            )
        {
            modelled = false;
        }
    }
    // The pings of the stages that ran, each called once for each group it
    // returns and once for its end by whatever reads it; the last of them
    // only as far as the batch read it, and its end only if the batch found
    // it (a cursor left open has not).
    let last_hash = ran.iter().rposition(|(name, _)| {
        matches!(
            name.as_str(),
            "$group" | "$count" | "$sortByCount" | "$bucket"
        )
    });
    let mut pings = modelled.then_some(0usize);
    let mut until_last = 0usize;
    // The pings made before the last stage's own groups.
    let mut before_last = None;
    for (at, (name, out)) in ran.iter().enumerate() {
        pings = match (name.as_str(), pings) {
            ("$group" | "$count" | "$sortByCount" | "$bucket", Some(n)) => {
                if Some(at) != last_hash {
                    until_last = n + out + 1;
                } else {
                    before_last = Some(n);
                }
                Some(n + out + 1)
            }
            // The find layer's own, which pings nowhere.
            ("$project" | "$unset", n) => n,
            _ => None,
        };
    }
    let open = cursor_id != 0;
    let mut carried = None;
    let mut loads_pinged = false;
    // A `$sort` behind the groups (past stages that read them all) takes
    // every group for the first batch, through the cursor stage's buffers as
    // they come, over the one tracker: the plan's pings are all in the
    // command, and the cursor's `getMore`s ping nothing (measured 8.2.11,
    // 2026-12-17: `2g + 2` pings of 20 to 150 groups at 1, 3, 10 and 50
    // iterations, whatever the buffers).
    let sorts_all = behind > 0
        && pipeline
            .iter()
            .any(|s| stage_name(s) == secantus_core::sbe::ENGINE_STAGE)
        && {
            let ordered: Vec<&str> = tail.iter().rev().map(|s| stage_name(s)).collect();
            ordered
                .iter()
                .position(|n| *n == "$sort")
                .is_some_and(|at| {
                    ordered[at + 1..].iter().all(|n| {
                        matches!(
                            *n,
                            "$project"
                                | "$unset"
                                | "$addFields"
                                | "$set"
                                | "$replaceRoot"
                                | "$replaceWith"
                                | "$limit"
                                | "$skip"
                        )
                    }) && ordered[..at].iter().all(|n| {
                        matches!(
                            *n,
                            "$project"
                                | "$unset"
                                | "$addFields"
                                | "$set"
                                | "$replaceRoot"
                                | "$replaceWith"
                                | "$match"
                                | "$redact"
                                | "$unwind"
                        )
                    })
                })
        };
    match pings {
        Some(n) if sorts_all && deadline::is_sbe_front_pinged() => {
            deadline::work_units(n as i64)?;
            if open {
                carried = Some((deadline::yield_pings(), true));
            }
        }
        Some(n) if drained && !loads_again && deadline::is_sbe_front_pinged() => {
            deadline::work_units(n as i64)?;
        }
        // The whole result came in the first batch, and the stages behind
        // the groups may not pull them all: the buffers they load ping as
        // each loads.
        Some(_)
            if drained
                && loads_some
                && before_last.is_some()
                && deadline::is_sbe_front_pinged() =>
        {
            deadline::work_units(before_last.unwrap_or(0) as i64)?;
            loads_pinged = true;
        }
        // A cursor left open: the batch's own groups, and its tracker kept
        // for the `getMore`s that pull the rest (nothing behind the pushed
        // stages loads buffers there yet).
        // Stages behind the pushed ones (a `$project` after the groups)
        // pull them through the cursor stage, whose first buffer of 32
        // takes every group there is and the end: all the pings fall in the
        // command and its `getMore`s ping nothing (measured 8.2.11,
        // 2026-12-16: 22 yields for ten groups of ten documents, then 0).
        Some(n)
            if open
                && behind > 0
                && results < CURSOR_STAGE_FIRST_BUFFER
                && deadline::is_sbe_front_pinged() =>
        {
            deadline::work_units(n as i64)?;
            carried = Some((deadline::yield_pings(), true));
        }
        // More groups than the first buffer holds, the stages behind them
        // plain: the pings before the last stage's groups fall in the
        // command, and the groups' own as each buffer loads (the caller's,
        // over the tracker this keeps).
        Some(_)
            if open
                && behind > 0
                && results >= CURSOR_STAGE_FIRST_BUFFER
                && counted_tail
                && before_last.is_some()
                && deadline::is_sbe_front_pinged() =>
        {
            deadline::work_units(before_last.unwrap_or(0) as i64)?;
            carried = Some((deadline::yield_pings(), true));
            loads_pinged = true;
        }
        Some(n) if open && behind == 0 && deadline::is_sbe_front_pinged() => {
            // A blocking last stage (`$sortByCount`, `$bucket`: the sort
            // behind the groups) takes every group for the first batch,
            // and its `getMore`s ping nothing.
            let blocks = last_hash
                .is_some_and(|at| matches!(ran[at].0.as_str(), "$sortByCount" | "$bucket"));
            if blocks {
                deadline::work_units(n as i64)?;
            } else {
                deadline::work_units((until_last + returned) as i64)?;
            }
            carried = Some((deadline::yield_pings(), blocks));
        }
        _ => deadline::yields_unmodelled(),
    }
    Ok((groups, carried, loads_pinged))
}

pub(crate) fn aggregate_inline(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let mut reply = aggregate(doc, ctx)?;
    if let Some(pending) = ctx.pending_batch.take() {
        let batch: Vec<Bson> = decode_docs(pending.batch)?
            .into_iter()
            .map(Bson::Document)
            .collect();
        if let Ok(cursor) = reply.get_document_mut("cursor") {
            cursor.insert(pending.batch_field, batch);
        }
    }
    Ok(reply)
}

/// Stages handled at the command layer (they read/write storage or need a
/// brute-force scan), rather than by the storage-free `secantus_core` pipeline
/// engine. Everything else flows through `apply_pipeline`.
fn is_storage_backed(name: &str) -> bool {
    matches!(
        name,
        "$lookup"
            | "$graphLookup"
            | "$facet"
            | "$sample"
            | "$collStats"
            | "$indexStats"
            | "$out"
            | "$merge"
            | "$geoNear"
            | "$unionWith"
            | crate::ts_buckets::BUCKETS_STAGE
            | crate::ts_buckets::VIEWS_STAGE
    )
}

/// Where the stages that read no collection may stand, and what each takes
/// (mongod 8.2.11): `{aggregate: 1}` needs a first stage that makes its own
/// documents; `$currentOp` runs only so, against `admin`; `$listLocalSessions`
/// only so; `$listSessions` only over `config.system.sessions`; each is first
/// or not at all, and takes a document of the options it knows.
fn source_stage_problem(
    pipeline: &[Bson],
    db: &str,
    coll: Option<&str>,
) -> Result<(), CommandError> {
    let namespace = |message: String| CommandError::new(73, "InvalidNamespace", message);
    let first = pipeline
        .first()
        .and_then(Bson::as_document)
        .and_then(|stage| stage.keys().next())
        .map(String::as_str);
    if coll.is_none() {
        match first {
            None => {
                return Err(namespace(
                    "{aggregate: 1} is not valid for an empty pipeline.".into(),
                ))
            }
            Some(
                "$currentOp"
                | "$listLocalSessions"
                | "$documents"
                | "$changeStream"
                | "$listCatalog"
                | "$queryStats"
                | "$querySettings"
                | "$listSampledQueries",
            ) => {}
            Some(other) => {
                return Err(namespace(format!(
                    "{{aggregate: 1}} is not valid for '{other}'; a collection is required."
                )))
            }
        }
    }
    for (i, stage) in pipeline.iter().enumerate() {
        let Some((name, spec)) = stage.as_document().and_then(|d| d.iter().next()) else {
            continue;
        };
        if name == "$listSampledQueries" {
            list_sampled_queries_problem(spec, db, coll, i)?;
            continue;
        }
        if name == "$querySettings" {
            if coll.is_some() {
                return Err(namespace(
                    "'$querySettings' can only be run with {aggregate: 1}".into(),
                ));
            }
            if i > 0 {
                return Err(CommandError::new(
                    40602,
                    "Location40602",
                    "$querySettings is only valid as the first stage in a pipeline",
                ));
            }
            continue;
        }
        if name == "$queryStats" {
            // Its argument parsed with the stage (`validate_query_stats`);
            // mongod 8.2.11 then checks the namespace before the position.
            if db != "admin" || coll.is_some() {
                return Err(namespace(
                    "$queryStats must be run against the 'admin' database with {aggregate: 1}"
                        .into(),
                ));
            }
            if i > 0 {
                return Err(CommandError::new(
                    40602,
                    "Location40602",
                    "$queryStats is only valid as the first stage in a pipeline",
                ));
            }
            continue;
        }
        let known: &[&str] = match name.as_str() {
            "$currentOp" => &[
                "allUsers",
                "idleConnections",
                "idleCursors",
                "idleSessions",
                "localOps",
                "truncateOps",
                "targetAllNodes",
            ],
            "$listLocalSessions" | "$listSessions" => &["allUsers", "users", "$_internalPredicate"],
            _ => continue,
        };
        let Bson::Document(options) = spec else {
            return Err(CommandError::new(
                14,
                "TypeMismatch",
                format!(
                    "{name} options must be specified in an object, but found: {}",
                    secantus_core::query::bson_type_name(spec)
                ),
            ));
        };
        match (name.as_str(), coll) {
            ("$currentOp", Some(_)) => {
                return Err(namespace(
                    "$currentOp must be run against the 'admin' database with {aggregate: 1}"
                        .into(),
                ))
            }
            ("$currentOp", None) if db != "admin" => {
                return Err(namespace(
                    "$currentOp must be run against the 'admin' database with {aggregate: 1}"
                        .into(),
                ))
            }
            ("$listLocalSessions", Some(_)) => {
                return Err(namespace(
                    "$listLocalSessions must be run against the database with {aggregate: 1}, \
                     not a collection"
                        .into(),
                ))
            }
            ("$listSessions", _) if (db, coll) != ("config", Some("system.sessions")) => {
                return Err(namespace(
                    "$listSessions may only be run against config.system.sessions".into(),
                ))
            }
            _ => {}
        }
        if i > 0 {
            return Err(CommandError::new(
                40602,
                "Location40602",
                format!("{name} is only valid as the first stage in a pipeline"),
            ));
        }
        for (option, value) in options {
            if !known.contains(&option.as_str()) {
                return Err(CommandError::new(
                    40415,
                    "IDLUnknownField",
                    format!("BSON field '{name}.{option}' is an unknown field."),
                ));
            }
            if name == "$currentOp" && !matches!(value, Bson::Boolean(_)) {
                return Err(CommandError::new(
                    14,
                    "TypeMismatch",
                    format!(
                        "The '{option}' parameter of the $currentOp stage must be a boolean \
                         value, but found: {}",
                        secantus_core::query::bson_type_name(value)
                    ),
                ));
            }
        }
        if name != "$currentOp" {
            check_session_spec(name, options)?;
        }
    }
    Ok(())
}

/// `$listSessions` and `$listLocalSessions` take `{allUsers: bool, users:
/// [{user, db}]}`, one or the other (measured 8.2.12, 2026-12-29). A list of
/// the wrong shape was read as naming nobody.
fn check_session_spec(stage: &str, spec: &Document) -> Result<(), CommandError> {
    let missing = |field: &str| {
        CommandError::new(
            40414,
            "IDLFailedToParse",
            format!("BSON field '{stage}.users.{field}' is missing but a required field"),
        )
    };
    let wrong = |field: &str, value: &Bson, expected: &str| {
        crate::umc::wrong_type(
            &format!("{stage}.{field}"),
            value,
            &format!("type '{expected}'"),
        )
    };
    for (field, value) in spec {
        match (field.as_str(), value) {
            (_, Bson::Null) => {}
            ("allUsers", Bson::Boolean(_)) => {}
            ("allUsers", v) => return Err(wrong(field, v, "bool")),
            ("users", Bson::Array(users)) => {
                for (i, user) in users.iter().enumerate() {
                    if matches!(user, Bson::Null) {
                        continue;
                    }
                    let Bson::Document(user) = user else {
                        return Err(wrong(&format!("users.{i}"), user, "object"));
                    };
                    for (key, value) in user {
                        match (key.as_str(), value) {
                            ("user" | "db", Bson::String(_) | Bson::Null) => {}
                            ("user" | "db", v) => {
                                return Err(wrong(&format!("users.{key}"), v, "string"))
                            }
                            _ => {
                                return Err(CommandError::new(
                                    40415,
                                    "IDLUnknownField",
                                    format!(
                                        "BSON field '{stage}.users.{key}' is an unknown field."
                                    ),
                                ))
                            }
                        }
                    }
                    for required in ["db", "user"] {
                        if user.get_str(required).is_err() {
                            return Err(missing(required));
                        }
                    }
                }
            }
            ("users", v) => return Err(wrong(field, v, "array")),
            (_, Bson::Document(_)) => {}
            (_, v) => return Err(wrong(field, v, "object")),
        }
    }
    let users = spec.get_array("users").map_or(&[][..], Vec::as_slice);
    if spec.get_bool("allUsers") == Ok(true) && !users.is_empty() {
        return Err(CommandError::new(
            12,
            "UnsupportedFormat",
            format!(
                "{stage} may not specify {{allUsers:true}} and {{users:[...]}} at the same time"
            ),
        ));
    }
    users
        .iter()
        .filter_map(Bson::as_document)
        .try_for_each(|u| {
            crate::ddl_checks::check_principal_db(u.get_str("db").unwrap_or_default())
        })
}

/// The sessions the server has seen (id, last use, whose), and the
/// calling user's digest.
type SeenSessions = (Vec<(Vec<u8>, bson::DateTime, Vec<u8>)>, Vec<u8>);

thread_local! {
    /// The sessions the server has seen, for the pipeline this thread runs.
    static SESSIONS: std::cell::RefCell<SeenSessions> =
        const { std::cell::RefCell::new((Vec::new(), Vec::new())) };
}

/// Whose sessions a session stage lists, as mongod 8.2.11 decides (an
/// auth-enabled replica set, measured 2026-10-16): `{}` the caller's own,
/// `{allUsers: true}` everyone's, `{users: [{user, db}, ...]}` those users'.
/// Each session's `uid` is the SHA-256 of the `user@db` that used it, and
/// without authentication every session is the empty user's.
fn session_owner_filter(spec: Option<&Bson>) -> impl Fn(&[u8]) -> bool {
    let spec = spec.and_then(Bson::as_document);
    let all = spec.is_some_and(|s| crate::util::truthy(s.get("allUsers").unwrap_or(&Bson::Null)));
    let named: Option<Vec<Vec<u8>>> = spec.and_then(|s| s.get_array("users").ok()).map(|users| {
        users
            .iter()
            .filter_map(Bson::as_document)
            .filter_map(|u| Some((u.get_str("db").ok()?, u.get_str("user").ok()?)))
            .map(|(db, user)| crate::session::user_digest(&[(db.to_string(), user.to_string())]))
            .collect()
    });
    // An empty list is no list (8.2.11).
    let named = named.filter(|users| !users.is_empty());
    let caller = SESSIONS.with(|sessions| sessions.borrow().1.clone());
    move |uid: &[u8]| {
        all || named.as_ref().map_or(uid == caller.as_slice(), |users| {
            users.iter().any(|u| u.as_slice() == uid)
        })
    }
}

/// What `$listSessions` lists: the records of `config.system.sessions`,
/// which the logical session cache's refresh writes (RM-224), of the users
/// `session_owner_filter` picks. A session used since the last refresh has
/// no record yet and is not listed (mongod 8.2.11, 2026-10-27).
fn recorded_sessions(
    storage: &dyn crate::storage::Storage,
    spec: Option<&Bson>,
) -> Result<Vec<Document>, CommandError> {
    let owned = session_owner_filter(spec);
    let records = storage
        .find("config", "system.sessions", &Document::new(), None, None)
        .map_err(crate::util::command_error)?;
    let mut out = Vec::new();
    for bytes in records {
        let record = crate::bsondoc::from_bytes(&bytes).map_err(|e| {
            CommandError::new(1, "InternalError", format!("config.system.sessions: {e}"))
        })?;
        let uid = match record.get_document("_id").ok().and_then(|id| id.get("uid")) {
            Some(Bson::Binary(b)) => b.bytes.clone(),
            _ => continue,
        };
        if owned(&uid) {
            out.push(record);
        }
    }
    Ok(out)
}

/// What `$listLocalSessions` lists: the sessions commands have come in
/// since the logical session cache last refreshed, as mongod shows one
/// (`{_id: {id, uid}, lastUse}`), of the users `session_owner_filter` picks.
fn known_sessions(spec: Option<&Bson>) -> Vec<Document> {
    let owned = session_owner_filter(spec);
    SESSIONS.with(|sessions| {
        let (seen, _) = &*sessions.borrow();
        seen.iter()
            .filter(|(_, _, uid)| owned(uid))
            .map(|(id, used, uid)| {
                doc! {
                    "_id": {
                        "id": bson::Binary {
                            subtype: bson::spec::BinarySubtype::Uuid,
                            bytes: id.clone(),
                        },
                        "uid": bson::Binary {
                            subtype: bson::spec::BinarySubtype::Generic,
                            bytes: uid.clone(),
                        },
                    },
                    "lastUse": *used,
                }
            })
            .collect()
    })
}

/// Source stages that ignore their input and emit a synthetic row, mirroring
/// `aggregate._stage_current_op` (reused for `$listLocalSessions` /
/// `$listSessions`). They need the command/db/coll context, so they're handled
/// at this layer rather than in the storage-free core engine.
fn is_source_stage(name: &str) -> bool {
    matches!(
        name,
        "$currentOp"
            | "$listLocalSessions"
            | "$listSessions"
            | "$listSampledQueries"
            | "$queryStats"
            | "$querySettings"
    )
}

/// `$listSampledQueries`'s argument and placement, checked as mongod 8.2.11
/// checks them (measured 2026-10-20): `admin` with `{aggregate: 1}`, a
/// document, a string `namespace` naming a valid namespace; any other field
/// is ignored.
fn list_sampled_queries_problem(
    spec: &Bson,
    db: &str,
    coll: Option<&str>,
    at: usize,
) -> Result<(), CommandError> {
    let invalid = |m: &str| CommandError::new(73, "InvalidNamespace", m);
    let Bson::Document(options) = spec else {
        return Err(CommandError::new(
            6876000,
            "Location6876000",
            format!(
                "$listSampledQueries must take a nested object but found: $listSampledQueries: {}",
                crate::argtypes::render_stage_value(spec)
            ),
        ));
    };
    if db != "admin" || coll.is_some() {
        return Err(invalid(
            "$listSampledQueries must be run against the 'admin' database with {aggregate: 1}",
        ));
    }
    match options.get("namespace") {
        None => {}
        Some(Bson::String(ns)) => {
            let valid = ns
                .split_once('.')
                .is_some_and(|(d, c)| !d.is_empty() && !c.is_empty());
            if !valid {
                return Err(invalid("The namespace is invalid"));
            }
        }
        Some(other) => {
            return Err(CommandError::new(
                14,
                "TypeMismatch",
                format!(
                    "BSON field '$listSampledQueries.namespace' is the wrong type '{}', expected \
                     type 'string'",
                    secantus_core::query::bson_type_name(other)
                ),
            ))
        }
    }
    if at > 0 {
        return Err(CommandError::new(
            40602,
            "Location40602",
            "$listSampledQueries is only valid as the first stage in a pipeline",
        ));
    }
    Ok(())
}

/// `$currentOp` / `$listLocalSessions` / `$listSessions` — emit one synthetic
/// "op" document (SecantusDB runs commands synchronously and keeps no per-op
/// registry). Port of `aggregate._stage_current_op`: the `command` field echoes
/// the actual aggregate request (with `$db` / `cursor` defaulted) so callers
/// that introspect it see a faithful row; the `ns` / `host` / `op` fields match
/// the Python stub.
fn apply_source_stage(
    _name: &str,
    db: &str,
    coll: Option<&str>,
    cmd_doc: &Document,
    client_metadata: Option<&Document>,
) -> Vec<Document> {
    let command_doc = if cmd_doc.contains_key("aggregate") {
        let mut c = cmd_doc.clone();
        if !c.contains_key("$db") {
            c.insert("$db", db.to_string());
        }
        if !c.contains_key("cursor") {
            c.insert("cursor", Document::new());
        }
        c
    } else {
        doc! { "aggregate": 1 }
    };
    let ns = format!("{}.{}", db, coll.unwrap_or("$cmd.aggregate"));
    let mut row = doc! {
        "type": "op",
        "host": "secantus",
        "desc": "$currentOp",
        "active": false,
        "currentOpTime": "",
        "command": command_doc,
        "ns": ns,
        "op": "command",
    };
    // Surface the connection's driver handshake metadata the way mongod's
    // `$currentOp` does: the whole `clientMetadata` document plus a top-level
    // `appName` lifted out of `application.name`. mongocxx's "client metadata
    // handshake feature" test connects with `?appName=…`, scans
    // `db.aggregate([{$currentOp: {}}])` for a row whose `appName` matches, and
    // only then checks `clientMetadata.{application,driver,os}` — with neither
    // field present its scan matched nothing and the test failed on a missing
    // op rather than on any of the metadata it meant to verify. Mirrors
    // `aggregate._stage_current_op`.
    if let Some(meta) = client_metadata {
        if let Some(name) = meta
            .get_document("application")
            .ok()
            .and_then(|a| a.get_str("name").ok())
        {
            row.insert("appName", name.to_string());
        }
        row.insert("clientMetadata", meta.clone());
    }
    vec![row]
}

/// The aggregation stages of `mongot`'s text search, which SecantusDB does
/// not have. mongod 8.2.11 with
/// no `mongot` parses the whole pipeline (a later unknown stage is still
/// 40324) and then refuses these as they run with 31082 (SearchNotEnabled),
/// (RM-605).
const ATLAS_STAGES: &[&str] = &["$search", "$searchMeta"];

/// mongod's error when a `pipeline` element is not a BSON document. Code 14
/// (TypeMismatch); libmongoc's `/change_stream/accepts_array` asserts on the
/// wording verbatim. Probed identical on mongod 6.0.16 and 8.3.4.
pub const PIPELINE_ELEMENT_MSG: &str = "Each element of the 'pipeline' array must be an object";

/// mongod's error when a stage *is* a document but isn't a single
/// `{operator: spec}` pair -- both an empty `{}` and a multi-key stage. Note
/// the trailing period, and that it is Location40323, not the generic 14.
pub const STAGE_ARITY_MSG: &str =
    "A pipeline stage specification object must contain exactly one field.";

/// mongod 8.2.11's refusal of the search-index commands without `mongot`
/// (code 31082), which an index of the type `search` still gets.
pub const SEARCH_INDEX_ATLAS_MSG: &str = "Using Atlas Search Database Commands and the \
$listSearchIndexes aggregation stage requires additional configuration. Please connect to Atlas \
or an AtlasCLI local deployment to enable. For more information on how to connect, see \
https://dochub.mongodb.org/core/atlas-cli-deploy-local-reqs.";

/// mongod 8.2.11's refusal of `$search` and `$searchMeta` without `mongot`
/// (code 31082). The missing space after "enable." is mongod's own.
pub const SEARCH_STAGE_ATLAS_MSG: &str = "Using $search and $vectorSearch aggregation stages \
requires additional configuration. Please connect to Atlas or an AtlasCLI local deployment to \
enable.For more information on how to connect, see \
https://dochub.mongodb.org/core/atlas-cli-deploy-local-reqs.";

/// The SearchNotEnabled (31082) refusal of a search-index command or stage.
pub fn search_not_enabled(msg: &str) -> CommandError {
    CommandError::new(31082, "SearchNotEnabled", msg)
}

/// Whether `name` is a recognised aggregation stage (the set the Python
/// `aggregate._STAGES` registry recognises). Keep in sync with that set.
pub(crate) fn recognized_stage(name: &str) -> bool {
    matches!(
        name,
        "$addFields"
            | "$rankFusion"
            | "$score"
            | "$scoreFusion"
            | "$bucket"
            | "$bucketAuto"
            | "$changeStream"
            | "$changeStreamSplitLargeEvent"
            | "$collStats"
            | "$count"
            | "$currentOp"
            | "$densify"
            | "$documents"
            | "$facet"
            | "$fill"
            | "$geoNear"
            | "$graphLookup"
            | "$group"
            | "$indexStats"
            | "$limit"
            | "$listCatalog"
            | "$listLocalSessions"
            | "$listSampledQueries"
            | "$listSessions"
            | "$lookup"
            | "$match"
            | "$merge"
            | "$out"
            | "$planCacheStats"
            | "$project"
            | "$querySettings"
            | "$queryStats"
            | "$redact"
            | "$replaceRoot"
            | "$replaceWith"
            | "$sample"
            | "$set"
            | "$setWindowFields"
            | "$_internalSetWindowFields"
            | INHIBIT_OPTIMIZATION
            | "$skip"
            | "$sort"
            | "$sortByCount"
            | "$unionWith"
            | "$unset"
            | "$unwind"
            | crate::vector_pipeline::STAGE
            | crate::vector_pipeline::LIST_STAGE
    )
}

/// Up-front pipeline stage-name validation (mongod validates at parse time,
/// before any document flows). An Atlas-only stage → SearchNotEnabled (31082) once the rest parses;
/// an unrecognised single-key stage → `Location40324`. Malformed stage shapes
/// (non-document / empty / multi-key) are left to the engine path. Mirrors
/// `aggregate.validate_stage_names`.
/// Parse-time check for a genuinely unknown expression operator inside a
/// `$project` stage — mongod reports `Location31325` ("Invalid $project ::
/// caused by :: Unknown expression $op") where the engine-fallback path would
/// give a generic `2 BadValue`. Mirrors `aggregate._stage_project`'s
/// `UnknownExpressionOperatorError` wrap on the Python server.
///
/// Only values that would route to the expression evaluator are scanned: a
/// single-key document whose key is a projection-only operator (`$slice` /
/// `$elemMatch` / `$meta` — valid inside `$project`, NOT expression operators)
/// is skipped, so it is never mislabeled. `first_unknown_expr_operator`
/// recurses through nested documents/arrays and flags only a truly-unknown
/// `$`-operator — a recognised-but-deferred operator still defers to Python.
/// Reject an operator argument document that omits a required field, at PARSE
/// time and with mongod's stage wrapper.
///
/// mongod validates a stage's expressions before reading any document, and
/// wraps what it finds as `Invalid $addFields :: caused by :: <message>` --
/// also for `$project` and `$set`. The SAME error inside `$group`, `$match`'s
/// `$expr` or `$redact` is reported BARE (measured 8.2.11, 2026-09-07), which
/// is why only these three stages are walked here; the evaluator carries the
/// same check for every other context and produces the bare form.
/// mongod 8.2.11 hands the query layer the first `$project` behind nothing
/// but `$match`es (a `{$skip: 0}` optimized away), and its planner refuses a
/// `{$meta: "sortKey"}` in that projection with no sort, before reading any
/// document and on a missing collection too (RM-634, measured 2026-11-23).
/// A `$project` behind any other stage is not pushed down and reads `[]`.
///
/// The same goes for the sub-pipeline of a `$unionWith`, which takes a
/// `$project` behind it: refused as that pipeline runs (measured 8.2.11,
/// 2026-12-29).
///
/// The `$project` is moved in front of a `$unionWith` too, where it is the
/// command's own.
fn pushed_project_sort_key_problem(ns: &str, pipeline: &[Bson]) -> Option<CommandError> {
    fn refused(pipeline: &[Bson]) -> bool {
        let passes = |s: &&Bson| {
            s.as_document().is_some_and(|d| {
                let skip = d.get("$skip");
                d.contains_key("$match")
                    || d.contains_key("$unionWith")
                    || skip.is_some_and(|n| matches!(n, Bson::Int32(0) | Bson::Int64(0)))
            })
        };
        let first = pipeline.iter().find(|s| !passes(s));
        let project = first.and_then(|s| s.as_document()?.get("$project"));
        project.is_some_and(|spec| crate::agg_meta::mentions(spec, "sortKey"))
    }
    fn refused_in_a_union(pipeline: &[Bson]) -> bool {
        pipeline.iter().enumerate().any(|(at, stage)| {
            let Some(union) = stage.as_document().and_then(|d| d.get("$unionWith")) else {
                return false;
            };
            let sub = union.as_document();
            let sub = sub.and_then(|spec| spec.get_array("pipeline").ok());
            let mut whole = sub.cloned().unwrap_or_default();
            whole.extend_from_slice(&pipeline[at + 1..]);
            refused(&whole) || refused_in_a_union(&whole)
        })
    }
    const PROBLEM: &str = "Failed to determine whether query system can provide a DISTINCT_SCAN \
                           grouping :: caused by :: cannot use sortKey $meta projection without a \
                           sort";
    if refused(pipeline) {
        return Some(CommandError::new(2, "BadValue", PROBLEM));
    }
    refused_in_a_union(pipeline).then(|| {
        let message = format!(
            "Executor error during aggregate command on namespace: {ns} :: caused by :: {PROBLEM}"
        );
        CommandError::new(2, "BadValue", message)
    })
}

/// mongod 8.2.11's query layer, given a `$sort` with a `$meta` key and no
/// `$limit`, computes the key as a field `$computed1` and, when the stages
/// it leaves read only some fields, adds that name (`$computed<n>`, n the
/// key's place in the sort) to the projection it
/// pushes down -- which its `FieldPath` refuses with 16410 (RM-691,
/// measured 2026-11-27: `[{$sort: {a: 1, s: {$meta: "randVal"}}},
/// {$project: {a: 1}}]`, and a `$group` on a field, an `$unset`, an
/// `$unwind` or a `$replaceRoot` behind it). A `$limit` taken with the
/// sort, a projection that itself reads metadata, stages needing the whole
/// document or none of its fields, and a missing collection all answer.
pub(crate) fn pushed_meta_sort_projection_problem(
    coll: &str,
    pipeline: &[Bson],
) -> Option<CommandError> {
    let q = crate::explain::pipeline_canonical(coll, pipeline);
    let sort = q.sort.as_ref()?;
    // The field is named for the key's place in the sort: `$computed0` when
    // the `$meta` key leads it.
    let at = sort.iter().position(|(k, v)| {
        k == crate::agg_meta::UNSET || v.as_document().is_some_and(|d| d.contains_key("$meta"))
    })?;
    if q.limit > 0 {
        return None;
    }
    let reads_meta = q.projection_stage.iter().chain(&q.rest).any(mentions_meta);
    let projected = q.projection.is_some() && !reads_meta;
    projected.then(|| {
        CommandError::new(
            16410,
            "Location16410",
            format!(
                "Consider using $getField or $setField for a field path with '.' or '$'. :: \
                 caused by :: FieldPath field names may not start with '$', given \
                 '$computed{at}'."
            ),
        )
    })
}

/// [`pushed_meta_sort_projection_problem`] of a sub-pipeline over `coll`,
/// which is found as its stage opens it: under the executor's prefix, where
/// `ns` is the command's namespace, and bare in an explain (measured 8.2.11,
/// 2026-12-29).
pub(crate) fn nested_meta_sort_problem(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    stages: &[Bson],
    ns: Option<&str>,
) -> Result<(), CommandError> {
    // The checks of an explained pipeline open nothing.
    if ns.is_some() && crate::explain::checking() {
        return Ok(());
    }
    let (base, whole) = resolve_view(storage, db, coll, stages.to_vec())?;
    if !crate::stats_admin::has_stats(storage, db, &base) {
        return Ok(());
    }
    match pushed_meta_sort_projection_problem(&base, &whole) {
        Some(mut e) => {
            e.errmsg = wrap_pipeline_error(e.errmsg, false, ns);
            Err(e)
        }
        None => Ok(()),
    }
}

/// [`nested_meta_sort_problem`] of the `$unionWith`s of a pipeline, those of
/// its facets among them, as `explain` meets it.
pub(crate) fn union_meta_sort_problem(
    storage: &dyn crate::storage::Storage,
    db: &str,
    pipeline: &[Bson],
) -> Result<(), CommandError> {
    for stage in pipeline.iter().filter_map(Bson::as_document) {
        if let Ok(facets) = stage.get_document("$facet") {
            for inner in facets.values().filter_map(Bson::as_array) {
                union_meta_sort_problem(storage, db, inner)?;
            }
        }
        let (coll, sub): (&str, &[Bson]) = match stage.get("$unionWith") {
            Some(Bson::String(coll)) => (coll, &[]),
            Some(Bson::Document(spec)) => (
                spec.get_str("coll").unwrap_or_default(),
                spec.get_array("pipeline").map_or(&[], Vec::as_slice),
            ),
            _ => continue,
        };
        if !coll.is_empty() {
            nested_meta_sort_problem(storage, db, coll, sub, None)?;
        }
        union_meta_sort_problem(storage, db, sub)?;
    }
    Ok(())
}

/// Whether a `$limit` in `later` takes no more than the `ready` documents
/// ahead of a `$unionWith`, which mongod then never opens: the stages up to
/// it pass one document on for each (measured 8.2.11, 2026-12-29).
fn union_never_reached(ready: usize, later: &[Bson]) -> bool {
    let mut ready = ready as i64;
    for stage in later {
        let count = |name: &str| stage.as_document()?.get(name).and_then(crate::util::as_i64);
        match stage_name(stage) {
            "$limit" => return count("$limit").is_some_and(|n| n > 0 && n <= ready),
            "$skip" => ready -= count("$skip").unwrap_or(i64::MAX).min(ready),
            "$project" | "$addFields" | "$set" | "$unset" | "$replaceRoot" | "$replaceWith" => {}
            _ => return false,
        }
    }
    false
}

/// Whether a stage reads any `$meta` value.
fn mentions_meta(v: &Bson) -> bool {
    match v {
        Bson::Document(d) => d.iter().any(|(k, x)| k == "$meta" || mentions_meta(x)),
        Bson::Array(a) => a.iter().any(mentions_meta),
        _ => false,
    }
}

fn validate_stage_expr_args(pipeline: &[Bson]) -> Result<(), CommandError> {
    const WRAPPED_STAGES: [&str; 3] = ["$addFields", "$project", "$set"];
    for stage in pipeline {
        let Some(d) = stage.as_document() else {
            continue;
        };
        for name in WRAPPED_STAGES {
            let Some(spec) = d.get(name) else { continue };
            if let Err(f) = secantus_core::expressions::validate_expression_args(spec) {
                if let Some((code, message)) = f.as_mongo() {
                    return Err(CommandError::new(
                        code,
                        crate::util::error_code_name(code),
                        format!("Invalid {name} :: caused by :: {message}"),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn validate_project_exprs(pipeline: &[Bson]) -> Result<(), CommandError> {
    const PROJECTION_ONLY_OPS: [&str; 3] = ["$slice", "$elemMatch", "$meta"];
    for stage in pipeline {
        let Some(spec) = stage
            .as_document()
            .and_then(|d| d.get("$project"))
            .and_then(Bson::as_document)
        else {
            continue;
        };
        for (_field, value) in spec.iter() {
            if let Bson::Document(d) = value {
                if d.len() == 1 {
                    let key = d.keys().next().map(String::as_str).unwrap_or_default();
                    if PROJECTION_ONLY_OPS.contains(&key) {
                        continue;
                    }
                }
            }
            // TOP LEVEL only. This used to recurse, which gave 31325 to a
            // nested unknown as well -- mongod answers 168 there, because the
            // projection parser owns only the field's own value and anything
            // deeper belongs to the generic expression parser. Measured 8.2.11,
            // 2026-09-17; `validate_unknown_exprs` picks up the nested case.
            if let Some(op) = secantus_core::expressions::top_level_unknown_expr_operator(value) {
                return Err(CommandError::new(
                    31325,
                    "Location31325",
                    format!("Invalid $project :: caused by :: Unknown expression {op}"),
                ));
            }
        }
    }
    Ok(())
}

/// An unknown expression operator anywhere the PROJECTION parser does not own,
/// reported as mongod's `168` with the envelope that position carries.
///
/// Runs after [`validate_project_exprs`], which takes the top-level value of a
/// `$project` field (its own `31325`). Everything else is the generic
/// expression parser's, and mongod's envelope depends on the stage (probed
/// 8.2.11, 2026-09-17):
///
/// ```text
/// $project / $addFields / $set   Invalid $<stage> :: caused by :: Unrecognized expression '$x'
/// $group / $replaceWith / $expr  Unrecognized expression '$x'        -- no envelope at all
/// ```
///
/// Only `$group`'s `_id` is walked. Its other fields are ACCUMULATOR position,
/// where `$push` / `$topN` / `$count` are valid and are absent from
/// `KNOWN_EXPR_OPS` precisely because they are not expressions -- walking them
/// would reject `{$group: {_id: "$g", p: {$push: "$s"}}}`, the plainest valid
/// pipeline there is. The Python server hit exactly that; see
/// `aggregate._expression_problem`.
pub(crate) fn validate_unknown_exprs(pipeline: &[Bson]) -> Result<(), CommandError> {
    // `$project` is the projection parser's ([`validate_parse`]), where a
    // single-field `{$id: 1}` is a DBRef path, not an operator.
    const WRAPPED: [&str; 2] = ["$addFields", "$set"];
    for stage in pipeline {
        let Some(d) = stage.as_document() else {
            continue;
        };

        for name in WRAPPED {
            let Some(spec) = d.get(name).and_then(Bson::as_document) else {
                continue;
            };
            for (_field, value) in spec.iter() {
                if let Some(op) = secantus_core::expressions::first_unknown_expr_operator(value) {
                    return Err(unknown_expr_error(Some(name), &op));
                }
            }
        }

        // Bare positions: the message goes to the client with no wrapper.
        let bare = [
            d.get("$group")
                .and_then(Bson::as_document)
                .and_then(|g| g.get("_id")),
            d.get("$replaceWith"),
            d.get("$match")
                .and_then(Bson::as_document)
                .and_then(|m| m.get("$expr")),
        ];
        for value in bare.into_iter().flatten() {
            if let Some(op) = secantus_core::expressions::first_unknown_expr_operator(value) {
                return Err(unknown_expr_error(None, &op));
            }
        }
    }
    Ok(())
}

/// mongod's PARSE of every stage's expressions, in pipeline order, before any
/// document is read (`secantus_core::expr_parse`): a projection's and an
/// `$addFields`' own structure, then each expression's. Sub-pipelines in
/// `$lookup`, `$unionWith` and `$facet` are parsed with their stage.
///
/// The envelope follows the stage, as measured on 8.2.11 (2026-10-23):
/// `$project`, `$addFields` and `$set` wrap the message as `Invalid <stage>
/// :: caused by :: ...`; `$replaceWith`, `$replaceRoot`, `$redact`,
/// `$match`'s `$expr`, `$lookup`'s `let` and `$setWindowFields` do not.
pub(crate) fn validate_parse(pipeline: &[Bson]) -> Result<(), CommandError> {
    validate_parse_in(pipeline, None)
}

/// [`validate_parse`] with the variables in scope (the command's `let`, and a
/// `$lookup`'s own inside its sub-pipeline): a filter's `$expr` that names
/// one that is not is refused in its place, as mongod resolves a variable
/// when it parses the expression -- ahead of a bad argument after it, and
/// inside a `$unionWith` pipeline or a `$geoNear` query too (17276, 8.2.11,
/// RM-1054). `None` leaves variables to the caller's own check.
pub(crate) fn validate_parse_in(
    pipeline: &[Bson],
    bound: Option<&[String]>,
) -> Result<(), CommandError> {
    use secantus_core::expr_parse::{self, ProjectionKind};
    for (at, stage) in pipeline.iter().enumerate() {
        let Some(d) = stage.as_document().filter(|d| d.len() == 1) else {
            continue;
        };
        let (name, spec) = d.iter().next().expect("one field");
        if let Err((within, f)) = crate::stage_paths::check(name, spec) {
            // What is wrong with the stage's fields is reported first, below.
            if argtypes::stage_spec_error(std::slice::from_ref(stage)).is_none() {
                return Err(parse_error(within, &f));
            }
        }
        let (wrapped, outcome) = match (name.as_str(), spec) {
            ("$addFields" | "$set", Bson::Document(s)) => (true, expr_parse::add_fields_spec(s)),
            ("$project", Bson::Document(s)) => (
                true,
                expr_parse::projection_spec(s, ProjectionKind::Aggregation),
            ),
            ("$replaceWith" | "$redact", v) => (false, expr_parse::operand(v)),
            ("$replaceRoot", Bson::Document(s)) => {
                (false, s.get("newRoot").map_or(Ok(()), expr_parse::operand))
            }
            ("$match", Bson::Document(filter)) => (false, filter_parse(filter, bound)),
            ("$_secantusScore", Bson::Document(s)) => {
                (false, scored_parse(s.get("score"), bound, None))
            }
            ("$_secantusFuse", Bson::Document(s)) => {
                let names = s.get_array("names").ok();
                (false, scored_parse(s.get("expression"), bound, names))
            }
            // `$text` is refused as the argument is read; the rest of what
            // does not belong there is the stage's own to refuse.
            ("$geoNear", Bson::Document(s))
                if s.get_document("query").is_ok_and(filter_has_text) =>
            {
                (
                    false,
                    s.get_document("query").map_or(Ok(()), |q| {
                        secantus_core::query::inner_filter_parses(q, None)
                    }),
                )
            }
            ("$geoNear", Bson::Document(s)) => (
                false,
                s.get_document("query")
                    .map_or(Ok(()), |q| filter_parse(q, bound)),
            ),
            ("$graphLookup", Bson::Document(s)) => (
                false,
                s.get_document("restrictSearchWithMatch")
                    .map_or(Ok(()), |q| restriction_parse(q, bound)),
            ),
            ("$lookup", Bson::Document(s)) => {
                if let Some(Bson::Document(vars)) = s.get("let") {
                    if let Err(f) = vars.values().try_for_each(expr_parse::operand) {
                        return Err(parse_error(None, &f));
                    }
                }
                if let Some(Bson::Array(inner)) = s.get("pipeline") {
                    // `let` binds inside this stage's own sub-pipeline.
                    let inner_bound = bound.map(|b| {
                        let mut v = b.to_vec();
                        if let Some(Bson::Document(vars)) = s.get("let") {
                            v.extend(vars.keys().cloned());
                        }
                        v
                    });
                    validate_parse_in(inner, inner_bound.as_deref())?;
                }
                continue;
            }
            ("$unionWith", Bson::Document(s)) => {
                if let Some(Bson::Array(inner)) = s.get("pipeline") {
                    validate_parse_in(inner, bound)?;
                }
                continue;
            }
            ("$facet", Bson::Document(s)) => {
                for inner in s.values() {
                    if let Bson::Array(inner) = inner {
                        validate_parse_in(inner, bound)?;
                    }
                }
                continue;
            }
            ("$setWindowFields" | "$_internalSetWindowFields", Bson::Document(s)) => {
                // The spec's own refusals come before any document's -- the
                // `$sort` the stage runs behind reads them first (RM-332).
                let presorted = name == "$_internalSetWindowFields";
                let outcome = window_fields_parse(s).and_then(|()| {
                    let mut whole = Bson::Document(s.clone());
                    crate::agg_meta::sort_by_any_field(&mut whole);
                    match secantus_core::set_window_fields_spec_refusal(&whole, presorted) {
                        Some(f) => Err(f),
                        None => Ok(()),
                    }
                });
                (false, outcome)
            }
            _ => continue,
        };
        if let Err(f) = outcome {
            return Err(parse_error(wrapped.then_some(name.as_str()), &f));
        }
        let problem = match (name.as_str(), spec) {
            ("$match", Bson::Document(filter)) => crate::agg_meta::filter_problem(filter),
            ("$setWindowFields", Bson::Document(s)) => (s.get_document("sortBy").ok())
                .and_then(argtypes::sort_spec_problem)
                .filter(|(code, _)| *code == 31138),
            _ => None,
        };
        if let Some(problem) = problem {
            // A `$sort` in front of it was parsed first.
            let earlier = pipeline[..at]
                .iter()
                .filter_map(|s| s.as_document()?.get_document("$sort").ok())
                .find_map(argtypes::sort_spec_problem);
            let (code, message) = earlier.unwrap_or(problem);
            return Err(CommandError::new(
                code,
                crate::util::error_code_name(code),
                message,
            ));
        }
    }
    Ok(())
}

/// The expression of a `$score`, or of a `$scoreFusion` that combines the
/// scores of the pipelines `names` with one (measured 8.2.11, 2026-12-29).
fn scored_parse(
    expr: Option<&Bson>,
    bound: Option<&[String]>,
    names: Option<&Vec<Bson>>,
) -> Result<(), Fallback> {
    let Some(expr) = expr else { return Ok(()) };
    secantus_core::expr_parse::operand(expr)?;
    let Some(bound) = bound else { return Ok(()) };
    let mut bound = bound.to_vec();
    bound.extend(
        names
            .into_iter()
            .flatten()
            .filter_map(|n| n.as_str().map(str::to_string)),
    );
    match argtypes::expression_problem(expr, &bound) {
        Some((code, message)) => Err(Fallback::mongo(code, message)),
        None => Ok(()),
    }
}

/// A stage's filter, each `$expr` in its place: an operator the query
/// language does not have and a bad argument are parse errors, whether or
/// not there is a document to test them on (RM-911).
///
/// A near operator is refused before its operand is read: a `$match`
/// cannot sort (5626500, 8.2.11, RM-1036).
fn filter_parse(filter: &Document, bound: Option<&[String]>) -> Result<(), Fallback> {
    if let Some((code, message)) = crate::near::misplaced_near(filter) {
        return Err(Fallback::mongo(code, message));
    }
    secantus_core::query::filter_parses(filter, &|v: &Bson| {
        secantus_core::expr_parse::operand(v)?;
        match bound.and_then(|b| argtypes::expression_problem(v, b)) {
            Some((code, msg)) => Err(Fallback::mongo(code, msg)),
            None => Ok(()),
        }
    })
}

/// A `$graphLookup`'s `restrictSearchWithMatch`, parsed with its stage
/// (measured 8.2.11, 2026-12-29).
fn restriction_parse(filter: &Document, bound: Option<&[String]>) -> Result<(), Fallback> {
    let parsed = match crate::near::misplaced_near(filter) {
        Some((code, message)) => Err(Fallback::mongo(code, message)),
        None => secantus_core::query::inner_filter_parses(filter, Some(&|_| Ok(())))
            .and_then(|()| filter_parse(filter, bound)),
    };
    parsed.map_err(|fault| match fault.as_mongo() {
        Some((code, message)) => Fallback::mongo(
            code,
            format!(
                "Failed to parse 'restrictSearchWithMatch' option to $graphLookup :: caused by \
                 :: {message}"
            ),
        ),
        None => fault,
    })
}

/// Every `$expr` in a query filter, through `$and` / `$or` / `$nor`.
pub(crate) fn filter_expr_parse(filter: &Document) -> Result<(), Fallback> {
    for (k, v) in filter {
        match (k.as_str(), v) {
            ("$expr", v) => secantus_core::expr_parse::operand(v)?,
            ("$and" | "$or" | "$nor", Bson::Array(items)) => {
                for item in items {
                    if let Bson::Document(d) = item {
                        filter_expr_parse(d)?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// `$setWindowFields`: `partitionBy` and each window function's argument.
/// A document argument whose first field is not an operator holds named
/// arguments (`$shift`'s `output`, `$topN`'s `n`), and a sort spec among
/// them is not an expression.
fn window_fields_parse(spec: &Document) -> Result<(), Fallback> {
    use secantus_core::expr_parse::operand;
    if let Some(v) = spec.get("partitionBy") {
        operand(v)?;
    }
    if let Some(Bson::Document(sort)) = spec.get("sortBy") {
        let refused = sort
            .keys()
            .find_map(|by| secantus_core::expr_parse::sort_path_error(by));
        refused.map_or(Ok(()), Err)?;
    }
    let Some(Bson::Document(output)) = spec.get("output") else {
        return Ok(());
    };
    for (name, field) in output {
        secantus_core::expr_parse::field_path_error(name).map_or(Ok(()), Err)?;
        let Bson::Document(f) = field else { continue };
        for (k, arg) in f {
            if !k.starts_with('$') {
                continue;
            }
            match arg {
                Bson::Document(named)
                    if named.keys().next().is_some_and(|k| !k.starts_with('$')) =>
                {
                    for (name, v) in named {
                        if name != "sortBy" {
                            operand(v)?;
                        }
                    }
                }
                other => operand(other)?,
            }
        }
    }
    Ok(())
}

/// A parse error as the client sees it, under `stage`'s envelope if any.
pub(crate) fn parse_error(stage: Option<&str>, f: &Fallback) -> CommandError {
    let (code, message) = f.as_mongo().unwrap_or((2, "invalid expression"));
    let message = match stage {
        Some(name) => format!("Invalid {name} :: caused by :: {message}"),
        None => message.to_string(),
    };
    CommandError::new(code, crate::util::error_code_name(code), message)
}

/// mongod's unknown-expression error, with `stage`'s envelope when it has one.
fn unknown_expr_error(stage: Option<&str>, op: &str) -> CommandError {
    let message = format!("Unrecognized expression '{op}'");
    let message = match stage {
        Some(name) => format!("Invalid {name} :: caused by :: {message}"),
        None => message,
    };
    CommandError::new(168, crate::util::error_code_name(168), message)
}

/// Refuse `$where` inside any `$match` stage, at aggregate PARSE time.
///
/// This is an aggregation-CONTEXT rule, not a scripting one: mongod answers
/// code 2 `$where is not allowed in this context` whether or not it has a
/// script engine (measured 8.2.11 both ways, 2026-09-29), so it is a DIFFERENT
/// refusal from the one a plain `find` gets (6108304, see `query.rs`) and must
/// not be folded into it.
///
/// Parse-time on purpose, and it has to run before `lift_leading_match`: once
/// the leading `$match` is lifted into the fetch filter it goes through the
/// query matcher, which answers the query-context refusal instead. A
/// non-leading `$match` already answered code 2, so this closes an asymmetry
/// between the first stage and every other one.
fn validate_no_where_in_match(pipeline: &[Bson]) -> Result<(), CommandError> {
    fn scan(value: &Bson) -> bool {
        match value {
            Bson::Document(d) => d.iter().any(|(k, v)| k == "$where" || scan(v)),
            Bson::Array(a) => a.iter().any(scan),
            _ => false,
        }
    }
    for stage in pipeline {
        if let Some(Bson::Document(spec)) = stage.as_document().and_then(|d| d.get("$match")) {
            if scan(&Bson::Document(spec.clone())) {
                return Err(CommandError::new(
                    2,
                    "BadValue",
                    "$where is not allowed in this context",
                ));
            }
        }
    }
    Ok(())
}
/// The pipeline as mongod's `LiteParsedPipeline` reads it, as the command
/// parses: each stage a one-field document whose name is a stage, `$lookup`'s
/// first read of its spec, and `$queryStats`'s spec. The rest of each
/// stage's spec is parsed as the command runs (`validate_stage_names` and
/// after; measured 8.2.11 with `$sample`, `$unwind`, `$bucket`,
/// `$setWindowFields`, `$densify`, `$fill`, `$querySettings` and the Atlas
/// stages, RM-386).
fn lite_parse_pipeline(pipeline: &[Bson], db: &str) -> Result<(), CommandError> {
    for stage in pipeline {
        let Some(d) = stage.as_document() else {
            return Err(CommandError::new(14, "TypeMismatch", PIPELINE_ELEMENT_MSG));
        };
        if d.len() != 1 {
            return Err(CommandError::new(40323, "Location40323", STAGE_ARITY_MSG));
        }
        let name = stage_name(stage);
        // mongod knows the Atlas stages; it refuses them as they run.
        if ATLAS_STAGES.contains(&name) {
            continue;
        }
        if !recognized_stage(name) && !crate::hybrid::is_prepared_stage(name) {
            return Err(CommandError::new(
                40324,
                "Location40324",
                format!("Unrecognized pipeline stage name: '{name}'"),
            ));
        }
        if name == "$queryStats" {
            validate_query_stats(d.get(name))?;
        }
        if name == "$lookup" {
            lookup_lite_parse(d.get(name), db)?;
        }
        if name == "$unionWith" {
            union_with_lite_parse(d.get(name))?;
        }
        // `$facet`'s lite parse reads its spec's shape first (40169-40171),
        // so a facet element that is not a stage is named, not the bare 14
        // of a pipeline element (RM-647).
        if name == "$facet" {
            facet_pipelines(d.get(name))?;
        }
        // A `$facet`'s, a `$lookup`'s and a `$unionWith`'s pipeline is a
        // `LiteParsedPipeline` of its own, built as its stage is read: an
        // unknown stage there is 40324 as the command parses (RM-603).
        for (_, sub, _) in sub_pipelines(stage) {
            lite_parse_pipeline(sub, db)?;
        }
    }
    Ok(())
}

/// What mongod's `$unionWith` refuses as it first reads its spec: a
/// `pipeline` that is not an array of documents (14). It used to be read
/// only where it was an array, and `pipeline: 1` ran the union with no
/// sub-pipeline (RM-603, measured 8.2.11).
fn union_with_lite_parse(spec: Option<&Bson>) -> Result<(), CommandError> {
    let Some(Bson::Document(spec)) = spec else {
        return Ok(());
    };
    match spec.get("pipeline") {
        None => Ok(()),
        Some(Bson::Array(stages)) if stages.iter().all(|s| matches!(s, Bson::Document(_))) => {
            Ok(())
        }
        Some(Bson::Array(_)) => Err(CommandError::new(14, "TypeMismatch", PIPELINE_ELEMENT_MSG)),
        Some(_) => Err(CommandError::new(
            14,
            "TypeMismatch",
            "A pipeline must be an array of objects",
        )),
    }
}

pub(crate) fn validate_stage_names(pipeline: &[Bson], db: &str) -> Result<(), CommandError> {
    // An Atlas stage parses and is refused as it runs, after the rest of the
    // pipeline has parsed (RM-605).
    let mut atlas: Option<&str> = None;
    for stage in pipeline {
        // Both of these used to `continue`, so a malformed element sailed past
        // validation: `pipeline: [42]` reached execution and surfaced as a bare
        // internal error, and a two-key stage was silently accepted.
        let Some(d) = stage.as_document() else {
            return Err(CommandError::new(14, "TypeMismatch", PIPELINE_ELEMENT_MSG));
        };
        if d.len() != 1 {
            return Err(CommandError::new(40323, "Location40323", STAGE_ARITY_MSG));
        }
        let name = stage_name(stage);
        if ATLAS_STAGES.contains(&name) {
            if name == "$search" && !matches!(d.get(name), Some(Bson::Document(_))) {
                return Err(CommandError::new(
                    10065,
                    "Location10065",
                    "invalid parameter: expected an object ($search)",
                ));
            }
            atlas.get_or_insert(name);
            continue;
        }
        if !recognized_stage(name) && !crate::hybrid::is_prepared_stage(name) {
            return Err(CommandError::new(
                40324,
                "Location40324",
                format!("Unrecognized pipeline stage name: '{name}'"),
            ));
        }
        // Spec-level validation with mongod's own codes. The core engine
        // signals "cannot do this" with a bare `Err(())`, which the adapter
        // reports as a generic `BadValue` (2) -- so a MALFORMED spec was
        // indistinguishable from an unimplemented one, and every case below
        // answered 2 where mongod has a specific code. Validating the spec here,
        // before the engine runs, is the same place `$facet` already does it and
        // avoids widening the engine's error type. All probed against 8.2.11.
        match name {
            "$setWindowFields" | "$_internalSetWindowFields" => {
                validate_set_window_fields(name, d.get(name))?
            }
            "$sample" => validate_sample(d.get(name))?,
            "$unwind" => validate_unwind(d.get(name))?,
            "$bucket" => validate_bucket(d.get(name))?,
            "$densify" => validate_densify(d.get(name))?,
            "$fill" => validate_fill(d.get(name))?,
            "$queryStats" => validate_query_stats(d.get(name))?,
            INHIBIT_OPTIMIZATION => validate_inhibit_optimization(d.get(name))?,
            "$querySettings" => {
                crate::query_settings::validate_stage(d.get(name))?;
            }
            _ => {}
        }
        lookups_lite_parse(std::slice::from_ref(stage), db)?;
        crate::vector_pipeline::problems(std::slice::from_ref(stage))?;
        nested_query_stats_specs(stage)?;
    }
    match atlas {
        Some(_) => Err(search_not_enabled(SEARCH_STAGE_ATLAS_MSG)),
        None => Ok(()),
    }
}

/// What mongod's `$lookup` refuses as it first reads the stage, before any
/// other stage-field check (an unknown field, a missing `as`): `from` that is
/// not a string (9) or names no collection (73), a `pipeline` that is not an
/// array of documents (14), and with no `from` a pipeline that does not make
/// its own documents (9) -- such a `$lookup` reads no collection (RM-413,
/// measured 8.2.11).
fn lookup_lite_parse(spec: Option<&Bson>, db: &str) -> Result<(), CommandError> {
    let Some(Bson::Document(spec)) = spec else {
        return Ok(());
    };
    match spec.get("from") {
        None | Some(Bson::String(_) | Bson::Document(_)) => {}
        Some(other) => {
            return Err(CommandError::new(
                9,
                "FailedToParse",
                format!(
                    "$lookup 'from' field must be a string, but found {}",
                    secantus_core::query::bson_type_name(other)
                ),
            ))
        }
    }
    if matches!(spec.get("from"), Some(Bson::String(s)) if s.is_empty()) {
        return Err(CommandError::new(
            73,
            "InvalidNamespace",
            format!("invalid $lookup namespace: {db}"),
        ));
    }
    let pipeline = match spec.get("pipeline") {
        None => None,
        Some(Bson::Array(stages)) => {
            if !stages.iter().all(|s| matches!(s, Bson::Document(_))) {
                return Err(CommandError::new(14, "TypeMismatch", PIPELINE_ELEMENT_MSG));
            }
            Some(stages)
        }
        Some(_) => {
            return Err(CommandError::new(
                14,
                "TypeMismatch",
                "A pipeline must be an array of objects",
            ))
        }
    };
    if !spec.contains_key("from") {
        let Some(stages) = pipeline else {
            return Err(CommandError::new(
                9,
                "FailedToParse",
                "must specify 'pipeline' when 'from' is empty",
            ));
        };
        if !stages
            .first()
            .is_some_and(|s| stage_name(s) == "$documents")
        {
            return Err(CommandError::new(
                9,
                "FailedToParse",
                "$lookup stage without explicit collection must have a pipeline with \
                 $documents as first stage",
            ));
        }
    }
    Ok(())
}

/// Every `$lookup` in `pipeline` and in the pipelines its stages hold
/// (`$facet`, `$lookup`, `$unionWith`), read as `lookup_lite_parse` reads one.
fn lookups_lite_parse(pipeline: &[Bson], db: &str) -> Result<(), CommandError> {
    for stage in pipeline {
        if stage_name(stage) == "$lookup" {
            lookup_lite_parse(stage.as_document().and_then(|d| d.get("$lookup")), db)?;
        }
        for (_, sub, _) in sub_pipelines(stage) {
            lookups_lite_parse(sub, db)?;
        }
    }
    Ok(())
}

/// The pipelines a stage runs inside it, with the stage's name and whether
/// each reads a collection: `$facet`'s read the stage's own input (`None`,
/// whatever the outer pipeline reads); `$lookup`'s and `$unionWith`'s read
/// `from` / `coll`, or no collection when they name none.
pub(crate) fn sub_pipelines(stage: &Bson) -> Vec<(&str, &[Bson], Option<bool>)> {
    let Some((name, spec)) = stage.as_document().and_then(|d| d.iter().next()) else {
        return Vec::new();
    };
    match (name.as_str(), spec) {
        ("$facet", Bson::Document(facets)) => facets
            .values()
            .filter_map(Bson::as_array)
            .map(|p| ("$facet", p.as_slice(), None))
            .collect(),
        ("$lookup" | "$unionWith", Bson::Document(spec)) => {
            let source = if name == "$lookup" { "from" } else { "coll" };
            let reads = !matches!(spec.get(source), None | Some(Bson::Null));
            spec.get_array("pipeline")
                .map(|p| vec![(name.as_str(), p.as_slice(), Some(reads))])
                .unwrap_or_default()
        }
        _ => Vec::new(),
    }
}

/// A `$queryStats` inside another stage's pipeline is parsed with it, so its
/// argument is checked where that stage stands (mongod 8.2.11).
fn nested_query_stats_specs(stage: &Bson) -> Result<(), CommandError> {
    for (_, stages, _) in sub_pipelines(stage) {
        for inner in stages {
            if let Some(spec) = inner.as_document().and_then(|d| d.get("$queryStats")) {
                validate_query_stats(Some(spec))?;
            }
            nested_query_stats_specs(inner)?;
        }
    }
    Ok(())
}

/// Where a `$queryStats` inside another stage's pipeline is refused, once
/// the whole pipeline has parsed (mongod 8.2.11, measured 2026-11-08): a
/// sub-pipeline that reads a collection, or any outside `admin`, is not
/// `{aggregate: 1}` on `admin` (73); a collectionless one on `admin` meets
/// the nesting stage's own refusal.
fn nested_query_stats_problem(
    pipeline: &[Bson],
    db: &str,
    reads_collection: bool,
) -> Option<CommandError> {
    pipeline.iter().find_map(|stage| {
        sub_pipelines(stage)
            .into_iter()
            .find_map(|(kind, stages, reads)| {
                query_stats_in(stages, kind, db, reads.unwrap_or(reads_collection))
            })
    })
}

/// The refusal of the first `$queryStats` in `stages`, the pipeline `kind`
/// runs over a collection when `reads`, or under them.
pub(crate) fn query_stats_in(
    stages: &[Bson],
    kind: &str,
    db: &str,
    reads: bool,
) -> Option<CommandError> {
    for stage in stages {
        if stage_name(stage) == "$queryStats" {
            if db != "admin" || reads {
                return Some(CommandError::new(
                    73,
                    "InvalidNamespace",
                    "$queryStats must be run against the 'admin' database with {aggregate: 1}",
                ));
            }
            let (code, errmsg) = match kind {
                "$facet" => (
                    40600,
                    "$queryStats is not allowed to be used within a $facet stage",
                ),
                "$lookup" => (
                    51047,
                    "$queryStats is not allowed within a $lookup's sub-pipeline",
                ),
                _ => (
                    31441,
                    "$queryStats is not allowed within a $unionWith's sub-pipeline",
                ),
            };
            return Some(CommandError::new(code, format!("Location{code}"), errmsg));
        }
        if let Some(problem) = nested_query_stats_problem(std::slice::from_ref(stage), db, reads) {
            return Some(problem);
        }
    }
    None
}

/// `$queryStats`'s argument, parsed as mongod 8.2.11's IDL parses it
/// (measured 2026-11-08): a document whose fields are read in order, each
/// checked as it is read -- `transformIdentifiers` a document of `algorithm`
/// (`"hmac-sha-256"` or `"none"`) and `hmacKey` (sensitive binData of 32
/// bytes or more) -- then the required `algorithm`, then the pairing of the
/// two. A null field is an absent one. Where the stage may stand is
/// `source_stage_problem`'s, checked after every stage has parsed.
fn validate_query_stats(spec: Option<&Bson>) -> Result<(), CommandError> {
    let Some(spec) = spec else { return Ok(()) };
    let Bson::Document(spec) = spec else {
        return Err(CommandError::new(
            9,
            "FailedToParse",
            format!(
                "$queryStats value must be an object. Found: {}",
                secantus_core::query::bson_type_name(spec)
            ),
        ));
    };
    let wrong_type = |path: &str, value: &Bson, expected: &str| {
        CommandError::new(
            14,
            "TypeMismatch",
            format!(
                "BSON field '{path}' is the wrong type '{}', expected type '{expected}'",
                secantus_core::query::bson_type_name(value)
            ),
        )
    };
    let unknown = |path: &str| {
        CommandError::new(
            40415,
            "IDLUnknownField",
            format!("BSON field '{path}' is an unknown field."),
        )
    };
    for (field, value) in spec {
        if field != "transformIdentifiers" {
            return Err(unknown(&format!("$queryStats.{field}")));
        }
        let transform = match value {
            Bson::Null => continue,
            Bson::Document(d) => d,
            other => {
                return Err(wrong_type(
                    "$queryStats.transformIdentifiers",
                    other,
                    "object",
                ))
            }
        };
        let mut algorithm: Option<&str> = None;
        let mut key = false;
        for (field, value) in transform {
            let path = format!("$queryStats.transformIdentifiers.{field}");
            match (field.as_str(), value) {
                (_, Bson::Null) if field == "algorithm" || field == "hmacKey" => {}
                ("algorithm", Bson::String(name)) => {
                    if name != "hmac-sha-256" && name != "none" {
                        return Err(CommandError::new(
                            2,
                            "BadValue",
                            format!(
                                "Enumeration value '{name}' for field '{path}' is not a valid \
                                 value."
                            ),
                        ));
                    }
                    algorithm = Some(name);
                }
                ("algorithm", other) => return Err(wrong_type(&path, other, "string")),
                ("hmacKey", Bson::Binary(b)) => {
                    if b.subtype != bson::spec::BinarySubtype::Sensitive {
                        return Err(CommandError::new(
                            14,
                            "TypeMismatch",
                            format!(
                                "BSON field '{path}' is the wrong binData type '{}', expected \
                                 type 'sensitive'",
                                crate::session::binary_subtype_name(b.subtype)
                            ),
                        ));
                    }
                    if b.bytes.len() < 32 {
                        return Err(CommandError::new(
                            2,
                            "BadValue",
                            format!(
                                "hmacKey must be greater than or equal to 32 bytes, found \
                                 length: {}",
                                b.bytes.len()
                            ),
                        ));
                    }
                    key = true;
                }
                ("hmacKey", other) => return Err(wrong_type(&path, other, "binData")),
                _ => return Err(unknown(&path)),
            }
        }
        match algorithm {
            None => {
                return Err(CommandError::new(
                    40414,
                    "IDLFailedToParse",
                    "BSON field '$queryStats.transformIdentifiers.algorithm' is missing but a \
                     required field",
                ))
            }
            Some("none") => {
                return Err(CommandError::new(
                    9,
                    "FailedToParse",
                    "Algorithm specified but found no valid algorithm",
                ))
            }
            Some(_) if !key => {
                return Err(CommandError::new(
                    9,
                    "FailedToParse",
                    "The 'hmacKey' parameter of the $queryStats stage must be specified when \
                     applying the hmac-sha-256 algorithm",
                ))
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// `$sample`'s `size` as mongod reads it; `None` for what is not a number.
pub(crate) fn sample_size(size: &Bson) -> Option<i64> {
    secantus_core::hashed::whole_number(size)
}

/// `$sample`'s `size`: a number, and a positive one.
fn validate_sample(spec: Option<&Bson>) -> Result<(), CommandError> {
    let Some(spec) = spec.and_then(Bson::as_document) else {
        return Ok(());
    };
    let Some(size) = spec.get("size") else {
        return Ok(());
    };
    // mongod reads it with `safeNumberLong` and wants more than zero: 0,
    // 0.5 and NaN are refused, 1.5 is 1, a decimal is a number (measured
    // 8.2.11, 2026-12-21).
    let Some(n) = sample_size(size) else {
        return Err(CommandError::new(
            28746,
            "Location28746",
            "size argument to $sample must be a number",
        ));
    };
    if n <= 0 {
        return Err(CommandError::new(
            28747,
            "Location28747",
            "size argument to $sample must be a positive integer",
        ));
    }
    Ok(())
}

pub(crate) use secantus_core::aggregate::INHIBIT_OPTIMIZATION;

/// `$_internalInhibitOptimization` takes an empty object: anything but an
/// object is a `TypeMismatch` (14), an object with a field a
/// `FailedToParse` (9) (`createFromBson`, measured 8.2.11).
fn validate_inhibit_optimization(spec: Option<&Bson>) -> Result<(), CommandError> {
    match spec {
        Some(Bson::Document(d)) if d.is_empty() => Ok(()),
        Some(Bson::Document(d)) => Err(CommandError::new(
            9,
            "FailedToParse",
            format!(
                "{INHIBIT_OPTIMIZATION} must take an empty object but found: {}",
                secantus_core::update::render_shell(&Bson::Document(d.clone()))
            ),
        )),
        other => Err(CommandError::new(
            14,
            "TypeMismatch",
            format!(
                "{INHIBIT_OPTIMIZATION} must take a nested object but found: \
                 {INHIBIT_OPTIMIZATION}: {}",
                secantus_core::update::render_shell(other.unwrap_or(&Bson::Null))
            ),
        )),
    }
}

/// `$unwind`'s string form must be a field PATH, i.e. `$`-prefixed.
fn validate_unwind(spec: Option<&Bson>) -> Result<(), CommandError> {
    if let Some((code, message)) = spec.and_then(crate::argtypes::unwind_problem) {
        return Err(CommandError::new(code, format!("Location{code}"), message));
    }
    let (path, index) = match spec {
        Some(Bson::String(p)) => (p.as_str(), None),
        Some(Bson::Document(d)) => match d.get_str("path") {
            Ok(p) => (p, d.get_str("includeArrayIndex").ok()),
            Err(_) => return Ok(()),
        },
        _ => return Ok(()),
    };
    // An empty path is "no path specified", which mongod reports before it
    // objects to the missing `$` prefix (probed 8.2.11).
    if path.is_empty() {
        return Err(CommandError::new(
            28812,
            "Location28812",
            "no path specified to $unwind stage",
        ));
    }
    let Some(field) = path.strip_prefix('$') else {
        return Err(CommandError::new(
            28818,
            "Location28818",
            format!("path option to $unwind stage should be prefixed with a '$': {path}"),
        ));
    };
    if path.contains('\0') {
        return Err(CommandError::new(
            16419,
            "Location16419",
            "field path must not contain embedded null characters",
        ));
    }
    // Both are a `FieldPath`: no name in them is empty or begins with a `$`,
    // so a variable is no path either (measured 8.2.11, 2026-12-29).
    match [Some(field), index]
        .into_iter()
        .flatten()
        .find_map(secantus_core::expr_parse::field_path_error)
    {
        Some(secantus_core::fallback::Fallback::Mongo { code, message, .. }) => {
            Err(CommandError::new(code, format!("Location{code}"), message))
        }
        _ => Ok(()),
    }
}

/// `$bucket` needs at least two boundaries to define one bucket.
fn validate_bucket(spec: Option<&Bson>) -> Result<(), CommandError> {
    let Some(spec) = spec.and_then(Bson::as_document) else {
        return Ok(());
    };
    if let Some(Bson::Array(b)) = spec.get("boundaries") {
        if b.len() < 2 {
            return Err(CommandError::new(
                40192,
                "Location40192",
                format!(
                    "The $bucket 'boundaries' field must have at least 2 values, \
                     but found {} value(s).",
                    b.len()
                ),
            ));
        }
    }
    Ok(())
}

/// `$densify`'s `range`: a strictly positive `step`; a `unit` that is one of
/// mongod's time units, with a whole `step`; and `bounds` that are two
/// ascending numbers without a unit or two ascending dates with one
/// (measured 8.2.11, 2026-12-20).
fn validate_densify(spec: Option<&Bson>) -> Result<(), CommandError> {
    let Some(range) = spec
        .and_then(Bson::as_document)
        .and_then(|d| d.get("range"))
        .and_then(Bson::as_document)
    else {
        return Ok(());
    };
    let unit = match range.get("unit") {
        None | Some(Bson::Null) => None,
        Some(Bson::String(u)) => {
            const UNITS: &[&str] = &[
                "year",
                "quarter",
                "month",
                "week",
                "day",
                "hour",
                "minute",
                "second",
                "millisecond",
            ];
            if !UNITS.contains(&u.as_str()) {
                return Err(CommandError::new(
                    9,
                    "FailedToParse",
                    format!("unknown time unit value: {u}"),
                ));
            }
            Some(u.as_str())
        }
        Some(other) => {
            return Err(CommandError::new(
                14,
                "TypeMismatch",
                format!(
                    "BSON field '$densify.range.unit' is the wrong type '{}', expected type \
                     'string'",
                    secantus_core::query::bson_type_name(other)
                ),
            ));
        }
    };
    let step = match range.get("step") {
        Some(Bson::Int32(v)) => f64::from(*v),
        Some(Bson::Int64(v)) => *v as f64,
        Some(Bson::Double(v)) => *v,
        Some(Bson::Decimal128(v)) => v.to_string().parse().unwrap_or(f64::NAN),
        Some(_) => f64::NAN,
        None => return Ok(()),
    };
    // NaN spelled out rather than written as `!(step > 0.0)`: that form relies
    // on NaN comparing false, which clippy rejects as a negated comparison on a
    // partially-ordered type. A non-numeric `step` lands here as NaN above.
    if step.is_nan() || step <= 0.0 {
        return Err(CommandError::new(
            5733401,
            "Location5733401",
            "The step parameter in a range statement must be a strictly positive numeric value",
        ));
    }
    if unit.is_some() && step.fract() != 0.0 {
        return Err(CommandError::new(
            6586400,
            "Location6586400",
            "The step parameter in a range statement must be a whole number when densifying a \
             date range",
        ));
    }
    if let Some(Bson::Array(bounds)) = range.get("bounds") {
        let ascending = CommandError::new(
            5733402,
            "Location5733402",
            "A bounding array must be an ascending array of either two dates or two numbers",
        );
        let number = |b: &Bson| match b {
            Bson::Int32(v) => Some(f64::from(*v)),
            Bson::Int64(v) => Some(*v as f64),
            Bson::Double(v) => Some(*v),
            Bson::Decimal128(v) => v.to_string().parse().ok(),
            _ => None,
        };
        match bounds.as_slice() {
            [Bson::DateTime(lo), Bson::DateTime(hi)] => {
                if lo > hi {
                    return Err(ascending);
                }
                if unit.is_none() {
                    return Err(CommandError::new(
                        5733410,
                        "Location5733410",
                        "A bounding array of dates must specify a unit",
                    ));
                }
            }
            [lo, hi] => match (number(lo), number(hi)) {
                (Some(lo), Some(hi)) if lo <= hi => {
                    if unit.is_some() {
                        return Err(CommandError::new(
                            5733409,
                            "Location5733409",
                            "Numeric bounds may not have unit parameter",
                        ));
                    }
                }
                _ => return Err(ascending),
            },
            _ => {}
        }
    }
    Ok(())
}

/// `$fill`'s per-field `method`, when given, is `locf` or `linear`.
fn validate_fill(spec: Option<&Bson>) -> Result<(), CommandError> {
    let Some(output) = spec
        .and_then(Bson::as_document)
        .and_then(|d| d.get("output"))
        .and_then(Bson::as_document)
    else {
        return Ok(());
    };
    for (_field, field_spec) in output.iter() {
        let Some(fs) = field_spec.as_document() else {
            continue;
        };
        if let Some(m) = fs.get("method") {
            let ok = matches!(m.as_str(), Some("locf") | Some("linear"));
            if !ok {
                return Err(CommandError::new(
                    6050202,
                    "Location6050202",
                    "Method must be either locf or linear",
                ));
            }
        }
    }
    Ok(())
}

/// `$setWindowFields`'s own fields. Anything else is REJECTED rather than
/// ignored: an unknown top-level key used to be accepted silently, so a caller
/// who misspelled `partitionBy` -- or put `range` at the top level, where it
/// looks plausible but belongs inside a window -- got a wrong answer instead of
/// an error. Codes and messages probed against mongod 8.2.11. Mirrors the
/// Python server's `_SET_WINDOW_FIELDS_KNOWN`.
const SET_WINDOW_FIELDS_KNOWN: &[&str] = &["partitionBy", "sortBy", "output"];

fn validate_set_window_fields(stage: &str, spec: Option<&Bson>) -> Result<(), CommandError> {
    let Some(spec) = spec.and_then(Bson::as_document) else {
        return Ok(()); // shape errors are the engine's to report
    };
    // The IDL types each field as it reads it, so a wrong type and an
    // unknown field are reported in document order (RM-604).
    for (field, value) in spec {
        if let Some((code, msg)) =
            crate::argtypes::window_stage_field_type_problem("$setWindowFields", field, value)
        {
            let msg = msg.replacen("$setWindowFields", stage, 1);
            return Err(CommandError::new(code, "TypeMismatch", msg));
        }
        if !field.starts_with('$') && !SET_WINDOW_FIELDS_KNOWN.contains(&field.as_str()) {
            return Err(CommandError::new(
                40415,
                "IDLUnknownField",
                format!("BSON field '{stage}.{field}' is an unknown field."),
            ));
        }
    }
    // A null `output` is an absent one.
    if matches!(spec.get("output"), None | Some(Bson::Null)) {
        return Err(CommandError::new(
            40414,
            "IDLFailedToParse",
            format!("BSON field '{stage}.output' is missing but a required field"),
        ));
    }
    Ok(())
}

/// The stage operator name (the single key of a stage document), or `""`.
pub(crate) fn stage_name(stage: &Bson) -> &str {
    stage
        .as_document()
        .and_then(|d| d.keys().next())
        .map(String::as_str)
        .unwrap_or("")
}

/// Run a pipeline that may interleave storage-free stages (handled in one shot by
/// `secantus_core::apply_pipeline`) with storage-backed stages (`$lookup` etc.,
/// handled here). Consecutive storage-free stages are buffered and flushed
/// through the core engine; each storage-backed stage is applied in between. This
/// is the Rust analogue of `commands.py`'s `_aggregate`, where every stage —
/// storage-free or not — dispatches through the same `apply_pipeline`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_segmented(
    input: Vec<Document>,
    pipeline: &[Bson],
    db: &str,
    coll: Option<&str>,
    vars: &Vars,
    storage: &dyn crate::storage::Storage,
    collation: Option<&Collation>,
    cmd_doc: &Document,
    client_metadata: Option<&Document>,
) -> Result<Vec<Document>, CommandError> {
    run_segmented_ahead(
        input,
        pipeline,
        &[],
        db,
        coll,
        vars,
        storage,
        collation,
        cmd_doc,
        client_metadata,
    )
}

thread_local! {
    /// Set by [`unwound_next`].
    static UNWOUND_NEXT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The caller's next [`run_segmented`] ends with a `$lookup` whose matches
/// the stage behind it, an `$unwind`, takes apart.
pub(crate) fn unwound_next() {
    UNWOUND_NEXT.with(|n| n.set(true));
}

/// [`run_segmented`], for stages whose documents go on to the stages
/// `later`, which decide what is kept of each.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_segmented_ahead(
    input: Vec<Document>,
    pipeline: &[Bson],
    later: &[Bson],
    db: &str,
    coll: Option<&str>,
    vars: &Vars,
    storage: &dyn crate::storage::Storage,
    collation: Option<&Collation>,
    cmd_doc: &Document,
    client_metadata: Option<&Document>,
) -> Result<Vec<Document>, CommandError> {
    // mongod names the COMMAND's namespace in an execution-time aggregate
    // error, wherever the failing stage runs: `<db>.$cmd.aggregate` after a
    // `$documents`, the outer collection inside a `$lookup` / `$unionWith`
    // (RM-656, 8.2.11).
    let ns = COMMAND_NS
        .with(|n| n.borrow().clone())
        .unwrap_or_else(|| format!("{db}.{}", coll.unwrap_or("")));
    let unwound_next = UNWOUND_NEXT.with(|n| n.replace(false));
    let _constant_vars = secantus_core::expr_rewrite::constant_vars(vars);
    // The target of the stage that writes is made ready first, as mongod does.
    let place = crate::agg_write::Place {
        db,
        coll,
        vars,
        storage,
        collation,
        bypass: bool_field(cmd_doc, "bypassDocumentValidation", false),
    };
    let mut writer = match pipeline.last() {
        Some(last) => crate::agg_write::Writer::of(last, place)?,
        None => None,
    };
    let mut docs = input;
    // The storage of each document in `docs`, when the run of stages that
    // made them kept it (a `$unionWith` hands it on).
    let mut carried: Option<Vec<secantus_core::docstore::Stored>> = None;
    let _keep = pipeline
        .iter()
        .any(|s| stage_name(s) == "$unionWith")
        .then(secantus_core::aggregate::keep_left_stores);
    let mut buffer: Vec<Bson> = Vec::new();
    // Whether the stage now at is one the slot-based engine runs, as the
    // markers [`secantus_core::sbe::mark`] put in the pipeline say, or the
    // caller that took them out.
    let mut in_sbe = secantus_core::sbe::active();
    // The stages a `$lookup` ran as it went.
    let mut ran = 0usize;
    for (at, stage) in pipeline.iter().enumerate() {
        let name = stage_name(stage);
        if name == secantus_core::sbe::ENGINE_STAGE {
            in_sbe = matches!(
                stage
                    .as_document()
                    .and_then(|d| d.get(secantus_core::sbe::ENGINE_STAGE)),
                Some(Bson::Boolean(true))
            );
        }
        if ran > 0 {
            ran -= 1;
        } else if name == "$documents" {
            // `$documents: [<expr>, …]` is a source stage: it ignores its input
            // and emits the (evaluated) array as the new document stream. mongod
            // only allows it first in a collectionless aggregate; run any buffered
            // stages first so ordering errors still surface in order.
            if !buffer.is_empty() {
                let _ = core_run(docs, &buffer, vars, collation, Some(&ns))?;
                buffer.clear();
            }
            let spec = stage.as_document().and_then(|d| d.get(name));
            // The checks and their errors are `documents_stage`'s; the
            // documents themselves come from the stages mongod desugars
            // `$documents` into, run with what follows, so each is counted
            // as the storage its expression object built, not as read BSON
            // (`totalBytesSorted`, and the memory budget, RM-686, 8.2.11).
            documents_stage(spec, vars, coll, at)?;
            docs = vec![Document::new()];
            carried = None;
            if let Some(spec) = spec {
                buffer.push(Bson::Document(
                    bson::doc! {"$addFields": {"_tempDocumentsField": spec.clone()}},
                ));
                buffer.push(Bson::Document(
                    bson::doc! {"$unwind": "$_tempDocumentsField"},
                ));
                buffer.push(Bson::Document(
                    bson::doc! {"$replaceRoot": {"newRoot": "$_tempDocumentsField"}},
                ));
            }
        } else if name == crate::list_catalog::STAGE {
            if !buffer.is_empty() {
                let _ = core_run(docs, &buffer, vars, collation, Some(&ns))?;
                buffer.clear();
            }
            docs = crate::list_catalog::entries(storage, db, coll)?;
            carried = None;
        } else if is_source_stage(name) {
            // Source stages (e.g. `$currentOp` / `$listLocalSessions`) ignore the
            // input and emit a synthetic row. Run (and discard) any buffered
            // stages first so a malformed earlier stage still errors in order,
            // matching Python; the source stage replaces the docs regardless.
            if !buffer.is_empty() {
                let _ = core_run(docs, &buffer, vars, collation, Some(&ns))?;
                buffer.clear();
            }
            carried = None;
            docs = if name == "$querySettings" {
                // Every query setting (RM-219).
                crate::query_settings::stage_rows(
                    storage,
                    stage.as_document().and_then(|d| d.get(name)),
                )?
            } else if name == "$listSampledQueries" {
                // The queries `configureQueryAnalyzer` sampled. This server
                // has no query analyzer (the command is 59 here), so it has
                // sampled none: the list is empty, as mongod's is on a set
                // that never configured one (RM-215).
                Vec::new()
            } else if name == "$queryStats" {
                // The query stats store's entries (RM-215): none until
                // `internalQueryStatsRateLimit` is set off its default, 0.
                crate::query_stats::stage_rows(stage.as_document().and_then(|d| d.get(name)))?
            } else if name == "$currentOp" {
                // The registry's operations, and its idle cursors when asked
                // (RM-216); the synthetic row only off-server.
                let spec = stage.as_document().and_then(|d| d.get_document(name).ok());
                let option = |option: &str, default: bool| {
                    spec.and_then(|spec| spec.get_bool(option).ok())
                        .unwrap_or(default)
                };
                crate::ops::current_op_rows(
                    option("allUsers", false),
                    option("idleConnections", false),
                    option("idleCursors", false),
                    option("idleSessions", true),
                    Some(storage),
                )
                .unwrap_or_else(|| apply_source_stage(name, db, coll, cmd_doc, client_metadata))
            } else if name == "$listSessions" {
                recorded_sessions(storage, stage.as_document().and_then(|d| d.get(name)))?
            } else {
                known_sessions(stage.as_document().and_then(|d| d.get(name)))
            };
        } else if is_storage_backed(name) {
            if !buffer.is_empty() {
                // The stages from this one on run after the buffered ones.
                let after = [&pipeline[at..], later].concat();
                let _after = secantus_core::aggregate::downstream(&after);
                secantus_core::aggregate::carry_stores(carried.take());
                docs = core_run(docs, &buffer, vars, collation, Some(&ns))?;
                carried = secantus_core::aggregate::take_left_stores();
                buffer.clear();
            }
            if name == "$unionWith"
                && !crate::explain::checking()
                && union_never_reached(docs.len(), &pipeline[at + 1..])
            {
                continue;
            }
            if let Some(mut writer) = matches!(name, "$out" | "$merge")
                .then(|| writer.take())
                .flatten()
            {
                writer.add(docs)?;
                writer.finish()?;
                return Ok(Vec::new());
            }
            let spec = stage.as_document().and_then(|d| d.get(name)).cloned();
            // A `$facet`'s sub-pipelines run behind the stages ahead of it
            // (RM-1080).
            let _ahead =
                (name == "$facet").then(|| secantus_core::aggregate::facet_ahead(&pipeline[..at]));
            let before = docs.len();
            // A `$sort` or a window behind a `$lookup` the slot-based engine
            // ran counts each joined document as it was built.
            let counted_as_built = name == "$lookup"
                && in_sbe
                && pipeline[at + 1..].iter().any(|s| {
                    matches!(
                        stage_name(s),
                        "$sort" | "$setWindowFields" | "$_internalSetWindowFields"
                    )
                });
            // The stages that can take some of a `$lookup`'s documents
            // before it has made the rest.
            let behind = pipeline[at + 1..]
                .iter()
                .take_while(|s| {
                    stage_name(s) == secantus_core::sbe::ENGINE_STAGE
                        || secantus_core::aggregate::is_per_document(s)
                })
                .count();
            let can_go = name == "$lookup"
                && behind > 0
                && (!counted_as_built || secantus_core::process_memory::limited());
            let _held = (name == "$lookup").then(|| {
                let unwound = crate::pipe::unwound_join(pipeline, at).is_some()
                    || at + 1 == pipeline.len() && unwound_next;
                let held =
                    !unwound && !(in_sbe && passes_by_hash(storage, db, spec.as_ref(), collation));
                secantus_core::memlimit::joins_held(held)
            });
            let mut onward = Onward {
                run: can_go.then(|| {
                    let stages = &pipeline[at + 1..=at + behind];
                    let later = [&pipeline[at + 1 + behind..], later].concat();
                    let ns = &ns;
                    let engine = secantus_core::sbe::active();
                    Box::new(move |docs, last: bool| {
                        let _after = secantus_core::aggregate::downstream(&later);
                        // The rest are joined in the engine the stage is of.
                        let _engine = (!last).then(|| secantus_core::sbe::enter(engine));
                        core_run(docs, stages, vars, collation, Some(ns))
                    }) as OnwardRun<'_>
                }),
                went: false,
                opens: false,
                opened: None,
            };
            secantus_core::aggregate::set_left_stores(None);
            docs = apply_storage_stage(
                name,
                spec.as_ref(),
                docs,
                db,
                coll,
                vars,
                storage,
                collation,
                &mut onward,
            )
            .map_err(|e| match name {
                "$lookup" | "$graphLookup" | "$unionWith" => joined_error(e, &ns),
                _ => e,
            })?;
            if onward.went {
                ran = behind;
                carried = None;
                continue;
            }
            // A `$unionWith` passes the documents ahead of it on as they
            // are and adds those its pipeline made, each as stored.
            let added = secantus_core::aggregate::take_left_stores();
            carried = match (name, carried.take(), added) {
                ("$unionWith", Some(mut ahead), Some(made))
                    if ahead.len() == before && ahead.len() + made.len() == docs.len() =>
                {
                    ahead.extend(made);
                    Some(ahead)
                }
                // A `$lookup` the slot-based engine ran hands the classic
                // stages after it each document as SBE built it (a `makeObj`
                // of the record and the joined array), which a `$sort` or a
                // window then counts: not as BSON read (RM-827).
                ("$lookup", _, _) if counted_as_built => {
                    // The scan under it projects what the pipeline reads
                    // and the joins' local fields, so only those are in the
                    // record SBE builds the document over.
                    let after: Vec<Bson> = pipeline[at + 1..]
                        .iter()
                        .chain(later)
                        .filter(|s| stage_name(s) != secantus_core::sbe::ENGINE_STAGE)
                        .cloned()
                        .collect();
                    let mut kept = secantus_core::downstream_fields(&after);
                    if let Some(kept) = kept.as_mut() {
                        for st in pipeline[..=at]
                            .iter()
                            .filter(|s| stage_name(s) == "$lookup")
                        {
                            if let Some(local) = st
                                .as_document()
                                .and_then(|d| d.get_document("$lookup").ok())
                                .and_then(|l| l.get_str("localField").ok())
                            {
                                kept.insert(local.split('.').next().unwrap_or(local).to_string());
                            }
                        }
                    }
                    Some(
                        docs.iter()
                            .map(|d| {
                                let d: Document = d
                                    .iter()
                                    .filter(|(k, _)| kept.as_ref().is_none_or(|f| f.contains(*k)))
                                    .map(|(k, v)| (k.clone(), v.clone()))
                                    .collect();
                                let backed = d
                                    .keys()
                                    .map(|k| (k.clone(), secantus_core::docstore::Backed::Whole))
                                    .collect();
                                secantus_core::docstore::sbe_built_over(&d, &backed)
                            })
                            .collect(),
                    )
                }
                _ => None,
            };
        } else {
            buffer.push(stage.clone());
        }
    }
    if !buffer.is_empty() {
        let _after = secantus_core::aggregate::downstream(later);
        secantus_core::aggregate::carry_stores(carried.take());
        docs = core_run(docs, &buffer, vars, collation, Some(&ns))?;
    }
    Ok(docs)
}

/// `$documents: [<expr>, …]` — evaluate each array element (against an empty
/// root) into a document. The array itself may be an expression (e.g. a `$$var`)
/// that resolves to an array of documents.
fn documents_stage(
    spec: Option<&Bson>,
    vars: &Vars,
    coll: Option<&str>,
    at: usize,
) -> Result<Vec<Document>, CommandError> {
    let spec = spec.ok_or_else(|| bad_value("$documents requires an array"))?;
    // An EMPTY document spec is rejected while the stage is desugared into a
    // projection, so it answers 51270 even against a collection; every other
    // argument gets the namespace error below (probed 8.2.11), under the
    // stage's "Invalid $documents" parse envelope (RM-651).
    if matches!(spec, Bson::Document(d) if d.is_empty()) {
        return Err(CommandError::new(
            51270,
            "Location51270",
            "Invalid $documents :: caused by :: Invalid empty sub-projection: _tempDocumentsField",
        ));
    }
    // A `$documents` that is not its pipeline's first stage is refused for
    // its position before the namespace is looked at: 40602 under a
    // `$lookup` / `$unionWith` that reads a collection (RM-651, 8.2.11).
    if at > 0 {
        return Err(CommandError::new(
            40602,
            "Location40602",
            "$documents is only valid as the first stage in a pipeline",
        ));
    }
    // The NAMESPACE check comes before the argument is looked at at all:
    // `$documents` is only legal in a collection-less aggregate. This ran
    // happily against a collection and reported an argument error instead.
    if coll.is_some_and(|c| !c.is_empty()) {
        return Err(CommandError::new(
            73,
            "InvalidNamespace",
            "'$documents' can only be run with {aggregate: 1}",
        ));
    }
    let empty = Document::new();
    // An expression that fails is reported with its own error. mongod
    // optimizes the stage's argument as it builds the pipeline, so the error
    // carries the optimizer's wrapper; a top-level constant is refused that
    // way by `stage_fold_error` before a document is read, and one reaching
    // here (a sub-pipeline's, reading a `let` variable) is optimized per
    // outer document, under the executor prefix of the running command
    // (RM-654, probed 8.2.11).
    let value = secantus_core::expressions::evaluate(&empty, spec, vars).map_err(|f| {
        let Some((code, msg)) = f.as_mongo() else {
            return bad_value("$documents expression not supported");
        };
        let ns = COMMAND_NS.with(|n| n.borrow().clone());
        CommandError::new(
            code,
            crate::util::error_code_name(code),
            wrap_pipeline_error(
                format!("Failed to optimize pipeline :: caused by :: {msg}"),
                false,
                ns.as_deref(),
            ),
        )
    })?;
    let arr = match value {
        Bson::Array(a) => a,
        // mongod desugars `$documents` into a `$queue` the executor fills, so
        // a value that is not an array fails at RUN time, under the executor
        // prefix of the command running it -- `<db>.$cmd.aggregate`, or the
        // outer collection's namespace inside a `$lookup` / `$unionWith`
        // (RM-531, probed 8.2.11 for numbers, strings, null, booleans,
        // documents, `$$ROOT` and `$$NOW`). This answered 2 BadValue.
        _ => {
            let ns = COMMAND_NS.with(|n| n.borrow().clone());
            return Err(CommandError::new(
                5858203,
                crate::util::error_code_name(5858203),
                wrap_pipeline_error("an array is expected".to_string(), false, ns.as_deref()),
            ));
        }
    };
    let mut out = Vec::with_capacity(arr.len());
    for elem in arr {
        match elem {
            Bson::Document(d) => out.push(d),
            // mongod unwinds the array into `_tempDocumentsField` and makes
            // each element the root, so an element that is not a document
            // fails at RUN time with `$replaceRoot`'s 40228, under the
            // executor prefix of the command running it (RM-653, 8.2.11).
            other => {
                let rendered = secantus_core::aggregate::render_value_compact(&other);
                let type_name = secantus_core::query::bson_type_name(&other);
                let input = secantus_core::aggregate::render_value_compact(&Bson::Document(
                    bson::doc! {"_tempDocumentsField": other},
                ));
                let ns = COMMAND_NS.with(|n| n.borrow().clone());
                return Err(CommandError::new(
                    40228,
                    crate::util::error_code_name(40228),
                    wrap_pipeline_error(
                        format!(
                            "elements within the array passed to $documents must evaluate to \
                             an object, but resulting value was: {rendered}. Type of resulting \
                             value: '{type_name}'. Input document: {input}"
                        ),
                        false,
                        ns.as_deref(),
                    ),
                ));
            }
        }
    }
    Ok(out)
}

/// Run a run of storage-free stages through the core engine, mapping the engine's
/// `Fallback` to the `BadValue` the client sees for unsupported constructs.
/// `collation` applies to `$match` string comparison + `$sort` order.
fn core_run(
    docs: Vec<Document>,
    stages: &[Bson],
    vars: &Vars,
    collation: Option<&Collation>,
    ns: Option<&str>,
) -> Result<Vec<Document>, CommandError> {
    // Several stages can fail at RUNTIME with an error mongod names but the
    // engine can only signal as `Fallback` — the input documents are kept for
    // the naming re-check below, which consumes them. `$redact` was the first;
    // `$densify` / `$bucket` / `$switch` were measured divergent on 2026-08-31
    // (the Rust server answered a generic `2 BadValue` for all of them).
    // The gate is deliberately narrow: `saved` is cloned on the SUCCESS path
    // too, and `$project` / `$addFields` / `$set` are ubiquitous, so gating on
    // the stage name alone would copy every input document for most
    // aggregations. `may_name_runtime_error` scans the pipeline SPEC for the
    // shapes that can actually fail this way.
    let nameable = secantus_core::aggregate::may_name_runtime_error(stages);
    let saved = nameable
        .then(|| secantus_core::aggregate::copied(&docs))
        .transpose()?;
    secantus_core::aggregate::apply_pipeline(docs, stages, vars, collation).map_err(|fault| {
        // Looked for again only where the input was kept for it.
        let stages = if saved.is_some() { stages } else { &[] };
        stage_fault(
            &fault,
            || saved.unwrap_or_default(),
            stages,
            vars,
            collation,
            ns,
        )
    })
}

/// An engine's `fault` as mongod words it. One the engine did not name is
/// looked for again by running `stages` over `docs`.
pub(crate) fn stage_fault(
    fault: &secantus_core::fallback::Fallback,
    docs: impl FnOnce() -> Vec<Document>,
    stages: &[Bson],
    vars: &Vars,
    collation: Option<&Collation>,
    ns: Option<&str>,
) -> CommandError {
    // The engine can now name the error itself, which is the common case for
    // a bad ARGUMENT (`{$round: ["$n", 1.5]}`, `{$range: [0, 5, 0]}`,
    // `{$ln: 0}`, ...). Those used to land in the generic "not supported"
    // reply below, which told the client the server could not do `$round`
    // when in fact `$round` is fine and 1.5 is not a precision.
    if let Some((code, errmsg)) = fault.as_mongo() {
        // A PARSE error is sent bare here. The projection-style stages get
        // `Invalid $<stage> :: caused by ::` from `validate_stage_expr_args`
        // before execution, so anything reaching this point is inside
        // `$group` / `$expr` / `$redact`, where mongod adds no wrapper.
        let errmsg = if fault.is_bare() {
            errmsg.to_string()
        } else {
            wrap_pipeline_error(errmsg.to_string(), fault.folded(), ns)
        };
        return CommandError::new(code, crate::util::error_code_name(code), errmsg);
    }
    if !stages.is_empty() {
        if let Some((code, errmsg, folded)) =
            secantus_core::aggregate::runtime_error(&docs(), stages, vars, collation)
        {
            // Which of mongod's two prefixes depends on WHEN it failed. A
            // constant expression is folded at optimization time and says
            // so; a document-dependent one fails per document under the
            // executor prefix. This server had no wrapper at all.
            let errmsg = wrap_pipeline_error(errmsg, folded, ns);
            return CommandError::new(code, crate::util::error_code_name(code), errmsg);
        }
    }
    CommandError::new(
        2,
        "BadValue",
        "aggregation pipeline uses a stage or operator not supported by the Rust server",
    )
}

/// What mongod refuses in the pipelines a stage holds, as it parses that
/// stage and so before it runs anything (measured 8.2.11, 2026-10-13 and
/// 2026-11-14). A sub-pipeline's own stages are parsed first, so whatever
/// they refuse comes first; then a `$lookup` or `$unionWith` refuses a
/// writing stage in its pipeline (51047 / 31441), and a `$facet`, once its
/// spec has the right shape and every facet has parsed, refuses the first
/// stage of each facet in turn that may not run inside one (40600,
/// `facet_pipeline_problem`). These
/// RAN: a `$facet` wrote to the target, and ran a `$documents` (RM-530).
fn nested_stage_problem(pipeline: &[Bson]) -> Option<CommandError> {
    fn writer(stages: &[Bson]) -> Option<&str> {
        stages
            .iter()
            .map(stage_name)
            .find(|name| matches!(*name, "$out" | "$merge"))
    }
    for stage in pipeline {
        let Some((name, spec)) = stage.as_document().and_then(|d| d.iter().next()) else {
            continue;
        };
        match (name.as_str(), spec) {
            ("$facet", _) => {
                let facets = match facet_pipelines(Some(spec)) {
                    Ok(facets) => facets,
                    Err(e) => return Some(e),
                };
                // Every facet is parsed before any is checked: `{a: [<a
                // $documents in a $unionWith>], b: [{$facet: {}}]}` is b's 40169.
                let parsed = facets
                    .iter()
                    .find_map(|(_, stages)| nested_stage_problem(stages));
                if parsed.is_some() {
                    return parsed;
                }
                let checked = facets
                    .iter()
                    .find_map(|(_, stages)| facet_pipeline_problem(stages));
                if checked.is_some() {
                    return checked;
                }
            }
            ("$lookup" | "$unionWith", Bson::Document(spec)) => {
                let Ok(stages) = spec.get_array("pipeline") else {
                    continue;
                };
                if let Some(problem) = nested_stage_problem(stages) {
                    return Some(problem);
                }
                let search = stages
                    .iter()
                    .find(|s| name == "$lookup" && searches_in_lookup(s))
                    .map(stage_name);
                if let Some(found) = search.or_else(|| writer(stages)) {
                    let (code, errmsg) = if name == "$lookup" {
                        (
                            51047,
                            format!("{found} is not allowed within a $lookup's sub-pipeline"),
                        )
                    } else {
                        (
                            31441,
                            format!("{found} is not allowed within a $unionWith's sub-pipeline"),
                        )
                    };
                    return Some(CommandError::new(code, format!("Location{code}"), errmsg));
                }
            }
            _ => {}
        }
    }
    None
}

/// A `$facet` spec's pipelines, in order, once the whole spec has the shape
/// mongod reads before it parses any of them: a non-empty object (40169),
/// each value an array (40170) of objects (40171, which names the element).
pub(crate) fn facet_pipelines(spec: Option<&Bson>) -> Result<Vec<(&str, &[Bson])>, CommandError> {
    let s = spec
        .and_then(Bson::as_document)
        .filter(|d| !d.is_empty())
        .ok_or_else(|| {
            // mongod ECHOES the offending spec, which the message omitted.
            let rendered = spec.map(argtypes::render_stage_value).unwrap_or_default();
            CommandError::new(
                40169,
                "Location40169",
                format!(
                    "the $facet specification must be a non-empty object, \
                     but found: $facet: {rendered}"
                ),
            )
        })?;
    let mut facets = Vec::with_capacity(s.len());
    for (name, sub) in s {
        crate::stage_paths::facet_name(name).map_err(|f| parse_error(None, &f))?;
        let stages = sub.as_array().ok_or_else(|| {
            CommandError::new(
                40170,
                "Location40170",
                // mongod names the TYPE it found rather than restating the rule.
                format!(
                    "arguments to $facet must be arrays, {name} is type {}",
                    secantus_core::query::bson_type_name(sub)
                ),
            )
        })?;
        // mongod names the element as `BSONElement::toString` prints it:
        // its type, its index in the array and its value (RM-647, 8.2.11).
        if let Some((index, bad)) = stages
            .iter()
            .enumerate()
            // Despite its wording, an empty object passes here and is the
            // pipeline's 40323 (measured 8.2.11).
            .find(|(_, stage)| !matches!(stage, Bson::Document(_)))
        {
            return Err(CommandError::new(
                40171,
                "Location40171",
                format!(
                    "elements of arrays in $facet spec must be non-empty objects, \
                     {name} argument contained an element of type {}: {index}: {}",
                    secantus_core::query::bson_type_name(bad),
                    argtypes::render_stage_value(bad)
                ),
            ));
        }
        facets.push((name.as_str(), stages.as_slice()));
    }
    Ok(facets)
}

/// The first stage of a facet's pipeline that may not run inside a
/// `$facet` (40600, mongod 8.2.11): one that writes, reads an index or a
/// catalog of its own, another `$facet`, or a `$documents` -- named as
/// itself, or as "inside of" the `$lookup` / `$unionWith` that holds it,
/// however deep (RM-530, [`source_holder`]).
pub(crate) fn facet_pipeline_problem(stages: &[Bson]) -> Option<CommandError> {
    stages.iter().find_map(|stage| {
        let name = stage_name(stage);
        let found = match name {
            "$out" | "$merge" | "$facet" | "$documents" => name.to_string(),
            name if OWN_SOURCE.contains(&name) => name.to_string(),
            _ => {
                let (found, holder) = source_holder(stage)?;
                format!("{found} inside of {holder}")
            }
        };
        Some(CommandError::new(
            40600,
            "Location40600",
            format!("{found} is not allowed to be used within a $facet stage"),
        ))
    })
}

/// The stages that read an index, a catalog or a search of their own, which
/// a `$facet` may not hold (measured 8.2.11, 2026-12-29).
const OWN_SOURCE: &[&str] = &[
    "$geoNear",
    "$indexStats",
    "$collStats",
    "$planCacheStats",
    crate::list_catalog::STAGE,
    crate::vector_pipeline::STAGE,
    crate::vector_pipeline::LIST_STAGE,
];

/// The first stage no `$facet` may hold in the pipelines `stage` holds, and
/// the `$lookup` or `$unionWith` that runs it: the outermost one that holds
/// such a stage itself, as mongod 8.2.11 names it. A `$documents` counts
/// under a stage that reads no collection: one that reads a collection
/// refuses it first (73), and a nested `$facet` refuses its own.
fn source_holder(stage: &Bson) -> Option<(&str, &str)> {
    sub_pipelines(stage)
        .into_iter()
        .filter(|(kind, _, _)| *kind != "$facet")
        .find_map(|(kind, stages, reads)| {
            let own = stages.iter().map(stage_name).find(|s| match *s {
                "$documents" => reads == Some(false),
                s => OWN_SOURCE.contains(&s),
            });
            own.map(|s| (s, kind))
                .or_else(|| stages.iter().find_map(source_holder))
        })
}

/// Whether a stage of a `$lookup`'s pipeline runs a `$vectorSearch`, itself
/// or in a `$unionWith`: mongod refuses it by the name of the stage there
/// (measured 8.2.11, 2026-12-29).
fn searches_in_lookup(stage: &Bson) -> bool {
    match stage_name(stage) {
        crate::vector_pipeline::STAGE => true,
        "$unionWith" => sub_pipelines(stage)
            .iter()
            .any(|(_, stages, _)| stages.iter().any(searches_in_lookup)),
        _ => false,
    }
}

/// The kind of stage a sub-pipeline runs under.
#[derive(Clone, Copy, PartialEq)]
enum SubPipeline {
    Lookup,
    UnionWith,
}

thread_local! {
    /// The sub-pipelines being run on this thread, innermost last, each with
    /// the namespace of the `aggregate` command that holds it.
    static SUB_PIPELINE: std::cell::RefCell<Vec<(SubPipeline, Option<String>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The namespace of the `aggregate` command running on this thread.
    static COMMAND_NS: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The namespace of the `aggregate` command running on this thread.
pub(crate) fn command_namespace(db: &str) -> String {
    COMMAND_NS
        .with(|ns| ns.borrow().clone())
        .unwrap_or_else(|| db.to_string())
}

/// While alive, a sub-pipeline of `kind` is running.
pub(crate) struct InSubPipeline;

impl InSubPipeline {
    fn enter(kind: SubPipeline) -> Self {
        let ns = COMMAND_NS.with(|n| n.borrow().clone());
        SUB_PIPELINE.with(|s| s.borrow_mut().push((kind, ns)));
        InSubPipeline
    }
}

impl Drop for InSubPipeline {
    fn drop(&mut self) {
        SUB_PIPELINE.with(|s| {
            s.borrow_mut().pop();
        });
    }
}

/// While alive, a `$unionWith`'s pipeline is running.
pub(crate) fn in_union() -> InSubPipeline {
    InSubPipeline::enter(SubPipeline::UnionWith)
}

/// Whether the running `aggregate` is collectionless (`aggregate: 1`),
/// which takes no lock of its own while its pipeline runs.
fn command_holds_no_lock() -> bool {
    COMMAND_NS.with(|n| {
        n.borrow()
            .as_deref()
            .is_some_and(|ns| ns.ends_with(".$cmd.aggregate"))
    })
}

/// A read of a `$lookup`'s or `$unionWith`'s collection under no lock of
/// the command's: mongod acquires the collection, then its cursor stage
/// loads a buffer, each taking the global IS (RM-357).
fn unlocked_foreign_read() -> Result<(), CommandError> {
    // mongod's command lets its lock go once its pipeline is built, so
    // each read takes the global IS and an execution ticket of its own:
    // the line's admissions are one more than its global grants, as for a
    // `find` (measured 8.2.11, 2026-12-10: a `$lookup` of n documents,
    // 1 + 2n grants and 2 + 2n admissions).
    crate::lock_manager::let_statement_ticket_go();
    crate::lock_manager::global_read()?;
    crate::lock_manager::global_read()
}

/// Whether `stage` refers to one of the `let` variables (`$$name`,
/// `$$name.path`).
pub(crate) fn uses_variable(stage: &Bson, let_spec: Option<&Document>) -> bool {
    let Some(names) = let_spec else {
        return false;
    };
    match stage {
        Bson::String(s) => s.strip_prefix("$$").is_some_and(|v| {
            let name = v.split('.').next().unwrap_or(v);
            names.contains_key(name)
        }),
        Bson::Document(d) => d.values().any(|v| uses_variable(v, let_spec)),
        Bson::Array(items) => items.iter().any(|v| uses_variable(v, let_spec)),
        _ => false,
    }
}

/// Whether the first stage mongod runs of a `$lookup`'s sub-pipeline reads a
/// variable of `let_spec`, once its `$match`es are moved ahead and joined
/// into one: the sub-pipeline then reads its collection for each outer
/// document, and otherwise once (measured 8.2.11).
fn reads_variable_first(pipeline: Option<&Vec<Bson>>, let_spec: Option<&Document>) -> bool {
    let Some(pipeline) = pipeline else {
        return false;
    };
    let stages = crate::explain::hoist::hoist_runnable(pipeline);
    let matches = stages
        .iter()
        .take_while(|s| stage_name(s) == "$match")
        .count();
    stages
        .iter()
        .take(matches.max(1))
        .any(|s| uses_variable(s, let_spec))
}

/// How many leading stages of a `$lookup`'s sub-pipeline come to the same for
/// each of its outer documents: those that read no `let` variable and make
/// no random choice (measured 8.2.11, 2026-12-31).
fn runs_once(sub: &[Bson], let_spec: Option<&Document>) -> usize {
    fn names(stage: &Bson, wanted: &dyn Fn(&str) -> bool) -> bool {
        match stage {
            Bson::Document(d) => d.iter().any(|(k, v)| wanted(k) || names(v, wanted)),
            Bson::Array(items) => items.iter().any(|v| names(v, wanted)),
            _ => false,
        }
    }
    let random = |k: &str| matches!(k, "$sample" | "$rand" | "$sampleRate");
    let once = sub
        .iter()
        .take_while(|stage| !uses_variable(stage, let_spec) && !names(stage, &random))
        .count();
    // A stage that reads what an earlier one left beside its documents (a
    // sort key, a text score) runs in one pipeline with it.
    let beside = |k: &str| k == "$meta" || k.starts_with("$_internal");
    let apart = !sub[once..].iter().any(|stage| names(stage, &beside));
    if once == sub.len() || apart {
        once
    } else {
        0
    }
}

/// `stage` with each `$$name` of `let_spec` replaced by its value in `vars`,
/// as a `$literal`; a MISSING one, or one with a path, is left as written.
pub(crate) fn bind_let_constants(stage: &Bson, let_spec: Option<&Document>, vars: &Vars) -> Bson {
    let Some(names) = let_spec else {
        return stage.clone();
    };
    match stage {
        Bson::String(s) => s
            .strip_prefix("$$")
            .filter(|v| names.contains_key(*v))
            .and_then(|v| vars.value(v))
            .map_or_else(
                || stage.clone(),
                |v| Bson::Document(bson::doc! { "$literal": v.clone() }),
            ),
        Bson::Document(d) => Bson::Document(
            d.iter()
                .map(|(k, v)| (k.clone(), bind_let_constants(v, let_spec, vars)))
                .collect(),
        ),
        Bson::Array(items) => Bson::Array(
            items
                .iter()
                .map(|v| bind_let_constants(v, let_spec, vars))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// While alive, the `aggregate` command on `ns` is running.
pub(crate) struct InCommand(Option<String>);

impl InCommand {
    pub(crate) fn enter(ns: &str) -> Self {
        InCommand(COMMAND_NS.with(|n| n.borrow_mut().replace(ns.to_string())))
    }
}

impl Drop for InCommand {
    fn drop(&mut self) {
        let before = self.0.take();
        COMMAND_NS.with(|n| *n.borrow_mut() = before);
    }
}

/// mongod's two wrappers for an error raised inside a pipeline: a
/// constant-folded expression fails at optimization time and says so, while a
/// document-dependent one fails per document under the executor prefix.
pub(crate) fn wrap_pipeline_error(errmsg: String, folded: bool, ns: Option<&str>) -> String {
    if folded {
        return format!("Failed to optimize pipeline :: caused by :: {errmsg}");
    }
    match ns {
        Some(ns) => format!(
            "Executor error during aggregate command on namespace: \
             {ns} :: caused by :: {errmsg}"
        ),
        None => errmsg,
    }
}

pub(crate) fn bad_value(msg: impl Into<String>) -> CommandError {
    CommandError::new(2, "BadValue", msg)
}

/// The aggregation memory budgets `setParameter` has left (RM-211).
pub(crate) fn budgets_of(ctx: &CommandContext) -> secantus_core::memlimit::Budgets {
    ctx.server_params
        .as_ref()
        .map(|p| p.budgets())
        .unwrap_or_default()
}

/// What a storage-backed stage meets as it runs, a memory budget it cannot
/// spill among them (RM-211): mongod's error, under the executor prefix of the command running it.
pub(crate) fn budget_error(f: secantus_core::fallback::Fallback) -> CommandError {
    let Some((code, msg)) = f.as_mongo() else {
        return bad_value("aggregation memory budget exceeded");
    };
    let ns = COMMAND_NS.with(|n| n.borrow().clone());
    CommandError::new(
        code,
        crate::util::error_code_name(code),
        wrap_pipeline_error(msg.to_string(), false, ns.as_deref()),
    )
}

/// Runs the stages behind a `$lookup` on some of its documents; `true` for
/// the last of them.
type OnwardRun<'a> =
    Box<dyn FnMut(Vec<Document>, bool) -> Result<Vec<Document>, CommandError> + 'a>;

/// Where a `$lookup` can hand on what it has made.
///
/// mongod joins a document when the stage behind asks for one, so it holds
/// one joined document at a time. Here a stage makes all of its documents
/// before the next one runs, which for a `$lookup` is each outer document
/// with every match in it. Past [`HANDED_ON`] of those the per-document
/// stages behind it run on what there is, before the rest is made.
struct Onward<'a> {
    run: Option<OnwardRun<'a>>,
    /// The stages behind have run, on every document.
    went: bool,
    /// The caller reads what is joined itself ([`open_lookup`]).
    opens: bool,
    opened: Option<crate::pipe::Nested>,
}

const HANDED_ON: usize = 16 << 20;

/// What the stages of a `$lookup`'s pipeline may make of the documents they
/// are given before they pull them instead.
const HELD_AT_ONCE: usize = 32 << 20;

/// What a `$lookup` makes, handed on as it grows.
struct Joins<'a, 'b> {
    held: Vec<Document>,
    bytes: usize,
    done: Vec<Document>,
    onward: &'a mut Onward<'b>,
}

impl<'a, 'b> Joins<'a, 'b> {
    fn new(onward: &'a mut Onward<'b>) -> Self {
        Joins {
            held: Vec::new(),
            bytes: 0,
            done: Vec::new(),
            onward,
        }
    }

    /// `doc` with `joined` at `as_field`. They come to `bytes`.
    fn push(
        &mut self,
        mut doc: Document,
        as_field: &str,
        joined: Vec<Document>,
        bytes: usize,
    ) -> Result<(), CommandError> {
        let joined_docs = joined.len();
        let joined = Bson::Array(joined.into_iter().map(Bson::Document).collect());
        set_field_path(&mut doc, as_field, joined);
        self.held.push(doc);
        self.bytes += bytes;
        // A document held takes more than its bytes.
        let held = bytes + joined_docs * 256;
        add_joined(held);
        secantus_core::memlimit::made(held).map_err(budget_error)?;
        if self.bytes > HANDED_ON {
            if let Some(run) = self.onward.run.as_mut() {
                self.onward.went = true;
                self.bytes = 0;
                self.done
                    .extend(run(std::mem::take(&mut self.held), false)?);
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<Document>, CommandError> {
        match self.onward.run.as_mut() {
            Some(run) if self.onward.went => {
                self.done.extend(run(self.held, true)?);
                Ok(self.done)
            }
            _ => Ok(self.held),
        }
    }
}

#[derive(Default)]
struct Pools {
    documents: std::collections::HashMap<(String, String), std::rc::Rc<Vec<Document>>>,
    /// The `$lookup`s that read once for all outer documents and have, by
    /// their `from` and `as`.
    read: std::collections::HashSet<(String, String, String)>,
    /// The results that are the same for every outer document, by the
    /// `$lookup`'s argument ([`Same`]).
    same: std::collections::HashMap<Vec<u8>, Joined>,
    /// Where each value of a `foreignField` is in a collection held
    /// ([`JoinIndex`]).
    indexes: std::collections::HashMap<(String, String, String), std::rc::Rc<JoinIndex>>,
}

/// Where a foreign collection held for a join has each value of its
/// `foreignField`, as mongod's hash join has them: what an outer document can
/// match, for [`lookup_joined`] to look at instead of every document.
#[derive(Default)]
pub(crate) struct JoinIndex {
    places: std::collections::HashMap<Vec<u8>, Vec<u32>>,
    /// The documents whose value only a comparison can tell.
    others: Vec<u32>,
}

/// Fewer documents than this are compared one by one.
const INDEXED_FROM: usize = 64;

impl JoinIndex {
    /// The index of `foreign` by `field`, kept while the pools are; `None`
    /// when `outer` documents are too few to be worth one.
    pub(crate) fn of(
        (db, from): (&str, &str),
        foreign: &[Document],
        field: &str,
        outer: usize,
        collation: Option<&Collation>,
    ) -> Option<std::rc::Rc<JoinIndex>> {
        if foreign.len() < INDEXED_FROM || collation.is_some() {
            return None;
        }
        let key = (db.to_string(), from.to_string(), field.to_string());
        let kept = POOLS.with(|p| Some(p.borrow().as_ref()?.indexes.get(&key).cloned()));
        if let Some(Some(index)) = kept {
            return Some(index);
        }
        if kept.is_none() && outer < 4 {
            return None;
        }
        let mut index = JoinIndex::default();
        for (at, doc) in (0u32..).zip(foreign) {
            let keys = match plain_value(doc, field) {
                None => None,
                Some(None) => Some(vec![join_key(&Bson::Null)]),
                Some(Some(Bson::Array(items))) => Some(items.iter().map(join_key).collect()),
                Some(Some(v)) => Some(vec![join_key(v)]),
            };
            match keys.and_then(|keys| keys.into_iter().collect::<Option<Vec<_>>>()) {
                None => index.others.push(at),
                Some(keys) => {
                    for key in keys {
                        let places = index.places.entry(key).or_default();
                        if places.last() != Some(&at) {
                            places.push(at);
                        }
                    }
                }
            }
        }
        let index = std::rc::Rc::new(index);
        POOLS.with(|p| {
            if let Some(pools) = p.borrow_mut().as_mut() {
                pools.indexes.insert(key, index.clone());
            }
        });
        Some(index)
    }

    /// The places of the documents that have one of `values`, a missing one
    /// counted as null, and of those only a comparison can tell; `None`: any
    /// can.
    pub(crate) fn all<'a>(
        &self,
        values: impl Iterator<Item = &'a Bson>,
    ) -> Option<(Vec<u32>, &[u32])> {
        let mut sure = Vec::new();
        for value in values {
            if let Some(found) = self.places.get(&join_key(value)?) {
                sure.extend_from_slice(found);
            }
        }
        Some((sure, &self.others))
    }

    /// The places of the documents that can match `doc` by its
    /// `local_field`, in order; `None`: any can.
    fn places(&self, doc: &Document, local_field: &str) -> Option<Vec<u32>> {
        let mut values = secantus_core::all_values_at_path(doc, local_field);
        if values.is_empty() {
            values.push(&Bson::Null);
        }
        let mut places = self.others.clone();
        for value in values {
            if let Some(found) = self.places.get(&join_key(value)?) {
                places.extend_from_slice(found);
            }
        }
        places.sort_unstable();
        places.dedup();
        Some(places)
    }
}

/// The value at `path` through documents alone, `Some(None)` where there is
/// none; `None` when an array is on the way.
fn plain_value<'a>(doc: &'a Document, path: &str) -> Option<Option<&'a Bson>> {
    match path.split_once('.') {
        None => Some(doc.get(path)),
        Some((head, rest)) => match doc.get(head) {
            Some(Bson::Document(d)) => plain_value(d, rest),
            Some(Bson::Array(_)) => None,
            _ => Some(None),
        },
    }
}

/// The same bytes for values that compare equal, and other bytes for the
/// rest; `None` for a kind that is compared instead.
fn join_key(v: &Bson) -> Option<Vec<u8>> {
    let tagged = |tag: u8, bytes: &[u8]| {
        let mut key = Vec::with_capacity(1 + bytes.len());
        key.push(tag);
        key.extend_from_slice(bytes);
        Some(key)
    };
    let whole = |n: i64| tagged(1, &n.to_le_bytes());
    match v {
        Bson::Null => tagged(0, &[]),
        Bson::Int32(n) => whole(i64::from(*n)),
        Bson::Int64(n) => whole(*n),
        Bson::Double(d) if d.is_nan() => None,
        // 2^63 is the first past the range.
        Bson::Double(d) if d.fract() == 0.0 && *d >= -(2f64.powi(63)) && *d < 2f64.powi(63) => {
            whole(*d as i64)
        }
        Bson::Double(d) => tagged(2, &d.to_bits().to_le_bytes()),
        Bson::String(s) => tagged(3, s.as_bytes()),
        Bson::ObjectId(id) => tagged(4, &id.bytes()),
        Bson::Boolean(b) => tagged(5, &[u8::from(*b)]),
        Bson::DateTime(t) => tagged(6, &t.timestamp_millis().to_le_bytes()),
        _ => None,
    }
}

thread_local! {
    /// The bytes the `$lookup`s on this thread have joined
    /// ([`take_joined`]).
    static JOINED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The collections `$lookup`s on this thread have read whole, while
    /// something keeps them ([`keep_pools`]).
    static POOLS: std::cell::RefCell<Option<Pools>> = const { std::cell::RefCell::new(None) };
}

/// The stages joined `bytes` more to their documents ([`take_joined`]).
pub(crate) fn add_joined(bytes: usize) {
    JOINED.with(|j| j.set(j.get() + bytes));
}

/// The bytes joined on this thread since this was last asked.
pub(crate) fn take_joined() -> usize {
    JOINED.with(|j| j.replace(0))
}

/// Until this drops, a collection a `$lookup` reads whole is read once,
/// however few documents each run of the stage is given.
pub(crate) struct KeepPools(Option<Pools>);

pub(crate) fn keep_pools() -> KeepPools {
    KeepPools(POOLS.with(|p| p.replace(Some(Pools::default()))))
}

impl Drop for KeepPools {
    fn drop(&mut self) {
        POOLS.with(|p| p.replace(self.0.take()));
    }
}

/// Whether this is the first run of a `$lookup` whose one read of `from`
/// serves all outer documents, while the pools are kept.
fn first_read(db: &str, from: &str, as_field: &str) -> bool {
    POOLS.with(|p| {
        p.borrow_mut().as_mut().is_none_or(|pools| {
            pools
                .read
                .insert((db.to_string(), from.to_string(), as_field.to_string()))
        })
    })
}

/// Every document of `from`, read once while the pools are kept.
pub(crate) fn pool_of(
    storage: &dyn crate::storage::Storage,
    db: &str,
    from: &str,
    collation: Option<&Collation>,
) -> Result<std::rc::Rc<Vec<Document>>, CommandError> {
    let key = (db.to_string(), from.to_string());
    if let Some(held) = POOLS.with(|p| p.borrow().as_ref()?.documents.get(&key).cloned()) {
        return Ok(held);
    }
    let all = collection_documents(storage, db, from, &Document::new(), collation)?;
    let all = std::rc::Rc::new(all);
    POOLS.with(|p| {
        if let Some(pools) = p.borrow_mut().as_mut() {
            pools.documents.insert(key, all.clone());
        }
    });
    Ok(all)
}

/// Whether `from` is too large to be held for a join, and is queried for each
/// outer document instead. mongod holds a collection of at most 100 MB in a
/// hash join (`internalQueryCollectionMaxDataSizeBytesToChooseHashJoin`); one
/// with a limit on its memory holds less.
pub(crate) fn too_large_to_pool(
    storage: &dyn crate::storage::Storage,
    db: &str,
    from: &str,
) -> Result<bool, CommandError> {
    let most = if secantus_core::process_memory::limited() {
        32 << 20
    } else {
        100 << 20
    };
    crate::pipe::outgrows(storage, db, from, most)
}

/// Whether `v` asks for something at random.
fn varies(v: &Bson) -> bool {
    match v {
        Bson::Document(d) => d
            .iter()
            .any(|(k, v)| matches!(k.as_str(), "$rand" | "$sample" | "$sampleRate") || varies(v)),
        Bson::Array(items) => items.iter().any(varies),
        _ => false,
    }
}

/// A sub-pipeline's `$sort` that its query's plan runs, over whole documents,
/// as a pipeline's leading one is (measured 8.2.11, 2026-12-29: a `$project`
/// behind it takes something off what it holds only where the plan runs that
/// projection below the sort).
struct SubSort {
    at: usize,
    /// Not in an index's order.
    blocking: bool,
    /// The projection below it, when it leaves a document it already ran on
    /// as it is.
    project: Option<crate::explain::stream::Projected>,
}

impl SubSort {
    fn of(
        storage: &dyn crate::storage::Storage,
        db: &str,
        from: &str,
        sub: &[Bson],
        collation: Option<&Collation>,
    ) -> Option<SubSort> {
        let at = crate::pipe::plan_sort_at(sub)?;
        if crate::explain::checking() || !storage.collection_exists(db, from).ok()? {
            return None;
        }
        let query = crate::explain::pipeline_canonical(from, sub);
        let vars = Vars::new();
        let ask = crate::explain::order::Ask {
            db,
            coll: from,
            filter: &query.filter,
            sort: Some(query.sort.as_ref()?),
            hint: None,
            collation,
            vars: &vars,
            limit: 0,
            asked: Default::default(),
        };
        let blocking = crate::explain::order::sorts_in_memory(storage, &ask);
        let project = blocking
            .then(|| {
                let projection = query.projection.as_ref();
                crate::explain::order::projected_below_sort(storage, &ask, projection)
            })
            .flatten()
            .filter(|p| crate::explain::stream::projects_once(&p.0));
        Some(SubSort {
            at,
            blocking,
            project,
        })
    }
}

/// Run the sub-pipeline `sub` over `docs`, which are held.
fn run_sub(
    mut docs: Vec<Document>,
    sub: &[Bson],
    sort: Option<&SubSort>,
    (db, from): (&str, &str),
    vars: &Vars,
    storage: &dyn crate::storage::Storage,
    collation: Option<&Collation>,
) -> Result<Vec<Document>, CommandError> {
    let run = |docs, stages: &[Bson], later: &[Bson]| {
        let (from, none) = (Some(from), Document::new());
        run_segmented_ahead(
            docs, stages, later, db, from, vars, storage, collation, &none, None,
        )
    };
    let Some(sort) = sort else {
        return run(docs, sub, &[]);
    };
    let (front, rest) = sub.split_at(sort.at);
    if !front.is_empty() {
        docs = run(docs, front, rest)?;
    }
    if let Some(project) = &sort.project {
        let (spec, query) = project.as_ref();
        let projected: Result<Vec<_>, _> = docs
            .iter()
            .map(|d| secantus_core::projection::apply_projection(d, spec, query.as_ref()))
            .collect();
        // One that fails is the pipeline's own stage to report.
        docs = projected.unwrap_or(docs);
    }
    let _leading = secantus_core::aggregate::leading_sort(sort.blocking, false);
    run(docs, rest, &[])
}

/// The runs of a `$lookup`'s sub-pipeline, for what the refusal of its plan's
/// sort says: mongod tries the plan until the second run has made its cache
/// entry active (measured 8.2.11, 2026-12-29). Where the runs are modelled
/// (`AggStream::run_sub_pipeline`) that has the exact state, and refuses
/// first.
struct Tried<'a> {
    storage: &'a dyn crate::storage::Storage,
    db: &'a str,
    /// The stage, when its plan has a sort to refuse.
    stage: Option<Bson>,
    /// For each plan cache key its documents' queries have: whether there was
    /// no active entry, and the runs since.
    runs: std::collections::HashMap<String, (bool, usize)>,
}

impl<'a> Tried<'a> {
    fn of(
        storage: &'a dyn crate::storage::Storage,
        db: &'a str,
        spec: &Document,
        sub: Option<&[Bson]>,
    ) -> Self {
        let refuses = !secantus_core::memlimit::disk_allowed()
            && sub.is_some_and(|sub| crate::pipe::plan_sort_at(sub).is_some());
        Tried {
            storage,
            db,
            stage: refuses.then(|| Bson::Document(bson::doc! { "$lookup": spec.clone() })),
            runs: Default::default(),
        }
    }

    /// Whether the run for `doc`, which is about to start, is a trial.
    fn trial(&mut self, doc: &Document) -> bool {
        let Some(stage) = &self.stage else {
            return false;
        };
        let (key, cached) = crate::agg_stream::lookup_entry(self.storage, self.db, stage, doc);
        let (fresh, runs) = self.runs.entry(key).or_insert((!cached, 0));
        *runs += 1;
        *fresh && *runs <= 2
    }
}

/// The documents a `$lookup` joins to one outer document, and their size.
type Joined = (std::rc::Rc<Vec<Document>>, usize);

/// The result of a `$lookup`'s pipeline that is the same for every outer
/// document, or of its leading stages that are, kept while the pools are
/// ([`keep_pools`]) or for one run.
struct Same {
    key: Option<Vec<u8>>,
    result: Option<Joined>,
}

impl Same {
    fn of(spec: &Document) -> Same {
        // Inside another's pipeline, a variable of that one can differ.
        let nested = SUB_PIPELINE.with(|s| !s.borrow().is_empty());
        let key = secantus_core::bsondoc::to_vec(spec)
            .ok()
            .filter(|_| !nested);
        let result = key
            .as_ref()
            .and_then(|key| POOLS.with(|p| p.borrow().as_ref()?.same.get(key).cloned()));
        Same { key, result }
    }

    fn kept(&self) -> Option<Joined> {
        self.result.clone()
    }

    fn keep(&mut self, joined: &[Document], bytes: usize) -> Result<(), CommandError> {
        let copy = std::rc::Rc::new(secantus_core::aggregate::copied(joined)?);
        self.result = Some((copy, bytes));
        if let (Some(key), Some(result)) = (self.key.take(), &self.result) {
            POOLS.with(|p| {
                if let Some(pools) = p.borrow_mut().as_mut() {
                    pools.same.insert(key, result.clone());
                }
            });
        }
        Ok(())
    }
}

/// `outer`, and what the `$lookup` of `spec` joins to it, to be read as it is
/// asked for.
pub(crate) fn open_lookup(
    spec: &Bson,
    outer: Document,
    db: &str,
    vars: &Vars,
    storage: &dyn crate::storage::Storage,
    collation: Option<&Collation>,
) -> Result<(Document, crate::pipe::Nested), CommandError> {
    let mut onward = Onward {
        run: None,
        went: false,
        opens: true,
        opened: None,
    };
    let mut docs = apply_lookup(
        Some(spec),
        vec![outer],
        db,
        vars,
        storage,
        collation,
        &mut onward,
    )?;
    match (docs.pop(), onward.opened) {
        (Some(doc), Some(nested)) => Ok((doc, nested)),
        _ => Err(bad_value("$lookup has no collection to read")),
    }
}

/// While this lives, the stages that run are a `$lookup`'s.
#[must_use = "the stages are the command's own when this drops"]
pub(crate) fn in_lookup() -> impl Sized {
    (
        InSubPipeline::enter(SubPipeline::Lookup),
        crate::foreign_reads::nested(),
    )
}

/// Whether the join by `spec` could make an array past mongod's limit, but
/// that it is by hash, which has none.
fn passes_by_hash(
    storage: &dyn crate::storage::Storage,
    db: &str,
    spec: Option<&Bson>,
    collation: Option<&Collation>,
) -> bool {
    let Some(Bson::Document(spec)) = spec else {
        return false;
    };
    let (Ok(from), Ok(foreign)) = (spec.get_str("from"), spec.get_str("foreignField")) else {
        return false;
    };
    let most = secantus_core::memlimit::budgets().lookup / 2;
    // Without the disk to spill to it is by nested loops.
    secantus_core::memlimit::disk_allowed()
        && !spec.contains_key("pipeline")
        && storage
            .collection_sizes(db, from)
            .is_ok_and(|s| usize::try_from(s.data_size).is_ok_and(|n| n > most))
        && crate::explain::join_strategy(storage, db, from, foreign, true, collation)
            == crate::explain::JoinStrategy::Hash
}

/// An error of a stage's own as it runs, under the executor prefix of the
/// command running it. One that stops the operation keeps its own text.
pub(crate) fn running_error(mut e: CommandError) -> CommandError {
    let stops = matches!(e.code, 50 | 262 | 279 | 290 | 11600 | 11601);
    if !stops && !e.errmsg.starts_with("Executor error") {
        let ns = COMMAND_NS.with(|n| n.borrow().clone());
        e.errmsg = wrap_pipeline_error(std::mem::take(&mut e.errmsg), false, ns.as_deref());
    }
    e
}

/// An error of a stage that reads another collection: one met as that read's
/// plans were tried is an error of the command's execution, where the
/// command's own read reports it as it is (measured 8.2.11, 2027-01-01).
pub(crate) fn joined_error(mut e: CommandError, ns: &str) -> CommandError {
    if e.errmsg.starts_with(crate::near::MULTIPLANNER) {
        e.errmsg = wrap_pipeline_error(e.errmsg, false, Some(ns));
    }
    e
}

/// The documents a `$lookup` joins to one outer document, held to mongod's
/// 100 MiB for one result (RM-211). Answers what they come to.
fn lookup_budget(joined: &[Document], from: &str) -> Result<usize, CommandError> {
    let mut used = 0usize;
    for (n, d) in joined.iter().enumerate() {
        secantus_core::memlimit::lookup_add(&mut used, n, d, from).map_err(budget_error)?;
    }
    Ok(used)
}

/// Dispatch one storage-backed stage.
#[allow(clippy::too_many_arguments)]
fn apply_storage_stage(
    name: &str,
    spec: Option<&Bson>,
    docs: Vec<Document>,
    db: &str,
    coll: Option<&str>,
    vars: &Vars,
    storage: &dyn crate::storage::Storage,
    collation: Option<&Collation>,
    onward: &mut Onward<'_>,
) -> Result<Vec<Document>, CommandError> {
    if let (Some(spec), Some(first)) = (spec, docs.first()) {
        // `$geoNear` refuses its own once a document is near enough.
        let paths = (name != "$geoNear")
            .then(|| secantus_core::aggregate::run_path_refusal(name, spec))
            .flatten();
        let refused = paths.or_else(|| {
            // The join is a filter on the value, which is read as BSON.
            let local = spec.as_document()?.get_str("localField").ok()?;
            let deep = |d: &Document| {
                secantus_core::all_values_at_path(d, local)
                    .into_iter()
                    .any(|v| secantus_core::depth::value_exceeds(v, secantus_core::depth::MAX_BSON))
            };
            (name == "$lookup" && (deep(first) || docs.iter().any(deep)))
                .then(secantus_core::depth::not_bson)
        });
        if let Some((code, message)) = refused.as_ref().and_then(Fallback::as_mongo) {
            let ns = format!("{db}.{}", coll.unwrap_or_default());
            return Err(CommandError::new(
                code,
                crate::util::error_code_name(code),
                wrap_pipeline_error(message.to_string(), false, Some(&ns)),
            ));
        }
    }
    // Optimized for each outer document, what a join reads of a time-series
    // collection fails as the executor's error.
    if matches!(name, "$lookup" | "$graphLookup") && !docs.is_empty() {
        if let Some(join) = spec.and_then(Bson::as_document) {
            crate::timeseries::check_join_dates(storage, db, join).map_err(|mut e| {
                e.errmsg = format!(
                    "Executor error during aggregate command on namespace: {db}.{} :: caused by \
                     :: {}",
                    coll.unwrap_or_default(),
                    e.errmsg
                );
                e
            })?;
        }
    }
    match name {
        "$lookup" => {
            let ns = format!("{db}.{}", coll.unwrap_or_default());
            let fault = (!docs.is_empty()).then(|| lookup_fold_error(spec, &ns));
            if let Some(e) = fault.flatten() {
                return Err(e);
            }
            apply_lookup(spec, docs, db, vars, storage, collation, onward)
        }
        "$graphLookup" => crate::graph_lookup::apply(spec, docs, db, vars, storage, collation),
        "$facet" => apply_facet(spec, docs, db, coll, vars, storage, collation),
        "$sample" => apply_sample(spec, docs),
        "$collStats" => apply_coll_stats(spec, db, coll, storage),
        "$indexStats" => apply_index_stats(spec, db, coll, storage),
        // A read of `system.buckets.<name>`: the stage names the collection.
        crate::ts_buckets::VIEWS_STAGE => crate::ts_buckets::view_definitions(storage, db),
        crate::ts_buckets::BUCKETS_STAGE => {
            let name = spec.and_then(Bson::as_str).unwrap_or_default();
            crate::ts_buckets::of_collection(storage, db, name)
        }
        "$geoNear" => apply_geo_near(spec, docs, db, coll, vars, storage),
        "$unionWith" => apply_union_with(spec, docs, db, vars, storage, collation),
        _ => Err(bad_value(format!(
            "unsupported storage-backed stage {name}"
        ))),
    }
}

/// The collection mongod names for what a collectionless stage reads: a
/// `$lookup` with no `from` reads `<db>.$cmd.aggregate`, as `{aggregate: 1}`
/// does.
pub(crate) const COLLECTIONLESS_COLL: &str = "$cmd.aggregate";

/// What the read of a pipeline's front counts. The random cursor of a
/// `$sample` looks for no plan.
fn front_uses(sampled: bool, sbe: bool, grouped: bool) -> crate::explain::order::Uses<'static> {
    match sampled {
        true => crate::explain::order::Uses::Joined,
        false => crate::explain::order::Uses::Front { sbe, grouped },
    }
}

/// Count the indexes one read of `from` by a sub-pipeline uses, as mongod
/// counts each plan its executor runs (`$indexStats`' `accesses.ops`; RM-966,
/// measured 8.2.11): `stages` is the sub-pipeline whose leading stages make
/// the read's query.
fn count_foreign_read(
    storage: &dyn crate::storage::Storage,
    db: &str,
    from: &str,
    stages: &[Bson],
    vars: &Vars,
    collation: Option<&Collation>,
    uses: crate::explain::order::Uses,
) {
    let q = crate::explain::pipeline_canonical(from, stages);
    count_foreign_query(
        storage,
        db,
        from,
        &q.filter,
        q.sort.as_ref(),
        vars,
        collation,
        uses,
    );
}

/// [`count_foreign_read`] for a query already made.
#[allow(clippy::too_many_arguments)]
pub(crate) fn count_foreign_query(
    storage: &dyn crate::storage::Storage,
    db: &str,
    from: &str,
    filter: &Document,
    sort: Option<&Document>,
    vars: &Vars,
    collation: Option<&Collation>,
    uses: crate::explain::order::Uses,
) {
    let ask = crate::explain::order::Ask {
        db,
        coll: from,
        filter,
        sort,
        hint: None,
        collation,
        vars,
        limit: 0,
        asked: Default::default(),
    };
    crate::explain::order::count_index_use(storage, &ask, uses);
}

/// `$lookup` — join a foreign collection in: the `localField` /
/// `foreignField` form, whose query for each outer document is
/// [`lookup_filter`], or the `let` + `pipeline` form (each outer doc binds
/// `let` vars, then runs the sub-pipeline over the candidate foreign docs).
/// With an index that leads with `foreignField`, the first form runs its
/// query on the foreign collection for each outer document, so `as` is in
/// index order. Otherwise the collection is read once and matched in memory.
fn apply_lookup(
    spec: Option<&Bson>,
    docs: Vec<Document>,
    db: &str,
    vars: &Vars,
    storage: &dyn crate::storage::Storage,
    collation: Option<&Collation>,
    onward: &mut Onward<'_>,
) -> Result<Vec<Document>, CommandError> {
    let spec = spec
        .and_then(Bson::as_document)
        .ok_or_else(|| bad_value("$lookup requires a document spec"))?;
    // `from: {db, coll}` is a syntax mongod parses and refuses for an
    // ordinary collection (RM-180, measured 8.2.11): 14 for a part that is
    // not a string, else 9 naming both parts.
    if let Some(Bson::Document(target)) = spec.get("from") {
        let part = |key: &str| -> Result<String, CommandError> {
            match target.get(key) {
                None => Ok(String::new()),
                Some(Bson::String(v)) => Ok(v.clone()),
                Some(other) => Err(CommandError::new(
                    14,
                    "TypeMismatch",
                    format!(
                        "BSON field 'from.{key}' is the wrong type '{}', expected type 'string'",
                        secantus_core::query::bson_type_name(other)
                    ),
                )),
            }
        };
        let (on_db, on_coll) = (part("db")?, part("coll")?);
        // The two namespaces mongod reads through this syntax (measured
        // 8.2.11, RM-717): `local.oplog.rs` and `config.cache.chunks.*`.
        // Every other one, `local` and `config` collections among them, is
        // refused below.
        if (on_db == "local" && on_coll == "oplog.rs")
            || (on_db == "config" && on_coll.starts_with("cache.chunks."))
        {
            let mut local = spec.clone();
            local.insert("from", on_coll);
            return apply_lookup(
                Some(&Bson::Document(local)),
                docs,
                &on_db,
                vars,
                storage,
                collation,
                onward,
            );
        }
        return Err(CommandError::new(
            9,
            "FailedToParse",
            format!(
                "$lookup with syntax {{from: {{db:<>, coll:<>}},..}} is not supported for db: \
                 {on_db} and coll: {on_coll}"
            ),
        ));
    }
    // No `from`: the pipeline makes its own documents (`lookup_lite_parse`
    // has refused any other shape), and reads no collection (RM-413).
    let from = match spec.get("from") {
        None => None,
        Some(_) => Some(
            spec.get_str("from")
                .map_err(|_| bad_value("$lookup requires 'from' (string)"))?,
        ),
    };
    let as_field = spec
        .get_str("as")
        .map_err(|_| bad_value("$lookup requires 'as' (string)"))?;
    let local_field = spec.get_str("localField").ok();
    let foreign_field = spec.get_str("foreignField").ok();
    let written_pipeline = spec.get("pipeline").and_then(Bson::as_array);
    // A `$sort` in the sub-pipeline sets the sort key its own
    // `{$meta: "sortKey"}` and `$_internalSetWindowFields` ranks read, as the
    // top-level pipeline's does (mongod 8.2.11, RM-521): the one the read of
    // `from` takes, a view's stages in front (RM-523). Rewritten once, run
    // for every outer document.
    let rewritten = written_pipeline.map(|sub| {
        let mut stages = sub.clone();
        crate::agg_meta::rewrite_sort_metadata(&mut stages, || {
            let (base, whole) = resolve_view(storage, db, from?, sub.clone()).ok()?;
            crate::agg_meta::query_sort(&base, &whole)
        });
        stages
    });
    let sub_pipeline = rewritten.as_ref();
    let let_spec = spec.get("let").and_then(Bson::as_document);
    let bind = |doc: &Document| -> Result<Vars, CommandError> {
        let mut sub_vars = vars.clone();
        if let Some(ls) = let_spec {
            for (k, expr) in ls.iter() {
                // A variable binds what its expression came to: a value, a
                // stored `undefined` among them, or MISSING, which the
                // sub-pipeline reads as mongod's EOO `Value` does (RM-763).
                let v = secantus_core::expressions::evaluate_field(doc, expr, vars).map_err(
                    |f| match f.as_mongo() {
                        Some(_) => budget_error(f),
                        None => bad_value("$lookup let expression not supported"),
                    },
                )?;
                sub_vars.insert(k.clone(), v);
            }
        }
        Ok(sub_vars)
    };

    let Some(from) = from else {
        let sub = sub_pipeline.ok_or_else(|| {
            bad_value("$lookup stage without explicit collection must have a pipeline")
        })?;
        // mongod puts the `localField` / `foreignField` match right after the
        // `$documents` that make the candidates, ahead of the rest.
        let (source, rest) = sub.split_at(sub.len().min(1));
        let mut out = Joins::new(onward);
        for doc in docs {
            let sub_vars = bind(&doc)?;
            let _sub = InSubPipeline::enter(SubPipeline::Lookup);
            let run = |input: Vec<Document>, stages: &[Bson]| {
                run_segmented(
                    input,
                    stages,
                    db,
                    None,
                    &sub_vars,
                    storage,
                    collation,
                    &Document::new(),
                    None,
                )
            };
            let mut made = run(Vec::new(), source)?;
            if let (Some(lf), Some(ff)) = (local_field, foreign_field) {
                made = lookup_joined(&made, None, &lookup_filter(&doc, lf, ff), collation)?;
            }
            let joined = run(made, rest)?;
            let bytes = lookup_budget(&joined, COLLECTIONLESS_COLL)?;
            out.push(doc, as_field, joined, bytes)?;
        }
        return out.finish();
    };

    // A collectionless `aggregate` holds no lock, so each read of `from`
    // takes the global IS of its own, twice (mongod 8.2.11, one-member
    // replica set, 2026-11-18: `{$documents: [3 docs]}` then an equality
    // `$lookup` reads `Global: {r: 7}`, the one before the pipeline and two
    // per document). mongod's sub-pipeline cache reads `from` once for all
    // the outer documents unless the pipeline's first stage is correlated:
    // the equality form's `$match` on `foreignField`, or a `let` variable
    // in that stage (RM-357).
    let joins = local_field.zip(foreign_field);
    let correlated = joins.is_some() || reads_variable_first(written_pipeline, let_spec);
    if !docs.is_empty() && command_holds_no_lock() {
        let reads = if correlated { docs.len() } else { 1 };
        for _ in 0..reads {
            unlocked_foreign_read()?;
        }
    }

    // Each read of `from` counts the indexes its plan uses (RM-966,
    // measured 8.2.11, three outer documents over `a_1`): an uncorrelated
    // sub-pipeline is read once and its result kept (1); a correlated one,
    // once per outer document (3). The `localField` / `foreignField` form
    // with no pipeline is one indexed nested-loop join in SBE (1), and a
    // read per outer document in the classic engine (3).
    //
    // `doc` bound into the stages that make the read: all of them, or for
    // one that serves every document those with nothing of one in them.
    // mongod optimizes the sub-pipeline for each outer document with its
    // `let` variables bound as constants, so its query plans over them.
    let bound = |doc: &Document, whole: bool| -> Result<(Vec<Bson>, Vars), CommandError> {
        let sub_vars = bind(doc)?;
        let join = joins
            .map(|(lf, ff)| Bson::Document(bson::doc! { "$match": lookup_filter(doc, lf, ff) }));
        let stages = join.iter().chain(sub_pipeline.into_iter().flatten());
        let stages = if whole || correlated {
            stages
                .map(|s| bind_let_constants(s, let_spec, &sub_vars))
                .collect()
        } else {
            let shared = stages.take_while(|s| !uses_variable(s, let_spec));
            shared.cloned().collect()
        };
        Ok((stages, sub_vars))
    };
    let count = |doc: &Document| -> Result<(), CommandError> {
        let (stages, sub_vars) = bound(doc, false)?;
        let uses = crate::explain::order::Uses::Joined;
        count_foreign_read(storage, db, from, &stages, &sub_vars, collation, uses);
        Ok(())
    };
    // How many of the queries are still to be counted as they run.
    let owed = std::cell::Cell::new(0);
    let note = |doc: &Document| -> Result<crate::agg_stream::Noted, CommandError> {
        let Some(left) = usize::checked_sub(owed.get(), 1) else {
            return Ok(Default::default());
        };
        owed.set(left);
        let counts = crate::agg_stream::next_join(spec);
        if counts.reads {
            count(doc)?;
        }
        if !counts.finds {
            return Ok(Default::default());
        }
        let (stages, sub_vars) = bound(doc, true)?;
        Ok(crate::agg_stream::note_join(
            storage, db, spec, doc, &stages, &sub_vars, collation,
        ))
    };
    // How the slot-based engine joins, when it runs the `$lookup`; one with
    // a pipeline runs in the classic engine.
    let strategy = joins
        .filter(|_| sub_pipeline.is_none() && secantus_core::sbe::active())
        .map(|(_, ff)| {
            crate::explain::join_strategy(
                storage,
                db,
                from,
                ff,
                secantus_core::memlimit::disk_allowed(),
                collation,
            )
        });
    // One read serves every document, and it is still to be made.
    let once = !correlated || strategy.is_some();
    let mut first = !crate::foreign_reads::is_continued();
    if !docs.is_empty() && !crate::foreign_reads::is_modelled() {
        let take = match once {
            true => usize::from(first && first_read(db, from, as_field)),
            false => docs.len(),
        };
        if strategy.is_none() && crate::agg_stream::joins_are_noted() {
            owed.set(take);
        } else {
            docs.iter().take(take).try_for_each(&count)?;
        }
    }

    let query_each = !docs.is_empty() && (onward.opens || too_large_to_pool(storage, db, from)?);
    // What `sub` makes of the documents of `from` that match `filter`, read
    // as it pulls them, and what they come to. `counts`: mongod makes that
    // read too.
    let open = |filter: &Document, sub: &[Bson], sub_vars: &Vars, counts: bool| {
        let nested =
            crate::pipe::Nested::open(storage, (db, from), filter, sub, sub_vars, collation)?;
        Ok::<_, CommandError>(nested.counting(counts))
    };
    let read_each = |filter: &Document, sub: &[Bson], sub_vars: &Vars, trial: bool, counts| {
        let mut nested = open(filter, sub, sub_vars, counts)?;
        nested.trial = trial;
        let _sub = in_lookup();
        let (mut joined, mut bytes) = (Vec::new(), 0);
        while let Some(docs) = nested.next(storage)? {
            for doc in docs {
                // Before mongod's own limit, which one an `$unwind` takes
                // apart has not.
                secantus_core::memlimit::made_fits(bytes).map_err(budget_error)?;
                secantus_core::memlimit::lookup_add(&mut bytes, joined.len(), &doc, from)
                    .map_err(budget_error)?;
                joined.push(doc);
            }
        }
        Ok::<_, CommandError>((joined, bytes))
    };

    // The simple form: each outer document's query runs on the foreign
    // collection as its plan runs it, and `as` is in the order it returns.
    // With no index that serves it the collection is read once, and matched
    // in memory; one too large for that is queried for each document.
    if sub_pipeline.is_none() {
        let (lf, ff) = joins
            .ok_or_else(|| bad_value("$lookup requires localField+foreignField or pipeline"))?;
        if let Some(strategy) = strategy {
            crate::foreign_reads::scanned(storage, db, from, strategy, first, docs.len());
        }
        // Whether the join reads for `doc` by a plan of its own, and not by
        // the scans counted above.
        let seeks = |doc: &Document| {
            let seeks = crate::foreign_reads::seeks(strategy, doc, lf);
            if !seeks {
                crate::foreign_reads::not_sought(storage, db, from, strategy);
            }
            seeks
        };
        if let (true, Some(doc)) = (onward.opens, docs.first()) {
            note(doc)?;
            let filter = lookup_filter(doc, lf, ff);
            onward.opened = Some(open(&filter, &[], vars, seeks(doc))?);
            return Ok(docs);
        }
        let leading = !query_each && foreign_field_has_leading_index(storage, db, from, ff)?;
        let direct = leading && crate::foreign_reads::one_plain_index(storage, db, from, ff)?;
        let outer = docs.len();
        let mut held: Option<(std::rc::Rc<Vec<Document>>, Option<std::rc::Rc<JoinIndex>>)> = None;
        let mut out = Joins::new(onward);
        for doc in docs {
            secantus_core::deadline::poll_now()?;
            note(&doc)?;
            let filter = lookup_filter(&doc, lf, ff);
            let seeks = seeks(&doc);
            if query_each {
                let (joined, bytes) = read_each(&filter, &[], vars, false, seeks)?;
                out.push(doc, as_field, joined, bytes)?;
                continue;
            }
            let mut read = crate::foreign_reads::Read::default();
            if direct && crate::foreign_reads::one_plain_value(&doc, lf, collation) {
                // Counted below, by what it finds.
            } else if seeks {
                let stage = Bson::Document(bson::doc! { "$match": filter.clone() });
                let sbe = strategy.is_some();
                let stages = [stage];
                read = crate::foreign_reads::read(storage, db, from, &stages, vars, collation, sbe)?;
            } else {
                read.counted = true;
            }
            let joined = match read.rows {
                Some(rows) => rows,
                None if leading => collection_documents(storage, db, from, &filter, collation)?,
                None => {
                    let (held, index) = match &held {
                        Some(held) => held,
                        None => {
                            let all = pool_of(storage, db, from, collation)?;
                            let index = JoinIndex::of((db, from), &all, ff, outer, collation);
                            held.insert((all, index))
                        }
                    };
                    let places = index.as_ref().and_then(|index| index.places(&doc, lf));
                    lookup_joined(held, places, &filter, collation)?
                }
            };
            if !read.counted {
                // One value through an index on the field alone, or an index
                // this server does not read through (a hashed one): its keys
                // are those of the documents it finds.
                crate::foreign_reads::note(joined.len() as i64, joined.len() as i64);
            }
            let bytes = lookup_budget(&joined, from)?;
            out.push(doc, as_field, joined, bytes)?;
        }
        return out.finish();
    }

    // The pipeline form runs its pipeline's query on the foreign collection
    // for each outer document (the simple form's join is not checked:
    // whether mongod plans it depends on which engine runs it).
    if let (Some(sub), None, None, false) = (
        written_pipeline,
        local_field,
        foreign_field,
        docs.is_empty(),
    ) {
        let (filter, sort) = crate::explain::pipeline_query(from, sub);
        crate::notablescan::check_foreign(
            storage,
            db,
            &crate::notablescan::Read {
                coll: from,
                filter: &filter,
                sort: sort.as_ref(),
                hint: None,
                collation,
                shown: Default::default(),
            },
        )?;
    }
    // A sub-pipeline that searches for text reads what its search finds,
    // for every outer document the same.
    let searched = match sub_pipeline {
        Some(_) if docs.is_empty() => None,
        Some(sub) => crate::text_pipeline::read_nested(
            storage,
            db,
            from,
            &command_namespace(db),
            sub,
            vars,
            collation,
        )?,
        None => None,
    };
    if searched.is_some() && joins.is_some() {
        // The join's own `$match` comes first.
        let lists = sub_pipeline.is_some_and(|sub| crate::vector_pipeline::searches(sub));
        let (code, reason) = if lists {
            let name = crate::vector_pipeline::LIST_STAGE;
            let reason = format!("{name} is only valid as the first stage in a pipeline");
            (40602, reason)
        } else {
            let reason = "$match with $text is only allowed as the first pipeline stage";
            (17313, reason.to_string())
        };
        return Err(CommandError::new(
            code,
            format!("Location{code}"),
            format!(
                "Executor error during aggregate command on namespace: {} :: caused by :: {reason}",
                command_namespace(db)
            ),
        ));
    }
    let (searched, searched_rest) = match searched {
        Some(found) => (Some(std::rc::Rc::new(found.docs)), Some(found.rest)),
        None => (None, None),
    };
    let Some(sub) = searched_rest.as_ref().or(sub_pipeline) else {
        return Err(bad_value(
            "$lookup requires localField+foreignField or pipeline",
        ));
    };
    let query_each = query_each && searched.is_none();

    // A pipeline that reads nothing of the outer document, and nothing at
    // random, answers the same for each: mongod keeps its result.
    let alike = joins.is_none() && !sub.iter().any(|s| uses_variable(s, let_spec) || varies(s));
    let mut same = alike.then(|| Same::of(spec));
    // The stages ahead of the first that does are run once, and what they
    // made is kept, as mongod's sub-pipeline cache does.
    let front = match alike || correlated {
        true => 0,
        false => runs_once(sub, let_spec),
    };
    let mut ahead = (front > 0).then(|| Same::of(spec));
    let mut sorts: Option<(Option<SubSort>, Option<SubSort>)> = None;
    let mut tried = Tried::of(storage, db, spec, Some(&sub[..]));
    let each_filter = |doc: &Document| match joins {
        Some((lf, ff)) => lookup_filter(doc, lf, ff),
        None => Document::new(),
    };
    if let (true, Some(doc), None) = (onward.opens, docs.first(), &searched) {
        let mut nested = open(&each_filter(doc), sub, &bind(doc)?, correlated || first)?;
        nested.trial = tried.trial(doc);
        note(doc)?;
        onward.opened = Some(nested);
        return Ok(docs);
    }
    // The collection whole, and where it has each value of the field it is
    // joined by: read when a join needs it.
    let outer = docs.len();
    let mut pool: Option<(std::rc::Rc<Vec<Document>>, Option<std::rc::Rc<JoinIndex>>)> = None;
    // What one read for every outer document gave.
    let mut shared: Option<std::rc::Rc<Vec<Document>>> = searched.clone();
    let mut out = Joins::new(onward);
    for doc in docs {
        secantus_core::deadline::poll_now()?;
        if let Some((joined, bytes)) = same.as_ref().and_then(Same::kept) {
            let joined = secantus_core::aggregate::copied(&joined)?;
            out.push(doc, as_field, joined, bytes)?;
            continue;
        }
        // Bind `let` vars against the outer doc, then run the sub-pipeline
        // over what its query reads of the foreign collection: the rows its
        // plan gives, or the whole collection (the documents the join
        // fields pair, with both).
        let sub_vars = bind(&doc)?;
        let trial = tried.trial(&doc);
        let noted = note(&doc)?;
        let counts = correlated || std::mem::take(&mut first);
        let before = crate::foreign_reads::so_far();
        if query_each {
            let (joined, bytes) = read_each(&each_filter(&doc), sub, &sub_vars, trial, counts)
                .map_err(|e| noted.refused(storage, db, trial, e))?;
            if let Some(same) = same.as_mut() {
                same.keep(&joined, bytes)?;
            }
            out.push(doc, as_field, joined, bytes)?;
            continue;
        }
        let made = ahead.as_ref().and_then(Same::kept);
        let candidates: Vec<Document> = match (&made, &shared) {
            (Some((made, _)), _) => secantus_core::aggregate::copied(made)?,
            (None, Some(shared)) => secantus_core::aggregate::copied(shared)?,
            (None, None) => {
                let (stages, _) = bound(&doc, false)?;
                let read = crate::foreign_reads::read(
                    storage, db, from, &stages, &sub_vars, collation, false,
                );
                if !counts {
                    crate::foreign_reads::back_to(before);
                }
                let rows = match read {
                    Ok(read) => read.rows,
                    Err(e) => return Err(noted.refused(storage, db, trial, e)),
                };
                let rows = match (rows, joins) {
                    (Some(rows), _) => rows,
                    (None, join) => {
                        let (held, index) = match &pool {
                            Some(pool) => pool,
                            None => {
                                let all = pool_of(storage, db, from, collation)?;
                                let index = join.and_then(|(_, ff)| {
                                    JoinIndex::of((db, from), &all, ff, outer, collation)
                                });
                                pool.insert((all, index))
                            }
                        };
                        match join {
                            Some((lf, _)) => {
                                let places =
                                    index.as_ref().and_then(|index| index.places(&doc, lf));
                                lookup_joined(held, places, &each_filter(&doc), collation)?
                            }
                            None => secantus_core::aggregate::copied(held)?,
                        }
                    }
                };
                if !correlated && front == 0 && same.is_none() {
                    shared = Some(std::rc::Rc::new(secantus_core::aggregate::copied(&rows)?));
                }
                rows
            }
        };
        let _sub = in_lookup();
        let (sort_ahead, sort) =
            sorts.get_or_insert_with(|| match SubSort::of(storage, db, from, sub, collation) {
                Some(sort) if sort.at < front => (Some(sort), None),
                Some(sort) => (
                    None,
                    Some(SubSort {
                        at: sort.at - front,
                        ..sort
                    }),
                ),
                None => (None, None),
            });
        let names = (db, from);
        let _trial = secantus_core::sorter::on_trial(trial);
        let limit = secantus_core::memlimit::limit_made(HELD_AT_ONCE);
        let run = |docs, stages: &[Bson], sort: &Option<SubSort>| {
            let sort = sort.as_ref();
            run_sub(docs, stages, sort, names, &sub_vars, storage, collation)
        };
        let begun = match ahead.as_mut().filter(|_| made.is_none()) {
            Some(ahead) => run(candidates, &sub[..front], sort_ahead).and_then(|docs| {
                ahead.keep(&docs, 0)?;
                Ok(docs)
            }),
            None => Ok(candidates),
        };
        let ran = begun.and_then(|docs| run(docs, &sub[front..], sort));
        let hit = limit.hit();
        drop(limit);
        let joined = match ran {
            // Its stages are given what they make a part at a time.
            Err(_) if hit && searched.is_none() => {
                crate::foreign_reads::back_to(before);
                let (joined, bytes) = read_each(&each_filter(&doc), sub, &sub_vars, trial, counts)
                    .map_err(|e| noted.refused(storage, db, trial, e))?;
                if let Some(same) = same.as_mut() {
                    same.keep(&joined, bytes)?;
                }
                out.push(doc, as_field, joined, bytes)?;
                continue;
            }
            ran => ran.map_err(|e| noted.refused(storage, db, trial, e))?,
        };
        let bytes = lookup_budget(&joined, from)?;
        if let Some(same) = same.as_mut() {
            same.keep(&joined, bytes)?;
        }
        out.push(doc, as_field, joined, bytes)?;
    }
    out.finish()
}

/// Whether the foreign collection has an index whose *leading* column is `field`
/// and all columns are ASC/DESC (`1`/`-1`) — the shape `$lookup` can drive through
/// `Storage::find` (single-field, compound-prefix, or multikey all light up at
/// IXSCAN). Geo / hashed / text indexes are excluded (their direction values are
/// strings). Mirrors `aggregate._foreign_field_has_simple_index`.
pub(crate) fn foreign_field_has_leading_index(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    field: &str,
) -> Result<bool, CommandError> {
    let is_dir = |v: &Bson| matches!(v, Bson::Int32(1 | -1) | Bson::Int64(1 | -1));
    let indexes = storage.list_indexes(db, coll).map_err(command_error)?;
    for ix in &indexes {
        if let Ok(key) = ix.get_document("key") {
            let mut it = key.iter();
            if let Some((first, _)) = it.next() {
                if first == field && key.values().all(is_dir) {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// `$facet` at the command layer: run each named sub-pipeline through
/// `run_segmented` (not the storage-free core engine) so storage-backed stages
/// like `$lookup` / `$graphLookup` work inside a facet. Each sub-pipeline sees a
/// copy of the same input docs; results collect into one output doc. Mirrors the
/// Python pipeline, where every facet sub-pipeline dispatches through the same
/// `apply_pipeline` as the top level.
#[allow(clippy::too_many_arguments)]
fn apply_facet(
    spec: Option<&Bson>,
    docs: Vec<Document>,
    db: &str,
    coll: Option<&str>,
    vars: &Vars,
    storage: &dyn crate::storage::Storage,
    collation: Option<&Collation>,
) -> Result<Vec<Document>, CommandError> {
    // mongod refuses these as it parses the pipeline, which the command does
    // before it runs (`nested_stage_problem`); a pipeline that reaches here
    // another way is held to the same spec and the same stages.
    let facets = facet_pipelines(spec)?;
    // The stages ahead of the `$facet`: a `$sort` in a facet after a
    // `$group` sizes each group as SBE built it, as with no `$facet`
    // (measured 8.2.11, RM-1080).
    let ahead = secantus_core::aggregate::facet_ahead_stages();
    let mut out = Document::new();
    // The size of the document being built (RM-211).
    let mut used = 0usize;
    let n = facets.len();
    let _nested = crate::foreign_reads::nested();
    let pipelines: Vec<Vec<Bson>> = facets
        .iter()
        .map(|(_, p)| crate::foreign_reads::paged_first(p))
        .collect();
    let input = docs.len();
    let passes = crate::foreign_reads::Passes::over(&pipelines, input);
    for (i, (name, written)) in facets.into_iter().enumerate() {
        if let Some(problem) = facet_pipeline_problem(written) {
            return Err(problem);
        }
        let sub_pipeline = &pipelines[i];
        if crate::text_pipeline::leads(sub_pipeline) {
            let ns = command_namespace(db);
            return Err(CommandError::new(
                17309,
                "Location17309",
                format!(
                    "Executor error during aggregate command on namespace: {ns} :: caused by :: \
                     Should never call getNext on a $match stage with $text clause"
                ),
            ));
        }
        let examined = crate::foreign_reads::so_far();
        // Each sub-pipeline runs over its own copy of the input docs.
        let _ahead = secantus_core::aggregate::facet_ahead(&ahead);
        let before = secantus_core::memlimit::sorted_so_far();
        let mut res = run_segmented(
            secantus_core::aggregate::copied(&docs)?,
            sub_pipeline,
            db,
            coll,
            vars,
            storage,
            collation,
            &Document::new(),
            None,
        )?;
        // mongod counts the last of two or more facets' sorts twice
        // (measured 8.2.11, RM-1086).
        if n > 1 && i + 1 == n {
            secantus_core::memlimit::count_sorted_since_again(before);
        }
        passes.recount(&pipelines, i, input, examined);
        secantus_core::aggregate::drop_metadata(&mut res);
        for d in &res {
            secantus_core::memlimit::facet_add(&mut used, d).map_err(budget_error)?;
        }
        out.insert(
            name.to_string(),
            Bson::Array(res.into_iter().map(Bson::Document).collect()),
        );
    }
    Ok(vec![out])
}

/// `$unionWith` — concatenate docs from another collection, optionally after a
/// sub-pipeline. The spec is a bare collection name (`{$unionWith: "coll"}`) or
/// `{coll, pipeline}`. The sub-pipeline sees the stage's variables (the
/// command's `let`, an enclosing `$lookup`'s; mongod's `$unionWith` has no
/// `let` of its own, 8.2.11), and the union docs
/// are appended after the input docs (no dedup). Mirrors
/// `aggregate._stage_union_with`.
fn apply_union_with(
    spec: Option<&Bson>,
    mut docs: Vec<Document>,
    db: &str,
    vars: &Vars,
    storage: &dyn crate::storage::Storage,
    collation: Option<&Collation>,
) -> Result<Vec<Document>, CommandError> {
    secantus_core::aggregate::set_left_stores(None);
    let mut union = open_union(spec, db, vars, storage, collation)?;
    let kept = secantus_core::aggregate::take_left_stores();
    while let Some(more) = union.next(storage)? {
        docs.extend(more);
    }
    secantus_core::aggregate::set_left_stores(kept);
    Ok(docs)
}

/// What a `$unionWith` adds to the documents it is given.
pub(crate) fn open_union(
    spec: Option<&Bson>,
    db: &str,
    vars: &Vars,
    storage: &dyn crate::storage::Storage,
    collation: Option<&Collation>,
) -> Result<crate::pipe::Union, CommandError> {
    use crate::pipe::{Nested, Union};
    // The sub-pipeline sees every variable of the stage's scope: the
    // command's `let`, `$$NOW` and `$$CLUSTER_TIME` (RM-655), and an
    // enclosing `$lookup`'s `let`, MISSING ones MISSING (RM-763; probed
    // 8.2.11, which gives `$unionWith` no `let` of its own).
    let sys = vars.clone();
    let (from, sub_pipeline): (Option<&str>, Option<&Vec<Bson>>) = match spec {
        // An EMPTY collection name is not a namespace. This used to return the
        // outer documents unchanged -- a wrong ANSWER. mongod renders the
        // namespace with the collection half empty, so the database name runs
        // straight into "is" (probed 8.2.11 -- the message really has no space).
        Some(Bson::String(s)) if s.is_empty() => {
            return Err(CommandError::new(
                73,
                "InvalidNamespace",
                format!("Namespace {db}is not a valid collection name"),
            ));
        }
        Some(Bson::String(s)) => (Some(s.as_str()), None),
        Some(Bson::Document(d)) => {
            // No `coll` when the pipeline makes its own documents (RM-179,
            // measured 8.2.11): `argtypes` refuses any other shape.
            let from = match d.get("coll") {
                None => None,
                Some(_) => Some(
                    d.get_str("coll")
                        .map_err(|_| bad_value("$unionWith requires 'coll' (string)"))?,
                ),
            };
            let sub = match d.get("pipeline") {
                None => None,
                Some(Bson::Array(a)) if !a.is_empty() => Some(a),
                Some(Bson::Array(_)) => None, // empty pipeline is a no-op
                Some(_) => return Err(bad_value("$unionWith 'pipeline' must be an array")),
            };
            (from, sub)
        }
        _ => {
            return Err(bad_value(
                "$unionWith requires a collection name or {coll, pipeline} doc",
            ))
        }
    };
    let Some(from) = from else {
        let sub = sub_pipeline.ok_or_else(|| bad_value("$unionWith requires 'coll' (string)"))?;
        let _sub = InSubPipeline::enter(SubPipeline::UnionWith);
        let made = run_segmented(
            Vec::new(),
            sub,
            db,
            None,
            &sys,
            storage,
            collation,
            &Document::new(),
            None,
        )?;
        secantus_core::aggregate::set_left_stores(None);
        return Ok(Union::Held(made));
    };
    if let Some(sub) = sub_pipeline {
        let (filter, sort) = crate::explain::pipeline_query(from, sub);
        crate::notablescan::check_foreign(
            storage,
            db,
            &crate::notablescan::Read {
                coll: from,
                filter: &filter,
                sort: sort.as_ref(),
                hint: None,
                collation,
                shown: Default::default(),
            },
        )?;
    }
    // Read under no lock of a collectionless `aggregate`'s own: the global
    // IS twice, as a `$lookup`'s read (RM-357).
    if command_holds_no_lock() {
        unlocked_foreign_read()?;
    }
    // Its read counts the indexes its plan uses, once (RM-966).
    count_foreign_read(
        storage,
        db,
        from,
        sub_pipeline.map_or(&[][..], Vec::as_slice),
        &sys,
        collation,
        crate::explain::looks::front(
            storage,
            db,
            from,
            sub_pipeline.map_or(&[][..], Vec::as_slice),
            None,
            collation,
        ),
    );
    let searched = match sub_pipeline {
        Some(sub) => crate::text_pipeline::read_nested(
            storage,
            db,
            from,
            &command_namespace(db),
            sub,
            &sys,
            collation,
        )?,
        None => None,
    };
    // One too large to hold is read as its pipeline pulls it.
    let large = searched.is_none()
        && crate::pipe::outgrows(storage, db, from, crate::explain::stream::LARGE)?;
    // The command's own pipeline counts what its unions read; one within a
    // `$facet` or a `$lookup` is counted here.
    let counts = crate::foreign_reads::is_nested();
    if counts && !large {
        let stages = sub_pipeline.map_or(&[][..], Vec::as_slice);
        crate::foreign_reads::read(storage, db, from, stages, &sys, collation, false)?;
    }
    let (mut foreign, searched_rest) = match searched {
        Some(found) => (found.docs, Some(found.rest)),
        None => (
            // The check of an explained pipeline reads no document.
            if large || crate::explain::checking() {
                Vec::new()
            } else {
                collection_documents(storage, db, from, &Document::new(), collation)?
            },
            None,
        ),
    };
    if let Some(sub) = searched_rest.as_ref().or(sub_pipeline) {
        let _sub = InSubPipeline::enter(SubPipeline::UnionWith);
        // A `$sort` in the sub-pipeline sets the sort key its own
        // `{$meta: "sortKey"}` and `$_internalSetWindowFields` ranks read, as
        // a `$lookup`'s does (mongod 8.2.11, RM-624): the one the read of
        // `from` takes, a view's stages in front.
        let mut rewritten = crate::vector_pipeline::united(sub.clone(), &format!("{db}.{from}"))?;
        crate::agg_meta::rewrite_sort_metadata(&mut rewritten, || {
            let (base, whole) = resolve_view(storage, db, from, sub.clone()).ok()?;
            crate::agg_meta::query_sort(&base, &whole)
        });
        // mongod plans the sub-pipeline as a query of its own, so it has its
        // own pushdown into SBE (measured 8.2.11: `$mod` by zero in a
        // `$group` there is SBE's 4848403).
        let hoisted = crate::explain::hoist::hoist_runnable(&rewritten);
        let sub = match crate::explain::sbe_pushdown(storage, db, from, &hoisted, None, collation) {
            Some(end) => {
                if storage.collection_exists(db, from).unwrap_or(false) {
                    secantus_core::sbe::build_check(&hoisted[..end], &Vars::new())
                        .map_err(|f| parse_error(None, &f))?;
                }
                mark_sbe(hoisted, end)
            }
            None => hoisted,
        };
        if large {
            let nothing = Document::new();
            let nested = Nested::open(storage, (db, from), &nothing, &sub, &sys, collation)?;
            return Ok(Union::Nested(Box::new(nested.counting(counts))));
        }
        let sort = SubSort::of(storage, db, from, &sub, collation);
        let _planned = secantus_core::sorter::on_trial(false);
        foreign = run_sub(
            foreign,
            &sub,
            sort.as_ref(),
            (db, from),
            &sys,
            storage,
            collation,
        )?;
        // What the pipeline's documents are stored as, for the stages after
        // this one to size them (the `$group` that holds one whole).
        let kept =
            secantus_core::aggregate::take_left_stores().filter(|st| st.len() == foreign.len());
        secantus_core::aggregate::set_left_stores(kept);
        return Ok(Union::Held(foreign));
    }
    if large {
        let nested = Nested::open(storage, (db, from), &Document::new(), &[], &sys, collation)?;
        return Ok(Union::Nested(Box::new(nested.counting(counts))));
    }
    secantus_core::aggregate::set_left_stores(None);
    Ok(Union::Held(foreign))
}

/// Set `path` (dotted) in `doc` to `value`, creating intermediate documents —
/// for `$lookup`'s `as` target. `set_path` in `secantus-core` is deliberately
/// private (its `Result<_, ()>` defer signal isn't public API), so this is a
/// small local setter; `as` is almost always a top-level field.
pub(crate) fn set_field_path(doc: &mut Document, path: &str, value: Bson) {
    match path.split_once('.') {
        None => {
            doc.insert(path, value);
        }
        Some((head, rest)) => {
            let child = match doc.get_mut(head) {
                Some(Bson::Document(d)) => d,
                _ => {
                    doc.insert(head, Document::new());
                    doc.get_document_mut(head).expect("just inserted")
                }
            };
            set_field_path(child, rest, value);
        }
    }
}

/// The query a `$lookup` runs on its foreign collection for `doc`: mongod's
/// `makeMatchStageFromInput`. `foreignField` is matched as any query matches
/// a path, so it goes through arrays too. With no value at `localField` the
/// join is on null, so an empty array joins what null joins (RM-529).
///
/// A regex joins an equal regex and a document with a `$`-prefixed key an
/// equal document. `$in` would read the first as a pattern and refuse the
/// second, so each value is then an `$eq` of its own (measured 8.2.11,
/// RM-904).
pub(crate) fn lookup_filter(doc: &Document, local_field: &str, foreign_field: &str) -> Document {
    let values = secantus_core::all_values_at_path(doc, local_field)
        .into_iter()
        .cloned()
        .collect();
    equal_to_any(foreign_field, values)
}

/// The query for a document with one of `values` (null for none) at `field`.
pub(crate) fn equal_to_any(field: &str, mut values: Vec<Bson>) -> Document {
    let literal = |v: &Bson| match v {
        Bson::RegularExpression(_) => true,
        Bson::Document(d) => d.keys().next().is_some_and(|k| k.starts_with('$')),
        _ => false,
    };
    if values.len() <= 1 {
        doc! { field: { "$eq": values.pop().unwrap_or(Bson::Null) } }
    } else if values.iter().any(literal) {
        let each: Vec<Bson> = values
            .into_iter()
            .map(|v| Bson::Document(doc! { field: { "$eq": v } }))
            .collect();
        doc! { "$or": each }
    } else {
        doc! { field: { "$in": values } }
    }
}

/// The documents of `foreign` that `filter` (a [`lookup_filter`]) matches,
/// which are at `places` ([`JoinIndex::places`]).
fn lookup_joined(
    foreign: &[Document],
    places: Option<Vec<u32>>,
    filter: &Document,
    collation: Option<&Collation>,
) -> Result<Vec<Document>, CommandError> {
    use secantus_core::query;
    let in_sets = query::InSets::prepare(filter);
    let _in_sets = query::InSetsGuard::install(&in_sets);
    let vars = Vars::new();
    let mut joined = Vec::new();
    let docs: Box<dyn Iterator<Item = &Document>> = match &places {
        Some(places) => Box::new(places.iter().filter_map(|at| foreign.get(*at as usize))),
        None => Box::new(foreign.iter()),
    };
    for doc in docs {
        let matched =
            query::matches(doc, filter, &vars, collation).map_err(crate::ts_store::match_error)?;
        if matched {
            secantus_core::deadline::check_memory()?;
            joined.push(doc.clone());
        }
    }
    Ok(joined)
}

/// `$sample` — `{size: N}`. Random N-doc subset (whole set when N ≥ len).
/// `SECANTUS_SAMPLE_SEED` pins the RNG for deterministic tests, mirroring
/// `aggregate._SAMPLE_RNG`.
fn apply_sample(spec: Option<&Bson>, docs: Vec<Document>) -> Result<Vec<Document>, CommandError> {
    use rand::seq::SliceRandom;
    let size = spec
        .and_then(Bson::as_document)
        .and_then(|d| d.get("size"))
        .and_then(sample_size)
        .ok_or_else(|| bad_value("$sample requires {size: N}"))?;
    if size < 0 {
        return Err(bad_value("$sample size must be non-negative"));
    }
    let size = size as usize;
    if size >= docs.len() {
        return Ok(docs);
    }
    let mut docs = docs;
    match sample_seed() {
        Some(seed) => {
            use rand::SeedableRng;
            let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
            docs.shuffle(&mut rng);
        }
        None => docs.shuffle(&mut rand::rng()),
    }
    docs.truncate(size);
    Ok(docs)
}

fn sample_seed() -> Option<u64> {
    std::env::var("SECANTUS_SAMPLE_SEED")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
}

/// A BSON number (int32 / int64 / double) as `f64`.
fn bson_f64(b: &Bson) -> Option<f64> {
    match b {
        Bson::Double(d) => Some(*d),
        Bson::Int32(i) => Some(*i as f64),
        Bson::Int64(i) => Some(*i as f64),
        _ => None,
    }
}

/// Resolve a view namespace to its base collection + combined pipeline, following
/// a `viewOn` chain (a view may be defined on another view) and prepending each
/// view's stored `viewPipeline` ahead of the caller's pipeline until a base
/// (non-view) collection is reached. Returns the inputs unchanged when `coll`
/// isn't a view. Mirrors `commands._resolve_view`.
///
/// A chain of [`crate::views::MAX_VIEW_DEPTH`] views or more, or a cycle, is
/// mongod's 165 (measured 8.2.11, 2026-10-14: a chain of 19 views resolves
/// and one of 20 does not, though 20 can be created). There was no limit.
pub(crate) fn resolve_view(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    pipeline: Vec<Bson>,
) -> Result<(String, Vec<Bson>), CommandError> {
    let mut coll = coll.to_string();
    let own = pipeline.len();
    let mut combined = pipeline;
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    loop {
        if !seen.insert(coll.clone()) || seen.len() > crate::views::MAX_VIEW_DEPTH {
            return Err(CommandError::new(
                165,
                "ViewDepthLimitExceeded",
                format!(
                    "View depth too deep or view cycle detected; maximum depth is {}",
                    crate::views::MAX_VIEW_DEPTH
                ),
            ));
        }
        let Ok(opts) = storage.get_collection_options(db, &coll) else {
            break;
        };
        let Ok(view_on) = opts.get_str("viewOn") else {
            break;
        };
        let mut prepended: Vec<Bson> = opts
            .get_array("viewPipeline")
            .map(|a| a.to_vec())
            .unwrap_or_default();
        prepended.extend(combined);
        combined = prepended;
        // A namespace read as a view of itself is a derived source
        // (`system.views`, a time-series collection's buckets): its stage
        // produces the documents, and it is where the chain ends. A user's
        // view cannot be defined on itself: `create` refuses the cycle.
        if view_on == coll {
            break;
        }
        coll = view_on.to_string();
    }
    if combined.len() > own {
        crate::pipeline_limits::check_written(combined.len() - own)?;
        crate::pipeline_limits::check_views(storage, db, &combined)?;
    }
    crate::pipeline_limits::check_parsed(&combined)?;
    Ok((coll, combined))
}

/// mongod's refusal of a leading `$match` on `$text`, which needs a text
/// index this server cannot search: 27, naming the collection a view
/// resolves to when there is none, and 17313 when the view's own stages, or
/// a time-series collection's unpacking, come first (measured 8.2.11,
/// 2026-12-01).
pub(crate) fn text_match_problem(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    pipeline: &[Bson],
) -> Result<Option<(i32, String)>, CommandError> {
    let Some(filter) = pipeline
        .first()
        .and_then(Bson::as_document)
        .and_then(|stage| stage.get_document("$match").ok())
        .filter(|filter| filter_has_text(filter))
    else {
        return Ok(None);
    };
    let (base, whole) = resolve_view(storage, db, coll, pipeline.to_vec())?;
    let series = storage
        .get_collection_options(db, &base)
        .is_ok_and(|o| o.contains_key("timeseries"));
    // A namespace this server derives is a view of itself, and a collection
    // of mongod's.
    if series || (base != coll && whole.len() > pipeline.len()) {
        return Ok(Some((
            17313,
            "$match with $text is only allowed as the first pipeline stage".to_string(),
        )));
    }
    Ok(crate::crud::text_query_problem(storage, db, &base, filter))
}

/// The documents of `db.coll` matching `filter` -- a collection's own, or a
/// view's: its pipeline's output over the collection it is defined on. Every
/// stage that reads ANOTHER namespace (`$lookup`, `$graphLookup`,
/// `$unionWith`) and `distinct` go through here; reading a view's own storage
/// instead found nothing, so a `$lookup` from a view matched no document.
pub(crate) fn collection_documents(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    filter: &Document,
    collation: Option<&Collation>,
) -> Result<Vec<Document>, CommandError> {
    if crate::ts_store::layout_of(storage, db, coll).is_some() {
        return crate::ts_store::measurements(
            storage,
            db,
            coll,
            filter,
            &Vars::new(),
            collation,
            false,
        );
    }
    if let Some(found) = crate::text_pipeline::read_nested(
        storage,
        db,
        coll,
        &format!("{db}.{coll}"),
        &[],
        &Vars::new(),
        collation,
    )? {
        let mut stages = found.rest;
        if !filter.is_empty() {
            stages.push(Bson::Document(doc! { "$match": filter.clone() }));
        }
        return run_segmented(
            found.docs,
            &stages,
            db,
            Some(coll),
            &Vars::new(),
            storage,
            collation,
            &Document::new(),
            None,
        );
    }
    if !crate::views::is_view(storage, db, coll) {
        // A collation decides only what a filter matches.
        let comparing = collation.filter(|_| !filter.is_empty());
        let found = storage
            .find_collated(db, coll, filter, None, None, comparing, &Vars::new())
            .map_err(command_error)?;
        return decode_docs(crate::explain::order::in_clustered_order(
            storage, db, coll, collation, found,
        ));
    }
    let mut tail: Vec<Bson> = Vec::new();
    if !filter.is_empty() {
        tail.push(Bson::Document(doc! { "$match": filter.clone() }));
    }
    let (base, pipeline) = resolve_view(storage, db, coll, tail)?;
    let input = decode_docs(
        storage
            .find(db, &base, &Document::new(), None, None)
            .map_err(command_error)?,
    )?;
    run_segmented(
        input,
        &pipeline,
        db,
        Some(&base),
        &Vars::new(),
        storage,
        collation,
        &Document::new(),
        None,
    )
}

/// The candidate fetch for a leading bounded `$geoNear`: `Some(filter)`
/// holding every document the stage can return (it re-applies the exact
/// distance bounds, so the output is the same; only the documents read
/// shrink), when the stage has a numeric `maxDistance` and a `2d` or
/// `2dsphere` index on `key` of the kind its point reads; else `None` (every
/// document is read).
///
/// The stage measures a line or a polygon by its nearest point, so on the
/// sphere the candidates are what INTERSECTS the disc of the distance, not
/// what lies within it: a `$geoIntersects` with a polygon drawn around the
/// disc, its edges tangent to a slightly larger circle. In the plane a `2d`
/// index holds points only, and a `$center` holds every point inside.
pub(crate) fn geo_near_index_filter(
    spec: &Bson,
    db: &str,
    coll: Option<&str>,
    storage: &dyn crate::storage::Storage,
) -> Option<Document> {
    const EARTH_RADIUS_METERS: f64 = secantus_core::geoshape::EARTH_RADIUS_METERS;
    let spec = spec.as_document()?;
    let max_distance = match spec.get("maxDistance") {
        Some(Bson::Int32(n)) => *n as f64,
        Some(Bson::Int64(n)) => *n as f64,
        Some(Bson::Double(d)) if d.is_finite() && *d >= 0.0 => *d,
        _ => return None, // no numeric maxDistance -> no optimization
    };
    let coll = coll?;
    let indexes = storage.list_indexes(db, coll).ok()?;
    // Geo-indexed fields (field -> "2dsphere"/"2d"), in list_indexes order.
    let mut geo_fields: Vec<(String, String)> = Vec::new();
    for idx in &indexes {
        if let Ok(key) = idx.get_document("key") {
            for (field, v) in key {
                if let Bson::String(t) = v {
                    if (t == "2dsphere" || t == "2d") && !geo_fields.iter().any(|(f, _)| f == field)
                    {
                        geo_fields.push((field.clone(), t.clone()));
                    }
                }
            }
        }
    }
    if geo_fields.is_empty() {
        return None;
    }
    let key: String = match spec.get_str("key") {
        Ok(k) if !k.is_empty() => k.to_string(),
        _ => geo_fields[0].0.clone(), // infer: first geo index (mongod's behaviour)
    };
    let idx_type = geo_fields
        .iter()
        .find(|(f, _)| *f == key)
        .map(|(_, t)| t.as_str())?;
    // Parse `near` -> (spherical, the distance in radians on the sphere, cx, cy).
    let (spherical, radians, cx, cy) = match spec.get("near") {
        Some(Bson::Document(d)) if d.get_str("type").ok() == Some("Point") => {
            let coords = d.get_array("coordinates").ok()?;
            if coords.len() != 2 {
                return None;
            }
            (
                true,
                max_distance / EARTH_RADIUS_METERS,
                bson_f64(&coords[0])?,
                bson_f64(&coords[1])?,
            )
        }
        Some(Bson::Array(a)) if a.len() == 2 => {
            // A legacy point on the sphere gives its distance in radians.
            let sph = spec.get_bool("spherical").unwrap_or(false);
            (sph, max_distance, bson_f64(&a[0])?, bson_f64(&a[1])?)
        }
        _ => return None,
    };
    // The candidate shape must match the index type.
    if spherical && idx_type != "2dsphere" {
        return None;
    }
    if !spherical && idx_type != "2d" {
        return None;
    }
    let inner = if spherical {
        let ring = disc_polygon(cx, cy, radians)?;
        doc! { "$geoIntersects": { "$geometry": { "type": "Polygon", "coordinates": [ring] } } }
    } else {
        let radius = max_distance * (1.0 + 1e-9); // inflate -> guaranteed superset
        let center = Bson::Array(vec![Bson::Double(cx), Bson::Double(cy)]);
        doc! { "$geoWithin": { "$center": Bson::Array(vec![center, Bson::Double(radius)]) } }
    };
    let mut filter = Document::new();
    filter.insert(key, inner);
    Some(filter)
}

/// A closed ring (`[lng, lat]` pairs) around the disc of `radians` about
/// `(lng, lat)`: a regular polygon whose edges (great circles) stay outside
/// a circle a little larger than the disc. `None` when the disc is too large
/// for a polygon smaller than a hemisphere to hold it.
fn disc_polygon(lng: f64, lat: f64, radians: f64) -> Option<Vec<Bson>> {
    const SIDES: usize = 16;
    // Room for rounding, and for a disc of no size at all.
    let r = (radians * (1.0 + 1e-6)).max(1e-6) + 1e-9;
    // A regular polygon whose sides are tangent to the circle of radius r
    // has its vertices at R with tan(R) = tan(r) / cos(pi / n).
    let tan_vertex = r.tan() / (std::f64::consts::PI / SIDES as f64).cos();
    if !(r < 1.2 && tan_vertex.is_finite() && tan_vertex > 0.0) {
        return None;
    }
    let d = tan_vertex.atan();
    let (lat1, lng1) = (lat.to_radians(), lng.to_radians());
    let mut ring = Vec::with_capacity(SIDES + 1);
    for i in 0..SIDES {
        let bearing = 2.0 * std::f64::consts::PI * i as f64 / SIDES as f64;
        let lat2 = (lat1.sin() * d.cos() + lat1.cos() * d.sin() * bearing.cos())
            .clamp(-1.0, 1.0)
            .asin();
        let lng2 =
            lng1 + (bearing.sin() * d.sin() * lat1.cos()).atan2(d.cos() - lat1.sin() * lat2.sin());
        let mut lng_deg = lng2.to_degrees();
        while lng_deg > 180.0 {
            lng_deg -= 360.0;
        }
        while lng_deg < -180.0 {
            lng_deg += 360.0;
        }
        ring.push(Bson::Array(vec![
            Bson::Double(lng_deg),
            Bson::Double(lat2.to_degrees().clamp(-90.0, 90.0)),
        ]));
    }
    ring.push(ring[0].clone());
    Some(ring)
}

/// One `$geoNear` stage as mongod reads it.
struct GeoNearStage<'a> {
    near: secantus_core::geoshape::Near,
    /// Distances are given and returned in radians: a legacy point on the
    /// sphere.
    radians: bool,
    /// The stage said `spherical: true`.
    asked_spherical: bool,
    distance_field: Option<&'a str>,
    include_locs: Option<&'a str>,
    key: Option<&'a str>,
    query: Option<&'a Document>,
    multiplier: f64,
}

fn geo_near_stage(spec: &Document) -> Result<GeoNearStage<'_>, CommandError> {
    use secantus_core::geoshape::{Near, EARTH_RADIUS_METERS};
    let fail =
        |code: i32, text: String| CommandError::new(code, crate::util::error_code_name(code), text);
    let number = |v: &Bson, wrong: &str, negative: &str| -> Result<f64, CommandError> {
        match bson_f64(v) {
            None => Err(fail(14, wrong.to_string())),
            Some(n) if n < 0.0 => Err(fail(2, negative.to_string())),
            Some(n) => Ok(n),
        }
    };
    let (mut near, mut spherical) = (None, false);
    let (mut min, mut max, mut multiplier) = (None, None, 1.0);
    let (mut distance_field, mut include_locs, mut key, mut query) = (None, None, None, None);
    for (name, v) in spec {
        match name.as_str() {
            "near" => {
                if !matches!(v, Bson::Document(_) | Bson::Array(_)) {
                    return Err(fail(
                        5860401,
                        "$geoNear requires near argument to be a GeoJSON object or a legacy \
                         point(array)"
                            .to_string(),
                    ));
                }
                near = Some(v);
            }
            "distanceField" => match v {
                Bson::String(f) if f.is_empty() => {
                    return Err(fail(
                        40352,
                        "FieldPath cannot be constructed with empty string".to_string(),
                    ))
                }
                Bson::String(f) if f.starts_with('$') => {
                    return Err(fail(
                        16410,
                        format!(
                            "Consider using $getField or $setField for a field path with '.' or \
                             '$'. :: caused by :: FieldPath field names may not start with '$', \
                             given '{f}'."
                        ),
                    ))
                }
                Bson::String(f) => distance_field = Some(f.as_str()),
                _ => {
                    return Err(fail(
                        16606,
                        "$geoNear requires that the 'distanceField' option is a String".to_string(),
                    ))
                }
            },
            "maxDistance" => {
                max = Some(number(
                    v,
                    "$geoNear requires $maxDistance to evaluate to a number",
                    "maxDistance must be nonnegative",
                )?)
            }
            "minDistance" => {
                min = Some(number(
                    v,
                    "$geoNear requires $minDistance to evaluate to a number",
                    "minDistance must be nonnegative",
                )?)
            }
            "distanceMultiplier" => {
                multiplier = number(
                    v,
                    "distanceMultiplier must be a number",
                    "distanceMultiplier must be nonnegative",
                )?
            }
            "spherical" => {
                spherical =
                    !matches!(v, Bson::Boolean(false) | Bson::Null) && bson_f64(v) != Some(0.0)
            }
            "query" => match v {
                Bson::Document(q) => query = Some(q),
                _ => return Err(fail(14, "query must be an object".to_string())),
            },
            "key" => match v {
                Bson::String(k) if k.is_empty() => {
                    return Err(fail(
                        2,
                        "$geoNear parameter 'key' cannot be the empty string".to_string(),
                    ))
                }
                Bson::String(k) => key = Some(k.as_str()),
                other => {
                    return Err(fail(
                        14,
                        format!(
                            "$geoNear parameter 'key' must be of type string but found type: {}",
                            secantus_core::query::bson_type_name(other)
                        ),
                    ))
                }
            },
            "includeLocs" => match v {
                Bson::String(f) => include_locs = Some(f.as_str()),
                _ => {
                    return Err(fail(
                        16607,
                        "$geoNear requires that 'includeLocs' option is a String".to_string(),
                    ))
                }
            },
            "limit" | "num" => {
                return Err(fail(
                    if name == "limit" { 50858 } else { 50857 },
                    format!(
                        "$geoNear no longer supports the '{name}' parameter. Use a $limit stage \
                         instead."
                    ),
                ))
            }
            "uniqueDocs" => {}
            other => return Err(fail(2, format!("Unknown argument to $geoNear: {other}"))),
        }
    }
    let near =
        near.ok_or_else(|| fail(5860400, "$geoNear requires a 'near' argument".to_string()))?;
    // A GeoJSON point is on the sphere whatever `spherical` says.
    let geojson = matches!(near, Bson::Document(d) if d.contains_key("type"));
    let centre = if geojson {
        let d = near.as_document().expect("a GeoJSON object");
        match secantus_core::geoshape::geojson(d) {
            Ok(secantus_core::geoshape::Geom::Point(p)) => p,
            _ => {
                return Err(fail(
                    2,
                    "invalid argument in geo near query: type".to_string(),
                ))
            }
        }
    } else {
        let parts: Vec<&Bson> = match near {
            Bson::Array(a) => a.iter().collect(),
            Bson::Document(d) => d.values().collect(),
            _ => Vec::new(),
        };
        match (
            parts.first().and_then(|v| bson_f64(v)),
            parts.get(1).and_then(|v| bson_f64(v)),
        ) {
            (Some(x), Some(y)) => (x, y),
            _ => {
                let first = near.as_document().map(|d| d.keys().next());
                return Err(fail(
                    2,
                    match first {
                        Some(None) => "$geometry is required for geo near query".to_string(),
                        Some(Some(name)) => {
                            format!("invalid argument in geo near query: {name}")
                        }
                        None => "invalid argument in geo near query: 0".to_string(),
                    },
                ));
            }
        }
    };
    let radians = spherical && !geojson;
    let metres = |d: Option<f64>| d.map(|d| if radians { d * EARTH_RADIUS_METERS } else { d });
    if let Some(q) = query {
        if let Some((code, message)) = crate::near::misplaced_near(q) {
            return Err(fail(code, message));
        }
    }
    Ok(GeoNearStage {
        near: Near {
            centre,
            spherical: spherical || geojson,
            geojson,
            min: metres(min),
            max: metres(max),
        },
        radians,
        asked_spherical: spherical,
        distance_field,
        include_locs,
        key,
        query,
        multiplier,
    })
}

/// `$geoNear`: the documents nearest first, each with its distance.
///
/// A GeoJSON `near` measures on the sphere in metres and reads a `2dsphere`
/// index. A legacy point measures in the plane and reads a `2d` index, or
/// with `spherical: true` on the sphere in radians and reads either. Every
/// geometry the index holds is measured: a line or a polygon by its nearest
/// point.
fn apply_geo_near(
    spec: Option<&Bson>,
    docs: Vec<Document>,
    db: &str,
    coll: Option<&str>,
    vars: &Vars,
    storage: &dyn crate::storage::Storage,
) -> Result<Vec<Document>, CommandError> {
    let within = SUB_PIPELINE.with(|s| s.borrow().last().cloned());
    near_stage(spec, docs, db, coll, vars, storage, within.as_ref()).map_err(|mut e| {
        // Run for each document of the outer pipeline, the stage fails under
        // the outer command's executor prefix (measured 8.2.11, 2026-10-15).
        if let Some((_, Some(ns))) = &within {
            if !e.errmsg.starts_with("Executor error during") {
                e.errmsg = wrap_pipeline_error(e.errmsg, false, Some(ns));
            }
        }
        e
    })
}

#[allow(clippy::too_many_arguments)]
fn near_stage(
    spec: Option<&Bson>,
    docs: Vec<Document>,
    db: &str,
    coll: Option<&str>,
    vars: &Vars,
    storage: &dyn crate::storage::Storage,
    within: Option<&(SubPipeline, Option<String>)>,
) -> Result<Vec<Document>, CommandError> {
    let spec = spec
        .and_then(Bson::as_document)
        .ok_or_else(|| bad_value("$geoNear requires a document spec"))?;
    let stage = geo_near_stage(spec);
    // The index is looked for before the point is read.
    let bad_point = matches!(&stage, Err(e) if e.code == 5_860_401
        || e.errmsg.contains("geo near query"));
    if let (Some(c), true) = (coll, stage.is_ok() || bad_point) {
        if !storage.collection_exists(db, c).map_err(command_error)? {
            return Err(CommandError::new(
                26,
                "NamespaceNotFound",
                format!("$geoNear requires a geo index to run, but {db}.{c} does not exist"),
            ));
        }
        if bad_point && !spec.contains_key("key") {
            infer_geo_near_key(db, coll, storage)?;
        }
    }
    let stage = stage?;
    let key: String = match stage.key {
        Some(k) => k.to_string(),
        None => infer_geo_near_key(db, coll, storage)?,
    };
    let coll = coll.ok_or_else(|| bad_value("$geoNear requires a collection"))?;
    // The index has to be one this kind of point reads.
    let readable = |kind: &str| match kind {
        "2dsphere" => stage.near.spherical,
        "2d" => !stage.near.geojson,
        _ => false,
    };
    let indexes = storage.list_indexes(db, coll).map_err(command_error)?;
    let usable: Vec<(&Document, String)> = indexes
        .iter()
        .filter_map(|ix| {
            let kind = ix.get_document("key").ok()?.get_str(&key).ok()?;
            readable(kind).then(|| (ix, kind.to_string()))
        })
        .collect();
    if !usable.is_empty() {
        // A `2d` index hashes the centre before it reads anything. Inside a
        // `$lookup` mongod meets that while it tries plans, whatever their
        // number.
        let tried = matches!(within, Some((SubPipeline::Lookup, _)));
        crate::near::centre_hashes(&usable, stage.near.centre).map_err(|e| match e {
            crate::storage::StorageError::WriteError { code, errmsg, .. } => {
                let errmsg = if tried && !errmsg.starts_with(crate::near::MULTIPLANNER) {
                    format!("{}{errmsg}", crate::near::MULTIPLANNER)
                } else if errmsg.starts_with(crate::near::MULTIPLANNER) || within.is_some() {
                    errmsg
                } else {
                    wrap_pipeline_error(errmsg, false, Some(&format!("{db}.{coll}")))
                };
                CommandError::new(code, crate::util::error_code_name(code), errmsg)
            }
            other => command_error(other),
        })?;
    }
    if usable.is_empty() {
        // mongod parses the query before it plans, so an unknown top-level
        // operator is its 2, not the 291 (measured 8.2.11, 2026-10-15).
        if let Some(secantus_core::fallback::Fallback::Mongo { code, message, .. }) = stage
            .query
            .and_then(secantus_core::query::unknown_top_level_refusal)
        {
            return Err(CommandError::new(
                code,
                crate::util::error_code_name(code),
                message,
            ));
        }
        return Err(CommandError::new(
            291,
            "NoQueryExecutionPlans",
            geo_near_unplannable(
                &stage,
                spec,
                &key,
                db,
                coll,
                "unable to find index for $geoNear query",
            ),
        ));
    }
    let unit = if stage.radians {
        secantus_core::geoshape::EARTH_RADIUS_METERS
    } else {
        1.0
    };
    let mut scored: Vec<(f64, bool, Document)> = Vec::new();
    for doc in docs {
        if let Some(q) = stage.query {
            if !secantus_core::query::matches(&doc, q, vars, None).map_err(|f| match f {
                secantus_core::fallback::Fallback::Mongo { code, message, .. } => {
                    CommandError::new(code, crate::util::error_code_name(code), message)
                }
                _ => bad_value("query uses a construct the Rust server does not support"),
            })? {
                continue;
            }
        }
        let Some(value) = secantus_core::get_path(&doc, &key).cloned() else {
            continue;
        };
        let Some(d) = stage
            .near
            .distance(&value)
            .filter(|d| stage.near.admits(*d))
        else {
            continue;
        };
        let shaped =
            matches!(&value, Bson::Document(g) if g.get_str("type").is_ok_and(|t| t != "Point"));
        let mut out = doc;
        if let Some(field) = stage.distance_field {
            set_field_path(&mut out, field, Bson::Double(d / unit * stage.multiplier));
        }
        if let Some(field) = stage.include_locs {
            set_field_path(&mut out, field, value);
        }
        scored.push((d, shaped, out));
    }
    if scored.is_empty() {
        return Ok(Vec::new());
    }
    let refused =
        secantus_core::aggregate::run_path_refusal("$geoNear", &Bson::Document(spec.clone()));
    if let Some((code, message)) = refused.as_ref().and_then(Fallback::as_mongo) {
        // The outer command's prefix is the caller's to add.
        let ns = format!("{db}.{coll}");
        let outer = within.is_some_and(|(_, ns)| ns.is_some());
        return Err(CommandError::new(
            code,
            crate::util::error_code_name(code),
            wrap_pipeline_error(message.to_string(), false, (!outer).then_some(ns.as_str())),
        ));
    }
    scored.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    // mongod's own order: its ring search over the index, which leaves
    // documents at one distance as its queue does.
    if let Some(rank) = geo_near_ranks(&stage, &key, db, coll, storage)? {
        let at = |d: &Document| {
            d.get("_id")
                .and_then(|id| secantus_core::sortkey::encode_value(id, None).ok())
                .and_then(|id| rank.get(&id).copied())
                .unwrap_or(usize::MAX)
        };
        scored.sort_by_key(|(_, _, d)| at(d));
    }
    Ok(scored.into_iter().map(|(_, _, d)| d).collect())
}

/// A leading `$geoNear`, read as the cursor asks (RM-347): what its
/// search measures and what it gives each document it returns.
pub(crate) struct GeoNearRead {
    pub near: secantus_core::geoshape::Near,
    pub key: String,
    pub query: Document,
    distance_field: Option<String>,
    include_locs: Option<String>,
    /// What a distance is divided by to be given in the stage's units.
    unit: f64,
    multiplier: f64,
}

impl GeoNearRead {
    /// `doc` as the stage returns it: with its distance and its location
    /// in the fields the stage names. `None`: it holds nothing the stage
    /// measures within its bounds.
    pub(crate) fn annotate(&self, mut doc: Document) -> Option<Document> {
        let value = secantus_core::get_path(&doc, &self.key).cloned()?;
        let d = self
            .near
            .distance(&value)
            .filter(|d| self.near.admits(*d))?;
        if let Some(field) = &self.distance_field {
            set_field_path(
                &mut doc,
                field,
                Bson::Double(d / self.unit * self.multiplier),
            );
        }
        if let Some(field) = &self.include_locs {
            set_field_path(&mut doc, field, value);
        }
        Some(doc)
    }
}

/// The `$geoNear` `spec` over `db.coll` as a read the cursor makes, when
/// the stage is one mongod runs: `None` when it refuses it, which the read
/// of the whole pipeline then reports as it does.
pub(crate) fn geo_near_read(
    spec: &Bson,
    db: &str,
    coll: &str,
    storage: &dyn crate::storage::Storage,
) -> Option<GeoNearRead> {
    if secantus_core::aggregate::run_path_refusal("$geoNear", spec).is_some() {
        return None;
    }
    // Every refusal the stage makes before it reads a document.
    near_stage(
        Some(spec),
        Vec::new(),
        db,
        Some(coll),
        &Vars::new(),
        storage,
        None,
    )
    .ok()?;
    let stage = geo_near_stage(spec.as_document()?).ok()?;
    let key = match stage.key {
        Some(k) => k.to_string(),
        None => infer_geo_near_key(db, Some(coll), storage).ok()?,
    };
    Some(GeoNearRead {
        near: stage.near,
        key,
        query: stage.query.cloned().unwrap_or_default(),
        distance_field: stage.distance_field.map(str::to_string),
        include_locs: stage.include_locs.map(str::to_string),
        unit: if stage.radians {
            secantus_core::geoshape::EARTH_RADIUS_METERS
        } else {
            1.0
        },
        multiplier: stage.multiplier,
    })
}

/// mongod's message for a `$geoNear` it could not plan, for `reason`.
fn geo_near_unplannable(
    stage: &GeoNearStage<'_>,
    spec: &Document,
    key: &str,
    db: &str,
    coll: &str,
    reason: &str,
) -> String {
    let max = match spec.get("maxDistance").and_then(bson_f64) {
        Some(m) => crate::crud::fmt_g(m),
        None => "1.79769e+308".to_string(),
    };
    let collation = secantus_core::collation::active()
        .map_or_else(|| doc! {"locale": "simple"}, |c| c.spec().clone());
    let collation = crate::explain::printed_value(&Bson::Document(collation));
    format!(
        "error processing query: ns={db}.{coll}Tree: {}\nSort: {{}}\nProj: {{}}\nCollation: \
         {collation}\n planner returned error :: caused by :: {reason}",
        crate::near::tree(
            stage.query,
            &format!(
                "GEONEAR  field={key} maxdist={max} isNearSphere={}",
                i32::from(stage.asked_spherical)
            )
        )
    )
}

/// mongod's refusal of a leading `$geoNear`, with no hint, over a compound
/// index none of the query's predicates bounds the leading field of
/// (`explain::plan::near_refusal`): 291 either way, "unable to find index
/// for $geoNear query" or "No query solutions".
pub(crate) fn check_geo_near_plan(
    spec: &Bson,
    db: &str,
    coll: &str,
    storage: &dyn crate::storage::Storage,
) -> Result<(), CommandError> {
    let Some(spec) = spec.as_document() else {
        return Ok(());
    };
    // A stage that is not well formed, or is refused for another reason,
    // says so where it runs.
    let Ok(stage) = geo_near_stage(spec) else {
        return Ok(());
    };
    if stage
        .query
        .and_then(secantus_core::query::unknown_top_level_refusal)
        .is_some()
    {
        return Ok(());
    }
    let key = match stage.key {
        Some(k) => k.to_string(),
        None => match infer_geo_near_key(db, Some(coll), storage) {
            Ok(key) => key,
            // No index to read (measured 8.2.11, 2026-12-29: at every
            // verbosity of `explain`). A collection that is not there is
            // said so where the stage runs (26, RM-1047).
            Err(e) if e.code == 27 => {
                return match storage.collection_exists(db, coll).map_err(command_error)? {
                    true => Err(e),
                    false => Ok(()),
                }
            }
            Err(_) => return Ok(()),
        },
    };
    let readable = |kind: &str| match kind {
        "2dsphere" => stage.near.spherical,
        "2d" => !stage.near.geojson,
        _ => false,
    };
    let indexes = storage.list_indexes(db, coll).map_err(command_error)?;
    let usable = indexes.iter().any(|ix| {
        ix.get_document("key")
            .ok()
            .and_then(|k| k.get_str(&key).ok())
            .is_some_and(readable)
    });
    if !usable {
        return Ok(());
    }
    let catalog =
        crate::explain::catalog_of_collection(storage, db, coll).map_err(command_error)?;
    let empty = Document::new();
    let query = stage.query.unwrap_or(&empty);
    let canonical = crate::explain::parsed_query(query);
    let implies = |partial: &Document| storage.query_implies_partial(query, partial);
    match crate::explain::near_refusal(&canonical, &key, &stage.near, &catalog, &implies, None) {
        Some(why) => Err(CommandError::new(
            291,
            "NoQueryExecutionPlans",
            geo_near_unplannable(&stage, spec, &key, db, coll, why.message()),
        )),
        None => Ok(()),
    }
}

/// The query a leading `$geoNear` plans, as mongod's `$geoNearCursor`
/// does: the stage's `query` and a near leaf on its key (`$nearSphere`
/// under `spherical: true`, `$near` otherwise; the stage's `minDistance`
/// and `maxDistance` as doubles beside the point). The first document is
/// the filter this server's planner reads (a GeoJSON point under
/// `$geometry`), the second the `parsedQuery` mongod lists (measured
/// 8.2.11, RM-787). `None`: a stage that is not well formed, which says so
/// where it runs.
pub(crate) fn geo_near_cursor_query(
    spec: &Document,
    db: &str,
    coll: &str,
    storage: &dyn crate::storage::Storage,
) -> Option<(Document, Document)> {
    let stage = geo_near_stage(spec).ok()?;
    let key = match stage.key {
        Some(k) => k.to_string(),
        None => infer_geo_near_key(db, Some(coll), storage).ok()?,
    };
    let near = spec.get("near")?.clone();
    let op = if stage.asked_spherical {
        "$nearSphere"
    } else {
        "$near"
    };
    let mut bounds = Document::new();
    for (name, op_name) in [
        ("minDistance", "$minDistance"),
        ("maxDistance", "$maxDistance"),
    ] {
        if let Some(n) = spec.get(name).and_then(bson_f64) {
            bounds.insert(op_name, n);
        }
    }
    let mut listed = doc! { op: near.clone() };
    listed.extend(bounds.clone());
    let planned = match &near {
        Bson::Document(_) => {
            let mut g = doc! { "$geometry": near };
            g.extend(bounds);
            doc! { op: g }
        }
        _ => listed.clone(),
    };
    let empty = Document::new();
    let query = stage.query.unwrap_or(&empty);
    let mut clauses: Vec<Bson> = Vec::new();
    let canonical = crate::explain::parsed_query(query);
    match canonical.get_array("$and") {
        Ok(items) if canonical.len() == 1 => clauses.extend(items.iter().cloned()),
        _ => clauses.extend(
            canonical
                .iter()
                .map(|(k, v)| Bson::Document(doc! { k.clone(): v.clone() })),
        ),
    }
    let leaf = doc! { key.clone(): listed };
    let parsed = if clauses.is_empty() {
        leaf
    } else {
        clauses.push(Bson::Document(leaf));
        doc! { "$and": clauses }
    };
    let leaf = Bson::Document(doc! { key: planned });
    let filter = if query.is_empty() {
        leaf.as_document()?.clone()
    } else {
        doc! { "$and": [Bson::Document(query.clone()), leaf] }
    };
    Some((filter, parsed))
}

/// mongod's refusals of a leading `$geoNear` under the command's `hint`
/// (measured, 8.2.11): a `$natural` hint is 2, a hint naming no index is 2
/// with the query, a hint to an index that cannot answer the stage 291.
/// A `$geoNear` hinted to a geo index it reads, whose `query` bounds no
/// field ahead of the geo one, is planned by mongod as a scan of the hinted
/// index, not a near search: the first document that scan returns carries no
/// distance, and the aggregate fails on it with 9911902 (measured 8.2.11,
/// 2026-11-29, RM-786). No document matching: the empty answer.
fn check_hinted_whole_index_scan(
    stage: &GeoNearStage<'_>,
    key: &str,
    hint: &Bson,
    db: &str,
    coll: &str,
    storage: &dyn crate::storage::Storage,
) -> Result<(), CommandError> {
    if stage
        .query
        .and_then(secantus_core::query::unknown_top_level_refusal)
        .is_some()
    {
        return Ok(());
    }
    let catalog =
        crate::explain::catalog_of_collection(storage, db, coll).map_err(command_error)?;
    let empty = Document::new();
    let query = stage.query.unwrap_or(&empty);
    let canonical = crate::explain::parsed_query(query);
    let implies = |partial: &Document| storage.query_implies_partial(query, partial);
    if crate::explain::near_refusal(&canonical, key, &stage.near, &catalog, &implies, None)
        .is_none()
    {
        return Ok(());
    }
    let Some(index) =
        crate::explain::geo::hinted_geo(storage, db, coll, Some(hint)).map_err(command_error)?
    else {
        return Ok(());
    };
    let Some(matched) = storage
        .matching_rows(db, coll, query, None, None, &Vars::new())
        .map_err(command_error)?
    else {
        return Ok(());
    };
    let mut rows = matched.rows;
    rows.sort_unstable_by_key(|(recordid, _)| recordid.clone());
    let scan = crate::explain::geo::scan(storage, db, coll, query, Some(index), true)
        .map_err(command_error)?;
    let first = match scan.and_then(|scan| scan.order(rows.clone())) {
        Some(ordered) => ordered.into_iter().next(),
        None => rows.into_iter().next(),
    };
    let Some((_, blob)) = first else {
        return Ok(());
    };
    let doc = secantus_core::bsondoc::from_bytes(&blob).map_err(|e| {
        CommandError::new(
            1,
            "InternalError",
            format!("failed to decode document: {e}"),
        )
    })?;
    Err(CommandError::new(
        9911902,
        crate::util::error_code_name(9911902),
        wrap_pipeline_error(
            format!(
                "Query returned a document that is unexpectedly missing the geoNear \
                 distance: {}",
                secantus_core::aggregate::render_value_compact(&Bson::Document(doc))
            ),
            false,
            Some(&format!("{db}.{coll}")),
        ),
    ))
}

pub(crate) fn check_geo_near_hint(
    spec: &Bson,
    hint: &Bson,
    db: &str,
    coll: &str,
    storage: &dyn crate::storage::Storage,
) -> Result<(), CommandError> {
    let Some(spec) = spec.as_document() else {
        return Ok(());
    };
    if matches!(hint, Bson::Document(d) if d.is_empty()) {
        return Ok(());
    }
    let stage = geo_near_stage(spec)?;
    let key: String = match stage.key {
        Some(k) => k.to_string(),
        None => infer_geo_near_key(db, Some(coll), storage)?,
    };
    if matches!(hint, Bson::Document(d) if d.contains_key("$natural")) {
        return Err(CommandError::new(
            2,
            "BadValue",
            "geoNear expression not allowed with $natural hint",
        ));
    }
    let specs = storage.list_indexes(db, coll).map_err(command_error)?;
    let named = specs.iter().find(|s| match hint {
        Bson::String(name) => s.get_str("name") == Ok(name),
        Bson::Document(k) => s
            .get_document("key")
            .is_ok_and(|key| secantus_core::order::same_key_pattern(key, k)),
        _ => false,
    });
    if let Some(refused @ crate::util::HintRefusal::Ambiguous(..)) =
        crate::util::hint_refusal(storage, db, coll, Some(hint))
    {
        return Err(
            refused.error(|reason| geo_near_unplannable(&stage, spec, &key, db, coll, reason))
        );
    }
    let Some(named) = named else {
        return Err(CommandError::new(
            2,
            "BadValue",
            geo_near_unplannable(
                &stage,
                spec,
                &key,
                db,
                coll,
                "hint provided does not correspond to an existing index",
            ),
        ));
    };
    let readable = named
        .get_document("key")
        .ok()
        .and_then(|k| k.get_str(&key).ok())
        .is_some_and(|kind| match kind {
            "2dsphere" => stage.near.spherical,
            "2d" => !stage.near.geojson,
            _ => false,
        });
    if readable {
        return check_hinted_whole_index_scan(&stage, &key, hint, db, coll, storage);
    }
    Err(CommandError::new(
        291,
        "NoQueryExecutionPlans",
        geo_near_unplannable(
            &stage,
            spec,
            &key,
            db,
            coll,
            "unable to find index for $geoNear query",
        ),
    ))
}

/// Where each document of the collection comes in mongod's `$geoNear`, by
/// its `_id`, or `None` when the search is not replayed here.
fn geo_near_ranks(
    stage: &GeoNearStage<'_>,
    key: &str,
    db: &str,
    coll: &str,
    storage: &dyn crate::storage::Storage,
) -> Result<Option<std::collections::HashMap<Vec<u8>, usize>>, CommandError> {
    let Some(index) = crate::explain::geo::near_index(storage, db, coll, key, &stage.near)
        .map_err(command_error)?
    else {
        return Ok(None);
    };
    let Some(all) = storage
        .collection_at_most(db, coll, 2000)
        .map_err(command_error)?
    else {
        return Ok(None);
    };
    let docs: Option<Vec<Document>> = all
        .iter()
        .map(|(_, blob)| secantus_core::bsondoc::from_bytes(blob).ok())
        .collect();
    let Some(docs) = docs else {
        return Ok(None);
    };
    let multikey =
        crate::explain::geo::multikey_fields(storage, db, coll, &index).map_err(command_error)?;
    let Some(order) =
        crate::explain::geo::geo_near_order(&index, &multikey, &stage.near, stage.query, &docs)
    else {
        return Ok(None);
    };
    Ok(Some(
        order
            .into_iter()
            .enumerate()
            .filter_map(|(rank, i)| {
                let id = docs[i].get("_id")?;
                Some((secantus_core::sortkey::encode_value(id, None).ok()?, rank))
            })
            .collect(),
    ))
}

/// The field `$geoNear` measures when the stage names none: that of the
/// collection's `2d` index when it has one, else of its `2dsphere` index.
/// Two of a kind is mongod's refusal.
fn infer_geo_near_key(
    db: &str,
    coll: Option<&str>,
    storage: &dyn crate::storage::Storage,
) -> Result<String, CommandError> {
    let coll = coll.ok_or_else(|| bad_value("$geoNear requires a collection"))?;
    let indexes = storage.list_indexes(db, coll).map_err(command_error)?;
    let fields = |kind: &str| -> Vec<String> {
        indexes
            .iter()
            .filter_map(|ix| ix.get_document("key").ok())
            .flat_map(|key| key.iter())
            .filter(|(_, v)| matches!(v, Bson::String(s) if s == kind))
            .map(|(field, _)| field.clone())
            .collect()
    };
    let not_found = |text: String| CommandError::new(27, "IndexNotFound", text);
    for kind in ["2d", "2dsphere"] {
        let mut found = fields(kind);
        match found.len() {
            0 => {}
            1 => return Ok(found.remove(0)),
            _ => {
                return Err(not_found(format!(
                    "There is more than one {kind} index on {db}.{coll}; unsure which to use for \
                     $geoNear"
                )))
            }
        }
    }
    Err(not_found(
        "$geoNear requires a 2d or 2dsphere index, but none were found".to_string(),
    ))
}

/// `$collStats` — first-stage collection statistics. Minimal but driver-faithful
/// shape (mirrors `aggregate._stage_coll_stats`): `ns` / `host` / `localTime`,
/// plus `storageStats` / `latencyStats` / `count` sub-docs when requested.
fn apply_coll_stats(
    spec: Option<&Bson>,
    db: &str,
    coll: Option<&str>,
    storage: &dyn crate::storage::Storage,
) -> Result<Vec<Document>, CommandError> {
    let coll = coll.ok_or_else(|| bad_value("$collStats requires a collection"))?;
    let spec = coll_stats_spec(spec)?;
    let spec = Some(&spec);
    let ns_text = format!("{db}.{coll}");
    let missing = |what: &str| {
        CommandError::new(
            26,
            "NamespaceNotFound",
            format!(
                "Executor error during aggregate command on namespace: {ns_text} :: caused by \
                 :: Unable to retrieve {what} in $collStats stage :: caused by :: Collection \
                 [{ns_text}] not found."
            ),
        )
    };
    let exists = crate::stats_admin::has_stats(storage, db, coll);
    // A time-series collection's statistics are its buckets': their
    // namespace, and how many there are.
    let buckets = if storage
        .get_collection_options(db, coll)
        .is_ok_and(|o| o.contains_key("timeseries"))
    {
        Some(crate::ts_buckets::of_collection(storage, db, coll)?.len() as i64)
    } else {
        None
    };
    let count = match buckets {
        Some(n) => n,
        // The size storer's record count, as mongod's (RM-191).
        None => {
            storage
                .collection_sizes(db, coll)
                .map_err(command_error)?
                .records
        }
    };
    let ns = match buckets {
        Some(_) => format!("{db}.{}{coll}", crate::ts_buckets::BUCKETS_PREFIX),
        None => format!("{db}.{coll}"),
    };
    let mut out = doc! {
        "ns": ns,
        "host": "secantus",
        "localTime": bson::DateTime::now(),
    };
    if let Some(Bson::Document(options)) = spec.and_then(|s| s.get("storageStats")) {
        if !exists {
            return Err(missing("storageStats"));
        }
        let scale = options
            .get("scale")
            .and_then(crate::util::as_i64)
            .unwrap_or(1);
        let storage_stats = crate::stats_admin::storage_stats(storage, db, coll, scale)?;
        out.insert("storageStats", storage_stats);
    }
    if let Some(Bson::Document(options)) = spec.and_then(|s| s.get("latencyStats")) {
        let histograms = options.get_bool("histograms").unwrap_or(false);
        out.insert(
            "latencyStats",
            crate::topstats::latency_stats(&ns_text, histograms),
        );
    }
    if spec.is_some_and(|s| s.contains_key("count")) {
        if !exists {
            return Err(missing("count"));
        }
        out.insert("count", crate::admin::int_bson(count));
    }
    Ok(vec![out])
}

/// A `$collStats` specification, checked as mongod's parser checks it
/// (8.2.11): a document of the sections it knows, each a document, with a
/// `storageStats.scale` of 1 or more and a boolean `histograms`.
fn coll_stats_spec(spec: Option<&Bson>) -> Result<Document, CommandError> {
    let wrong = |path: &str, value: &Bson, expected: &str| {
        CommandError::new(
            14,
            "TypeMismatch",
            format!(
                "BSON field '{path}' is the wrong type '{}', expected {expected}",
                secantus_core::query::bson_type_name(value)
            ),
        )
    };
    let spec = match spec {
        Some(Bson::Document(spec)) => spec,
        other => {
            let shown =
                other.map_or_else(|| "null".to_string(), secantus_core::query::bson_value_repr);
            return Err(CommandError::new(
                5447000,
                "Location5447000",
                format!("$collStats must take a nested object but found: $collStats: {shown}"),
            ));
        }
    };
    for (key, value) in spec {
        let path = format!("$collStats.{key}");
        match (key.as_str(), value) {
            (
                "latencyStats" | "storageStats" | "count" | "queryExecStats" | "operationStats",
                Bson::Document(section),
            ) => match (
                key.as_str(),
                section.get("scale"),
                section.get("histograms"),
            ) {
                ("storageStats", Some(scale), _) if !matches!(scale, Bson::Null) => {
                    let Some(n) = crate::util::as_i64(scale).filter(|_| {
                        matches!(
                            scale,
                            Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
                        )
                    }) else {
                        return Err(wrong(
                            &format!("{path}.scale"),
                            scale,
                            "types '[decimal, double, int, long]'",
                        ));
                    };
                    if n < 1 {
                        return Err(bad_value(format!(
                            "BSON field 'scale' value must be >= 1, actual value '{n}'"
                        )));
                    }
                }
                ("latencyStats", _, Some(flag)) if !matches!(flag, Bson::Boolean(_)) => {
                    return Err(CommandError::new(
                        14,
                        "TypeMismatch",
                        format!(
                            "Field 'histograms' should be a boolean value, but found: {}",
                            secantus_core::query::bson_type_name(flag)
                        ),
                    ));
                }
                _ => {}
            },
            (
                "latencyStats" | "storageStats" | "count" | "queryExecStats" | "operationStats",
                Bson::Null,
            ) => {}
            (
                "latencyStats" | "storageStats" | "count" | "queryExecStats" | "operationStats",
                v,
            ) => return Err(wrong(&path, v, "type 'object'")),
            ("targetAllNodes" | "$_requestOnTimeseriesView", _) => {}
            _ => {
                return Err(CommandError::new(
                    40415,
                    "IDLUnknownField",
                    format!("BSON field '{path}' is an unknown field."),
                ));
            }
        }
    }
    Ok(spec.clone())
}

/// `$indexStats` — one doc per index (mirrors `aggregate._stage_index_stats`).
fn apply_index_stats(
    spec: Option<&Bson>,
    db: &str,
    coll: Option<&str>,
    storage: &dyn crate::storage::Storage,
) -> Result<Vec<Document>, CommandError> {
    if !matches!(spec, Some(Bson::Document(d)) if d.is_empty()) {
        return Err(CommandError::new(
            28803,
            "Location28803",
            "The $indexStats stage specification must be an empty object",
        ));
    }
    let coll = coll.ok_or_else(|| bad_value("$indexStats requires a collection"))?;
    let mut indexes = storage.list_indexes(db, coll).map_err(command_error)?;
    // A time-series collection has no `_id` index.
    if storage
        .get_collection_options(db, coll)
        .is_ok_and(|o| o.contains_key("timeseries"))
    {
        indexes.retain(|ix| ix.get_str("name") != Ok("_id_"));
    }
    // An index still being built is listed too, `building: true` (mongod
    // 8.2.11, RM-321).
    let building = crate::admin::building_indexes(storage, db, coll);
    Ok(indexes
        .into_iter()
        .map(|ix| (ix, false))
        .chain(building.into_iter().map(|ix| (ix, true)))
        .map(|(ix, is_building)| {
            // The index as `listIndexes` shows it, less what only the
            // catalog keeps.
            let mut spec = doc! {
                "v": 2_i32,
                "key": ix.get_document("key").cloned().unwrap_or_default(),
                "name": ix.get_str("name").unwrap_or("").to_string(),
            };
            for (option, value) in &ix {
                if !matches!(option.as_str(), "v" | "key" | "name" | "ns")
                    && !crate::admin::INDEX_CATALOG_ONLY.contains(&option.as_str())
                {
                    spec.insert(option.clone(), value.clone());
                }
            }
            let name = ix.get_str("name").unwrap_or("").to_string();
            // Each plan that read the index, since it was made or this
            // process began, whichever was later.
            let (ops, since) = storage.index_use(db, coll, &name).unwrap_or((0, None));
            let mut out = doc! {
                "name": name,
                "key": ix.get_document("key").cloned().unwrap_or_default(),
                "host": "secantus",
                "accesses": {
                    "ops": ops,
                    "since": since.unwrap_or_else(crate::handshake::process_started),
                },
                "spec": spec,
            };
            if is_building {
                out.insert("building", true);
            }
            out
        })
        .collect())
}

/// The `validator` a `$out` / `$merge` holds what it writes into `coll` to:
/// none when the command bypasses it (`bypassDocumentValidation`), or when
/// `validationAction` is not `"error"`, its default.
pub(crate) fn target_validator(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    bypass: bool,
) -> Result<Option<Document>, CommandError> {
    if bypass {
        return Ok(None);
    }
    let opts = storage
        .get_collection_options(db, coll)
        .map_err(command_error)?;
    let enforced = opts.get_str("validationAction").unwrap_or("error") == "error";
    Ok(match opts.get_document("validator") {
        Ok(v) if enforced && !v.is_empty() => Some(v.clone()),
        _ => None,
    })
}

/// Refuse `doc` with `DocumentValidationFailure` (121) if `validator` does.
pub(crate) fn enforce_validator(validator: &Document, doc: &Document) -> Result<(), CommandError> {
    // A validator no interrupt reaches (RM-313).
    let _opaque = secantus_core::deadline::opaque();
    if secantus_core::query::matches(doc, validator, &Vars::new(), None).unwrap_or(false) {
        return Ok(());
    }
    // The `errInfo` an insert carries.
    let mut e = CommandError::new(
        121,
        "DocumentValidationFailure",
        "Document failed validation",
    );
    let mut extra = Document::new();
    extra.insert(
        "errInfo",
        crate::crud::validation_error_info(validator, doc),
    );
    e.extra = Some(Box::new(extra));
    Err(e)
}

/// Resolve `$out`'s target. Accepts `"coll"` or `{db, coll}`.
pub(crate) fn out_target(spec: Option<&Bson>, db: &str) -> Result<(String, String), CommandError> {
    match spec {
        // An EMPTY collection name is not a namespace. It used to be accepted
        // and the stage wrote to a nameless collection, reporting success --
        // a `$out` that silently did nothing. mongod renders the namespace with
        // the collection half empty, so the database name stands alone (73).
        Some(Bson::String(c)) if c.is_empty() => Err(CommandError::new(
            73,
            "InvalidNamespace",
            format!("Invalid $out target namespace, {db}"),
        )),
        Some(Bson::String(c)) => out_name(db.to_string(), c.clone()),
        Some(Bson::Document(d)) => {
            let wrong_type = |field: &str, value: &Bson, expected: &str| {
                CommandError::new(
                    14,
                    "TypeMismatch",
                    format!(
                        "BSON field '$out.{field}' is the wrong type '{}', expected type \
                         '{expected}'",
                        secantus_core::query::bson_type_name(value)
                    ),
                )
            };
            let (mut out_db, mut out_coll) = (None, None);
            for (key, value) in d {
                match (key.as_str(), value) {
                    ("db", Bson::String(s)) => out_db = Some(s.clone()),
                    ("coll", Bson::String(s)) => out_coll = Some(s.clone()),
                    ("db" | "coll", Bson::Null) => {}
                    ("db" | "coll", other) => return Err(wrong_type(key, other, "string")),
                    ("timeseries", Bson::Document(_) | Bson::Null) => {}
                    ("timeseries", other) => return Err(wrong_type(key, other, "object")),
                    _ => {}
                }
            }
            let coll = out_coll.ok_or_else(|| bad_value("$out target document requires 'coll'"))?;
            // The document form names its database: it is not optional
            // (measured 8.2.11, 2026-10-13; the current one was assumed).
            let Some(out_db) = out_db else {
                return Err(CommandError::new(
                    40414,
                    "IDLFailedToParse",
                    "BSON field '$out.db' is missing but a required field",
                ));
            };
            if out_db.is_empty() {
                return Err(CommandError::new(
                    73,
                    "InvalidNamespace",
                    format!("Invalid $out target namespace, .{coll}"),
                ));
            }
            if coll.is_empty() {
                return Err(CommandError::new(
                    73,
                    "InvalidNamespace",
                    format!("Invalid $out target namespace, {out_db}"),
                ));
            }
            out_name(out_db, coll)
        }
        _ => Err(bad_value("$out requires a collection name or {db, coll}")),
    }
}

/// A `$out` target mongod will not write: a name no collection can have, or
/// one of the system's own. These were written.
fn out_name(db: String, coll: String) -> Result<(String, String), CommandError> {
    if coll.starts_with('.') {
        return Err(CommandError::new(
            73,
            "InvalidNamespace",
            format!("Collection names cannot start with '.': {coll}"),
        ));
    }
    if coll.starts_with("system.") {
        return Err(CommandError::new(
            17385,
            "Location17385",
            format!("Can't $out to special collection: {coll}"),
        ));
    }
    if is_internal_db(&db) {
        return Err(CommandError::new(
            31321,
            "Location31321",
            format!("Can't $out to internal database: {db}"),
        ));
    }
    let refused = if coll.contains('$') {
        Some(format!("Invalid collection name: {coll}"))
    } else {
        crate::admin::invalid_write_namespace(&db, &coll).map(|e| e.errmsg)
    };
    match refused {
        Some(reason) => Err(CommandError::new(
            20,
            "IllegalOperation",
            format!("error with target namespace: {reason}"),
        )),
        None => Ok((db, coll)),
    }
}

/// mongod's `NamespaceString::isOnInternalDb`: `$out` and `$merge` refuse
/// to write to these databases (31321 / 31320, measured 8.2.11).
pub(crate) fn is_internal_db(db: &str) -> bool {
    matches!(db, "admin" | "local" | "config")
}

/// The most statements one write command takes, which is as many as mongod
/// puts in one of the stage's batches.
pub(crate) const MERGE_BATCH: usize = 100_000;

/// The write rounds mongod 8.2.11 takes inserting a `whenMatched: "fail"`
/// batch of `batch` documents, unordered, of which those at `failed` are
/// duplicates (measured 2026-10-24, 27 shapes). It tries the whole batch at
/// once, and a duplicate rolls that back -- a round, not taken for a batch
/// of one. Then it inserts again from the start of what is left: each try
/// commits up to the next duplicate and ends there, a round each, and the
/// run after the last duplicate is one more. One round when nothing fails.
pub(crate) fn merge_fail_rounds(batch: usize, failed: &[usize]) -> usize {
    let Some(&last) = failed.iter().max() else {
        return 1;
    };
    let whole = usize::from(batch > 1);
    let mut positions: Vec<usize> = failed.to_vec();
    positions.sort_unstable();
    positions.dedup();
    whole + positions.len() + usize::from(last + 1 < batch)
}

#[cfg(test)]
mod merge_fail_rounds_tests {
    use super::merge_fail_rounds;

    /// mongod 8.2.11's global IX count for each shape, 2026-10-24.
    #[test]
    fn matches_mongod() {
        let measured: &[(usize, &[usize], usize)] = &[
            (1, &[0], 1),
            (2, &[0], 3),
            (2, &[1], 2),
            (3, &[0], 3),
            (3, &[1], 3),
            (3, &[2], 2),
            (4, &[0, 2], 4),
            (4, &[1], 3),
            (4, &[3], 2),
            (4, &[0, 1, 2, 3], 5),
            (6, &[0], 3),
            (6, &[5], 2),
            (6, &[2, 4], 4),
            (8, &[0], 3),
            (8, &[6], 3),
            (8, &[7], 2),
            (8, &[1, 2], 4),
            (8, &[1, 5], 4),
            (8, &[0, 7], 3),
            (8, &[3, 4, 5], 5),
            (5, &[0, 1, 2, 3, 4], 6),
            (3, &[0, 1], 4),
            (4, &[], 1),
        ];
        for (batch, failed, rounds) in measured {
            assert_eq!(
                merge_fail_rounds(*batch, failed),
                *rounds,
                "{batch} {failed:?}"
            );
        }
    }
}

/// A write error, or a failed reply, as the error a stage raises: its code
/// and message, and whatever else it carried (`keyPattern`, `errInfo`).
pub(crate) fn write_error_of(error: &Document) -> CommandError {
    let code = crate::util::as_i64_field(error, "code") as i32;
    let errmsg = error.get_str("errmsg").unwrap_or("write failed");
    let mut extra = error.clone();
    for key in [
        "index",
        "code",
        "codeName",
        "errmsg",
        "ok",
        "n",
        "nModified",
    ] {
        extra.remove(key);
    }
    let e = CommandError::new(code, crate::util::error_code_name(code), errmsg);
    if extra.is_empty() {
        e
    } else {
        e.with_extra(extra)
    }
}

/// Insert into a stage's target, failing on the first document the storage
/// refuses. `Storage::insert` REPORTS a refused document in its result rather
/// than failing, and dropping that result lost the document without a word.
pub(crate) fn insert_or_fail(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    docs: Vec<Vec<u8>>,
) -> Result<(), CommandError> {
    let (_, errors) = storage
        .insert(db, coll, docs, true)
        .map_err(command_error)?;
    match errors.into_iter().next() {
        Some(first) => Err(write_error_of(&first)),
        None => Ok(()),
    }
}

/// `$merge` `whenMatched`: either a named mode or an inline aggregation pipeline
/// applied to each matched document (with the incoming doc bound to `$$new`).
pub(crate) enum WhenMatched {
    Mode(String),
    Pipeline(Vec<Bson>),
}

/// A `$merge` stage as given: where it writes, the fields that pair a
/// document with one already there, what to do with each kind, and the
/// stage's own variables.
pub(crate) struct MergeSpec {
    pub(crate) db: String,
    pub(crate) coll: String,
    pub(crate) on: Vec<String>,
    pub(crate) matched: WhenMatched,
    pub(crate) not_matched: String,
    pub(crate) let_vars: Option<Document>,
}

/// Parse `$merge`'s spec, refusing what mongod refuses in the order it
/// refuses it (measured 8.2.11, 2026-10-13): each field as the document has
/// it, then `whenNotMatched`'s value, the pair of modes, and `let`.
pub(crate) fn merge_spec(spec: Option<&Bson>, db: &str) -> Result<MergeSpec, CommandError> {
    let located = |code: i32, msg: String| CommandError::new(code, format!("Location{code}"), msg);
    let wrong_type = |path: &str, value: &Bson, expected: &str| {
        CommandError::new(
            14,
            "TypeMismatch",
            format!(
                "BSON field '{path}' is the wrong type '{}', expected type '{expected}'",
                secantus_core::query::bson_type_name(value)
            ),
        )
    };
    let fields = match spec {
        // Empty target: not a namespace. mongod QUOTES it here and does not in
        // `$out` -- the two messages really are shaped differently.
        Some(Bson::String(c)) if c.is_empty() => {
            return Err(CommandError::new(
                73,
                "InvalidNamespace",
                format!("Invalid $merge target namespace: '{db}'"),
            ));
        }
        Some(Bson::String(c)) => {
            return Ok(MergeSpec {
                db: db.to_string(),
                coll: c.clone(),
                on: vec!["_id".to_string()],
                matched: WhenMatched::Mode("merge".to_string()),
                not_matched: "insert".to_string(),
                let_vars: None,
            })
        }
        Some(Bson::Document(d)) => d,
        _ => return Err(bad_value("$merge requires a string or document spec")),
    };
    let mut target: Option<(String, String)> = None;
    let mut on = vec!["_id".to_string()];
    let mut matched = WhenMatched::Mode("merge".to_string());
    let mut not_matched = "insert".to_string();
    let mut let_vars: Option<Document> = None;
    for (key, value) in fields {
        match key.as_str() {
            "into" => match value {
                Bson::String(c) if c.is_empty() => {
                    return Err(located(
                        5786800,
                        "$merge 'into' field cannot be an empty string".to_string(),
                    ))
                }
                Bson::String(c) => target = Some((db.to_string(), c.clone())),
                Bson::Document(into) => {
                    let (mut out_db, mut out_coll) = (None, None);
                    for (name, part) in into {
                        let slot = match name.as_str() {
                            "db" => &mut out_db,
                            "coll" => &mut out_coll,
                            other => {
                                return Err(CommandError::new(
                                    40415,
                                    "IDLUnknownField",
                                    format!("BSON field 'into.{other}' is an unknown field."),
                                ))
                            }
                        };
                        match part {
                            Bson::String(s) => *slot = Some(s.clone()),
                            Bson::Null => {}
                            other => {
                                return Err(wrong_type(&format!("into.{name}"), other, "string"))
                            }
                        }
                    }
                    let Some(out_coll) = out_coll.filter(|c| !c.is_empty()) else {
                        return Err(located(
                            5786801,
                            "$merge 'into' field must specify a 'coll' that is not empty, null \
                             or undefined"
                                .to_string(),
                        ));
                    };
                    let out_db = out_db.filter(|d| !d.is_empty());
                    target = Some((out_db.unwrap_or_else(|| db.to_string()), out_coll));
                }
                other => {
                    return Err(located(
                        51178,
                        format!(
                            "$merge 'into' field  must be either a string or an object, but \
                             found {}",
                            secantus_core::query::bson_type_name(other)
                        ),
                    ))
                }
            },
            "on" => {
                on = match value {
                    Bson::String(s) => vec![s.clone()],
                    Bson::Array(items) => {
                        let mut names = Vec::with_capacity(items.len());
                        for item in items {
                            match item {
                                Bson::String(s) => names.push(s.clone()),
                                other => {
                                    return Err(located(
                                        51134,
                                        format!(
                                            "$merge 'on' array elements must be strings, but \
                                             found {}",
                                            secantus_core::query::bson_type_name(other)
                                        ),
                                    ))
                                }
                            }
                        }
                        if names.is_empty() {
                            return Err(located(
                                51187,
                                "If explicitly specifying $merge 'on', must include at least \
                                 one field"
                                    .to_string(),
                            ));
                        }
                        names
                    }
                    other => {
                        return Err(located(
                            51186,
                            format!(
                                "$merge 'on' field  must be either a string or an array of \
                                 strings, but found {}",
                                secantus_core::query::bson_type_name(other)
                            ),
                        ))
                    }
                };
                for (index, name) in on.iter().enumerate() {
                    if name.is_empty() {
                        return Err(located(
                            40352,
                            "FieldPath cannot be constructed with empty string".to_string(),
                        ));
                    }
                    if on[..index].contains(name) {
                        return Err(located(31465, format!("Found a duplicate field '{name}'")));
                    }
                }
            }
            "whenMatched" => {
                matched = match value {
                    Bson::Array(stages) => {
                        for stage in stages {
                            let Bson::Document(stage) = stage else {
                                return Err(CommandError::new(
                                    14,
                                    "TypeMismatch",
                                    "Each element of the 'pipeline' array must be an object",
                                ));
                            };
                            let name = stage.keys().next().map(String::as_str).unwrap_or("");
                            if !recognized_stage(name) {
                                return Err(located(
                                    40324,
                                    format!("Unrecognized pipeline stage name: '{name}'"),
                                ));
                            }
                        }
                        WhenMatched::Pipeline(stages.clone())
                    }
                    Bson::String(mode) => {
                        const MODES: &[&str] = &["merge", "replace", "keepExisting", "fail"];
                        if !MODES.contains(&mode.as_str()) {
                            return Err(bad_value(format!(
                                "Enumeration value '{mode}' for field 'whenMatched' is not a \
                                 valid value."
                            )));
                        }
                        WhenMatched::Mode(mode.clone())
                    }
                    other => {
                        return Err(located(
                            51191,
                            format!(
                                "$merge 'whenMatched' field  must be either a string or an \
                                 array, but found {}",
                                secantus_core::query::bson_type_name(other)
                            ),
                        ))
                    }
                }
            }
            "whenNotMatched" => match value {
                Bson::String(mode) if !["insert", "discard", "fail"].contains(&mode.as_str()) => {
                    return Err(bad_value(format!(
                        "Enumeration value '{mode}' for field '$merge.whenNotMatched' is not a \
                         valid value."
                    )))
                }
                Bson::String(mode) => not_matched = mode.clone(),
                Bson::Null => {}
                other => return Err(wrong_type("$merge.whenNotMatched", other, "string")),
            },
            "let" => match value {
                Bson::Document(bindings) => let_vars = Some(bindings.clone()),
                Bson::Null => {}
                other => return Err(wrong_type("$merge.let", other, "object")),
            },
            other => {
                return Err(CommandError::new(
                    40415,
                    "IDLUnknownField",
                    format!("BSON field '$merge.{other}' is an unknown field."),
                ))
            }
        }
    }
    let Some((out_db, out_coll)) = target else {
        return Err(CommandError::new(
            40414,
            "IDLFailedToParse",
            "BSON field '$merge.into' is missing but a required field",
        ));
    };
    let mode_name = match &matched {
        WhenMatched::Mode(mode) => Some(mode.as_str()),
        WhenMatched::Pipeline(_) => None,
    };
    // `keepExisting` and `fail` say what to do with a document that is
    // already there, and only make sense when the others are inserted.
    if matches!(mode_name, Some("keepExisting" | "fail")) && not_matched != "insert" {
        return Err(located(
            51181,
            format!(
                "Combination of $merge modes 'whenMatched: {}' and 'whenNotMatched: \
                 {not_matched}' is not supported",
                mode_name.unwrap_or_default()
            ),
        ));
    }
    if let Some(bindings) = &let_vars {
        if let Some(mode) = mode_name {
            return Err(located(
                51199,
                format!("Cannot use 'let' variables with 'whenMatched: {mode}' mode"),
            ));
        }
        for (name, expr) in bindings {
            let starts = name.chars().next();
            if !starts.is_some_and(|c| c.is_ascii_lowercase() || !c.is_ascii()) {
                return Err(CommandError::new(
                    9,
                    "FailedToParse",
                    format!("'{name}' starts with an invalid character for a user variable name"),
                ));
            }
            if name == "new" && expr.as_str() != Some("$$ROOT") {
                return Err(located(
                    51273,
                    "'let' may not define a value for the reserved 'new' variable other than \
                     '$$ROOT'"
                        .to_string(),
                ));
            }
            if let Some(op) = secantus_core::expressions::first_unknown_expr_operator(expr) {
                return Err(CommandError::new(
                    168,
                    "InvalidPipelineOperator",
                    format!("Unrecognized expression '{op}'"),
                ));
            }
        }
    }
    Ok(MergeSpec {
        db: out_db,
        coll: out_coll,
        on,
        matched,
        not_matched,
        let_vars,
    })
}

/// Validate that a non-`_id` `$merge` `on` is backed by a unique index on the
/// target whose key fields are exactly the `on` fields (mongod code 51183). The
/// default `on: ["_id"]` is always satisfied (the `_id` index is unique).
///
/// The index holds every document (a partial one does not count) and
/// compares as the pipeline does: one built under another collation, or on
/// a collection whose default is another, does not count either.
pub(crate) fn merge_validate_on(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    on: &[String],
    collation: Option<&Collation>,
) -> Result<(), CommandError> {
    if on.len() == 1 && on[0] == "_id" {
        return Ok(());
    }
    let simple = |spec: Option<&Document>| -> Option<(String, i64)> {
        let spec = spec?;
        let locale = spec.get_str("locale").unwrap_or("simple");
        if locale == "simple" {
            return None;
        }
        let strength = spec
            .get("strength")
            .and_then(crate::util::as_i64)
            .unwrap_or(3);
        Some((locale.to_string(), strength))
    };
    let pipeline_collation = simple(collation.map(|c| c.spec()));
    let options = storage.get_collection_options(db, coll).unwrap_or_default();
    let default_collation = options.get_document("collation").ok();
    let mut want: Vec<&str> = on.iter().map(String::as_str).collect();
    want.sort_unstable();
    let indexes = storage.list_indexes(db, coll).unwrap_or_default();
    for idx in &indexes {
        if !idx.get_bool("unique").unwrap_or(false) || idx.contains_key("partialFilterExpression") {
            continue;
        }
        let index_collation = simple(idx.get_document("collation").ok().or(default_collation));
        if index_collation != pipeline_collation {
            continue;
        }
        if let Ok(key) = idx.get_document("key") {
            let mut have: Vec<&str> = key.keys().map(String::as_str).collect();
            have.sort_unstable();
            if have == want {
                return Ok(());
            }
        }
    }
    Err(CommandError::new(
        51183,
        "Location51183",
        "Cannot find index to verify that join fields will be unique",
    ))
}

/// Whether the first pipeline stage has `key`.
pub(crate) fn first_stage_has(pipeline: &[Bson], key: &str) -> bool {
    matches!(pipeline.first(), Some(Bson::Document(d)) if d.contains_key(key))
}

/// Whether the first pipeline stage has any of `keys`.
fn first_stage_has_any(pipeline: &[Bson], keys: &[&str]) -> bool {
    matches!(pipeline.first(), Some(Bson::Document(d)) if keys.iter().any(|k| d.contains_key(*k)))
}

/// What the front of a pipeline, past its lifted `$match`, asks of the read.
#[derive(Default)]
struct LeadingSort {
    /// A plain `$sort` (every key a field, every value 1 or -1).
    sort: Option<Document>,
    /// The `$match` right after that `$sort`, when nothing was lifted.
    filter: Option<Document>,
    /// How many documents the stages after the `$sort` take; 0 is all.
    limit: i64,
}

/// The `$sort` mongod puts in front of a leading `$setWindowFields`: `None`
/// when the pipeline does not start with one that sorts, `Some(None)` when
/// it sorts by a computed partition, else its partition field and `sortBy`.
fn window_sort(rest: &[Bson]) -> Option<Option<Document>> {
    let spec = rest
        .iter()
        .find(|s| stage_name(s) != secantus_core::sbe::ENGINE_STAGE)?
        .as_document()?
        .get_document("$setWindowFields")
        .ok()?;
    let mut sort = Document::new();
    match spec.get("partitionBy") {
        None => {}
        Some(Bson::String(p)) if p.starts_with('$') && !p.starts_with("$$") => {
            sort.insert(p[1..].to_string(), 1);
        }
        Some(_) => return Some(None),
    }
    if let Ok(by) = spec.get_document("sortBy") {
        // The partition's field keeps its direction, as mongod's sort
        // pattern keeps the first of two.
        for (k, v) in by {
            if !sort.contains_key(k) {
                sort.insert(k.clone(), v.clone());
            }
        }
    }
    (!sort.is_empty()).then_some(Some(sort))
}

fn leading_sort(rest: &[Bson], nothing_lifted: bool) -> LeadingSort {
    let stage = |i: usize, name: &str| {
        rest.get(i)
            .and_then(Bson::as_document)
            .filter(|d| d.len() == 1)
            .and_then(|d| d.get(name))
    };
    let Some(Bson::Document(spec)) = stage(0, "$sort") else {
        return LeadingSort::default();
    };
    if !crate::explain::order::plain_sort(spec) {
        return LeadingSort::default();
    }
    let mut out = LeadingSort {
        sort: Some(spec.clone()),
        ..LeadingSort::default()
    };
    let mut at = 1;
    if nothing_lifted {
        if let Some(Bson::Document(m)) = stage(1, "$match") {
            out.filter = Some(m.clone());
            at = 2;
        }
    }
    let whole = |v: &Bson| as_i64(v).filter(|n| *n >= 0);
    let skip = stage(at, "$skip").and_then(whole);
    if skip.is_some() {
        at += 1;
    }
    if let Some(limit) = stage(at, "$limit").and_then(whole).filter(|n| *n > 0) {
        out.limit = limit.saturating_add(skip.unwrap_or(0));
    }
    out
}

/// `rest` with its first `end` stages in SBE. A leading `$sort`, `$skip` or
/// `$limit` evaluates no expression, and the read before the pipeline takes
/// them: the marker goes after them, so they are still read that way.
fn mark_sbe(rest: Vec<Bson>, end: usize) -> Vec<Bson> {
    let start = rest[..end.min(rest.len())]
        .iter()
        .take_while(|s| matches!(stage_name(s), "$sort" | "$skip" | "$limit"))
        .count();
    secantus_core::sbe::mark(rest, start, end)
}

/// If the pipeline starts with `{$match: {...}}`, return its filter and the
/// remaining stages; otherwise an empty filter and the whole pipeline.
fn lift_leading_match(pipeline: &[Bson]) -> (Document, Vec<Bson>) {
    if let Some(Bson::Document(d)) = pipeline.first() {
        if let Some(Bson::Document(m)) = d.get("$match") {
            return (m.clone(), pipeline[1..].to_vec());
        }
    }
    (Document::new(), pipeline.to_vec())
}

/// Process the leading **pass-through prefix** of a pipeline over the fetched
/// RAW blobs, before `decode_docs` materialises them. `$skip` / `$limit` drop or
/// truncate whole documents and a (non-leading) `$match` filters via
/// `query::matches_raw` (decoding only the filter's fields) — none of these
/// inspect a document beyond the filter's fields or its position, so a limiting
/// or selective prefix shrinks the set that the heavier stages (`$group` /
/// `$sort` / computed `$project` / `$unwind` / …) must decode. Order-preserving,
/// so the reduced-then-decoded input is identical to decoding everything and
/// running the same stages through `apply_pipeline`. Stops at the first stage it
/// doesn't handle (or a `$match` whose filter the raw matcher defers on),
/// returning the reduced blobs and the remaining pipeline for the normal
/// decode + run path.
fn reduce_raw_prefix(
    mut bytes: Vec<Vec<u8>>,
    pipeline: &[Bson],
    vars: &Vars,
    collation: Option<&Collation>,
) -> (Vec<Vec<u8>>, Vec<Bson>) {
    let mut consumed = 0;
    for stage in pipeline {
        let Some(sd) = stage.as_document() else { break };
        if sd.len() != 1 {
            break;
        }
        let Some((name, arg)) = sd.iter().next() else {
            break;
        };
        match name.as_str() {
            // Only fast-path a clearly-valid INTEGER argument. A whole double
            // (`$limit: 2.0`) is valid but a fractional / bool / negative /
            // zero-`$limit` argument must raise — deferring every non-integer
            // arg to the full engine keeps its validation intact (it accepts the
            // whole double and computes it; it raises on the rest).
            "$skip" => match arg {
                Bson::Int32(n) if *n >= 0 => {
                    let n = (*n as usize).min(bytes.len());
                    bytes.drain(..n);
                }
                Bson::Int64(n) if *n >= 0 => {
                    let n = (*n as usize).min(bytes.len());
                    bytes.drain(..n);
                }
                _ => break,
            },
            "$limit" => match arg {
                Bson::Int32(n) if *n > 0 => bytes.truncate(*n as usize),
                Bson::Int64(n) if *n > 0 => bytes.truncate(*n as usize),
                _ => break,
            },
            // The fields it reads are in the memory an explain reports of a
            // later sort (measured 8.2.11, 2026-12-29): the stage counts them.
            "$match" if secantus_core::memlimit::capturing() => break,
            "$match" => {
                let Some(filter) = arg.as_document() else {
                    break;
                };
                let mut kept = Vec::with_capacity(bytes.len());
                let mut deferred = false;
                for blob in &bytes {
                    let Ok(raw) = bson::RawDocument::from_bytes(blob) else {
                        deferred = true;
                        break;
                    };
                    match secantus_core::query::matches_raw(raw, filter, vars, collation) {
                        Ok(true) => kept.push(blob.clone()),
                        Ok(false) => {}
                        Err(_) => {
                            deferred = true;
                            break;
                        }
                    }
                }
                if deferred {
                    break; // a filter the raw matcher can't do -> full engine
                }
                bytes = kept;
            }
            _ => break, // first heavier stage — stop
        }
        consumed += 1;
    }
    (bytes, pipeline[consumed..].to_vec())
}

#[cfg(test)]
mod current_op_metadata_tests {
    use super::*;

    fn meta() -> Document {
        doc! {
            "application": {"name": "my-app"},
            "driver": {"name": "mongoc / mongocxx", "version": "1.2.3"},
            "os": {"type": "Darwin"},
        }
    }

    /// mongocxx's client-metadata handshake test scans `$currentOp` for a row
    /// whose top-level `appName` matches the one it connected with, and only
    /// then inspects `clientMetadata`. With neither field the scan matched
    /// nothing, so the test failed on a missing op rather than on the metadata
    /// it meant to check.
    #[test]
    fn current_op_surfaces_app_name_and_client_metadata() {
        let rows = apply_source_stage("$currentOp", "db", None, &doc! {}, Some(&meta()));
        let row = &rows[0];
        assert_eq!(row.get_str("appName").unwrap(), "my-app");
        let cm = row.get_document("clientMetadata").unwrap();
        assert_eq!(
            cm.get_document("driver").unwrap().get_str("name").unwrap(),
            "mongoc / mongocxx"
        );
        assert!(
            cm.get_document("os").is_ok(),
            "os is asserted by the test too"
        );
    }

    /// No handshake metadata (an internal caller) ⇒ neither field, rather than
    /// an empty `appName` that a scan could match by accident.
    #[test]
    fn current_op_omits_the_fields_without_metadata() {
        let rows = apply_source_stage("$currentOp", "db", None, &doc! {}, None);
        assert!(rows[0].get("appName").is_none());
        assert!(rows[0].get("clientMetadata").is_none());
    }

    /// Metadata without `application` (a driver that sent no appName) still
    /// surfaces `clientMetadata`, just no `appName` to match on.
    #[test]
    fn metadata_without_an_application_yields_no_app_name() {
        let m = doc! {"driver": {"name": "d", "version": "1"}, "os": {"type": "Linux"}};
        let rows = apply_source_stage("$currentOp", "db", None, &doc! {}, Some(&m));
        assert!(rows[0].get("appName").is_none());
        assert!(rows[0].get_document("clientMetadata").is_ok());
    }
}

#[cfg(test)]
mod malformed_pipeline_tests {
    use super::*;
    use bson::doc;

    /// A nested pipeline is lite-parsed with the command's own (RM-603,
    /// measured mongod 8.2.11).
    #[test]
    fn nested_pipelines_are_lite_parsed() {
        let check = |stage: Document| {
            lite_parse_pipeline(&[Bson::Document(stage)], "db")
                .err()
                .map(|e| (e.code, e.errmsg))
        };
        let unknown = Some((40324, "Unrecognized pipeline stage name: '$bogus'".into()));
        assert_eq!(check(doc! {"$facet": {"a": [{"$bogus": 1}]}}), unknown);
        assert_eq!(
            check(doc! {"$lookup": {"from": "c", "as": "x", "pipeline": [{"$bogus": 1}]}}),
            unknown
        );
        assert_eq!(
            check(doc! {"$unionWith": {"coll": "c", "pipeline": [{"$bogus": 1}]}}),
            unknown
        );
        assert_eq!(
            check(doc! {"$unionWith": {"coll": "c", "pipeline": 1}}),
            Some((14, "A pipeline must be an array of objects".into()))
        );
        assert_eq!(
            check(doc! {"$unionWith": {"coll": "c", "pipeline": [{"$match": {}}]}}),
            None
        );
    }

    /// Values probed against real mongod (6.0.16 and 8.3.4 agree): every
    /// non-document element of `pipeline` is 14 TypeMismatch with one wording.
    #[test]
    fn non_document_element_is_type_mismatch() {
        for bad in [
            Bson::Int32(42),
            Bson::String("stage".into()),
            Bson::Array(vec![Bson::String("nested".into())]),
            Bson::Null,
            Bson::Double(3.5),
            Bson::Boolean(true),
        ] {
            let err = validate_stage_names(std::slice::from_ref(&bad), "test")
                .expect_err(&format!("{bad:?} should be rejected"));
            assert_eq!(err.code, 14, "{bad:?}");
            assert_eq!(err.code_name, "TypeMismatch", "{bad:?}");
            assert_eq!(err.errmsg, PIPELINE_ELEMENT_MSG, "{bad:?}");
        }
    }

    /// A document of the wrong arity is a *different* error from the wrong
    /// type: Location40323, with a trailing period.
    #[test]
    fn wrong_arity_stage_is_location_40323() {
        for bad in [
            doc! {},
            doc! {"$match": {}, "$count": "n"},
            doc! {"$limit": 1, "$count": "n"},
        ] {
            let err = validate_stage_names(&[Bson::Document(bad.clone())], "test")
                .expect_err(&format!("{bad:?} should be rejected"));
            assert_eq!(err.code, 40323, "{bad:?}");
            assert_eq!(err.code_name, "Location40323", "{bad:?}");
            assert_eq!(err.errmsg, STAGE_ARITY_MSG, "{bad:?}");
        }
    }

    #[test]
    fn well_formed_pipeline_still_validates() {
        validate_stage_names(
            &[
                Bson::Document(doc! {"$match": {"x": 1}}),
                Bson::Document(doc! {"$count": "n"}),
            ],
            "test",
        )
        .expect("a valid pipeline must not be rejected");
    }

    fn joins(local: Document, path: &str, foreign: Document) -> bool {
        let filter = lookup_filter(&local, path, "b");
        let joined = lookup_joined(std::slice::from_ref(&foreign), None, &filter, None).unwrap();
        // By the index of a collection held, the same.
        let held = vec![foreign; INDEXED_FROM];
        let index = JoinIndex::of(("d", "c"), &held, "b", 4, None).unwrap();
        let found = lookup_joined(&held, index.places(&local, path), &filter, None).unwrap();
        assert_eq!(found.len(), joined.len() * held.len(), "{local} {held:?}");
        !joined.is_empty()
    }

    #[test]
    fn a_join_index_finds_what_a_comparison_does() {
        let values = [
            Bson::Null,
            Bson::Undefined,
            Bson::Int32(3),
            Bson::Int64(3),
            Bson::Double(3.0),
            Bson::Double(3.5),
            Bson::Double(-0.0),
            Bson::Int32(0),
            Bson::Double(f64::NAN),
            Bson::Double(9_223_372_036_854_775_808.0),
            Bson::Int64(i64::MAX),
            Bson::Decimal128("3".parse().unwrap()),
            Bson::String("3".into()),
            Bson::Symbol("3".into()),
            Bson::Boolean(false),
            bson::bson!({"x": 3}),
            bson::bson!([]),
            bson::bson!([3, "3", null]),
            bson::bson!([[3], {"b": 3}]),
            Bson::RegularExpression(bson::Regex {
                pattern: "3".into(),
                options: String::new(),
            }),
        ];
        let mut joined = 0;
        // `$eq` refuses an undefined value.
        for l in values.iter().filter(|v| **v != Bson::Undefined) {
            for f in &values {
                joined += usize::from(joins(doc! {"a": l.clone()}, "a", doc! {"b": f.clone()}));
            }
            joins(doc! {"a": l.clone()}, "a", doc! {});
            joins(doc! {}, "a", doc! {"b": l.clone()});
        }
        assert!(joined > values.len());
    }

    /// An empty `localField` array joins what null joins -- a missing, null or
    /// `[null]` foreign field, never `[]` or a value -- as on mongod 8.2.11
    /// (RM-529).
    #[test]
    fn an_empty_local_array_joins_what_null_joins() {
        let empty = || doc! {"arr": []};
        assert!(joins(empty(), "arr", doc! {}));
        assert!(joins(empty(), "arr", doc! {"b": Bson::Null}));
        assert!(joins(empty(), "arr", doc! {"b": [Bson::Null]}));
        assert!(!joins(empty(), "arr", doc! {"b": []}));
        assert!(!joins(empty(), "arr", doc! {"b": 1}));
        // A non-empty array still joins element by element.
        assert!(joins(doc! {"arr": [1]}, "arr", doc! {"b": 1}));
        assert!(!joins(doc! {"arr": [1]}, "arr", doc! {"b": Bson::Null}));
    }

    /// A value `$in` would read as a pattern or an operator joins its equal,
    /// alone or among others, as on mongod 8.2.11 (RM-904).
    #[test]
    fn a_regex_or_dollar_document_joins_its_equal() {
        let regex = Bson::RegularExpression(bson::Regex {
            pattern: "^a".into(),
            options: String::new(),
        });
        for value in [regex, bson::bson!({"$x": 1})] {
            for local in [value.clone(), Bson::Array(vec![value.clone(), 1.into()])] {
                let local = doc! {"a": local};
                assert!(joins(local.clone(), "a", doc! {"b": value.clone()}));
                assert!(!joins(local, "a", doc! {"b": "abc"}));
            }
        }
    }

    /// `$lookup` is read before its fields are checked, in mongod 8.2.11's
    /// order: `from`, then `pipeline`, then, with no `from`, a pipeline that
    /// makes its own documents (RM-413).
    #[test]
    fn lookup_is_read_in_mongods_order() {
        let check = |spec: Document| {
            validate_stage_names(&[Bson::Document(doc! {"$lookup": spec})], "db")
                .err()
                .map(|e| (e.code, e.errmsg))
        };
        let docs = bson::bson!([{"$documents": [{"b": 1}]}]);
        assert_eq!(check(doc! {"pipeline": docs.clone(), "as": "z"}), None);
        assert_eq!(
            check(doc! {"bogus": 1, "pipeline": 5, "from": 5, "as": "z"}),
            Some((
                9,
                "$lookup 'from' field must be a string, but found int".into()
            ))
        );
        assert_eq!(
            check(doc! {"bogus": 1, "from": Bson::Null}),
            Some((
                9,
                "$lookup 'from' field must be a string, but found null".into()
            ))
        );
        assert_eq!(
            check(doc! {"pipeline": 5, "from": "", "as": "z"}),
            Some((73, "invalid $lookup namespace: db".into()))
        );
        assert_eq!(
            check(doc! {"pipeline": 5}),
            Some((14, "A pipeline must be an array of objects".into()))
        );
        assert_eq!(
            check(doc! {"from": "c", "pipeline": [5], "as": "z"}),
            Some((14, PIPELINE_ELEMENT_MSG.into()))
        );
        assert_eq!(
            check(doc! {"bogus": 1}),
            Some((9, "must specify 'pipeline' when 'from' is empty".into()))
        );
        let refused = Some((
            9,
            "$lookup stage without explicit collection must have a pipeline with $documents \
             as first stage"
                .to_string(),
        ));
        assert_eq!(check(doc! {"pipeline": [], "as": "z"}), refused);
        assert_eq!(check(doc! {"pipeline": [{"$match": {}}]}), refused);
        // A `$lookup` in any stage's pipeline is read the same way.
        let inner = doc! {"$lookup": {"pipeline": [{"$match": {}}], "as": "y"}};
        assert_eq!(
            check(doc! {"from": "c", "as": "z", "pipeline": [inner.clone()]}),
            refused
        );
        for outer in [
            doc! {"$facet": {"f": [inner.clone()]}},
            doc! {"$unionWith": {"coll": "c", "pipeline": [inner.clone()]}},
        ] {
            let err = validate_stage_names(&[Bson::Document(outer)], "db").err();
            assert_eq!(err.map(|e| (e.code, e.errmsg)), refused);
        }
    }
}

#[cfg(test)]
mod geo_near_candidate_tests {
    use super::*;

    fn unit(lng: f64, lat: f64) -> [f64; 3] {
        let (lng, lat) = (lng.to_radians(), lat.to_radians());
        [lat.cos() * lng.cos(), lat.cos() * lng.sin(), lat.sin()]
    }

    fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    }

    fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
        a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
    }

    /// The angle from `p` to the great circle through `a` and `b`.
    fn to_great_circle(p: [f64; 3], a: [f64; 3], b: [f64; 3]) -> f64 {
        let n = cross(a, b);
        (dot(p, n).abs() / dot(n, n).sqrt()).asin()
    }

    /// Every side of the candidate polygon passes outside the disc, so a
    /// shape that reaches into the disc meets the polygon.
    #[test]
    fn the_candidate_polygon_holds_the_disc() {
        for (lng, lat, r) in [
            (0.0, 0.0, 0.0157),
            (179.9, 10.0, 0.3),
            (-73.9, 40.7, 1e-7),
            (20.0, 89.0, 0.05),
            (0.0, -60.0, 1.0),
        ] {
            let ring = disc_polygon(lng, lat, r).expect("a polygon");
            assert_eq!(ring.len(), 17);
            let centre = unit(lng, lat);
            let pts: Vec<[f64; 3]> = ring
                .iter()
                .map(|p| {
                    let p = p.as_array().unwrap();
                    unit(bson_f64(&p[0]).unwrap(), bson_f64(&p[1]).unwrap())
                })
                .collect();
            for w in pts.windows(2) {
                let d = to_great_circle(centre, w[0], w[1]);
                assert!(d > r, "a side at {d} from a disc of {r}");
            }
        }
        // Too large for a polygon smaller than a hemisphere.
        assert!(disc_polygon(0.0, 0.0, 1.3).is_none());
    }
}

/// The error mongod raises optimizing one stage's expressions, as `(code,
/// message)`: every expression the stage holds, folded bottom-up
/// (`expr_rewrite::constant_expr_fault`), and the pipelines a `$facet` or
/// `$unionWith` holds, whose own optimizer adds its own prefix (measured
/// 8.2.11, 2026-10-22). A `$lookup`'s pipeline is optimized per outer
/// document, at run time, so it is not checked here.
fn stage_fold_error(stage: &bson::Document, vars: &Vars) -> Option<(i32, String)> {
    let (name, spec) = stage.iter().next()?;
    let nested = |pipeline: &Bson| {
        pipeline_fold_error(pipeline, vars).map(|(c, m)| {
            (
                c,
                format!("Failed to optimize pipeline :: caused by :: {m}"),
            )
        })
    };
    let fault = match (name.as_str(), spec) {
        ("$facet", Bson::Document(d)) => return d.values().find_map(nested),
        ("$unionWith", Bson::Document(d)) => return d.get("pipeline").and_then(nested),
        ("$project" | "$addFields" | "$set", Bson::Document(d)) => {
            d.values().find_map(|e| expression_fault(e, vars))
        }
        ("$group", Bson::Document(d)) => d.iter().find_map(|(k, v)| {
            if k == "_id" {
                expression_fault(v, vars)
            } else {
                accumulator_fault(v, vars)
            }
        }),
        ("$bucket" | "$bucketAuto", Bson::Document(d)) => d
            .get("groupBy")
            .and_then(|e| expression_fault(e, vars))
            .or_else(|| match d.get("output") {
                Some(Bson::Document(out)) => out.values().find_map(|a| accumulator_fault(a, vars)),
                _ => None,
            }),
        ("$setWindowFields" | "$_internalSetWindowFields", Bson::Document(d)) => d
            .get("partitionBy")
            .and_then(|e| expression_fault(e, vars))
            .or_else(|| match d.get("output") {
                Some(Bson::Document(out)) => out.values().find_map(|a| accumulator_fault(a, vars)),
                _ => None,
            }),
        ("$replaceRoot", Bson::Document(d)) => {
            d.get("newRoot").and_then(|e| expression_fault(e, vars))
        }
        ("$redact" | "$sortByCount" | "$replaceWith", e) => expression_fault(e, vars),
        // `$documents`' argument, or one of its elements (RM-654).
        ("$documents", e) => expression_fault(e, vars),
        _ => None,
    };
    fault
        .as_ref()
        .and_then(|f| f.as_mongo())
        .map(|(c, m)| (c, m.to_string()))
}

/// The error of a constant sub-expression in the sub-pipeline of the `$lookup`
/// of `spec`: the pipeline is optimized for each outer document, so it is an
/// executor error -- and none at all over no outer documents (mongod 8.2.11,
/// 2026-10-22; RM-251).
pub(crate) fn lookup_fold_error(spec: Option<&Bson>, ns: &str) -> Option<CommandError> {
    let sub = spec?.as_document()?.get("pipeline")?;
    let (code, msg) = pipeline_fold_error(sub, &Vars::new())?;
    Some(CommandError::new(
        code,
        crate::util::error_code_name(code),
        wrap_pipeline_error(wrap_pipeline_error(msg, true, None), false, Some(ns)),
    ))
}

/// [`stage_fold_error`] over a whole pipeline, `$match` filters included:
/// the first stage's error, without the optimizer's own prefix.
fn pipeline_fold_error(pipeline: &Bson, vars: &Vars) -> Option<(i32, String)> {
    let Bson::Array(stages) = pipeline else {
        return None;
    };
    stages.iter().filter_map(Bson::as_document).find_map(|s| {
        let in_filter = match s.get("$match") {
            Some(Bson::Document(filter)) => {
                secantus_core::expr_rewrite::constant_expr_error_in_filter_with(filter, vars)
            }
            _ => None,
        };
        in_filter.or_else(|| stage_fold_error(s, vars))
    })
}

/// Whether a filter holds `$text`, at the top or inside `$and` / `$or` /
/// `$nor`.
pub(crate) fn filter_has_text(filter: &Document) -> bool {
    filter.iter().any(|(k, v)| match (k.as_str(), v) {
        ("$text", _) => true,
        ("$and" | "$or" | "$nor", Bson::Array(a)) => a
            .iter()
            .any(|e| matches!(e, Bson::Document(d) if filter_has_text(d))),
        _ => false,
    })
}

/// [`secantus_core::expr_rewrite::constant_expr_fault`], less an error the
/// evaluator marks as per-document: that is not mongod's to raise while
/// optimizing, constant arguments or not.
fn expression_fault(e: &Bson, vars: &Vars) -> Option<secantus_core::fallback::Fallback> {
    secantus_core::expr_rewrite::constant_expr_fault_with(e, vars)
        .filter(|f| f.folded_verdict() != Some(false))
}

/// The fault in an accumulator's ARGUMENTS (`{$sum: <expr>}`, `{$topN: {n,
/// sortBy, output}}`, a window function beside its `window`): the
/// accumulator itself is not an expression, and neither is a `sortBy` or a
/// `window` spec.
fn accumulator_fault(v: &Bson, vars: &Vars) -> Option<secantus_core::fallback::Fallback> {
    let Bson::Document(d) = v else {
        return None;
    };
    d.iter()
        .filter(|(k, _)| k.as_str() != "window")
        .find_map(|(_, arg)| match arg {
            Bson::Document(named) if named.keys().next().is_some_and(|k| !k.starts_with('$')) => {
                named
                    .iter()
                    .filter(|(k, _)| k.as_str() != "sortBy")
                    .find_map(|(_, a)| expression_fault(a, vars))
            }
            other => expression_fault(other, vars),
        })
}

#[cfg(test)]
mod query_stats_tests {
    use super::*;
    use bson::doc;

    fn key(subtype: bson::spec::BinarySubtype, len: usize) -> Bson {
        Bson::Binary(bson::Binary {
            subtype,
            bytes: vec![0; len],
        })
    }

    fn spec_error(spec: Bson) -> Option<(i32, String)> {
        validate_stage_names(&[Bson::Document(doc! {"$queryStats": spec})], "test")
            .err()
            .map(|e| (e.code, e.errmsg))
    }

    /// `$queryStats`'s argument, field by field in order, as mongod 8.2.11
    /// parses it (RM-215).
    #[test]
    fn the_argument_parses_as_mongods_idl_does() {
        use bson::spec::BinarySubtype as B;
        let good = key(B::Sensitive, 32);
        assert_eq!(spec_error(Bson::Document(doc! {})), None);
        assert_eq!(
            spec_error(Bson::Document(doc! {"transformIdentifiers": Bson::Null})),
            None
        );
        assert_eq!(
            spec_error(Bson::Document(doc! {"transformIdentifiers": {
                "algorithm": "hmac-sha-256", "hmacKey": key(B::Sensitive, 64),
            }})),
            None
        );
        let cases: Vec<(Bson, i32, &str)> =
            vec![
            (Bson::Int32(1), 9, "$queryStats value must be an object. Found: int"),
            (
                Bson::Document(doc! {"x": 1, "transformIdentifiers": 1}),
                40415,
                "BSON field '$queryStats.x' is an unknown field.",
            ),
            (
                Bson::Document(doc! {"transformIdentifiers": 1, "x": 1}),
                14,
                "BSON field '$queryStats.transformIdentifiers' is the wrong type 'int', expected \
                 type 'object'",
            ),
            (
                Bson::Document(doc! {"transformIdentifiers": {"hmacKey": good.clone()}}),
                40414,
                "BSON field '$queryStats.transformIdentifiers.algorithm' is missing but a \
                 required field",
            ),
            (
                Bson::Document(doc! {"transformIdentifiers": {
                    "hmacKey": key(B::Sensitive, 1), "algorithm": 1,
                }}),
                2,
                "hmacKey must be greater than or equal to 32 bytes, found length: 1",
            ),
            (
                Bson::Document(doc! {"transformIdentifiers": {"algorithm": "x", "hmacKey": "k"}}),
                2,
                "Enumeration value 'x' for field '$queryStats.transformIdentifiers.algorithm' \
                 is not a valid value.",
            ),
            (
                Bson::Document(doc! {"transformIdentifiers": {
                    "algorithm": "hmac-sha-256", "hmacKey": key(B::Vector, 32),
                }}),
                14,
                "BSON field '$queryStats.transformIdentifiers.hmacKey' is the wrong binData \
                 type 'vector', expected type 'sensitive'",
            ),
            (
                Bson::Document(doc! {"transformIdentifiers": {
                    "algorithm": "hmac-sha-256", "hmacKey": Bson::Null,
                }}),
                9,
                "The 'hmacKey' parameter of the $queryStats stage must be specified when \
                 applying the hmac-sha-256 algorithm",
            ),
            (
                Bson::Document(doc! {"transformIdentifiers": {
                    "algorithm": "none", "hmacKey": good,
                }}),
                9,
                "Algorithm specified but found no valid algorithm",
            ),
        ];
        for (spec, code, message) in cases {
            assert_eq!(
                spec_error(spec.clone()),
                Some((code, message.to_string())),
                "{spec:?}"
            );
        }
    }

    /// A stage is correlated when it names one of the `let` variables,
    /// alone or with a path; `$$ROOT` and unbound names are not (RM-357).
    #[test]
    fn a_stage_uses_a_let_variable_by_name() {
        let names = doc! {"i": "$_id"};
        let uses = |stage: Bson| super::uses_variable(&stage, Some(&names));
        assert!(uses(
            bson::bson!({"$match": {"$expr": {"$eq": ["$_id", "$$i"]}}})
        ));
        assert!(uses(bson::bson!({"$addFields": {"z": "$$i.a"}})));
        assert!(!uses(bson::bson!({"$addFields": {"z": "$$ROOT"}})));
        assert!(!uses(bson::bson!({"$addFields": {"z": "$$it"}})));
        assert!(!super::uses_variable(&bson::bson!({"a": "$$i"}), None));
    }

    /// Only first, only on `admin` with `{aggregate: 1}`; nested, the
    /// sub-pipeline's namespace decides (mongod 8.2.11, RM-215).
    #[test]
    fn it_stands_first_in_a_collectionless_admin_pipeline() {
        let q = || Bson::Document(doc! {"$queryStats": {}});
        let code = |r: Result<(), CommandError>| r.err().map(|e| e.code);
        assert_eq!(code(source_stage_problem(&[q()], "admin", None)), None);
        assert_eq!(code(source_stage_problem(&[q()], "t", None)), Some(73));
        assert_eq!(
            code(source_stage_problem(&[q()], "admin", Some("c"))),
            Some(73)
        );
        let second = [Bson::Document(doc! {"$documents": []}), q()];
        assert_eq!(
            code(source_stage_problem(&second, "admin", None)),
            Some(40602)
        );
        assert_eq!(code(source_stage_problem(&second, "t", None)), Some(73));

        let nested = |stage: Document, db: &str, reads: bool| {
            nested_query_stats_problem(&[Bson::Document(stage)], db, reads).map(|e| e.code)
        };
        let facet = doc! {"$facet": {"f": [q()]}};
        assert_eq!(nested(facet.clone(), "admin", false), Some(40600));
        assert_eq!(nested(facet, "t", true), Some(73));
        let lookup = doc! {"$lookup": {"pipeline": [{"$documents": [{}]}, q()], "as": "x"}};
        assert_eq!(nested(lookup, "admin", false), Some(51047));
        let lookup_from = doc! {"$lookup": {"from": "c", "pipeline": [q()], "as": "x"}};
        assert_eq!(nested(lookup_from, "admin", false), Some(73));
        let union = doc! {"$unionWith": {"pipeline": [{"$documents": [{}]}, q()]}};
        assert_eq!(nested(union, "admin", false), Some(31441));
        let deep = doc! {"$lookup": {"from": "c", "as": "x", "pipeline": [
            {"$unionWith": {"coll": "c", "pipeline": [q()]}},
        ]}};
        assert_eq!(nested(deep, "t", true), Some(73));
        assert_eq!(
            nested(doc! {"$facet": {"f": [{"$match": {}}]}}, "t", true),
            None
        );
    }
}

#[cfg(test)]
mod nested_stage_tests {
    use super::*;
    use bson::{bson, doc};

    fn problem(pipeline: Bson) -> Option<(i32, String)> {
        let Bson::Array(stages) = pipeline else {
            panic!("a pipeline is an array");
        };
        nested_stage_problem(&stages).map(|e| (e.code, e.errmsg))
    }

    fn not_in_facet(what: &str) -> Option<(i32, String)> {
        Some((
            40600,
            format!("{what} is not allowed to be used within a $facet stage"),
        ))
    }

    /// `$documents` in a `$facet` is refused as it is parsed, named as
    /// itself or as inside the collectionless `$lookup` / `$unionWith` that
    /// holds it (RM-530, mongod 8.2.11).
    #[test]
    fn documents_in_a_facet_is_refused_by_name() {
        let d = bson!({"$documents": [{"b": 1}]});
        let facet = |stages: Bson| bson!([{"$facet": {"a": stages}}]);
        assert_eq!(
            problem(facet(bson!([{"$match": {}}, d.clone()]))),
            not_in_facet("$documents")
        );
        assert_eq!(
            problem(facet(bson!([{"$unionWith": {"pipeline": [d.clone()]}}]))),
            not_in_facet("$documents inside of $unionWith")
        );
        // The innermost collectionless stage, unless an outer one holds one.
        let deep = bson!([{"$unionWith": {"coll": "c", "pipeline": [
            {"$lookup": {"pipeline": [d.clone()], "as": "z"}},
        ]}}]);
        assert_eq!(
            problem(facet(deep)),
            not_in_facet("$documents inside of $lookup")
        );
        let both = bson!([{"$unionWith": {"pipeline": [
            d.clone(), {"$lookup": {"pipeline": [d.clone()], "as": "z"}},
        ]}}]);
        assert_eq!(
            problem(facet(both)),
            not_in_facet("$documents inside of $unionWith")
        );
        // Under a stage that reads a collection it is that stage's 73, later.
        let reads = bson!([{"$lookup": {"from": "c", "pipeline": [d.clone()], "as": "z"}}]);
        assert_eq!(problem(facet(reads)), None);
        // A nested `$facet` refuses its own first.
        let inner =
            bson!([{"$unionWith": {"pipeline": [d.clone(), {"$facet": {"x": [d.clone()]}}]}}]);
        assert_eq!(problem(facet(inner)), not_in_facet("$documents"));
    }

    /// The order mongod 8.2.11 refuses in: the whole facet spec's shape, then
    /// each facet in turn, its stages' own pipelines before its stages; and
    /// all of it before the outer pipeline's `$out`-is-last check.
    #[test]
    fn nested_refusals_come_in_parse_order() {
        let d = doc! {"$documents": [{"b": 1}]};
        let out = doc! {"$out": "x"};
        let writes_in_lookup =
            doc! {"$lookup": {"from": "c", "as": "z", "pipeline": [out.clone()]}};
        // Every facet's shape before any facet's stages.
        let shape = bson!([{"$facet": {"a": [d.clone()], "b": [5]}}]);
        assert_eq!(problem(shape).map(|p| p.0), Some(40171));
        // 40171 names the element, and comes before the pipeline's own 14
        // as the command parses (RM-647, mongod 8.2.11).
        let err = lite_parse_pipeline(
            &[Bson::Document(
                doc! {"$facet": {"a": [{"$match": {}}, "x"]}},
            )],
            "db",
        )
        .unwrap_err();
        assert_eq!(
            (err.code, err.errmsg.as_str()),
            (
                40171,
                "elements of arrays in $facet spec must be non-empty objects, \
                 a argument contained an element of type string: 1: \"x\""
            )
        );
        // A sub-pipeline's own refusal before the facet's.
        let first = bson!([{"$facet": {"a": [d.clone(), writes_in_lookup.clone()]}}]);
        assert_eq!(problem(first).map(|p| p.0), Some(51047));
        // Facets in order, stages in order.
        let ordered = bson!([{"$facet": {"a": [out.clone(), d.clone()], "b": [d.clone()]}}]);
        assert_eq!(problem(ordered), not_in_facet("$out"));
        // Every facet parses before any is checked.
        let union = doc! {"$unionWith": {"pipeline": [d.clone()]}};
        let later = bson!([{"$facet": {"a": [union], "b": [{"$facet": {}}]}}]);
        assert_eq!(problem(later).map(|p| p.0), Some(40169));
        // A `$unionWith` refuses its inner `$lookup`'s writer first.
        let union =
            bson!([{"$unionWith": {"coll": "c", "pipeline": [out.clone(), writes_in_lookup]}}]);
        assert_eq!(problem(union).map(|p| p.0), Some(51047));
        assert_eq!(problem(bson!([{"$facet": {}}])).map(|p| p.0), Some(40169));
    }
}

#[cfg(test)]
mod documents_argument_tests {
    use super::*;

    /// mongod 8.2.11 refuses a `$documents` argument that is not an array at
    /// RUN time, under the executor prefix of the command running it (RM-531).
    /// This answered 2 "$documents argument must evaluate to an array".
    /// mongod 8.2.11 refuses an empty spec under the stage's parse envelope,
    /// and a `$documents` past the first stage with 40602 before the
    /// namespace check's 73 (RM-651).
    #[test]
    fn parse_and_position_refusals() {
        let err = documents_stage(Some(&Bson::Document(doc! {})), &Vars::new(), Some("c"), 0)
            .unwrap_err();
        assert_eq!(err.code, 51270);
        assert_eq!(
            err.errmsg,
            "Invalid $documents :: caused by :: Invalid empty sub-projection: _tempDocumentsField"
        );
        let arr = Bson::Array(vec![Bson::Document(doc! {"b": 1})]);
        let err = documents_stage(Some(&arr), &Vars::new(), Some("c"), 1).unwrap_err();
        assert_eq!(err.code, 40602);
        let err = documents_stage(Some(&arr), &Vars::new(), Some("c"), 0).unwrap_err();
        assert_eq!(err.code, 73);
    }

    /// mongod 8.2.11 answers a `$documents` expression that fails inside a
    /// `$lookup` with the expression's own error, optimized per outer
    /// document under the executor prefix (RM-654). This answered 2
    /// "$documents expression not supported".
    #[test]
    fn a_failing_expression_is_its_own_error() {
        let _command = InCommand::enter("db.outer");
        let spec = Bson::Document(doc! {"$divide": [1, 0]});
        let err = documents_stage(Some(&spec), &Vars::new(), None, 0).unwrap_err();
        assert_eq!(err.code, 2);
        assert_eq!(
            err.errmsg,
            "Executor error during aggregate command on namespace: db.outer :: caused by :: \
             Failed to optimize pipeline :: caused by :: can't $divide by zero"
        );
    }

    #[test]
    fn a_non_array_is_an_executor_error_naming_the_command() {
        for (ns, spec) in [
            ("db.$cmd.aggregate", Bson::Int32(5)),
            ("db.outer", Bson::String("abc".into())),
            ("db.$cmd.aggregate", Bson::Null),
            ("db.$cmd.aggregate", Bson::Document(doc! {"a": 1})),
        ] {
            let _command = InCommand::enter(ns);
            let err = documents_stage(Some(&spec), &Vars::new(), None, 0).unwrap_err();
            assert_eq!(err.code, 5858203, "{spec:?}");
            assert_eq!(err.code_name, "Location5858203", "{spec:?}");
            assert_eq!(
                err.errmsg,
                format!(
                    "Executor error during aggregate command on namespace: {ns} :: \
                     caused by :: an array is expected"
                ),
                "{spec:?}"
            );
        }
    }
}

/// Whether `stages`, all of them ones a `$skip` or `$limit` moves ahead of
/// on its way to the `$sort` before them, hold one that passes one document
/// on for each: a `$match` after them would then move ahead of it too.
fn moves_past_sort(stages: &[Bson], one_for_one: &dyn Fn(&Bson) -> bool) -> bool {
    let bound = |s: &Bson| matches!(stage_name(s), "$skip" | "$limit");
    stages.iter().all(|s| bound(s) || one_for_one(s)) && stages.iter().any(one_for_one)
}

/// The `$skip`s and `$limit`s that reach the `$sort` before `tail` past
/// stages that pass one document on for each: the `$sort` takes in the
/// `$limit`s, and one `$skip` of their sum is left first. The most
/// documents the `$sort` keeps, if a `$limit` reached it (measured 8.2.11
/// 2026-11-30 by explain: `[{$sort}, {$project}, {$skip: 9}, {$limit:
/// 50}]` runs as a `$sort` that keeps 59, `$skip: 9` and the `$project`;
/// `[{$sort}, {$limit: 50}, {$skip: 9}, {$limit: 20}]` as one that keeps
/// 29 and the `$skip`) (RM-360).
fn sort_takes_limits(tail: &mut Vec<crate::cursors::TailStage>) -> Option<usize> {
    use crate::cursors::TailStage::{Limit, Many, One, Skip};
    let (mut kept, mut skipped, mut ones, mut taken) = (None::<usize>, 0usize, 0, 0);
    for stage in tail.iter() {
        match stage {
            Skip(n) => skipped = skipped.saturating_add(*n),
            Limit(n) => {
                let n = n.saturating_add(skipped);
                kept = Some(kept.map_or(n, |k| k.min(n)));
            }
            One => ones += 1,
            Many { .. } => break,
        }
        taken += 1;
    }
    let first = (skipped > 0).then_some(Skip(skipped));
    let moved: Vec<_> = first
        .into_iter()
        .chain(std::iter::repeat_n(One, ones))
        .collect();
    tail.splice(..taken, moved);
    kept
}

/// Fold the `$skip`s and `$limit`s side by side as mongod's optimizer
/// does: two `$skip`s add up (`DocumentSourceSkip::doOptimizeAt`), two
/// `$limit`s keep the smaller (`DocumentSourceLimit::doOptimizeAt`); a
/// `$skip` and a `$limit` stay as written, in either order (measured
/// 8.2.11 2026-11-29 by explain: `[{$group}, {$skip: 3}, {$limit: 100},
/// {$skip: 4}]` keeps its three stages). A `$limit` right after a
/// `$unwind` that keeps every document is also copied ahead of it, unless
/// one no larger is there (measured 8.2.11 2026-11-30 by explain:
/// `[{$group}, {$limit: 80}, {$unwind}, {$limit: 50}]` runs `$limit: 50`
/// on both sides) (RM-360).
fn fold_skips_and_limits(tail: &mut Vec<crate::cursors::TailStage>) {
    use crate::cursors::TailStage::{Limit, Many, Skip};
    let mut i = 0;
    while i + 1 < tail.len() {
        match (tail[i], tail[i + 1]) {
            (Skip(a), Skip(b)) => {
                tail[i] = Skip(a.saturating_add(b));
                tail.remove(i + 1);
                i = i.saturating_sub(1);
            }
            (Limit(a), Limit(b)) => {
                tail[i] = Limit(a.min(b));
                tail.remove(i + 1);
                i = i.saturating_sub(1);
            }
            (Many { keeps: true, .. }, Limit(n)) if !matches!(i.checked_sub(1).map(|p| tail[p]), Some(Limit(m)) if m <= n) =>
            {
                tail.insert(i, Limit(n));
                i = i.saturating_sub(1);
            }
            _ => i += 1,
        }
    }
}

#[cfg(test)]
mod fold_skips_and_limits_tests {
    use super::{fold_skips_and_limits, sort_takes_limits};
    use crate::cursors::TailStage::{Limit, Many, One, Skip};

    #[test]
    fn folds_as_mongods_optimizer_does() {
        let mut t = vec![Skip(7), Skip(5)];
        fold_skips_and_limits(&mut t);
        assert_eq!(t, vec![Skip(12)]);
        let mut t = vec![Limit(50), Limit(20)];
        fold_skips_and_limits(&mut t);
        assert_eq!(t, vec![Limit(20)]);
        let mut t = vec![Skip(7), Limit(50)];
        fold_skips_and_limits(&mut t);
        assert_eq!(t, vec![Skip(7), Limit(50)]);
        let mut t = vec![Skip(3), Limit(100), Skip(4)];
        fold_skips_and_limits(&mut t);
        assert_eq!(t, vec![Skip(3), Limit(100), Skip(4)]);
        let mut t = vec![Limit(9), One, Skip(1), Skip(2), Limit(4), Limit(3)];
        fold_skips_and_limits(&mut t);
        assert_eq!(t, vec![Limit(9), One, Skip(3), Limit(3)]);
    }

    #[test]
    fn a_limit_is_copied_ahead_of_an_unwind_that_keeps_every_document() {
        let unwind = |each, keeps| Many {
            each,
            pending: 0,
            keeps,
        };
        let (a, b) = (unwind(0, true), unwind(1, true));
        let mut t = vec![Limit(80), a, Limit(50)];
        fold_skips_and_limits(&mut t);
        assert_eq!(t, vec![Limit(50), a, Limit(50)]);
        let mut t = vec![Limit(20), a, Limit(50)];
        fold_skips_and_limits(&mut t);
        assert_eq!(t, vec![Limit(20), a, Limit(50)]);
        let mut t = vec![a, b, Limit(50)];
        fold_skips_and_limits(&mut t);
        assert_eq!(t, vec![Limit(50), a, Limit(50), b, Limit(50)]);
        let mut t = vec![unwind(0, false), Limit(50)];
        fold_skips_and_limits(&mut t);
        assert_eq!(t, vec![unwind(0, false), Limit(50)]);
    }

    #[test]
    fn a_sort_takes_in_the_limits_that_reach_it() {
        let mut t = vec![One, Skip(9), Limit(50)];
        assert_eq!(sort_takes_limits(&mut t), Some(59));
        assert_eq!(t, vec![Skip(9), One]);
        let mut t = vec![Limit(50), Skip(9), Limit(20)];
        assert_eq!(sort_takes_limits(&mut t), Some(29));
        assert_eq!(t, vec![Skip(9)]);
        let mut t = vec![One, Skip(9)];
        assert_eq!(sort_takes_limits(&mut t), None);
        assert_eq!(t, vec![Skip(9), One]);
    }
}

/// Where the `planned` stages that end `stages` run, or `None` when others
/// stand there. Several `$match`es side by side are planned as one, which
/// passes on what the last of them does.
fn planned_places(stages: &[Bson], planned: &[String]) -> Option<Vec<usize>> {
    let mut end = stages.len();
    let mut places = Vec::with_capacity(planned.len());
    for name in planned.iter().rev() {
        end = end.checked_sub(1)?;
        if stage_name(&stages[end]) != name {
            return None;
        }
        places.push(end);
        while name == "$match" && end > 0 && stage_name(&stages[end - 1]) == "$match" {
            end -= 1;
        }
    }
    places.reverse();
    Some(places)
}

#[cfg(test)]
mod planned_places_tests {
    use super::planned_places;
    use bson::{bson, Bson};

    fn stages(names: &[&str]) -> Vec<Bson> {
        names.iter().map(|n| bson!({ *n: {} })).collect()
    }

    fn places(run: &[&str], planned: &[&str]) -> Option<Vec<usize>> {
        let planned: Vec<String> = planned.iter().map(|n| n.to_string()).collect();
        planned_places(&stages(run), &planned)
    }

    #[test]
    fn stages_are_found_from_the_end() {
        let run = ["$project", "$unwind", "$redact"];
        assert_eq!(places(&run, &["$unwind", "$redact"]), Some(vec![1, 2]));
        assert_eq!(places(&run, &[]), Some(vec![]));
    }

    #[test]
    fn matches_side_by_side_are_the_last_of_them() {
        let run = ["$set", "$match", "$match", "$unwind"];
        assert_eq!(
            places(&run, &["$set", "$match", "$unwind"]),
            Some(vec![0, 2, 3])
        );
    }

    #[test]
    fn stages_elsewhere_are_not_found() {
        assert_eq!(places(&["$unwind", "$match"], &["$unwind"]), None);
        assert_eq!(places(&["$unwind"], &["$set", "$unwind"]), None);
    }
}

/// The classic stages around the blocking stage a pipeline read through
/// mongod's cursor stage ends in (RM-360).
#[derive(Clone, Debug, PartialEq, Eq)]
struct AfterCursorStage {
    /// The stages between the cursor stage and the blocking stage, each
    /// pulled once per document it passes on and once more for the end.
    between: usize,
    /// The names of those stages when a `$match`, `$redact` or `$unwind` is
    /// among them, so what each passes on is kept; else none, each passing
    /// on what it takes.
    front: Vec<String>,
    /// The blocking stage pulls every document, however few the pipeline
    /// returns (a `$sort` that took in a `$limit`, a `$group`).
    limited: bool,
    /// The stages after a `$group` up to and including the last `$sort`,
    /// `$group` or `$count` after it, each pulled once per document the stage passes on and
    /// once more for the end, as the `$group` is.
    held: usize,
    /// The stages after those, each pulled once per document returned.
    passing: usize,
    /// The stages after those when one drops or stops (`$skip`,
    /// `$limit`), which tick as they pull instead.
    tail: Option<Vec<crate::cursors::TailStage>>,
    /// The stages after a closing `$group` or `$count`, as written, when
    /// one ends the stages read through the cursor stage: the stages
    /// after it are counted by the groups it passes on.
    after_group: Option<usize>,
    /// The `$match`es, `$redact`s and `$unwind`s among those stages, by
    /// their place after the `$group` and name: each pulls until it has a document
    /// to pass on, so its ticks turn on what it makes of each. So are the
    /// `$group`s and `$count`s among them, whose total alone is kept.
    many: Vec<(usize, String)>,
    /// The most documents the last `$sort` after the `$group` keeps, when
    /// it took in a `$limit`.
    kept: Option<usize>,
}

impl AfterCursorStage {
    fn sorted(between: usize, limited: bool) -> Self {
        Self {
            between,
            front: Vec::new(),
            limited,
            held: 0,
            passing: 0,
            tail: None,
            after_group: None,
            many: Vec::new(),
            kept: None,
        }
    }
}

/// The stages after a `$group` that ends what mongod's slot-based engine
/// runs, when there are some and each passes on one document for each it
/// takes, or is a `$skip` or `$limit` (RM-1101): as the stages a pull
/// goes through, the `$skip`s and `$limit`s side by side folded as
/// mongod's optimizer folds them, and how many stages were written.
fn projected_after_sbe_group(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    pipeline: &[Bson],
    hint: Option<&Bson>,
    collation: Option<&secantus_core::collation::Collation>,
) -> Option<ProjectedAfterSbe> {
    use crate::cursors::TailStage;
    let hoisted = crate::explain::hoist::hoist_runnable(pipeline);
    let pushed = crate::explain::sbe_pushdown(storage, db, coll, &hoisted, hint, collation)?;
    let name = |s: &Bson| {
        s.as_document()
            .and_then(|d| d.keys().next())
            .map_or(String::new(), String::clone)
    };
    let after = hoisted.get(pushed..)?;
    let one_for_one = |s: &Bson| {
        matches!(
            name(s).as_str(),
            "$project" | "$unset" | "$addFields" | "$set" | "$replaceRoot" | "$replaceWith"
        ) && !crate::agg_stream::mentions_meta(s)
    };
    if pushed == 0 || name(&hoisted[pushed - 1]) != "$group" || after.is_empty() {
        return None;
    }
    let mut tail = Vec::new();
    let mut many: Vec<(usize, String)> = Vec::new();
    for (j, s) in after.iter().enumerate() {
        if one_for_one(s) {
            tail.push(TailStage::One);
            continue;
        }
        // A `$match`, `$redact` or `$unwind` stays where it is written and
        // passes on none, one or several for each group it takes.
        if matches!(name(s).as_str(), "$match" | "$redact" | "$unwind")
            && !crate::agg_stream::mentions_meta(s)
        {
            tail.push(TailStage::Many {
                each: many.len(),
                pending: 0,
                keeps: s
                    .as_document()
                    .and_then(|d| d.get_document("$unwind").ok())
                    .and_then(|u| u.get_bool("preserveNullAndEmptyArrays").ok())
                    .unwrap_or(false),
            });
            many.push((j, name(s)));
            continue;
        }
        let n = match name(s).as_str() {
            "$skip" | "$limit" => {
                s.as_document()
                    .and_then(|d| d.values().next())
                    .and_then(|v| match v {
                        Bson::Int32(n) if *n >= 0 => Some(*n as usize),
                        Bson::Int64(n) if *n >= 0 => Some(*n as usize),
                        _ => None,
                    })?
            }
            _ => return None,
        };
        tail.push(if name(s) == "$skip" {
            TailStage::Skip(n)
        } else {
            TailStage::Limit(n)
        });
    }
    let written = tail.len();
    fold_skips_and_limits(&mut tail);
    Some((tail, written, many))
}

/// The stages after a `$group` mongod's slot-based engine ran, as
/// [`projected_after_sbe_group`] reads them: the stages a pull goes through,
/// how many were written, and the `$match`es, `$redact`s and `$unwind`s
/// among those by their place and name.
type ProjectedAfterSbe = (Vec<crate::cursors::TailStage>, usize, Vec<(usize, String)>);

/// Whether mongod reads a `$sample` through the record store's random cursor
/// (`PipelineD::createRandomCursorExecutor`): the collection holds more than
/// 100 records and the sample is no more than the cluster parameter
/// `internalQueryCutoffForSampleFromRandomCursor` (5%) of them. The records the size
/// storer counts, as mongod's `numRecords()` does. Returns that count.
fn sample_random_cursor(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    stage: &Bson,
) -> Option<i64> {
    let size = stage
        .as_document()?
        .get_document("$sample")
        .ok()?
        .get("size")
        .and_then(sample_size)?;
    let records = storage.collection_sizes(db, coll).ok()?.records;
    (records > 100
        && (size as f64) <= (records as f64) * crate::cluster_params::sample_cutoff(storage))
    .then_some(records)
}

/// The collection a `$unionWith` reads when it closes `pipeline` over
/// mongod's cursor stage with no stages before it and nothing to run in its
/// own pipeline (RM-1101).
fn union_after_cursor_stage(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    pipeline: &[Bson],
    hint: Option<&Bson>,
    collation: Option<&secantus_core::collation::Collation>,
) -> Option<String> {
    let hoisted = crate::explain::hoist::hoist_runnable(pipeline);
    if crate::explain::sbe_pushdown(storage, db, coll, &hoisted, hint, collation).is_some() {
        return None;
    }
    let query = crate::explain::pipeline_canonical(coll, pipeline);
    if query.skip != 0 || query.limit != 0 || query.rest.len() != 1 {
        return None;
    }
    let spec = query.rest[0].as_document()?.get("$unionWith")?;
    let from = match spec {
        Bson::String(s) => s.as_str(),
        Bson::Document(d) if d.get_array("pipeline").map_or(true, Vec::is_empty) => {
            d.get_str("coll").ok()?
        }
        _ => return None,
    };
    let options = storage.get_collection_options(db, from).ok()?;
    (storage.collection_exists(db, from).unwrap_or(false)
        && !options.contains_key("viewOn")
        && !options.contains_key("collation")
        && !options.contains_key("timeseries"))
    .then(|| from.to_string())
}

/// A `$facet` that closes stages passing one document on for each, as
/// mongod's `$cursor` stage feeds it (RM-1101): the stages before it, and
/// each of its pipelines.
struct FacetShape {
    before: Vec<Bson>,
    facets: Vec<Vec<Bson>>,
}

impl FacetShape {
    /// The `getNext` calls the pipeline makes, after the cursor stage's own
    /// buffers: `DocumentSourceFacet::doGetNext` asks each facet's pipeline,
    /// in turn, for every result it has, and asks again until all of them
    /// have ended; each pipeline starts with a consumer of the tee buffer
    /// (`TeeBuffer::getNext`), which loads the cursor stage's documents
    /// through the stages before the facet once (every document, and one
    /// more call that finds the end), tells a consumer that has had them all
    /// to pause while another has not, and loads again when all have -- a
    /// call that finds the end again. A pipeline that ended is asked again
    /// by the second round, whose consumers find the buffer empty and load
    /// once more. Every stage's `getNext` is one tick of the command's
    /// interrupt checker, which all of them share.
    ///
    /// A stage is called once for each document it passes on and once for
    /// each call that finds the end. `None`: a stage that is not run as it
    /// was written (the counts are not known).
    #[allow(clippy::too_many_arguments)]
    fn ticks(
        &self,
        fed: Vec<Document>,
        found_end: usize,
        db: &str,
        coll: Option<&str>,
        vars: &Vars,
        storage: &dyn crate::storage::Storage,
        collation: Option<&Collation>,
        cmd_doc: &Document,
    ) -> Result<Option<u64>, CommandError> {
        let run = |docs: Vec<Document>, stage: &Bson| {
            run_segmented(
                docs,
                std::slice::from_ref(stage),
                db,
                coll,
                vars,
                storage,
                collation,
                cmd_doc,
                None,
            )
        };
        let mut docs = fed;
        for stage in &self.before {
            docs = run(docs, stage)?;
        }
        let n = docs.len() as u64;
        let before = self.before.len() as u64;
        let facets = self.facets.len() as u64;
        // The source's calls: every document and the end, the end again
        // when the buffer is loaded for the last time, and once more by
        // each facet's second round. Each is a call down the stages before
        // the facet, which pass on what they are given.
        let source = n + 2 + if facets > 1 { facets } else { 0 };
        let mut ticks = source * (before + 1);
        for stages in &self.facets {
            let mut cur = docs.clone();
            // The consumer passes on every document.
            ticks += n;
            let mut units = 0u64;
            for stage in stages {
                cur = run(cur, stage)?;
                // A stage mongod expands into two (`$count` is a `$group`
                // and a `$project`, `$bucket` and `$sortByCount` a `$group`
                // and a `$sort`) is two stages pulled, each as often as
                // the stage passes documents on; a blocking one is pulled
                // once for each document it is given and once more for the
                // end, which the stage before it passes on, the same
                // calls.
                let parts = facet_stage_units(stage);
                units += parts;
                ticks += cur.len() as u64 * parts;
            }
            // The calls that end it: one, or two with a second round.
            ticks += (units + 1) * if facets > 1 { 2 } else { 1 };
        }
        // The facet's own result and, when the batch is not full, its end.
        Ok(Some(ticks + 1 + found_end as u64))
    }
}

/// How many stages mongod's optimizer makes of one a `$facet`'s pipeline
/// holds (RM-1101).
fn facet_stage_units(stage: &Bson) -> u64 {
    match stage_name(stage) {
        "$count" | "$bucket" | "$sortByCount" => 2,
        _ => 1,
    }
}

/// The `$facet` that closes `pipeline` over mongod's cursor stage, when the
/// stages before it and in its pipelines are stages whose calls are
/// counted (`$match` and the stages that pass one document on for each).
fn facet_after_cursor_stage(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    pipeline: &[Bson],
    hint: Option<&Bson>,
    collation: Option<&secantus_core::collation::Collation>,
) -> Option<FacetShape> {
    let hoisted = crate::explain::hoist::hoist_runnable(pipeline);
    if crate::explain::sbe_pushdown(storage, db, coll, &hoisted, hint, collation).is_some() {
        return None;
    }
    let query = crate::explain::pipeline_canonical(coll, pipeline);
    if query.skip != 0 || query.limit != 0 {
        return None;
    }
    let one_for_one = |s: &Bson| {
        matches!(
            stage_name(s),
            "$project" | "$unset" | "$addFields" | "$set" | "$replaceRoot" | "$replaceWith"
        ) && !crate::agg_stream::mentions_meta(s)
    };
    let (last, before) = query.rest.split_last()?;
    let spec = last.as_document()?.get_document("$facet").ok()?;
    if !before.iter().all(one_for_one) || spec.is_empty() {
        return None;
    }
    let mut facets = Vec::new();
    for (_, stages) in spec {
        let stages = stages.as_array()?;
        if stages.is_empty()
            || !stages.iter().all(|s| {
                (one_for_one(s)
                    || matches!(
                        stage_name(s),
                        "$match"
                            | "$sort"
                            | "$group"
                            | "$count"
                            | "$bucket"
                            | "$bucketAuto"
                            | "$sortByCount"
                    ))
                    && !crate::agg_stream::mentions_meta(s)
                    && !crate::agg_meta::reads_sort_key(s)
            })
        {
            return None;
        }
        facets.push(stages.clone());
    }
    Some(FacetShape {
        before: before.to_vec(),
        facets,
    })
}

/// A `$sample` that leads `pipeline` as mongod's optimizer orders it (a
/// stage that does not depend on the order of the documents is moved after
/// it) and that it reads through the record store's random cursor
/// ([`sample_random_cursor`]): its size, and the stages after it, which must
/// each pass on one document for each they take.
fn random_cursor_sample(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    pipeline: &[Bson],
    hint: Option<&Bson>,
    collation: Option<&secantus_core::collation::Collation>,
) -> Option<(usize, usize)> {
    let _ = (hint, collation);
    let hoisted = crate::explain::hoist::hoist_runnable(pipeline);
    let (first, after) = hoisted.split_first()?;
    let size = first
        .as_document()?
        .get_document("$sample")
        .ok()?
        .get("size")
        .and_then(sample_size)?;
    sample_random_cursor(storage, db, coll, first)?;
    let one_for_one = |s: &Bson| {
        matches!(
            stage_name(s),
            "$project" | "$unset" | "$addFields" | "$set" | "$replaceRoot" | "$replaceWith"
        ) && !crate::agg_stream::mentions_meta(s)
    };
    after
        .iter()
        .all(one_for_one)
        .then_some((usize::try_from(size).ok()?, after.len()))
}

/// The documents mongod's cursor stage loads into its first buffer.
const CURSOR_STAGE_FIRST_BUFFER: usize = 32;

/// The classic stages between mongod's cursor stage and the stage that
/// ends `pipeline` (RM-360): none after the stages its slot-based engine
/// takes ([`sort_after_sbe_group`]), or, over a classic read, the stages
/// before a closing `$sort` when each passes on one document for each it
/// takes (measured 8.2.11 2026-11-18: `[{$addFields}, {$sort}]` of 300
/// documents 14 and a `getMore` of 4; `[{$project}, {$sort}]`, the
/// `$project` in the plan, 12 and 3). The second value says a `$limit`
/// after the `$sort` was folded into it, so the `$sort` pulled more
/// documents than the pipeline returned.
fn sort_after_cursor_stage(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    pipeline: &[Bson],
    hint: Option<&Bson>,
    collation: Option<&secantus_core::collation::Collation>,
) -> Option<AfterCursorStage> {
    if sort_after_sbe_group(storage, db, coll, pipeline, hint, collation) {
        return Some(AfterCursorStage::sorted(0, false));
    }
    let hoisted = crate::explain::hoist::hoist_runnable(pipeline);
    if crate::explain::sbe_pushdown(storage, db, coll, &hoisted, hint, collation).is_some() {
        return None;
    }
    let query = crate::explain::pipeline_canonical(coll, pipeline);
    let name = |s: &Bson| {
        s.as_document()
            .and_then(|d| d.keys().next())
            .map_or(String::new(), String::clone)
    };
    // A `$limit` after the `$sort` folds into it (a top-k sort), which
    // still pulls every document through the stages before it (measured
    // 8.2.11 2026-11-27: `[{$addFields}, {$sort}, {$limit: 5}]` of 300
    // documents 12).
    let mut rest = query.rest.as_slice();
    let mut limited = false;
    if let Some((last, front)) = rest.split_last() {
        let positive = last
            .as_document()
            .and_then(|d| d.get("$limit"))
            .and_then(|l| match l {
                Bson::Int32(n) => Some(i64::from(*n)),
                Bson::Int64(n) => Some(*n),
                _ => None,
            })
            .is_some_and(|n| n > 0);
        if positive && front.last().is_some_and(|s| name(s) == "$sort") {
            rest = front;
            limited = true;
        }
    }
    // A `$group` or `$count` closing such stages, run classic, pulls every
    // document through them as a limited `$sort` does, and passes on its
    // groups (measured 8.2.11 2026-11-28: `[{$addFields}, {$group}]` of
    // 300 documents in 3 groups 12, in 300 groups 14 and a `getMore` of 4;
    // `[{$addFields}, {$count}]` 12).
    let one_for_one = |s: &Bson| {
        matches!(
            name(s).as_str(),
            "$project" | "$unset" | "$addFields" | "$set" | "$replaceRoot" | "$replaceWith"
        ) && !crate::agg_stream::mentions_meta(s)
    };
    // So does one with stages after it that pass one document on for
    // each, or a `$sort` (measured 8.2.11 2026-11-28: `[{$addFields},
    // {$group}, {$project}]` of 300 documents in 300 groups 15 and a
    // `getMore` of 5; with a `$sort` after the `$group` 16 and 4).
    // A `$limit` a `$sort` after the `$group` took in is as a limited
    // `$sort` alone (measured 8.2.11 2026-11-29: `[{$addFields}, {$group},
    // {$sort}, {$limit: 50}]` of 300 groups 15).
    // A `$match`, `$redact` or `$unwind` before the blocking stage passes on
    // fewer or more documents than it takes (measured 8.2.11 2026-11-30,
    // 300 documents: `[{$unwind}, {$group}]` 13, `[{$redact}, {$group}]`
    // 13 and a `getMore` of 3). mongod's optimizer has placed them as
    // `query.rest` has.
    let refiltered = |s: &Bson| {
        matches!(name(s).as_str(), "$match" | "$redact" | "$unwind")
            && !crate::agg_stream::mentions_meta(s)
    };
    let front_names = |front: &[Bson]| -> Vec<String> {
        if front.iter().any(refiltered) {
            front.iter().map(name).collect()
        } else {
            Vec::new()
        }
    };
    // A `$sample` the random cursor does not take (see
    // [`sample_random_cursor`]) is a blocking stage over the cursor stage:
    // it pulls every document and loads them into a top-k sorter of its own
    // (`DocumentSourceSample::doGetNext`), and each of its `getNext`s calls
    // the sorter's (RM-1101, measured 8.2.11 2026-12-10).
    if let [only] = rest {
        if name(only) == "$sample"
            && query.skip == 0
            && query.limit == 0
            && crate::stats_admin::has_stats(storage, db, coll)
            && !(query.filter.is_empty() && sample_random_cursor(storage, db, coll, only).is_some())
        {
            return Some(AfterCursorStage {
                passing: 1,
                ..AfterCursorStage::sorted(0, true)
            });
        }
    }
    let at = rest.iter().position(|s| {
        matches!(
            name(s).as_str(),
            "$group" | "$count" | "$bucket" | "$bucketAuto" | "$sortByCount"
        )
    });
    if let Some(at) = at {
        let (front, last, after) = (&rest[..at], &rest[at], &rest[at + 1..]);
        if !crate::agg_stream::mentions_meta(last)
            && front.iter().all(|s| one_for_one(s) || refiltered(s))
            && query.skip == 0
            && query.limit == 0
        {
            // A second `$group` or `$count` drains the stages before it as
            // a `$sort` does, and passes on its own groups (measured 8.2.11
            // 2026-11-30: `[{$addFields}, {$group}, {$group}]` of 300
            // groups and 300 again 16 and a `getMore` of 4).
            let regroups = |s: &Bson| {
                matches!(name(s).as_str(), "$group" | "$count")
                    && !crate::agg_stream::mentions_meta(s)
            };
            // The stages before the last of these or `$sort` after it pull
            // every group and one more for the end; the rest pass on the
            // batch's.
            let last_drain = after
                .iter()
                .rposition(|s| name(s) == "$sort" || regroups(s));
            let (held, rest) = match last_drain {
                Some(i) => (i + 1, &after[i + 1..]),
                None => (0, after),
            };
            let drain = last_drain.map(|i| name(&after[i]));
            let sorts_last = drain.as_deref() == Some("$sort");
            let sortable = |s: &Bson| {
                name(s) == "$sort"
                    && !crate::agg_meta::reads_sort_key(s)
                    && !crate::agg_stream::mentions_meta(s)
            };
            // A `$redact` or `$unwind` among them passes on as many as it
            // makes of each; a `$sort` mongod's optimizer moves ahead of an
            // `$unwind` is there already in `query.rest` (measured 8.2.11
            // 2026-11-30: `[{$addFields}, {$group}, {$redact}, {$sort}]` of
            // 300 groups, 200 passing, 18 and a `getMore` of 3).
            let remade = |s: &Bson| {
                matches!(name(s).as_str(), "$redact" | "$unwind")
                    && !crate::agg_stream::mentions_meta(s)
            };
            if after[..held]
                .iter()
                .all(|s| one_for_one(s) || sortable(s) || remade(s) || regroups(s))
            {
                // After them, a `$skip` or `$limit` (not one a `$sort`
                // takes in, nor one beside another, which mongod's
                // optimizer folds) drops or stops, and is pulled as it
                // pulls (measured 8.2.11 2026-11-29: `[{$addFields},
                // {$group}, {$limit: 50}]` of 300 groups 13).
                let mut tail = Vec::new();
                use crate::cursors::TailStage;
                let mut ok = true;
                // The `$project` a `$count` ends in.
                if drain.as_deref() == Some("$count") {
                    tail.push(TailStage::One);
                }
                let mut many: Vec<_> = after[..held]
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| remade(s) || regroups(s))
                    .map(|(j, s)| (j, name(s)))
                    .collect();
                for (j, s) in rest.iter().enumerate() {
                    match name(s).as_str() {
                        // A `$match` after a `$skip` or `$limit` stays
                        // where it is written (mongod's optimizer moves
                        // one before a `$sort` or a stage it does not
                        // depend on, and into the `$group` on its `_id`),
                        // and pulls until a group passes (measured 8.2.11
                        // 2026-11-29: `[{$addFields}, {$group}, {$skip:
                        // 3}, {$match}]` of 300 groups, 99 passing, 18).
                        "$match"
                            if j > 0
                                && matches!(name(&rest[j - 1]).as_str(), "$skip" | "$limit")
                                && !(sorts_last && moves_past_sort(&rest[..j], &one_for_one))
                                && !crate::agg_stream::mentions_meta(s) =>
                        {
                            tail.push(TailStage::Many {
                                each: many.len(),
                                pending: 0,
                                keeps: false,
                            });
                            many.push((held + j, name(s)));
                        }
                        // A `$redact` or `$unwind` stays where it is
                        // written, and passes on none, one or (a
                        // `$unwind`) several for each it takes (measured
                        // 8.2.11 2026-11-30: `[{$addFields}, {$group},
                        // {$unwind}]` of 300 groups in batches of 40, 14
                        // and getMores of 3, 4, ...; with a `$redact` that
                        // drops 100 of them 15 and 4).
                        "$redact" | "$unwind" if !crate::agg_stream::mentions_meta(s) => {
                            tail.push(TailStage::Many {
                                each: many.len(),
                                pending: 0,
                                keeps: s
                                    .as_document()
                                    .and_then(|d| d.get_document("$unwind").ok())
                                    .and_then(|u| u.get_bool("preserveNullAndEmptyArrays").ok())
                                    .unwrap_or(false),
                            });
                            many.push((held + j, name(s)));
                        }
                        "$skip" | "$limit" => {
                            let n = s
                                .as_document()
                                .and_then(|d| d.values().next())
                                .and_then(|v| match v {
                                    Bson::Int32(n) if *n >= 0 => Some(*n as usize),
                                    Bson::Int64(n) if *n >= 0 => Some(*n as usize),
                                    _ => None,
                                });
                            match n {
                                Some(n) if name(s) == "$skip" => tail.push(TailStage::Skip(n)),
                                Some(n) => tail.push(TailStage::Limit(n)),
                                None => ok = false,
                            }
                        }
                        _ if one_for_one(s) => tail.push(TailStage::One),
                        _ => ok = false,
                    }
                }
                // mongod's optimizer folds a `$skip` or `$limit` beside
                // another before it runs (measured 8.2.11 2026-11-29:
                // `[{$addFields}, {$group}, {$skip: 7}, {$skip: 5}]` of
                // 300 groups 15, as one `$skip: 12`).
                fold_skips_and_limits(&mut tail);
                let kept = if sorts_last {
                    sort_takes_limits(&mut tail)
                } else {
                    None
                };
                let stops = tail.iter().any(|t| *t != crate::cursors::TailStage::One);
                if ok {
                    return Some(AfterCursorStage {
                        between: front.len(),
                        front: front_names(front),
                        limited: true,
                        held,
                        passing: tail.len(),
                        tail: stops.then_some(tail),
                        // A `$limit` the `$sort` took in still runs.
                        after_group: Some(after.len() + usize::from(limited)),
                        many,
                        kept,
                    });
                }
            }
        }
    }
    let (sort, between) = rest.split_last()?;
    let front = front_names(between);
    (query.skip == 0
        && query.limit == 0
        && (!between.is_empty() || query.projection_stage.is_some())
        && name(sort) == "$sort"
        && !crate::agg_meta::reads_sort_key(sort)
        && !crate::agg_stream::mentions_meta(sort)
        && between.iter().all(|s| one_for_one(s) || refiltered(s)))
    .then(|| AfterCursorStage {
        // The `$sort` pulls what those stages pass on, which the run keeps
        // as it does before a `$group`.
        after_group: (!front.is_empty()).then_some(usize::from(limited)),
        limited: limited || !front.is_empty(),
        front,
        ..AfterCursorStage::sorted(between.len(), limited)
    })
}

/// Whether `pipeline` ends in a stage the classic engine runs over
/// mongod's cursor stage after the stages its slot-based engine took
/// (RM-360): a `$group` followed by nothing but a `$sort`, or a `$count`,
/// `$bucket` or `$sortByCount`, which mongod expands into a `$group` SBE
/// takes and a `$project` (`$count`) or `$sort` it leaves to the pipeline
/// (measured 8.2.11 2026-11-17: `[{$count}]` 5, `[{$sortByCount}]` of 300
/// groups 12 and a `getMore` of 3, as a `$sort` of 300 groups).
fn sort_after_sbe_group(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    pipeline: &[Bson],
    hint: Option<&Bson>,
    collation: Option<&secantus_core::collation::Collation>,
) -> bool {
    let hoisted = crate::explain::hoist::hoist_runnable(pipeline);
    let Some(pushed) = crate::explain::sbe_pushdown(storage, db, coll, &hoisted, hint, collation)
    else {
        return false;
    };
    let name = |s: &Bson| {
        s.as_document()
            .and_then(|d| d.keys().next())
            .map_or(String::new(), String::clone)
    };
    if pushed > 0
        && hoisted.len() == pushed
        && matches!(
            name(&hoisted[pushed - 1]).as_str(),
            "$count" | "$bucket" | "$sortByCount"
        )
    {
        return true;
    }
    pushed > 0
        && hoisted.len() == pushed + 1
        && name(&hoisted[pushed - 1]) == "$group"
        && name(&hoisted[pushed]) == "$sort"
        && !crate::agg_meta::reads_sort_key(&hoisted[pushed])
        && !crate::agg_stream::mentions_meta(&hoisted[pushed])
}

/// [`crate::explain::hoist::drop_overridden_sorts_everywhere`] over a
/// pipeline of `coll`, except that a leading `$sort` on a time-series
/// collection's meta field stays where a later `$sort` overrides it: mongod's
/// `$_internalUnpackBucket` pushes it below the unpacking before the two
/// `$sort`s meet (`DocumentSourceInternalUnpackBucket::doOptimizeAt`,
/// "Before any other rewrites for the current stage, consider reordering
/// with $sort", r8.2.11: it reorders a `$sort` on the metadata that follows
/// the stage while no `_eventFilter` has been absorbed), so the buckets are
/// read in the default index's order
/// (300 keys and 300 buckets of 300 for `[$sort {m}, $match {v}, $sort {v}]`,
/// whatever the second sort names; measured 8.2.11, 2026-12-16).
fn drop_overridden_sorts_of(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    pipeline: &mut Vec<Bson>,
) {
    // (A second `$sort` on the meta field is pushed down as well, and the two
    // coalesce: the later one is the bucket sort, the first goes.)
    let pushed = crate::ts_store::layout_of(storage, db, coll).is_some_and(|layout| {
        let by_meta = |at: usize| {
            pipeline
                .get(at)
                .and_then(Bson::as_document)
                .filter(|d| d.len() == 1)
                .and_then(|d| d.get_document("$sort").ok())
                .is_some_and(|by| crate::ts_store::meta_sort(&layout, by).is_some())
        };
        by_meta(0) && !by_meta(1)
    });
    if pushed && pipeline.len() > 1 {
        let mut rest = pipeline.split_off(1);
        crate::explain::hoist::drop_overridden_sorts_everywhere(&mut rest);
        pipeline.append(&mut rest);
    } else {
        crate::explain::hoist::drop_overridden_sorts_everywhere(pipeline);
    }
}
