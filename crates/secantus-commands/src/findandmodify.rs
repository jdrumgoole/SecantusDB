//! The `findAndModify` command — atomically find one document and update/remove
//! it, returning the pre- or post-image.
//!
//! A port of `commands.py::_find_and_modify`, composed at the command layer from
//! the existing `Storage` trait methods: `find` limit-1 + sort picks the
//! target, then the write (`update_matching_*` / `delete_matching_with_let`)
//! is keyed by the matched `_id` *with the original query re-asserted*, in a
//! re-pick loop — a concurrent writer that changes or steals the doc makes
//! the write match 0 and we loop back, mirroring mongod re-evaluating the
//! predicate when it acquires the document write. The `new: true` post-image
//! comes from the write itself (`UpdateOutcome::post_image`, captured under
//! the storage lock), never from a re-`find` — the re-read was a race that
//! could hand two concurrent clients the same "new" document.
//!
//! `let` (`$expr` in `query`) + `collation` apply to the match (via
//! `find_collated`); the update/delete is keyed by the matched `_id`.
//!
//! Collection `validator` is enforced on the update/upsert path (code 121,
//! bypassable via `bypassDocumentValidation`), via `update_matching_array_filters`.
//!
//! **Deferred:** `arrayFilters`; `writeConcern`; `_reject_oplog_rs_write`.

use bson::{doc, Bson, Document};
use secantus_core::vars::Vars;

use crate::argtypes;
use crate::util::{bool_field, command_error, command_error_during, doc_field};
use crate::{CommandContext, CommandError, HandlerResult, StorageError};

/// `findAndModify` / `findandmodify`.
/// A bool-or-number argument read as mongod reads it: any number but zero is
/// true. `as_bool` alone read `upsert: 1` as false, so nothing was inserted.
fn truthy(value: Option<&Bson>) -> bool {
    match value {
        Some(Bson::Boolean(b)) => *b,
        Some(Bson::Int32(n)) => *n != 0,
        Some(Bson::Int64(n)) => *n != 0,
        Some(Bson::Double(d)) => *d != 0.0,
        Some(Bson::Decimal128(d)) => d.to_string().parse::<f64>().unwrap_or(0.0) != 0.0,
        _ => false,
    }
}

/// `findAndModify` as mongod's IDL parses it, before the command runs: its
/// fields and their types, the collection's name and `query`'s type. A
/// command refused here never ran -- no `Slow query` line, no profile entry,
/// not a connection's first command (RM-386, measured 8.2.11). An undefined
/// `$$variable` and a namespace mongod does not write are refused as it runs.
pub(crate) fn parse(doc: &Document) -> Result<(), CommandError> {
    const FIELDS: &[&str] = &[
        "findAndModify",
        "findandmodify",
        "query",
        "sort",
        "remove",
        "update",
        "new",
        "fields",
        "upsert",
        "bypassDocumentValidation",
        "bypass_document_validation",
        "arrayFilters",
        "hint",
        "collation",
        "let",
        "runtimeConstants",
        "legacyRuntimeConstants",
        "encryptionInformation",
        "sampleId",
        "bypassEmptyTsReplacement",
        "rawData",
        "originalQuery",
        "originalCollation",
        // Taken and ignored by mongod 8.2.11.
        "batchSize",
    ];
    if let Some(key) = argtypes::unknown_field(doc, FIELDS) {
        return Err(CommandError::new(
            40415,
            "IDLUnknownField",
            format!("BSON field 'findAndModify.{key}' is an unknown field."),
        ));
    }
    argtypes::require_bool_or_number(
        doc,
        "bypassDocumentValidation",
        "findAndModify.bypassDocumentValidation",
    )?;
    // `upsert` takes a bool OR any number here, unlike `update.updates.multi`.
    argtypes::require_bool_or_number(doc, "upsert", "findAndModify.upsert")?;
    argtypes::require_object(doc, "let", "findAndModify.let")?;
    for (field, path) in [
        ("fields", "findAndModify.fields"),
        ("sort", "findAndModify.sort"),
        ("collation", "findAndModify.collation"),
    ] {
        argtypes::require_object(doc, field, path)?;
    }
    argtypes::require_array_of_objects(doc, "arrayFilters", "findAndModify.arrayFilters")?;
    argtypes::require_hint(doc, "hint")?;
    // An `update` that is no update says so before what it does not go with.
    match doc.get("update") {
        None | Some(Bson::Document(_)) => {}
        Some(Bson::Array(stages)) => {
            if !stages.iter().all(|s| matches!(s, Bson::Document(_))) {
                return Err(CommandError::new(
                    14,
                    "TypeMismatch",
                    "Each element of the 'pipeline' array must be an object",
                ));
            }
        }
        Some(_) => {
            return Err(CommandError::new(
                9,
                "FailedToParse",
                "Update argument must be either an object or an array",
            ))
        }
    }
    // `new` and `remove` follow `upsert` above into the bool-OR-number family,
    // not the strict bool that `update.updates.multi` uses.
    argtypes::require_bool_or_number(doc, "new", "findAndModify.new")?;
    argtypes::require_bool_or_number(doc, "remove", "findAndModify.remove")?;
    match doc
        .get("findAndModify")
        .or_else(|| doc.get("findandmodify"))
    {
        Some(Bson::String(_)) => {}
        _ => {
            return Err(CommandError::new(
                2,
                "BadValue",
                "findAndModify requires a string collection name",
            ))
        }
    }
    // `query` must be a document. mongod rejects a bare value (e.g. an ObjectId
    // passed as a findOneAnd* filter) with TypeMismatch (14) rather than treating
    // it as an empty filter — mongo-node-driver's "object ids as a query
    // predicate" tests assert the error.
    // A null `query` is no query, as for the other optional fields.
    if let Some(q) = doc.get("query").filter(|q| !matches!(q, Bson::Null)) {
        if !matches!(q, Bson::Document(_)) {
            let ty = secantus_core::query::bson_type_name(q);
            return Err(CommandError::new(
                14,
                "TypeMismatch",
                format!(
                    "BSON field 'findAndModify.query' is the wrong type '{ty}', \
                     expected type 'object'"
                ),
            ));
        }
    }
    Ok(())
}

/// Options of a `findAndModify` that do not go together.
pub(crate) fn contradiction(doc: &Document) -> Result<(), CommandError> {
    let return_new = truthy(doc.get("new"));
    let upsert = truthy(doc.get("upsert"));
    let is_remove = truthy(doc.get("remove"));
    let update = doc.get("update");
    // Mutually-exclusive arg validation (FailedToParse, code 9). `remove` is
    // incompatible with all THREE of these; only the first was checked, so
    // `remove` alongside `new` or `upsert` was accepted and the delete ran --
    // mongod refuses the command outright. Wordings probed 8.2.11 (2026-09-02),
    // trailing space in the `upsert` one included.
    if is_remove && update.is_some() {
        return Err(CommandError::new(
            9,
            "FailedToParse",
            "Cannot specify both an update and remove=true",
        ));
    }
    if is_remove && return_new {
        return Err(CommandError::new(
            9,
            "FailedToParse",
            "Cannot specify both new=true and remove=true; 'remove' always returns the deleted \
             document",
        ));
    }
    if is_remove && upsert {
        return Err(CommandError::new(
            9,
            "FailedToParse",
            "Cannot specify both upsert=true and remove=true ",
        ));
    }
    if !is_remove && update.is_none() {
        return Err(CommandError::new(
            9,
            "FailedToParse",
            "Either an update or remove=true must be specified",
        ));
    }
    Ok(())
}

pub fn find_and_modify(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    parse(doc)?;
    crate::generic::refuse_buckets_flag(doc)?;
    let coll = match doc
        .get("findAndModify")
        .or_else(|| doc.get("findandmodify"))
    {
        Some(Bson::String(s)) => s.clone(),
        _ => {
            return Err(CommandError::new(
                2,
                "BadValue",
                "findAndModify requires a string collection name",
            ))
        }
    };
    if let Some(e) = crate::admin::invalid_write_namespace(&ctx.db_name, &coll) {
        return Ok(e.into_reply());
    }
    let query = doc_field(doc, "query");
    // `sort: {$natural: ±1}` picks the first or last document in storage
    // order. It used to be passed down as a field named `$natural`, which no
    // document has, so `-1` returned the FIRST document.
    let natural_hint = match doc.get("sort").and_then(Bson::as_document) {
        Some(sort) => argtypes::natural_sort(sort, doc.get("hint"))?,
        None => None,
    };
    let sort = doc
        .get("sort")
        .and_then(Bson::as_document)
        .filter(|_| natural_hint.is_none());
    let fields = doc.get("fields").and_then(Bson::as_document);
    // The document is projected, or found by its `_id` with no plan.
    let sort = sort.filter(|s| fields.is_some() || !crate::text::sort_unread(s, &query));
    let return_new = truthy(doc.get("new"));
    let upsert = truthy(doc.get("upsert"));
    // `as_bool` is None for a NUMBER, so `remove: 1` / `remove: 1.5` read as
    // "no remove" and then failed the update-or-remove check. mongod takes the
    // same bool-OR-number values the validator above accepts and reads a
    // nonzero one as true.
    let is_remove = truthy(doc.get("remove"));
    let update = doc.get("update");
    // An upsert into a collection that is not there creates it as it
    // writes, and plans its `_id` lookup against the collection it made:
    // IDHACK, which mongod builds without its planner and a check of its own
    // (9 checks, not the express path's 10; measured 8.2.11, 2026-12-10).
    if upsert
        && !is_remove
        && doc.get("hint").is_none()
        && doc.get("collation").is_none()
        && crate::explain::is_id_point(&query)
    {
        if let Ok(storage) = ctx.storage() {
            if !storage
                .collection_exists(&ctx.db_name, &coll)
                .unwrap_or(true)
            {
                crate::explain::plans_nothing();
            }
        }
    }
    contradiction(doc)?;
    // `arrayFilters` belongs to an operator update and to nothing else
    // (measured 8.2.11, 2026-10-12: both of these ran, ignoring it).
    let has_array_filters = doc.get("arrayFilters").is_some_and(|f| f != &Bson::Null);
    if has_array_filters && is_remove {
        return Ok(CommandError::new(
            9,
            "FailedToParse",
            "Cannot specify arrayFilters and remove=true",
        )
        .into_reply());
    }
    if has_array_filters && matches!(update, Some(Bson::Array(_))) {
        return Ok(CommandError::new(
            9,
            "FailedToParse",
            "Cannot specify arrayFilters and a pipeline update",
        )
        .into_reply());
    }
    // The rest is read with the collection held, which an upsert makes first:
    // one refused below leaves it behind (measured 8.2.11).
    if upsert {
        crate::crud::create_for_upsert(ctx.storage()?, &ctx.db_name, &coll)?;
    }
    // An upsert whose query holds `$expr` is refused (224) once its update,
    // collation and array filters are read, before its query, sort,
    // projection and hint are.
    let expr_upsert = upsert && secantus_core::update::upsert_query_has_expr(&query);
    // An undefined `$$variable` is a PARSE error (17276). The `update` may be a
    // PIPELINE, whose stages carry mongod's `Invalid $<stage> :: caused by ::`
    // wrapper; the query filter never does.
    {
        let bound: Vec<String> = match doc.get("let") {
            Some(Bson::Document(d)) => d.keys().cloned().collect(),
            _ => Vec::new(),
        };
        let vars = crate::util::command_let_vars(doc.get("let"), ctx);
        if let Some(Bson::Document(q)) = doc.get("query").filter(|_| !expr_upsert) {
            if let Some((code, msg)) = argtypes::expression_problem_in_filter_with(q, &bound, &vars)
            {
                return Err(CommandError::new(
                    code,
                    crate::util::error_code_name(code),
                    msg,
                ));
            }
        }
        if let Some(u) = doc.get("update") {
            if let Some((code, msg, stage)) = argtypes::expression_problem_in_update(u, &bound) {
                return Err(CommandError::new(
                    code,
                    crate::util::error_code_name(code),
                    argtypes::wrap_expression_problem(&msg, &stage),
                ));
            }
        }
    }
    if let Some(Bson::Document(u)) = update {
        if let Some((code, errmsg)) = crate::crud::update_spec_error(u) {
            return Ok(
                CommandError::new(code, crate::util::error_code_name(code), errmsg).into_reply(),
            );
        }
    }
    // A pipeline is checked before any document is looked for, so a bad one
    // is refused when nothing matches too. It was then a silent no-op.
    if let Some(Bson::Array(stages)) = update {
        if let Some(problem) = pipeline_update_problem(stages, &ctx.db_name) {
            return Ok(problem.into_reply());
        }
    }
    if let Some(Bson::Document(vars)) = doc.get("let") {
        if let Some((code, errmsg)) = argtypes::let_problem(vars, true) {
            return Ok(
                CommandError::new(code, crate::util::error_code_name(code), errmsg).into_reply(),
            );
        }
    }
    if !expr_upsert {
        if let Err(f) = crate::aggregate::filter_expr_parse(&query) {
            return Ok(crate::aggregate::parse_error(None, &f).into_reply());
        }
        if let Some((code, errmsg)) = sort.and_then(argtypes::sort_spec_problem) {
            return Ok(
                CommandError::new(code, crate::util::error_code_name(code), errmsg).into_reply(),
            );
        }
    }
    // So is the projection.
    if let Some(Bson::Document(spec)) = doc.get("fields").filter(|_| !expr_upsert) {
        if return_new && spec.keys().any(|k| k.ends_with(".$")) {
            return Ok(CommandError::new(
                2,
                "BadValue",
                "cannot use a positional projection and return the new document",
            )
            .into_reply());
        }
        if let Err(f) = crate::find::projection_parse(spec) {
            return Ok(crate::aggregate::parse_error(None, &f).into_reply());
        }
        if let Some(problem) = crate::find::projection_name_error(spec)
            .or_else(|| crate::find::projection_mix_error(spec))
            .or_else(|| crate::find::projection_expression_error(spec, doc.get("let"), ctx))
        {
            return Ok(problem.into_reply());
        }
    }

    let storage = ctx.storage()?;
    // `$text` needs a text index: mongod's 27 (measured 8.2.11).
    if let Some((code, errmsg)) = crate::crud::text_write_problem(
        storage,
        &ctx.db_name,
        &coll,
        &query,
        argtypes::given_hint(doc),
        doc.get_document("sort")
            .ok()
            .filter(|s| fields.is_some() || !crate::text::sort_unread(s, &query)),
        upsert,
    ) {
        return Ok(
            CommandError::new(code, crate::util::error_code_name(code), errmsg).into_reply(),
        );
    }
    // A standalone has no cluster time for `$$CLUSTER_TIME` to read.
    if let Some(e) = update.and_then(|u| {
        crate::util::cluster_time_unavailable(
            ctx.replica_set_name.is_none(),
            std::slice::from_ref(u),
        )
    }) {
        return Ok(e.into_reply());
    }
    // A replacement is a document given whole: an empty timestamp in it is
    // filled, as on an insert.
    let filled_update = match update {
        Some(Bson::Document(u)) if !secantus_core::update::is_operator_form(u) => {
            crate::crud::fill_empty_timestamps(u, storage).map(Bson::Document)
        }
        _ => None,
    };
    let update = filled_update.as_ref().or(update);
    // A time-series collection takes a `remove` with no sort, and nothing else.
    if storage
        .get_collection_options(&ctx.db_name, &coll)
        .is_ok_and(|o| o.contains_key("timeseries"))
    {
        if let Some(problem) = crate::timeseries::find_and_modify_problem(doc) {
            return Ok(CommandError::new(72, "InvalidOptions", problem).into_reply());
        }
    }
    // A sort reads one document, which mongod prints as `limit=1` beside
    // the sort (8.2.11, 2026-10-20), for an update and a remove alike.
    let given_sort = doc.get_document("sort").ok().filter(|s| !s.is_empty());
    let mut shown = crate::explain::CanonicalQuery::plain(&ctx.db_name, &coll, &query);
    shown.sort = given_sort;
    shown.limit = given_sort.map(|_| 1);
    if !expr_upsert {
        crate::util::validate_hint(storage, &ctx.db_name, &coll, doc.get("hint"), &shown)?;
    }
    let plain = !doc.contains_key("hint") && !doc.contains_key("collation");
    crate::operator_counters::write(&query, update, plain);
    // Command `let` (visible to `$expr` in `query`) + `collation` apply to the
    // match. The subsequent update/delete is keyed by the matched doc's `_id`.
    let let_vars = crate::util::command_let_vars(doc.get("let"), ctx);
    // mongod substitutes them before it plans a write's query too.
    let _constant_vars = secantus_core::expr_rewrite::constant_vars(&let_vars);
    let query = crate::text::bind(
        storage,
        &ctx.db_name,
        &coll,
        &query,
        sort.is_some_and(|s| crate::text::sort_by_score(s).1)
            || fields.is_some_and(|f| f.values().any(crate::text::reads_score)),
    )
    .map_err(command_error)?;
    let collation = crate::util::effective_collation(storage, &ctx.db_name, &coll, doc)?;
    let _active = secantus_core::collation::activate(collation.as_ref());
    // A time-series collection's one `findAndModify`, a `remove`: the first
    // measurement the query matches, deleted from its bucket.
    if is_remove && crate::ts_store::layout_of(storage, &ctx.db_name, &coll).is_some() {
        let gone = crate::ts_store::delete(
            storage,
            &ctx.db_name,
            &coll,
            &query,
            true,
            &let_vars,
            collation.as_ref(),
        )?;
        let value = match gone.into_iter().next() {
            Some(found) => project_value(found, fields, &query, None, &let_vars)?,
            None => {
                return Ok(doc! {
                    "lastErrorObject": { "n": 0 },
                    "value": Bson::Null,
                    "ok": 1.0,
                })
            }
        };
        return Ok(doc! {
            "lastErrorObject": { "n": 1 },
            "value": value,
            "ok": 1.0,
        });
    }
    // `arrayFilters` ($[ident] identifiers) for an operator-form update.
    let array_filters: Vec<Document> = doc
        .get("arrayFilters")
        .and_then(Bson::as_array)
        .map(|a| a.iter().filter_map(|b| b.as_document().cloned()).collect())
        .unwrap_or_default();
    if let Some(Bson::Document(u)) = doc.get("update") {
        if let Some(e) = argtypes::array_filters_refusal(u, &array_filters) {
            return Ok(e.into_reply());
        }
    }
    if expr_upsert {
        return Ok(CommandError::new(
            224,
            crate::util::error_code_name(224),
            "$expr is not allowed in the query predicate for an upsert",
        )
        .into_reply());
    }
    // Pipeline-form update (`update: [ {$set: …}, … ]`) vs operator/replacement.
    let pipeline = update.and_then(Bson::as_array);

    // Collection validator on the post-apply doc (code 121) unless
    // `bypassDocumentValidation` / `validationAction: warn|off`, mirroring the
    // `update` handler. Threaded into the update via `update_matching_array_filters`.
    // The `findAndModify` command is unusual in that the canonical wire field is
    // the snake_case `bypass_document_validation` (what pymongo's
    // `find_one_and_*` helpers emit); accept the camelCase spelling too for
    // raw-command callers.
    let bypass = bool_field(doc, "bypassDocumentValidation", false)
        || bool_field(doc, "bypass_document_validation", false);
    let val_opts = storage
        .get_collection_options(&ctx.db_name, &coll)
        .map_err(command_error)?;
    // `validationLevel: "moderate"` exempts documents that ALREADY failed the
    // validator from update-time validation; `"off"` disables it entirely.
    // Both were stored by `create` / `collMod` and then never consulted here.
    let validator_moderate = val_opts.get_str("validationLevel").unwrap_or("strict") == "moderate";
    let validator = if bypass {
        None
    } else {
        let action = val_opts.get_str("validationAction").unwrap_or("error");
        let level_off = val_opts.get_str("validationLevel").unwrap_or("strict") == "off";
        if level_off || action == "warn" || action == "off" {
            None
        } else {
            val_opts
                .get("validator")
                .and_then(Bson::as_document)
                .cloned()
                .or_else(|| {
                    crate::ts_buckets::validator_of(
                        storage,
                        crate::ts_buckets::lax(ctx),
                        &ctx.db_name,
                        &coll,
                    )
                })
        }
    };

    // Find → re-assert → write loop. The write below is keyed by the matched
    // doc's `_id` AND re-asserts the original query, so a concurrent writer
    // that changes (or steals) the doc between our find and our write makes
    // the write match 0 — we loop back and re-pick, mirroring mongod
    // re-evaluating the predicate when it acquires the document write. The
    // `new: true` post-image comes from the write itself
    // (`UpdateOutcome::post_image`), never from a re-`find` a concurrent
    // writer could land in front of.
    //
    // The loop is unbounded (mongod's predicate re-evaluation is too), so a
    // steal storm — many concurrent findAndModify contending for the same
    // job-queue document — is only visible if we say so. Log a warning every
    // few seconds of continuous re-picking, mirroring the storage layer's
    // write-conflict retry telemetry, so a livelock shows up in the server
    // log instead of as silent CPU.
    crate::notablescan::check(
        ctx,
        &crate::notablescan::Read {
            coll: &coll,
            filter: &query,
            sort,
            hint: natural_hint.as_ref().or(argtypes::given_hint(doc)),
            collation: collation.as_ref(),
            // A sort reads one document: mongod prints `limit=1`.
            shown: crate::notablescan::Shown {
                limit: doc
                    .get_document("sort")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .map(|_| 1),
                ..Default::default()
            },
        },
    )?;
    let repick_started = std::time::Instant::now();
    let mut repick_last_log = repick_started;
    let mut repick_count: u64 = 0;
    let mut duplicate_retried = false;
    secantus_core::deadline::begin_write_statement(crate::crud::express_write(Some(&query)));
    loop {
        // An interrupt point: each pick, so a kill also ends a re-pick storm
        // (RM-313).
        secantus_core::deadline::check_now()?;
        if repick_count > 0 {
            let now = std::time::Instant::now();
            if now.duration_since(repick_last_log) >= std::time::Duration::from_secs(5) {
                repick_last_log = now;
                eprintln!(
                    "secantus: findAndModify on {}.{} re-picking for {:.1}s \
                     ({repick_count} steals) — concurrent writers keep taking \
                     the matched document",
                    ctx.db_name,
                    coll,
                    now.duration_since(repick_started).as_secs_f64(),
                );
            }
        }
        // Find the target (first match in sort order), read as mongod's plan
        // reads it, counting what it examines (RM-023).
        let hint = natural_hint.as_ref().or(argtypes::given_hint(doc));
        let yields = secantus_core::deadline::yields();
        let selection = crate::explain::order::write_selection(
            storage,
            &crate::explain::order::Ask {
                db: &ctx.db_name,
                coll: &coll,
                filter: &query,
                sort,
                hint,
                collation: collation.as_ref(),
                vars: &let_vars,
                limit: 1,
                asked: crate::near::Asked {
                    projection: fields,
                    ..Default::default()
                },
            },
            crate::explain::order::Planned::Write {
                delete: is_remove,
                multi: false,
                upsert,
                returns: true,
            },
        )
        .map_err(|e| crate::util::command_error_during(e, "findAndModify"))?;
        // The row the read matched, as it matched it: the write does not
        // test it again (RM-391). Its `_id` and the query are the write's
        // filter, so the same bytes match that too.
        let mut matched_row = Vec::new();
        // The read ran to its end: an upsert inserts without a second one.
        let mut missed = false;
        let candidates = if let Some(sel) = selection {
            crate::opdebug::note_examined(
                sel.keys_examined,
                sel.docs_examined,
                Some(sel.summary.clone()),
            );
            crate::opdebug::note_write_run(sel.run);
            // No text index gives a sort's order.
            if sort.is_some_and(|s| !s.is_empty())
                && crate::text::holds(&query)
                && sel.summary != "EOF"
            {
                secantus_core::memlimit::note_sort_stage();
            }
            missed = sel.missed;
            matched_row = sel.matched;
            sel.first.into_iter().collect()
        } else {
            crate::explain::order::find(
                storage,
                &crate::explain::order::Ask {
                    db: &ctx.db_name,
                    coll: &coll,
                    filter: &query,
                    sort,
                    // The hint says which index is read, and so which
                    // matching document comes first.
                    hint: natural_hint.as_ref().or(argtypes::given_hint(doc)),
                    collation: collation.as_ref(),
                    vars: &let_vars,
                    limit: 1,
                    // The plan is made, and cached, once; a re-pick after a
                    // lost race reads it again. mongod's query carries a limit
                    // of one only under a sort.
                    asked: crate::near::Asked {
                        limit: i64::from(sort.is_some_and(|s| !s.is_empty())),
                        sort,
                        cached: repick_count == 0,
                        ..Default::default()
                    },
                },
            )
            .map_err(|e| crate::util::command_error_during(e, "findAndModify"))?
        };
        if repick_count == 0 {
            // The plan the first pick chose, counted once however many times a
            // lost race re-picks.
            crate::explain::order::count_index_use(
                storage,
                &crate::explain::order::Ask {
                    db: &ctx.db_name,
                    coll: &coll,
                    filter: &query,
                    sort,
                    hint: natural_hint.as_ref().or(argtypes::given_hint(doc)),
                    collation: collation.as_ref(),
                    vars: &let_vars,
                    limit: 1,
                    asked: Default::default(),
                },
                crate::explain::order::Uses::Write {
                    delete: is_remove,
                    multi: false,
                    upsert,
                    returns: true,
                },
            );
        }
        let matched = candidates.into_iter().next();

        // No match.
        let Some(mut matched_bytes) = matched else {
            if upsert && !is_remove {
                let first = if missed {
                    crate::explain::order::Pin::Rows(Vec::new())
                } else {
                    crate::explain::order::Pin::Store(Vec::new())
                };
                let outcome = match crate::explain::order::pinned(storage, first, || {
                    if let Some(stages) = pipeline {
                        storage.update_matching_pipeline(
                            &ctx.db_name,
                            &coll,
                            &query,
                            stages,
                            false,
                            true,
                            &let_vars,
                            collation.as_ref(),
                            validator.as_ref(),
                            validator_moderate,
                            return_new,
                        )
                    } else {
                        let upd = update
                            .and_then(Bson::as_document)
                            .cloned()
                            .unwrap_or_default();
                        storage.update_matching_array_filters(
                            &ctx.db_name,
                            &coll,
                            &query,
                            &upd,
                            false,
                            true,
                            &array_filters,
                            &let_vars,
                            collation.as_ref(),
                            validator.as_ref(),
                            validator_moderate,
                            return_new,
                        )
                    }
                }) {
                    Ok(o) => o,
                    // It lost a race to insert the very key it asks for:
                    // mongod runs it again, and it finds the document.
                    Err(StorageError::DuplicateKey(at))
                        if missed
                            && !duplicate_retried
                            && crate::explain::order::names_key(&query, &at) =>
                    {
                        duplicate_retried = true;
                        repick_count += 1;
                        continue;
                    }
                    Err(e) => return Ok(storage_err_reply(e, validator.as_ref())),
                };
                let upserted_id = outcome.upserted_id.unwrap_or(Bson::Null);
                if upserted_id != Bson::Null && is_capped(storage, &ctx.db_name, &coll) {
                    crate::lock_manager::note_capped_record_lock()?;
                }
                crate::transactions::note_statement(0, crate::transactions::StmtRecord::Delete);
                let value = if return_new && upserted_id != Bson::Null {
                    match outcome.post_image {
                        // The upserted doc, from the write itself — a re-`find`
                        // here races concurrent writers to the same doc.
                        Some(post) => project_value(post, fields, &query, None, &let_vars)?,
                        None => Bson::Null,
                    }
                } else {
                    Bson::Null
                };
                return Ok(doc! {
                    "lastErrorObject": { "n": 1, "updatedExisting": false, "upserted": upserted_id },
                    "value": value,
                    "ok": 1.0,
                });
            }
            // `updatedExisting` belongs to an UPDATE; a remove that matched
            // nothing reports `n` alone.
            // No document reached the engine, so mongod's parse-time checks
            // of the update's operands have not run here (RM-065).
            if let Some(Bson::Document(u)) = update.filter(|_| !is_remove) {
                if let Some((code, errmsg)) =
                    secantus_core::update::update_parse_error(u, &array_filters)
                {
                    let name = crate::mongod_codes::code_name(code).unwrap_or("BadValue");
                    return Ok(CommandError::new(code, name, errmsg).into_reply());
                }
            }
            let last_error = if is_remove {
                doc! { "n": 0 }
            } else {
                doc! { "n": 0, "updatedExisting": false }
            };
            return Ok(doc! {
                "lastErrorObject": last_error,
                "value": Bson::Null,
                "ok": 1.0,
            });
        };

        // The read yielded, so another writer may have changed the document
        // since it matched: it is read again, as mongod's `ensureStillMatches`
        // does, and picked again when it no longer matches (RM-843).
        if secantus_core::deadline::yields() != yields {
            if let Some((rid, _)) = matched_row.first().cloned() {
                let now = storage
                    .records_by_id(&ctx.db_name, &coll, std::slice::from_ref(&rid))
                    .map_err(command_error)?
                    .and_then(|mut rows| rows.pop().flatten());
                match now {
                    Some(now) if now == matched_bytes => {}
                    Some(now) if still_matches(&now, &query, &let_vars, collation.as_ref())? => {
                        matched_row = vec![(rid, now.clone())];
                        matched_bytes = now;
                    }
                    _ => {
                        repick_count += 1;
                        continue;
                    }
                }
            }
        }
        let mut matched_doc = decode(&matched_bytes)?;
        // The score it was found with, which a projection of the document as
        // updated reads too (measured 8.2.11, 2026-12-29).
        let mut score = crate::text::score(&query, &matched_doc, &let_vars, collation.as_ref());
        let matched_id = matched_doc.get("_id").cloned().unwrap_or(Bson::Null);
        // The write filter: the matched `_id` plus the original query re-asserted,
        // so the write only lands if the doc still satisfies the predicate.
        let mut write_filter = doc! { "_id": matched_id.clone() };
        if !query.is_empty() {
            write_filter.insert("$and", vec![Bson::Document(query.clone())]);
        }
        // Under a collation that `_id` equality also matches every `_id` the
        // collation holds equal (`"k"` and `"K"`), so the write names the
        // record of the document picked, or it would change another one.
        let mut picked = None;
        if collation.is_some() {
            let records = storage
                .record_ids_of(&ctx.db_name, &coll, &[&matched_bytes])
                .map_err(command_error)?;
            if let Some(records) = records {
                let Some(record) = records.into_iter().next().flatten() else {
                    // Removed since it was picked.
                    repick_count += 1;
                    continue;
                };
                picked = Some(record);
            }
        }

        // remove=true: delete the matched doc, return its (pre-image) value.
        if is_remove {
            let (deleted, row) = write_picked(storage, picked, matched_row, || {
                storage.delete_matching_with_let(
                    &ctx.db_name,
                    &coll,
                    &write_filter,
                    1,
                    &let_vars,
                    collation.as_ref(),
                )
            });
            let deleted = match deleted {
                Ok(n) => n,
                Err(e) => return Ok(storage_err_reply(e, validator.as_ref())),
            };
            // The document it removed, which another writer may have changed
            // since the read above.
            if let Some(row) = row.filter(|row| *row != matched_bytes) {
                matched_doc = decode(&row)?;
                score = crate::text::score(&query, &matched_doc, &let_vars, collation.as_ref());
            }
            if deleted == 0 {
                // A concurrent writer removed or changed the doc first — the
                // pre-image in hand was never ours to claim. Re-pick.
                repick_count += 1;
                continue;
            }
            if is_capped(storage, &ctx.db_name, &coll) {
                crate::lock_manager::note_capped_record_lock()?;
            }
            crate::transactions::note_statement(0, crate::transactions::StmtRecord::Delete);
            let value = project_value(matched_doc, fields, &query, score, &let_vars)?;
            // No `updatedExisting`: mongod reports it only for an UPDATE, and
            // drivers read `lastErrorObject` field by field.
            return Ok(doc! {
                "lastErrorObject": { "n": 1 },
                "value": value,
                "ok": 1.0,
            });
        }

        // Command-layer validator check that produces mongod's `errInfo`
        // (failingDocumentId + per-operator details) — storage enforces the
        // validator too, but its error lacks the detail drivers' errorResponse tests
        // read (mongo-c-driver findOneAndUpdate-errorResponse). Only the
        // operator/replacement form is reconstructible in-memory here; pipeline-form
        // falls back to storage's plain 121. Purely additive: it only short-circuits
        // on a clear post-apply validation failure, otherwise the storage write runs.
        if let Some(v) = &validator {
            if pipeline.is_none() {
                let upd = update
                    .and_then(Bson::as_document)
                    .cloned()
                    .unwrap_or_default();
                if let Ok(post) = secantus_core::update::apply_update(&matched_doc, &upd, false) {
                    if let Some((errmsg, info)) = crate::crud::validation_failure(v, &post) {
                        return Ok(doc! {
                            "ok": 0.0,
                            "errmsg": crate::util::exec_wrapped(
                                errmsg,
                                true,
                                "findAndModify",
                            ),
                            "code": 121,
                            "codeName": "DocumentValidationFailure",
                            "errInfo": info,
                        });
                    }
                }
            }
        }

        // A capped collection's update asks for the document it wrote, to see
        // whether its size changed.
        let capped = is_capped(storage, &ctx.db_name, &coll);
        let want_post = return_new || capped;
        // update: apply it to the matched doc (pipeline-form or operator/replacement).
        let (update_result, row) = write_picked(storage, picked, matched_row, || {
            if let Some(stages) = pipeline {
                storage.update_matching_pipeline(
                    &ctx.db_name,
                    &coll,
                    &write_filter,
                    stages,
                    false,
                    false,
                    &let_vars,
                    collation.as_ref(),
                    validator.as_ref(),
                    validator_moderate,
                    want_post,
                )
            } else {
                let upd = update
                    .and_then(Bson::as_document)
                    .cloned()
                    .unwrap_or_default();
                storage.update_matching_array_filters(
                    &ctx.db_name,
                    &coll,
                    &write_filter,
                    &upd,
                    false,
                    false,
                    &array_filters,
                    &let_vars,
                    collation.as_ref(),
                    validator.as_ref(),
                    validator_moderate,
                    want_post,
                )
            }
        });
        let outcome = match update_result {
            Ok(o) => o,
            Err(e) => return Ok(storage_err_reply(e, validator.as_ref())),
        };
        if outcome.matched == 0 {
            // Lost the race — the doc no longer satisfies the query. Re-pick.
            repick_count += 1;
            continue;
        }
        if let Some(row) = row.filter(|row| *row != matched_bytes) {
            matched_doc = decode(&row)?;
            score = crate::text::score(&query, &matched_doc, &let_vars, collation.as_ref());
            matched_bytes = row;
        }
        crate::profiler::note_modified(outcome.modified);
        // An update of a capped collection's document that changes its size
        // removes the record and inserts another.
        if outcome.modified > 0 && capped {
            let resized = outcome.post_image.as_ref().is_some_and(|post| {
                secantus_core::bsondoc::to_vec(post).is_ok_and(|b| b.len() != matched_bytes.len())
            });
            if resized {
                crate::lock_manager::note_capped_record_lock()?;
            }
        }
        if outcome.modified > 0 {
            crate::transactions::note_statement(0, crate::transactions::StmtRecord::Delete);
        }

        let value = if return_new {
            match outcome.post_image {
                // The post-image the write itself produced, captured under the
                // storage lock — never a re-`find` a concurrent writer can beat.
                Some(post) => project_value(post, fields, &query, score, &let_vars)?,
                None => Bson::Null,
            }
        } else {
            project_value(matched_doc, fields, &query, score, &let_vars)?
        };
        return Ok(doc! {
            "lastErrorObject": { "n": 1, "updatedExisting": true },
            "value": value,
            "ok": 1.0,
        });
    }
}

// --- helpers -------------------------------------------------------------

/// Run `f`, the write of the document this command picked, over the record
/// `picked` alone when it is given, and over the store's own candidates for
/// the write's filter otherwise. `rows` as
/// [`crate::explain::order::with_matched`] takes them.
fn write_picked<T>(
    storage: &dyn crate::storage::Storage,
    picked: Option<crate::storage::RecordId>,
    rows: Vec<(crate::storage::RecordId, Vec<u8>)>,
    f: impl FnOnce() -> T,
) -> (T, Option<Vec<u8>>) {
    crate::explain::order::with_matched(storage, rows, || {
        let Some(record) = picked else {
            return f();
        };
        let mut f = Some(f);
        let mut out = None;
        storage.with_candidate_order(vec![record], &mut || {
            if let Some(run) = f.take() {
                out = Some(run());
            }
        });
        match out {
            Some(done) => done,
            None => (f.take().expect("the write ran or it did not"))(),
        }
    })
}

/// Whether the document `blob` matches `query`, as the write's plan tests it.
fn still_matches(
    blob: &[u8],
    query: &Document,
    vars: &Vars,
    collation: Option<&secantus_core::collation::Collation>,
) -> Result<bool, CommandError> {
    let raw = bson::RawDocument::from_bytes(blob)
        .map_err(|e| CommandError::new(1, "InternalError", e.to_string()))?;
    secantus_core::query::matches_raw(raw, query, vars, collation).map_err(|f| {
        crate::util::command_error_during(crate::explain::stream::fault(f), "findAndModify")
    })
}

/// Whether `db.coll` is a capped collection.
fn is_capped(storage: &dyn crate::storage::Storage, db: &str, coll: &str) -> bool {
    storage.collection_is_capped(db, coll).unwrap_or(false)
}

/// What mongod refuses about a pipeline given as the `update`, as a command
/// error: a stage that is not a document, has no single name, or is unknown,
/// one an update may not run, and a stage whose own argument is malformed.
fn pipeline_update_problem(stages: &[Bson], db: &str) -> Option<CommandError> {
    const ALLOWED: [&str; 6] = [
        "$set",
        "$addFields",
        "$unset",
        "$project",
        "$replaceRoot",
        "$replaceWith",
    ];
    if let Err(e) = crate::aggregate::validate_stage_names(stages, db) {
        return Some(e);
    }
    for stage in stages {
        let name = stage
            .as_document()
            .and_then(|s| s.keys().next())
            .map(String::as_str)
            .unwrap_or_default();
        if !ALLOWED.contains(&name) {
            return Some(CommandError::new(
                72,
                "InvalidOptions",
                format!("{name} is not allowed to be used within an update"),
            ));
        }
    }
    if let Err(e) = crate::pipeline_limits::check(stages) {
        return Some(e);
    }
    if let Some((code, errmsg)) = argtypes::stage_spec_error(stages) {
        return Some(CommandError::new(
            code,
            crate::util::error_code_name(code),
            errmsg,
        ));
    }
    crate::aggregate::validate_parse(stages)
        .and_then(|()| crate::aggregate::validate_unknown_exprs(stages))
        .err()
}

fn decode(bytes: &[u8]) -> Result<Document, CommandError> {
    secantus_core::bsondoc::from_bytes(bytes)
        .map_err(|e| CommandError::new(1, "InternalError", format!("decode: {e}")))
}

/// [`project_value`] under a projection that reads the text score, which is
/// missing without a `$text` (measured 8.2.11, 2026-12-29).
fn project_with_score(
    mut value: Document,
    spec: &Document,
    query: &Document,
    score: Option<f64>,
    vars: &Vars,
) -> Result<Bson, CommandError> {
    let read = crate::text::projection_reading_score(spec);
    if let Some(score) = score {
        value.insert(crate::text::SCORE, score);
    }
    // The metadata fields are left as they are given, which projects nothing.
    let mut out = match project_plainly(value, &read, query, vars)? {
        Bson::Document(out) => out,
        other => return Ok(other),
    };
    out.remove(crate::text::SCORE);
    if let Some(score) = score {
        let whole = spec.iter().filter(|(_, v)| {
            matches!(
                secantus_core::projection::meta_spec(v),
                Some("textScore" | "score")
            )
        });
        for (field, _) in whole {
            secantus_core::aggregate::set_added_field(&mut out, field, &Bson::Double(score));
        }
    }
    Ok(Bson::Document(out))
}

/// Apply the optional projection to a value document, returning it as `Bson`.
fn project_value(
    value: Document,
    fields: Option<&Document>,
    query: &Document,
    score: Option<f64>,
    vars: &Vars,
) -> Result<Bson, CommandError> {
    if let Some(spec) = fields.filter(|f| f.values().any(crate::text::reads_score)) {
        return project_with_score(value, spec, query, score, vars);
    }
    match fields {
        Some(spec) if !spec.is_empty() => project_plainly(value, spec, query, vars),
        _ => Ok(Bson::Document(value)),
    }
}

fn project_plainly(
    value: Document,
    spec: &Document,
    query: &Document,
    vars: &Vars,
) -> Result<Bson, CommandError> {
    let q = if query.is_empty() { None } else { Some(query) };
    secantus_core::projection::apply_projection_with(&value, spec, q, vars)
        .map(Bson::Document)
        .map_err(|f| {
            // A Fallback carrying a mongod code is a real server error,
            // raised on the document: mongod's plan executor error
            // (measured 8.2.11, 2026-10-24). Only a bare Defer becomes
            // the generic refusal. Same treatment as `find` -- these
            // two share the engine, so a projection fix in one is a
            // fix in both.
            match f.as_mongo() {
                Some((code, msg)) => CommandError::new(
                    code,
                    crate::util::error_code_name(code),
                    format!("Plan executor error during findAndModify :: caused by :: {msg}"),
                ),
                None => CommandError::new(
                    2,
                    "BadValue",
                    "projection is not supported by the Rust server",
                ),
            }
        })
}

/// Shape a storage error into an `ok: 0` reply (findAndModify is single-doc, so
/// errors are command-level, not per-op `writeErrors`). Preserves the E11000
/// `keyPattern` / `keyValue`.
fn storage_err_reply(e: StorageError, validator: Option<&Document>) -> Document {
    match e {
        StorageError::ValidationFailure(failing) => {
            let mut r = command_error_during(
                StorageError::ValidationFailure(failing.clone()),
                "findAndModify",
            )
            .into_reply();
            if let Some(v) = validator {
                let (errmsg, info) = crate::crud::validation_report(v, &failing);
                r.insert(
                    "errmsg",
                    crate::util::exec_wrapped(errmsg, true, "findAndModify"),
                );
                r.insert("errInfo", info);
            }
            r
        }
        StorageError::DuplicateKey(info) => {
            let mut r = doc! {
                "ok": 0.0,
                "errmsg": crate::util::exec_wrapped(info.errmsg, info.exec, "findAndModify"),
                "code": 11000,
                "codeName": "DuplicateKey",
            };
            if let Some(kp) = info.key_pattern {
                r.insert("keyPattern", kp);
            }
            if let Some(kv) = info.key_value {
                r.insert("keyValue", kv);
            }
            if let Some(extra) = info.extra {
                r.extend(extra);
            }
            r
        }
        other => command_error_during(other, "findAndModify").into_reply(),
    }
}
