//! The `find` command — the keystone read path, and the producer of the cursors
//! the registry (R3) manages.
//!
//! A port of `commands.py::_find`'s non-tailable path. The Rust storage's
//! `find` returns the full ordered match set (it does not take skip / limit /
//! projection), so this handler does them: fetch (sorted, optionally hinted) →
//! `skip` → `limit` → `projection` (via `secantus_core::projection`) →
//! `_split_into_cursor` (firstBatch + register the remainder).
//!
//! Empty-result filter validation: when nothing matched, the filter is re-run
//! once against an empty document so an invalid / unsupported filter surfaces
//! `BadValue` (as it would against a non-empty collection through the storage
//! scan) instead of silently returning an empty cursor.
//!
//! `tailable: true` on a capped collection opens a tailable cursor: the matched
//! docs seed firstBatch (+ a queued remainder), then [`TailableFindProducer`]
//! polls for docs inserted afterwards (capped rollover → `CappedPositionLost`).
//!
//! **Notes:**
//! * `let` IS applied — command `let` vars (`$$NOW` + evaluated values) are
//!   visible to `$expr` in the filter, threaded through `find_collated`.
//!   `collation` IS applied — filter matching + sort order are collation-aware
//!   (COLLSCAN-forced); a non-ASCII / numericOrdering collation → `BadValue`.

use secantus_core::vars::Vars;
use std::sync::Arc;

use bson::{doc, Bson, Document};

use crate::argtypes;
use crate::cursors::{CursorProducer, CursorRegistry, TailableOptions};
use crate::storage::{RecordId, Storage};
use crate::util::{
    as_i64, bool_field, coll_arg, command_error, doc_field, docs_to_bson, encode_docs_ref,
};
use crate::{
    CommandContext, CommandError, HandlerResult, DEFAULT_BATCH_SIZE, MAX_GETMORE_BATCH_BYTES,
};

/// Producer for a tailable cursor on a capped collection (`find` with
/// `tailable: true`). Each `produce` scans the collection for documents whose
/// **RecordId** sorts after the last one returned — insertion order, which is
/// what mongod's tailable cursors follow and what capped FIFO eviction uses
/// (`id_key` order only coincides for monotonic `_id`s). If the cursor's anchor
/// has been evicted by capped rollover (the collection's min RecordId now
/// exceeds it), it surfaces `CappedPositionLost` (136). Mirrors
/// `commands.py::_find_tailable` (whose Python server is still `id_key`-keyed, so
/// there id_key IS insertion order — this RecordId form is the Rust-server fix).
struct TailableFindProducer {
    storage: Arc<dyn Storage>,
    db: String,
    coll: String,
    after: Option<i64>,
    fatal: Option<CommandError>,
    /// The cursor's query: a document inserted later is returned only if it
    /// matches, and in the cursor's projection. Both were dropped after the
    /// first batch, so a filtered tail returned every new document whole.
    filter: Document,
    projection: Option<Document>,
    let_vars: Vars,
    collation: Option<secantus_core::collation::Collation>,
    /// `returnKey` / `showRecordId`, shaped on every batch (RM-1008).
    shape: TailShape,
    /// The oplog tail when the last scan began. Every insert into the
    /// collection logs an entry, so a document the scan missed has a later
    /// seq: an `awaitData` getMore waits for the oplog to pass this, and
    /// sleeps until a write instead of rescanning (and re-taking an
    /// execution ticket) in a loop (RM-355).
    seen_seq: i64,
}

impl CursorProducer for TailableFindProducer {
    fn produce(&mut self, _want: usize) -> Vec<Vec<u8>> {
        if self.fatal.is_some() {
            return Vec::new();
        }
        // Read before the scan, so a write that races it moves the tail past
        // this and wakes the wait.
        self.seen_seq = crate::snapshot::tail_seq(self.storage.as_ref());
        // Capped rollover: if the doc we last returned has been evicted, the
        // cursor is lapped — mongod kills it with CappedPositionLost.
        if let Some(after) = self.after {
            match self.storage.collection_min_recordid(&self.db, &self.coll) {
                Ok(Some(min)) if min > after => {
                    self.fatal = Some(capped_position_lost());
                    return Vec::new();
                }
                Ok(None) => {
                    self.fatal = Some(capped_position_lost());
                    return Vec::new();
                }
                _ => {}
            }
        }
        match self
            .storage
            .scan_docs_after_recordid(&self.db, &self.coll, self.after)
        {
            Ok(rows) if !rows.is_empty() => {
                self.after = Some(rows[rows.len() - 1].0);
                if self.filter.is_empty() && self.projection.is_none() && !self.shape.any() {
                    return rows.into_iter().map(|(_rid, doc)| doc).collect();
                }
                let _active = secantus_core::collation::activate(self.collation.as_ref());
                let mut out = Vec::with_capacity(rows.len());
                let in_sets = secantus_core::query::InSets::prepare(&self.filter);
                let _in_sets = secantus_core::query::InSetsGuard::install(&in_sets);
                for (rid, blob) in rows {
                    let Ok(d) = secantus_core::bsondoc::from_bytes(blob.as_slice()) else {
                        continue;
                    };
                    let keep = self.filter.is_empty()
                        || secantus_core::query::matches(
                            &d,
                            &self.filter,
                            &self.let_vars,
                            self.collation.as_ref(),
                        )
                        .unwrap_or(false);
                    if !keep {
                        continue;
                    }
                    if self.shape.any() {
                        let projected = match &self.projection {
                            Some(spec) if !self.shape.return_key => project_to_docs(
                                vec![blob],
                                spec,
                                &self.filter,
                                &self.let_vars,
                                &format!("{}.{}", self.db, self.coll),
                            )
                            .ok()
                            .and_then(|mut v| v.pop()),
                            _ => Some(d),
                        };
                        if let Some(p) = projected {
                            if let Ok(mut enc) =
                                crate::util::encode_docs(vec![self.shape.apply(p, Some(rid))])
                            {
                                out.append(&mut enc);
                            }
                        }
                        continue;
                    }
                    match &self.projection {
                        None => out.push(blob),
                        Some(spec) => {
                            if let Ok(mut projected) = project_to_docs(
                                vec![blob],
                                spec,
                                &self.filter,
                                &self.let_vars,
                                &format!("{}.{}", self.db, self.coll),
                            ) {
                                if let Some(p) = projected.pop() {
                                    if let Ok(mut enc) = crate::util::encode_docs(vec![p]) {
                                        out.append(&mut enc);
                                    }
                                }
                            }
                        }
                    }
                }
                out
            }
            _ => Vec::new(),
        }
    }

    fn position(&self) -> i64 {
        self.seen_seq
    }

    fn invalidated(&self) -> bool {
        false
    }

    fn fatal_error(&self) -> Option<CommandError> {
        self.fatal.clone()
    }
}

/// What `returnKey` and `showRecordId` make of a tailable cursor's rows. Its
/// plan is a COLLSCAN, which has no index key: `returnKey` answers an empty
/// document for each match (and suppresses `showRecordId`), and
/// `showRecordId` adds the document's `$recordId` after its fields (mongod
/// 8.2.11, RM-1008).
#[derive(Clone, Copy, Default)]
struct TailShape {
    return_key: bool,
    show_record_id: bool,
}

impl TailShape {
    fn any(self) -> bool {
        self.return_key || self.show_record_id
    }

    fn apply(self, mut d: Document, rid: Option<i64>) -> Document {
        if self.return_key {
            return Document::new();
        }
        if let (true, Some(rid)) = (self.show_record_id, rid) {
            d.insert("$recordId", Bson::Int64(rid));
        }
        d
    }
}

fn capped_position_lost() -> CommandError {
    CommandError::new(
        136,
        "CappedPositionLost",
        "CollectionScan died due to position in capped collection being deleted.",
    )
}

/// Shape a `BadValue` for a filter the matcher couldn't evaluate, naming the
/// offending operator when there's an unrecognised one (e.g. `$badOperator`) so
/// drivers' error-document tests see the operator in the message, matching
/// mongod / the Python server.
pub(crate) fn query_filter_error(filter: &Document) -> CommandError {
    // An unrecognised aggregation-expression operator inside a `$expr` is
    // mongod's `168 InvalidPipelineOperator` — `Unrecognized expression '$op'` —
    // not a generic query-operator `BadValue`.
    if let Some(op) = unknown_expr_operator_in_filter(filter) {
        return CommandError::new(
            168,
            "InvalidPipelineOperator",
            format!("Unrecognized expression '{op}'"),
        );
    }
    // An invalid `$jsonSchema` keyword carries mongod's own code (9
    // FailedToParse / 14 TypeMismatch), not the generic BadValue.
    if let Some((code, name, msg)) = json_schema_error_in_filter(filter) {
        return CommandError::new(code, name, msg);
    }
    match secantus_core::query::first_unknown_operator(filter) {
        Some(op) => CommandError::new(2, "BadValue", format!("unsupported query operator: {op}")),
        None => CommandError::new(2, "BadValue", "unsupported or invalid query filter"),
    }
}

/// The first invalid `$jsonSchema` keyword violation anywhere in `filter`
/// (recursing through `$and`/`$or`/`$nor`), as mongod's (code, codeName,
/// errmsg). mongod validates schema keywords at parse time, so the command
/// entry points check this up-front — even against an empty collection.
pub(crate) fn json_schema_error_in_filter(
    filter: &Document,
) -> Option<(i32, &'static str, String)> {
    for (k, v) in filter.iter() {
        if k == "$jsonSchema" {
            if let Some(e) = secantus_core::query::json_schema_keyword_error(v) {
                return Some(e);
            }
        } else if (k == "$and" || k == "$or" || k == "$nor") && matches!(v, Bson::Array(_)) {
            if let Bson::Array(arr) = v {
                for sub in arr {
                    if let Bson::Document(d) = sub {
                        if let Some(e) = json_schema_error_in_filter(d) {
                            return Some(e);
                        }
                    }
                }
            }
        }
    }
    None
}

/// The first unrecognised expression operator reachable through a `$expr`
/// anywhere in `filter` (recursing through `$and`/`$or`/`$nor`). `None` when no
/// `$expr` references an unknown operator.
fn unknown_expr_operator_in_filter(filter: &Document) -> Option<String> {
    for (k, v) in filter.iter() {
        if k == "$expr" {
            if let Some(op) = secantus_core::expressions::first_unknown_expr_operator(v) {
                return Some(op);
            }
        } else if (k == "$and" || k == "$or" || k == "$nor") && matches!(v, Bson::Array(_)) {
            if let Bson::Array(arr) = v {
                for sub in arr {
                    if let Bson::Document(d) = sub {
                        if let Some(op) = unknown_expr_operator_in_filter(d) {
                            return Some(op);
                        }
                    }
                }
            }
        }
    }
    None
}

/// The option of a `find` mongod refuses as it converts the find to an
/// aggregation, which it does for a view or a time-series collection
/// (`asAggregationCommand`): 168 for the first, checked in mongod's order
/// (measured 8.2.11, 2026-11-10). `singleBatch` passes with `limit: 1`, a
/// `findOne`.
pub(crate) fn aggregation_refusal(doc: &Document) -> Option<CommandError> {
    let given = |f: &str| matches!(doc.get(f), Some(Bson::Boolean(true)));
    let message = ["min", "max"]
        .into_iter()
        .find(|f| matches!(doc.get(*f), Some(Bson::Document(d)) if !d.is_empty()))
        .or_else(|| ["returnKey", "showRecordId"].into_iter().find(|f| given(f)))
        .map(|f| format!("Option {f} not supported in aggregation."))
        .or_else(|| {
            given("tailable").then(|| "Tailable cursors are not supported in aggregation.".into())
        })
        .or_else(|| {
            ["noCursorTimeout", "allowPartialResults"]
                .into_iter()
                .find(|f| given(f))
                .or_else(|| {
                    (given("singleBatch") && doc.get("limit").and_then(as_i64) != Some(1))
                        .then_some("singleBatch")
                })
                .or_else(|| given("readOnce").then_some("readOnce"))
                .map(|f| format!("Option {f} not supported in aggregation."))
        })?;
    Some(CommandError::new(168, "InvalidPipelineOperator", message))
}

/// mongod's refusal of a `find` whose filter or projection does not parse,
/// as a reply, in its parser's order: the filter's `$expr`s, an unknown
/// expression operator, a `$jsonSchema`, then the projection. Each is
/// refused before any document is read, even on an empty collection, and
/// before a view or a time-series collection is resolved (RM-483).
fn parse_problem(doc: &Document, ctx: &CommandContext) -> Result<Option<Document>, CommandError> {
    let whole = doc_field(doc, "filter");
    let filter = parsed_filter(doc);
    // Each `$expr` is parsed as mongod parses it: a malformed expression is
    // refused before any document is read.
    if let Err(f) = crate::aggregate::filter_expr_parse(&filter) {
        return Ok(Some(crate::aggregate::parse_error(None, &f).into_reply()));
    }
    // An unrecognized `$expr` expression operator is rejected by mongod at parse
    // time (before any scan), so surface `168 InvalidPipelineOperator` regardless
    // of whether the collection is empty or any doc matches. (The per-doc scan
    // path would otherwise map it to a generic BadValue.)
    if let Some(op) = unknown_expr_operator_in_filter(&filter) {
        return Ok(Some(
            CommandError::new(
                168,
                "InvalidPipelineOperator",
                format!("Unrecognized expression '{op}'"),
            )
            .into_reply(),
        ));
    }
    // Same parse-time treatment for an invalid `$jsonSchema` keyword: mongod
    // rejects it (9 FailedToParse / 14 TypeMismatch) before any scan, even on
    // an empty collection — the per-doc path would silently ignore it.
    if let Some((code, name, msg)) = json_schema_error_in_filter(&filter) {
        return Ok(Some(CommandError::new(code, name, msg).into_reply()));
    }
    // `$text` needs a text index: mongod's 27 where there is none, as the filter is parsed, so before the projection, the sort and
    // what an aggregation does not take (measured 8.2.11, 2026-12-01).
    let coll = coll_arg(doc, "find")?;
    if let Some((code, errmsg)) =
        crate::crud::parsed_text_problem(ctx.storage()?, &ctx.db_name, &coll, &whole)
    {
        return Ok(Some(
            CommandError::new(code, crate::util::error_code_name(code), errmsg).into_reply(),
        ));
    }
    let filter = whole;
    // Before the projection is parsed, and whatever the collection is: a
    // view, one that is not capped, or none (measured 8.2.11, 2026-12-01).
    if bool_field(doc, "tailable", false) && matches!(crate::near::find_near(&filter), Ok(Some(_)))
    {
        return Ok(Some(
            CommandError::new(
                2,
                "BadValue",
                "Tailable cursors and geo $near cannot be used together",
            )
            .into_reply(),
        ));
    }
    // An empty projection means "no projection".
    let Some(spec) = doc
        .get("projection")
        .and_then(Bson::as_document)
        .filter(|d| !d.is_empty())
    else {
        return Ok(None);
    };
    // mongod's projection parser, in its order: names, collisions,
    // inclusion against exclusion, and every expression inside.
    if let Err(f) = projection_parse(spec) {
        return Ok(Some(crate::aggregate::parse_error(None, &f).into_reply()));
    }
    // A projection may not mix inclusion and exclusion (except `_id`). mongod
    // rejects it at parse with a per-field 31254 / 31253 — the exact wording
    // mongo-node-driver's projection-error tests assert.
    if let Some(err) = (spec.values().filter_map(Bson::as_document)).find_map(elem_match_error) {
        return Ok(Some(err.into_reply()));
    }
    if let Some(err) = projection_mix_error(spec) {
        return Ok(Some(err.into_reply()));
    }
    // `$meta` projection parse-time validation: an unknown argument is a
    // Location17308, and `{$meta: "textScore"}` without a `$text` query is a
    // Location40218. (Recognized-but-unsupported args validate clean here and
    // are omitted from the result by `apply_projection`.)
    if let Some(err) = projection_meta_error(spec, &filter) {
        return Ok(Some(err.into_reply()));
    }
    // mongod 8.2.11 refuses a top-level `{$meta: "sortKey"}` in a read with
    // no sort, `returnKey` or not (`BadValue`, measured 2026-11-15, RM-567).
    let has_sort = doc.get_document("sort").is_ok_and(|s| !s.is_empty());
    if !has_sort && !sort_key_meta_fields(spec).is_empty() {
        return Ok(Some(
            CommandError::new(
                2,
                "BadValue",
                "cannot use sortKey $meta projection without a sort",
            )
            .into_reply(),
        ));
    }
    if let Some(e) = projection_expression_error(spec, doc.get("let"), ctx) {
        return Err(e);
    }
    // Projection validation is parse-time in mongod, so an invalid spec
    // errors even when nothing matches.
    //
    // A NAMED error is passed through: the path-collision check answers
    // mongod's own 31249 / 31250, and rewriting it to a generic BadValue
    // threw that away. Only a `Defer` -- the positional cases whose exact
    // Location code (31276 / 31395 / 51246) this engine cannot reproduce --
    // still falls back to the generic message.
    let q = (!filter.is_empty()).then_some(&filter);
    if let Err(err) = secantus_core::projection::validate_projection(spec, q) {
        let reply = match err {
            secantus_core::fallback::Fallback::Mongo { code, message, .. } => {
                CommandError::new(code, crate::util::error_code_name(code), message)
            }
            _ => CommandError::new(2, "BadValue", "invalid positional projection"),
        };
        return Ok(Some(reply.into_reply()));
    }
    Ok(None)
}

/// `find` — run a query and open a cursor over the results.
/// Build the aggregate command equivalent to a `find` on a view: the find's
/// filter / sort / skip / limit / projection become pipeline stages (in that
/// order), over the view namespace, carrying the collation / let / batchSize.
fn build_view_find_aggregate(doc: &Document, coll: &str, natural_hint: Option<&Bson>) -> Document {
    // Any other hint names an index of the collection beneath the view, and
    // the aggregate reads that collection through it: mongod refuses one
    // that names no index (2) and returns documents in its order.
    let hint = natural_hint.or_else(|| argtypes::given_hint(doc));
    let mut pipeline: Vec<Bson> = Vec::new();
    if let Some(Bson::Document(f)) = doc.get("filter") {
        if !f.is_empty() {
            pipeline.push(Bson::Document(doc! { "$match": f.clone() }));
        }
    }
    // A `$natural` sort is not a `$sort` stage (which would read `$natural`
    // as a field path and fail): it is the direction the BASE collection is
    // scanned in, which the aggregate takes as a hint.
    if let Some(Bson::Document(s)) = doc.get("sort") {
        if !s.is_empty() && natural_hint.is_none() {
            pipeline.push(Bson::Document(doc! { "$sort": s.clone() }));
        }
    }
    if let Some(n) = doc.get("skip").and_then(as_i64) {
        if n > 0 {
            pipeline.push(Bson::Document(doc! { "$skip": n }));
        }
    }
    if let Some(n) = doc.get("limit").and_then(as_i64) {
        if n > 0 {
            pipeline.push(Bson::Document(doc! { "$limit": n }));
        }
    }
    if let Some(Bson::Document(p)) = doc.get("projection") {
        if !p.is_empty() {
            pipeline.push(Bson::Document(doc! { "$project": p.clone() }));
        }
    }
    let batch_size = doc
        .get("batchSize")
        .and_then(as_i64)
        .unwrap_or(DEFAULT_BATCH_SIZE as i64);
    let mut agg = doc! {
        "aggregate": coll,
        "pipeline": pipeline,
        "cursor": { "batchSize": batch_size },
    };
    if let Some(c) = doc.get("collation") {
        agg.insert("collation", c.clone());
    }
    if let Some(l) = doc.get("let") {
        agg.insert("let", l.clone());
    }
    if let Some(h) = hint {
        agg.insert("hint", h.clone());
    }
    if let Some(a) = doc.get("allowDiskUse") {
        agg.insert("allowDiskUse", a.clone());
    }
    agg
}

pub fn find(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let reply = find_body(doc, ctx)?;
    // A cursor left open remembers the indexes its plan reads: dropping one
    // kills it (`CursorRegistry::kill_index`), as it kills mongod's plan.
    let open = reply
        .get_document("cursor")
        .ok()
        .and_then(|c| c.get_i64("id").ok())
        .filter(|id| *id != 0);
    if let (Ok(coll), Ok(storage)) = (coll_arg(doc, "find"), ctx.storage()) {
        // A time-series collection's read was the aggregate's, which
        // counted its index use and keeps its cursor's indexes.
        if storage
            .get_collection_options(&ctx.db_name, &coll)
            .is_ok_and(|o| o.contains_key("timeseries"))
        {
            return Ok(reply);
        }
        let filter = doc_field(doc, "filter");
        let collation = crate::util::effective_collation(storage, &ctx.db_name, &coll, doc)
            .ok()
            .flatten();
        let ask = crate::explain::order::Ask {
            db: &ctx.db_name,
            coll: &coll,
            filter: &filter,
            sort: doc.get_document("sort").ok(),
            hint: argtypes::given_hint(doc),
            collation: collation.as_ref(),
            vars: &Vars::new(),
            limit: 0,
            asked: crate::near::Asked {
                skip: doc.get("skip").and_then(as_i64).unwrap_or(0),
                limit: doc.get("limit").and_then(as_i64).unwrap_or(0),
                projection: doc.get_document("projection").ok(),
                ..Default::default()
            },
        };
        let uncached = doc.get("tailable").is_some_and(crate::util::truthy)
            || ["min", "max"]
                .iter()
                .any(|k| doc.get_document(k).is_ok_and(|d| !d.is_empty()));
        // The plan ran once: each index it read is used once more.
        let ran = crate::explain::order::count_index_use(
            storage,
            &ask,
            if crate::views::is_view(storage, &ctx.db_name, &coll) {
                crate::explain::order::Uses::Joined
            } else if uncached {
                crate::explain::order::Uses::Uncached
            } else {
                crate::explain::order::Uses::Find
            },
        );
        if let Some(id) = open {
            let indexes = ran.unwrap_or_else(|| crate::explain::order::plan_indexes(storage, &ask));
            if !indexes.is_empty() {
                if let Ok(cursors) = ctx.cursors() {
                    cursors.set_plan_indexes(id, indexes);
                }
            }
        }
    }
    Ok(reply)
}

/// `find` as mongod's IDL parses it, before the command runs: its fields,
/// their types and ranges, and the tailable options that go together. A
/// command refused here never ran -- no `Slow query` line, no profile entry,
/// not a connection's first command (RM-386, measured 8.2.11). The sort, the
/// `let` names, the filter and the projection are parsed as it runs, as
/// mongod's canonical query parses them.
pub(crate) fn parse(doc: &Document, db: &str) -> Result<(), CommandError> {
    let coll = coll_arg(doc, "find")?;
    if coll.starts_with('$') {
        return Err(CommandError::new(
            73,
            "InvalidNamespace",
            format!("Invalid collection name specified '{db}.{coll}'"),
        ));
    }
    if let Some(key) = argtypes::unknown_field(doc, FIND_FIELDS) {
        return Err(CommandError::new(
            40415,
            "IDLUnknownField",
            format!("BSON field 'FindCommandRequest.{key}' is an unknown field."),
        ));
    }
    // Argument types, before anything reads them. A wrong-typed slot used to be
    // silently ignored here (`and_then(as_i64)` yields None -> the default), so
    // `find.limit: "x"` returned every document and reported success. mongod
    // reports find's numeric slots under its IDL name, `FindCommandRequest.limit`,
    // NOT `find.limit` -- probed, not guessed. See `crate::argtypes`.
    for field in ["filter", "sort", "projection", "collation"] {
        argtypes::require_object_expected(doc, field)?;
    }
    for field in ["limit", "skip", "batchSize"] {
        argtypes::require_number(doc, field, &format!("FindCommandRequest.{field}"))?;
    }
    argtypes::require_object(doc, "let", "FindCommandRequest.let")?;
    // Negative `skip` / `limit` are refused, not clamped (measured 8.2.11,
    // 2026-10-01: `skip: -1` returned every document).
    for field in ["skip", "limit", "batchSize"] {
        if let Some(n) = doc.get(field).and_then(as_i64) {
            if n < 0 {
                return Err(CommandError::new(
                    2,
                    "BadValue",
                    format!("BSON field '{field}' value must be >= 0, actual value '{n}'"),
                ));
            }
        }
    }
    // A `$natural` sort is read as the command parses (`{$natural: 2}` is
    // refused before it runs); any other sort spec as it runs.
    // A `$text` is refused as the filter parses, ahead of it (RM-1016).
    if let (Some(Bson::Document(sort)), false) = (doc.get("sort"), filter_holds_text(doc)) {
        argtypes::natural_sort(sort, doc.get("hint"))?;
    }
    // `min` / `max` are the Expected-field family, which REJECTS an explicit
    // null -- not the BSON-field family, which accepts it. Probed.
    argtypes::require_object_expected(doc, "min")?;
    argtypes::require_object_expected(doc, "max")?;
    argtypes::require_bool_value(doc, "singleBatch")?;
    // The `Field '<name>' should be a boolean value` family, which — unlike the
    // BSON-field family two lines up — REJECTS an explicit null. Five more slots
    // share `singleBatch`'s rule; before this they were accepted and ignored, so
    // `tailable: "x"` silently returned a non-tailable cursor.
    for field in [
        "tailable",
        "awaitData",
        "returnKey",
        "showRecordId",
        "allowDiskUse",
        "noCursorTimeout",
        "allowPartialResults",
        "readOnce",
    ] {
        argtypes::require_bool_value(doc, field)?;
    }
    require_same_bounds(doc)?;
    let tailable_asked = bool_field(doc, "tailable", false);
    if bool_field(doc, "awaitData", false) && !tailable_asked {
        return Err(CommandError::new(
            9,
            "FailedToParse",
            "Cannot set 'awaitData' without also setting 'tailable'",
        ));
    }
    if tailable_asked {
        // A tailable cursor follows storage order and never ends, so it takes
        // no other sort and no single batch.
        let natural_forward = match doc.get("sort") {
            None | Some(Bson::Null) => true,
            Some(Bson::Document(sort)) => {
                sort.is_empty()
                    || (sort.len() == 1 && sort.get("$natural").and_then(as_i64) == Some(1))
            }
            _ => true,
        };
        if !natural_forward {
            return Err(CommandError::new(
                2,
                "BadValue",
                "cannot use tailable option with a sort other than {$natural: 1}",
            ));
        }
        if bool_field(doc, "singleBatch", false) {
            return Err(CommandError::new(
                2,
                "BadValue",
                "cannot use tailable option with the 'singleBatch' option",
            ));
        }
    }
    argtypes::require_object(doc, "readConcern", "FindCommandRequest.readConcern")?;
    argtypes::require_hint(doc, "hint")
}

/// `min` and `max` name the same fields in the same order, whatever index
/// (if any) they bound (`validateFindCommandRequest`; measured 8.2.11).
pub(crate) fn require_same_bounds(doc: &Document) -> Result<(), CommandError> {
    let bound = |field: &str| doc.get_document(field).ok().filter(|d| !d.is_empty());
    match (bound("min"), bound("max")) {
        (Some(min), Some(max)) if !min.keys().eq(max.keys()) => Err(CommandError::new(
            51176,
            "Location51176",
            "min and max must have the same field names",
        )),
        _ => Ok(()),
    }
}

/// Whether the find's filter holds a `$text`.
fn filter_holds_text(doc: &Document) -> bool {
    matches!(doc.get("filter"), Some(Bson::Document(f)) if crate::aggregate::filter_has_text(f))
}

/// The filter mongod's parser reads: up to its first `$text`, where it stops
/// (RM-1016).
fn parsed_filter(doc: &Document) -> Document {
    let filter = doc_field(doc, "filter");
    crate::crud::text_cut(&filter).map_or(filter, |(prefix, _)| prefix)
}

fn find_body(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    parse(doc, &ctx.db_name)?;
    let coll = coll_arg(doc, "find")?;
    // `{$natural: ±1}` is storage order, which `find` runs as the `$natural`
    // hint; any other spec is an ordinary sort, checked as the query is
    // canonicalised (measured 8.2.11: `sort: {a: "x"}` runs, and counts),
    // after the filter and the projection. A `$natural` hint is checked
    // before all three (2026-12-01).
    argtypes::require_natural_hint(argtypes::given_hint(doc))?;
    // With a `$text` it is read after the filter, which refuses it.
    let text = filter_holds_text(doc);
    let natural_sort = || match doc.get("sort") {
        Some(Bson::Document(sort)) => argtypes::natural_sort(sort, doc.get("hint")),
        _ => Ok(None),
    };
    let mut natural_hint = if text { None } else { natural_sort()? };
    argtypes::require_let(doc)?;
    // An undefined `$$variable` is a PARSE error (17276), not the storage
    // layer's generic "unsupported construct" BadValue.
    {
        let bound: Vec<String> = match doc.get("let") {
            Some(Bson::Document(d)) => d.keys().cloned().collect(),
            _ => Vec::new(),
        };
        let vars = crate::util::command_let_vars(doc.get("let"), ctx);
        if doc
            .get("filter")
            .is_some_and(|f| matches!(f, Bson::Document(_)))
        {
            let f = parsed_filter(doc);
            if let Some((code, msg)) =
                argtypes::expression_problem_in_filter_with(&f, &bound, &vars)
            {
                return Err(CommandError::new(
                    code,
                    crate::util::error_code_name(code),
                    msg,
                ));
            }
        }
    }

    // mongod parses the find -- its filter and its projection -- before it
    // resolves a view or a time-series collection, so a find that does not
    // parse is refused naming what it names, with no `resolvedViews`
    // (measured 8.2.11, RM-483).
    if let Some(refused) = parse_problem(doc, ctx)? {
        return Ok(refused);
    }
    if text {
        if let Some((code, errmsg)) = crate::text::read_problem(
            &doc_field(doc, "filter"),
            argtypes::given_hint(doc),
            doc.get_document("sort").ok(),
            bool_field(doc, "tailable", false),
        ) {
            return Err(CommandError::new(
                code,
                crate::util::error_code_name(code),
                errmsg,
            ));
        }
        natural_hint = natural_sort()?;
    }
    if let (None, Some(Bson::Document(sort))) = (&natural_hint, doc.get("sort")) {
        argtypes::require_sort_spec(sort)?;
        if let Some((code, errmsg)) = crate::text::sort_problem(sort, &doc_field(doc, "filter")) {
            return Err(CommandError::new(
                code,
                crate::util::error_code_name(code),
                errmsg,
            ));
        }
    }
    if !crate::explain::order::is_uncounted() {
        crate::operator_counters::filter(&doc_field(doc, "filter"));
    }
    // A view: translate the find into the equivalent aggregate over the base
    // collection (the find options become pipeline stages after the view's own
    // pipeline) and delegate — the aggregate handler resolves the view. `find` and
    // `aggregate` return the same cursor-reply shape. Mirrors commands._find.
    let is_view = {
        let storage = ctx.storage()?;
        crate::opdebug::note_resolved_views(storage, &ctx.db_name, Some(&coll), &[]);
        storage
            .get_collection_options(&ctx.db_name, &coll)
            .map(|o| o.contains_key("viewOn"))
            .unwrap_or(false)
    };
    if is_view {
        if let Some(refused) = aggregation_refusal(doc) {
            return Ok(refused.into_reply());
        }
        let agg = build_view_find_aggregate(doc, &coll, natural_hint.as_ref());
        return crate::aggregate::aggregate(&agg, ctx);
    }
    let storage = ctx.storage()?;
    ctx.cursors()?;
    // mongod answers a `find` on a time-series collection as it answers one
    // on a view: with the aggregation it converts the find to, over the
    // buckets, read through its cursor stage as a time-series `aggregate`
    // is (RM-348), and counting what it examined as that does (RM-363).
    if storage
        .get_collection_options(&ctx.db_name, &coll)
        .is_ok_and(|o| o.contains_key("timeseries"))
    {
        if let Some(refused) = aggregation_refusal(doc) {
            return Ok(refused.into_reply());
        }
        // A hint naming no index is refused over the buckets
        // (`timeseries::check_hint`; the buckets are clustered, so
        // `{_id: 1}` names none).
        if let Err(e) = crate::timeseries::check_hint(
            storage,
            &ctx.db_name,
            &coll,
            &doc_field(doc, "filter"),
            argtypes::given_hint(doc),
        ) {
            return Ok(e.into_reply());
        }
        let agg = build_view_find_aggregate(doc, &coll, natural_hint.as_ref());
        return crate::aggregate::aggregate(&agg, ctx);
    }

    let filter = crate::text::bind(
        storage,
        &ctx.db_name,
        &coll,
        &doc_field(doc, "filter"),
        ["projection", "sort"]
            .iter()
            .any(|field| doc.get(*field).is_some_and(crate::text::reads_score)),
    )
    .map_err(command_error)?;
    let skip = doc.get("skip").and_then(as_i64).unwrap_or(0).max(0) as usize;
    let limit = doc.get("limit").and_then(as_i64).unwrap_or(0).max(0) as usize; // 0 ⇒ no limit
                                                                                // Validated above; normalised so a decimal or fractional direction reaches
                                                                                // storage as the 1 / -1 mongod reads it as (a decimal -1 sorted ascending).
    let sort_owned = doc
        .get("sort")
        .and_then(Bson::as_document)
        .filter(|_| natural_hint.is_none())
        .map(argtypes::normalise_sort_spec);
    let sort = sort_owned.as_ref();
    // An empty projection means "no projection" (return full docs). Mutable
    // because `returnKey` / `showRecordId` rewrite the result set and then
    // suppress any normal projection (mongod ignores `projection` for them).
    let mut projection = doc
        .get("projection")
        .and_then(Bson::as_document)
        .filter(|d| !d.is_empty());
    let hint = natural_hint.as_ref().or_else(|| argtypes::given_hint(doc));
    argtypes::require_natural_hint(hint)?;
    let collation = crate::util::effective_collation(storage, &ctx.db_name, &coll, doc)?;
    let _active = secantus_core::collation::activate(collation.as_ref());
    // The engine the read runs in: SBE under a query setting's
    // `queryFramework: "sbe"` when SBE compiles it (RM-418), which decides
    // how its expressions answer and fail, and its plan cache key.
    let sbe = crate::explain::find_runs_in_sbe(
        storage,
        &ctx.db_name,
        &coll,
        &filter,
        doc.get_document("projection").ok(),
        skip as i64,
        hint,
        collation.as_ref(),
    );
    let _engine = secantus_core::sbe::enter(sbe);
    // Command `let` → vars visible to `$expr` in the filter.
    let let_vars = crate::util::checked_let_vars(doc.get("let"))?;
    let _constant_vars = secantus_core::expr_rewrite::constant_vars(&let_vars);
    // `batchSize` is tri-state: absent ⇒ default, 0 ⇒ empty firstBatch + cursor,
    // explicit positive ⇒ that size. A present-but-non-numeric value (e.g. a
    // string) is a TypeMismatch — mongod rejects it, and the mongo-c-driver
    // find/batchSize test sends `{batchSize: 'foo'}` expecting a server error.
    let batch_size = match doc.get("batchSize") {
        // An explicit null is ACCEPTED and means "absent" (probed): `as_i64`
        // returns None for it, which used to fall into the type error below.
        Some(Bson::Null) | None => DEFAULT_BATCH_SIZE as i64,
        Some(b) => match as_i64(b) {
            Some(n) => n,
            None => {
                return Err(CommandError::new(
                    14,
                    "TypeMismatch",
                    "BSON field 'batchSize' is the wrong type, expected a number",
                ))
            }
        },
    };
    let single_batch = bool_field(doc, "singleBatch", false);
    let tailable = bool_field(doc, "tailable", false);
    let await_data = bool_field(doc, "awaitData", false);
    let ns = format!("{}.{}", ctx.db_name, coll);

    // A tailable cursor is only valid on a capped collection (mongod rejects it
    // on a non-capped one with BadValue). Check before the fetch.
    // `local.oplog.rs` is a view of the oplog table with no entry of its own
    // in the catalog; it is there all the same.
    let is_oplog = ctx.db_name == "local" && coll == "oplog.rs";
    let exists = is_oplog
        || storage
            .collection_exists(&ctx.db_name, &coll)
            .unwrap_or(false);
    // A collection that is not there is read by mongod's EOF plan, which
    // examines nothing (RM-023).
    if !exists {
        let _planning = crate::explain::planned_apart();
        crate::opdebug::note_examined(0, 0, None);
    }
    if tailable && !exists {
        // Nothing to tail: an empty batch and no cursor, not an error.
        return Ok(doc! {
            "cursor": { "firstBatch": [], "id": Bson::Int64(0), "ns": ns },
            "ok": 1.0,
        });
    }

    // A tailable read is a scan of the collection whatever its hint, `min`
    // and `max` (of a capped one: any other is refused below).
    let tailable_hint = tailable.then(|| crate::explain::tailable_hint(hint));
    let hint = tailable_hint.as_ref().or(hint);
    let read = crate::notablescan::Read {
        coll: &coll,
        filter: &filter,
        sort,
        hint,
        collation: collation.as_ref(),
        shown: crate::notablescan::Shown {
            projection: doc.get_document("projection").ok(),
            skip: doc.get("skip").and_then(as_i64),
            limit: doc.get("limit").and_then(as_i64),
            collation: doc.get_document("collation").ok().cloned(),
            batch_size: doc.get("batchSize").and_then(as_i64),
        },
    };
    // mongod refuses it with the query it was asked, as its planner
    // prints it (RM-498).
    if tailable
        && !storage
            .collection_is_capped(&ctx.db_name, &coll)
            .map_err(command_error)?
    {
        return Ok(CommandError::new(
            2,
            "BadValue",
            read.canonical(&ctx.db_name)
                .query_error("tailable cursor requested on non capped collection"),
        )
        .into_reply());
    }
    if tailable {
        crate::notablescan::check_tailable(ctx, &read)?;
    } else {
        read.check_hint(storage, &ctx.db_name)?;
        crate::notablescan::check(ctx, &read)?;
    }

    // A read that streams: its cursor reads on as `getMore` asks, from where
    // the last batch stopped (RM-080). The rest read whole, as before.
    // `min` / `max` are refused as mongod refuses them before anything is
    // read; a read that passes may stream.
    let min_doc = doc
        .get("min")
        .and_then(Bson::as_document)
        .filter(|d| !d.is_empty() && !tailable);
    let max_doc = doc
        .get("max")
        .and_then(Bson::as_document)
        .filter(|d| !d.is_empty() && !tailable);
    let min_max_key = if min_doc.is_some() || max_doc.is_some() {
        Some(check_min_max(
            min_doc,
            max_doc,
            hint,
            storage,
            &ctx.db_name,
            &coll,
            &read.canonical(&ctx.db_name),
        )?)
    } else {
        None
    };
    // A projection's `$meta` streams when it asks for what a streamed read
    // keeps: each document's RecordId and the key it was found at, and,
    // under `returnKey`, a top-level sort key (RM-567).
    let returns_key = bool_field(doc, "returnKey", false);
    let metas_stream = |p: &Document| {
        fn ok(v: &Bson) -> bool {
            match secantus_core::projection::meta_spec(v) {
                Some(m) => matches!(m, "recordId" | "indexKey"),
                None => match v {
                    Bson::Document(d) => d.values().all(ok),
                    Bson::Array(items) => items.iter().all(ok),
                    _ => true,
                },
            }
        }
        p.values().all(|v| {
            ok(v) || (returns_key && secantus_core::projection::meta_spec(v) == Some("sortKey"))
        })
    };
    let streamable = !tailable
        && !text
        && exists
        && (min_doc.is_some() == doc.contains_key("min"))
        && (max_doc.is_some() == doc.contains_key("max"))
        && !doc
            .get_document("projection")
            .is_ok_and(|p| !metas_stream(p))
        && (natural_hint.is_some()
            || !matches!(doc.get("sort"), Some(Bson::Document(given))
                if !given.is_empty() && !crate::explain::order::plain_sort(given)));
    if streamable {
        let asked = StreamAsk {
            coll: &coll,
            filter: &filter,
            sort,
            hint,
            skip,
            limit,
            batch_size,
            single_batch,
            let_vars: &let_vars,
            ns: &ns,
            collation: collation.as_ref(),
            min: min_doc,
            max: max_doc,
            return_key: bool_field(doc, "returnKey", false),
            show_record_id: bool_field(doc, "showRecordId", false),
            sbe,
        };
        if let Some(reply) = stream_find(ctx, doc, &asked)? {
            return Ok(reply);
        }
    }
    let storage = ctx.storage()?;
    let cursors = ctx.cursors()?;

    // `min` and `max` cut the hinted index's scan at a key and fix its
    // direction: that read keeps the order the store gives it. So does a
    // sort by a value that is not 1 or -1 (`-1.5`): mongod sorts by it and
    // does not read it from an index, and by here it has been made -1.
    let bounded = !tailable && (doc.contains_key("min") || doc.contains_key("max"));
    let inexact = matches!(doc.get("sort"), Some(Bson::Document(given))
        if !text && !given.is_empty() && !crate::explain::order::plain_sort(given));
    let mut docs = if bounded || inexact {
        storage.find_collated(
            &ctx.db_name,
            &coll,
            &filter,
            sort,
            hint,
            collation.as_ref(),
            &let_vars,
        )
    } else {
        crate::explain::order::find(
            storage,
            &crate::explain::order::Ask {
                db: &ctx.db_name,
                coll: &coll,
                filter: &filter,
                sort,
                hint,
                collation: collation.as_ref(),
                vars: &let_vars,
                limit: if limit > 0 {
                    skip.saturating_add(limit) as i64
                } else {
                    0
                },
                asked: crate::near::Asked {
                    skip: skip as i64,
                    limit: limit as i64,
                    sort,
                    projection: doc
                        .get_document("projection")
                        .ok()
                        .filter(|p| !p.is_empty()),
                    cached: true,
                    with_stages: false,
                    distinct: None,
                    sbe,
                    pipeline: false,
                    no_fields: false,
                },
            },
        )
    }
    .map_err(|e| crate::util::read_exec_error(e, "find", &format!("{}.{}", ctx.db_name, coll)))?;

    // A sort mongod's plan does in memory is held to its budget: spilled to
    // disk, or refused (292) under `allowDiskUse: false` (RM-315). The read
    // above already put the documents in order; the sorter counts them as
    // mongod's `SORT` stage does, and writes its runs when they spill.
    if let (Some(spec), false) = (sort, bounded || inexact) {
        let ask = crate::explain::order::Ask {
            db: &ctx.db_name,
            coll: &coll,
            filter: &filter,
            sort,
            hint,
            collation: collation.as_ref(),
            vars: &let_vars,
            limit: if limit > 0 {
                skip.saturating_add(limit) as i64
            } else {
                0
            },
            asked: Default::default(),
        };
        if crate::explain::order::sorts_in_memory(storage, &ask)
            && storage
                .collection_exists(&ctx.db_name, &coll)
                .unwrap_or(true)
        {
            let _disk_use = secantus_core::memlimit::allow_disk_use(
                doc.get_bool("allowDiskUse").unwrap_or(true),
            );
            let _budgets = secantus_core::memlimit::with_budgets(crate::aggregate::budgets_of(ctx));
            let mut decoded = crate::util::decode_docs(docs.clone())?;
            let (spec, scored) = crate::text::sort_by_score(spec);
            if text && scored {
                for d in decoded.iter_mut() {
                    crate::text::attach_score(&filter, d, &let_vars, collation.as_ref());
                }
            }
            let sizing = secantus_core::sorter::Sizing {
                made: None,
                beside: None,
                sizes: None,
                source: secantus_core::sorter::SortSource::QueryLayer,
                fields: None,
                budget: secantus_core::memlimit::budgets().sort,
                added: None,
            };
            let top = (limit > 0).then_some(skip.saturating_add(limit));
            secantus_core::sorter::sort_documents(decoded, &Bson::Document(spec), &sizing, top)
                .map_err(|f| match f.as_mongo() {
                    Some((code, msg)) => CommandError::new(
                        code,
                        crate::util::error_code_name(code),
                        format!(
                            "Executor error during find command: {}.{coll} :: caused by :: {msg}",
                            ctx.db_name
                        ),
                    ),
                    None => CommandError::new(2, "BadValue", "the sort could not be run"),
                })?;
        }
    }

    // A scan that matched nothing never ran the filter: check it now.
    if docs.is_empty() {
        validate_empty_result(&filter, &let_vars, collation.as_ref())?;
    }

    // Cursor `min` / `max` index bounds (inclusive lower / exclusive upper),
    // evaluated on the hinted index's key — applied to the index-ordered fetch
    // before skip/limit. (pymongo translates the legacy `$min`/`$max`/`$query`
    // filter wrapper into these top-level fields.)
    if let Some(key_spec) = &min_max_key {
        docs = match text_index_of(storage, &ctx.db_name, &coll, key_spec)? {
            Some(spec) => apply_text_min_max(docs, min_doc, max_doc, key_spec, &spec)?,
            None => apply_min_max(docs, min_doc, max_doc, key_spec)?,
        };
    }

    // skip / limit applied after the sorted fetch (the storage returns the full
    // ordered match set).
    if skip > 0 {
        if skip >= docs.len() {
            docs.clear();
        } else {
            docs.drain(..skip);
        }
    }
    if limit > 0 && docs.len() > limit {
        docs.truncate(limit);
    }

    // Tailable cursor: the matched docs seed firstBatch (+ a queued remainder);
    // a producer then polls the collection for docs inserted after this find.
    if tailable {
        let storage_arc = ctx
            .storage
            .as_ref()
            .ok_or_else(|| CommandError::new(1, "InternalError", "storage backend not configured"))?
            .clone();
        // Watermark = the collection's current max RecordId, so the producer
        // follows only docs inserted after this find — insertion order, aligned
        // with capped FIFO eviction. (Was the last matched doc's `id_key`, which
        // only tracks insertion order for monotonic `_id`s; a capped collection
        // with custom non-monotonic `_id`s would then drop follow-up inserts.)
        // `None` for an empty collection.
        let after = storage_arc
            .collection_max_recordid(&ctx.db_name, &coll)
            .map_err(command_error)?;
        // An empty capped collection gives a tailable cursor no position to
        // hold: mongod answers with a dead cursor (measured 8.2.11).
        if after.is_none() && docs.is_empty() && !is_oplog {
            return Ok(doc! {
                "cursor": { "firstBatch": [], "id": Bson::Int64(0), "ns": ns },
                "ok": 1.0,
            });
        }
        // The projection applies to every batch, this one and the producer's;
        // so do `returnKey` and `showRecordId` (RM-1008).
        let shape = TailShape {
            return_key: bool_field(doc, "returnKey", false),
            show_record_id: bool_field(doc, "showRecordId", false),
        };
        let record_ids = if shape.show_record_id && !shape.return_key {
            let refs: Vec<&[u8]> = docs.iter().map(Vec::as_slice).collect();
            storage_arc
                .record_ids_of(&ctx.db_name, &coll, &refs)
                .map_err(command_error)?
        } else {
            None
        };
        match projection {
            Some(spec) if !shape.return_key => {
                docs = crate::util::encode_docs(project_to_docs(
                    docs, spec, &filter, &let_vars, &ns,
                )?)?;
            }
            _ => {}
        }
        if shape.any() {
            let mut shaped = Vec::with_capacity(docs.len());
            for (i, bytes) in docs.iter().enumerate() {
                let d = secantus_core::bsondoc::from_bytes(bytes.as_slice())
                    .map_err(|e| CommandError::new(1, "InternalError", e.to_string()))?;
                let rid = record_ids
                    .as_ref()
                    .and_then(|ids| ids.get(i).cloned().flatten())
                    .and_then(|r| match r.to_bson() {
                        Bson::Int64(n) => Some(n),
                        _ => None,
                    });
                shaped.push(shape.apply(d, rid));
            }
            docs = crate::util::encode_docs(shaped)?;
        }
        let bs = batch_size.max(0) as usize;
        let split = bs.min(docs.len());
        let first_batch = docs[..split].to_vec();
        let initial_remaining = docs[split..].to_vec();
        let producer = Box::new(TailableFindProducer {
            storage: storage_arc,
            db: ctx.db_name.clone(),
            coll: coll.clone(),
            after,
            fatal: None,
            filter: filter.clone(),
            projection: projection.cloned(),
            let_vars: let_vars.clone(),
            seen_seq: 0,
            collation: collation.clone(),
            shape,
        });
        let cursor_id = cursors
            .register_tailable(
                &ns,
                producer,
                TailableOptions {
                    await_data,
                    initial_remaining,
                    ..Default::default()
                },
            )
            .map_err(|e| {
                CommandError::new(
                    1,
                    "InternalError",
                    format!("cursor registration failed: {e:?}"),
                )
            })?;
        // Its first batch is its plan's scan of the collection, read
        // whole: what that scan examined is counted by running the plan,
        // as `explain` does (RM-1009; mongod 8.2.11 profiles one over five
        // documents with `keysExamined: 0`, `docsExamined: 5`). What each
        // of its `getMore`s examines is not established: they count nothing.
        if ctx.exec_stats.is_none() {
            let store = ctx.storage.clone();
            if let Some((_, all)) = store.as_ref().and_then(|store| {
                crate::explain::summary::find_examined_marks(store.as_ref(), &ctx.db_name, doc)
            }) {
                ctx.exec_stats = Some(crate::ExecStats {
                    keys_examined: all.0,
                    docs_examined: all.1,
                    cursor_id,
                    ..Default::default()
                });
            }
        }
        return Ok(doc! {
            "cursor": {
                "firstBatch": docs_to_bson(first_batch)?,
                "id": Bson::Int64(cursor_id),
                "ns": ns,
            },
            "ok": 1.0,
        });
    }

    // `returnKey` replaces each result with just the key fields of the index
    // serving the query (the IXSCAN keyPattern, plus the sort fields), and
    // suppresses `showRecordId`. `showRecordId` alone tags each doc with a
    // synthetic `$recordId`. Both ignore `projection` (mongod does too), so we
    // rewrite the docs here and clear `projection`. Mirrors commands.py.
    let return_key = bool_field(doc, "returnKey", false);
    let show_record_id = bool_field(doc, "showRecordId", false);
    // `{$meta: "recordId"}` / `{$meta: "indexKey"}` in the projection. A
    // top-level one is added after the projected fields, where mongod puts
    // it; one inside an expression is read from a field the documents are
    // given for the projection (`agg_meta`). A RecordId the store cannot
    // give, or an index key of a plan that reads no single index scan, is
    // missing, as mongod's is (measured 8.2.11).
    let mut nested_spec: Option<Document> = None;
    let mut metas: Vec<(String, &str)> = Vec::new();
    if let (Some(spec), false) = (projection, return_key) {
        let mut rewritten = Document::new();
        let mut nested = false;
        for (k, v) in spec {
            match secantus_core::projection::meta_spec(v) {
                Some(m @ ("recordId" | "indexKey")) => metas.push((k.clone(), m)),
                // The sort key as an array (mongod 8.2.11, RM-703); a read
                // with no sort is refused before here.
                Some("sortKey") if sort.is_some() => metas.push((k.clone(), "sortKey")),
                // Under a `$text`, `score` is the text's (measured 8.2.11).
                Some("textScore" | "score") if text => metas.push((k.clone(), "textScore")),
                Some(_) => {}
                None => {
                    let mut v = v.clone();
                    nested |=
                        crate::agg_meta::replace(&mut v, "recordId", crate::agg_meta::RECORD_ID);
                    nested |=
                        crate::agg_meta::replace(&mut v, "indexKey", crate::agg_meta::INDEX_KEY);
                    nested |= text && crate::text::replace_score(&mut v);
                    rewritten.insert(k.clone(), v);
                    continue;
                }
            }
            rewritten.insert(k.clone(), v.clone());
        }
        if nested {
            nested_spec = Some(rewritten);
        }
    }
    let uses = |kind: &str, field: &str| {
        metas.iter().any(|(_, m)| *m == kind)
            || nested_spec
                .as_ref()
                .is_some_and(|s| s.values().any(|v| crate::agg_meta::reads(v, field)))
    };
    let wants_record_id =
        (show_record_id && !return_key) || uses("recordId", crate::agg_meta::RECORD_ID);
    let wants_index_key = uses("indexKey", crate::agg_meta::INDEX_KEY);
    // Each document's RecordId, as the store numbers its records (per
    // collection from 1, as mongod does); `None` when the store cannot say.
    let record_ids: Option<Vec<Option<crate::storage::RecordId>>> = if wants_record_id {
        let refs: Vec<&[u8]> = docs.iter().map(Vec::as_slice).collect();
        storage
            .record_ids_of(&ctx.db_name, &coll, &refs)
            .map_err(command_error)?
    } else {
        None
    };
    if let (Some(spec), true) = (projection, !metas.is_empty() || nested_spec.is_some()) {
        let mut originals: Vec<Document> = docs
            .iter()
            .map(|b| secantus_core::bsondoc::from_bytes(b.as_slice()))
            .collect::<Result<_, _>>()
            .map_err(|e| CommandError::new(1, "InternalError", e.to_string()))?;
        let index_keys = if wants_index_key {
            crate::explain::order::index_keys(
                storage,
                &crate::explain::order::Ask {
                    db: &ctx.db_name,
                    coll: &coll,
                    filter: &filter,
                    sort,
                    hint,
                    collation: collation.as_ref(),
                    vars: &let_vars,
                    limit: 0,
                    asked: Default::default(),
                },
                &originals,
            )
        } else {
            None
        };
        let sort_keys: Option<Vec<Bson>> = match sort {
            Some(s) if metas.iter().any(|(_, m)| *m == "sortKey") => Some(
                originals
                    .iter()
                    .map(|d| match crate::text::sort_by_score(s) {
                        (by, true) if text => {
                            let mut d = d.clone();
                            crate::text::attach_score(
                                &filter,
                                &mut d,
                                &let_vars,
                                collation.as_ref(),
                            );
                            sort_key_array(&d, &by, &ns)
                        }
                        _ => sort_key_array(d, s, &ns),
                    })
                    .collect::<Result<_, _>>()?,
            ),
            _ => None,
        };
        let scores: Option<Vec<Option<f64>>> = uses("textScore", crate::text::SCORE).then(|| {
            originals
                .iter()
                .map(|d| crate::text::score(&filter, d, &let_vars, collation.as_ref()))
                .collect()
        });
        let mut projected = match &nested_spec {
            Some(rewritten) => {
                crate::agg_meta::attach(
                    &mut originals,
                    record_ids.as_deref(),
                    index_keys.as_deref(),
                );
                for (d, score) in originals.iter_mut().zip(scores.iter().flatten()) {
                    if let Some(score) = score {
                        d.insert(crate::text::SCORE, *score);
                    }
                }
                let mut out = project_to_docs(
                    crate::util::encode_docs(originals)?,
                    rewritten,
                    &filter,
                    &let_vars,
                    &ns,
                )?;
                for d in out.iter_mut() {
                    d.remove(crate::agg_meta::RECORD_ID);
                    d.remove(crate::agg_meta::INDEX_KEY);
                    d.remove(crate::text::SCORE);
                }
                out
            }
            None => project_to_docs(docs, spec, &filter, &let_vars, &ns)?,
        };
        for (i, out) in projected.iter_mut().enumerate() {
            for (field, meta) in &metas {
                let value = match *meta {
                    "recordId" => record_ids
                        .as_ref()
                        .and_then(|r| r[i].as_ref())
                        .map(|r| r.to_bson()),
                    "sortKey" => sort_keys.as_ref().map(|k| k[i].clone()),
                    "textScore" => scores.as_ref().and_then(|s| s[i]).map(Bson::Double),
                    _ => index_keys.as_ref().map(|k| Bson::Document(k[i].clone())),
                };
                if let Some(v) = value {
                    secantus_core::aggregate::set_added_field(out, field, &v);
                }
            }
        }
        docs = crate::util::encode_docs(projected)?;
        projection = None;
    }
    if return_key || show_record_id {
        let mut key_fields: Vec<String> = Vec::new();
        if return_key {
            if let Ok(plan) = storage.explain_plan(&ctx.db_name, &coll, &filter, sort, hint) {
                if plan.get_str("kind") == Ok("IXSCAN") {
                    if let Ok(kp) = plan.get_document("keyPattern") {
                        key_fields.extend(kp.keys().cloned());
                    }
                }
            }
        }
        // A hinted text index's keys are no field's value.
        let pattern: Document = match hint {
            Some(hint) if return_key && !text => {
                resolve_index_key(storage, &ctx.db_name, &coll, hint).unwrap_or_default()
            }
            _ => Document::new(),
        };
        let text_key =
            text_index_of(storage, &ctx.db_name, &coll, &pattern)?.map(|spec| (spec, pattern));
        let sort_key_fields = match projection {
            Some(spec) if return_key => sort_key_meta_fields(spec),
            _ => Vec::new(),
        };
        // `showRecordId` adds to the projected document; only `returnKey`
        // replaces it.
        let projected_first = match projection {
            Some(spec) if !return_key => Some(project_to_docs(
                docs.clone(),
                spec,
                &filter,
                &let_vars,
                &ns,
            )?),
            _ => None,
        };
        let mut rewritten: Vec<Document> = Vec::with_capacity(docs.len());
        for (i, bytes) in docs.iter().enumerate() {
            let d = match &projected_first {
                Some(projected) => projected[i].clone(),
                None => secantus_core::bsondoc::from_bytes(bytes.as_slice())
                    .map_err(|e| CommandError::new(1, "InternalError", e.to_string()))?,
            };
            if return_key {
                let mut o = match &text_key {
                    Some((spec, pattern)) => {
                        crate::explain::order::first_text_key(spec, pattern, &d)
                    }
                    None => Document::new(),
                };
                for f in key_fields.iter().filter(|_| text_key.is_none()) {
                    if let Some(v) = d.get(f) {
                        o.insert(f.clone(), v.clone());
                    }
                }
                // A projection's `{$meta: "sortKey"}` fields stay, after the
                // index key, each the sort key as an array; one an index field
                // already names keeps that field's place
                // (`extractSortKeyMetaFieldsFromProjection`; measured 8.2.11,
                // RM-567).
                if let (false, Some(s)) = (sort_key_fields.is_empty(), sort) {
                    let key = sort_key_array(&d, s, &ns)?;
                    for f in &sort_key_fields {
                        o.insert(f.clone(), key.clone());
                    }
                }
                rewritten.push(o);
            } else {
                // The document's RecordId (mongod 8.2.11: after the first of
                // four is deleted, 2, 3, 4 -- not its place in the reply).
                let mut o = d;
                let rid = match &record_ids {
                    Some(ids) => ids[i].clone(),
                    None => Some(RecordId::Long((i + 1) as i64)),
                };
                if let Some(rid) = rid {
                    o.insert("$recordId", rid.to_bson());
                }
                rewritten.push(o);
            }
        }
        docs = crate::util::encode_docs(rewritten)?;
        projection = None;
    }

    // Two reply shapes:
    //   * projection — decode+project every firstBatch doc into an owned
    //     `Bson::Document` (projection inherently materialises); embed directly.
    //   * no projection — the firstBatch stays as pre-encoded storage blobs; hand
    //     them to the server via `ctx.pending_batch` so it splices them onto the
    //     wire (`encode_cursor_reply`) with no decode→re-encode round-trip. The
    //     reply then carries only the cursor envelope (`{ cursor: { id, ns } }`).
    // In both cases only the cursor *remainder* (stored as bytes in the registry)
    // is ever re-encoded.
    let reply: Result<Document, CommandError> = match projection {
        Some(spec) => {
            let projected = project_to_docs(docs, spec, &filter, &let_vars, &ns)?;
            let (first_batch, cursor_id): (Vec<Bson>, i64) = if single_batch {
                let mut projected = projected;
                projected.truncate(batch_size.max(0) as usize);
                (projected.into_iter().map(Bson::Document).collect(), 0)
            } else if batch_size == 0 && exists {
                let rest = crate::util::encode_docs(projected)?;
                (Vec::new(), open_cursor(cursors, &ns, rest, limit > 0)?)
            } else {
                split_docs_into_cursor(projected, batch_size, &ns, cursors, limit > 0)?
            };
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
        None => {
            let (first, cursor_id) = if single_batch {
                docs.truncate(batch_size.max(0) as usize);
                (docs, 0)
            } else if batch_size == 0 && exists {
                // `batchSize: 0` asks for the cursor and no documents, and
                // mongod opens one even when nothing matches.
                (Vec::new(), open_cursor(cursors, &ns, docs, limit > 0)?)
            } else {
                // A positive `limit` bounds the result, so mongod closes the
                // cursor the moment it is reached rather than spending a
                // trailing empty getMore.
                split_into_cursor(docs, batch_size, &ns, cursors, limit > 0)?
            };
            ctx.pending_batch = Some(crate::PendingBatch {
                batch_field: "firstBatch",
                batch: first,
            });
            Ok(doc! {
                "cursor": {
                    "id": Bson::Int64(cursor_id),
                    "ns": ns,
                },
                "ok": 1.0,
            })
        }
    };
    let reply = reply?;
    // A clustered collection's read (a time-series collection's buckets
    // among them) is read whole, as no stream reads one: what its plan
    // examined is counted by running it, as `explain` does, when the first
    // batch ends the read (RM-586; mongod 8.2.11's line for a `find` of
    // ten buckets has `keysExamined: 0`, `docsExamined: 10`, `nBatches: 1`).
    //
    // One that leaves its cursor open counts each batch as far as the
    // plan went to fill it, and the last batch on to the end of the read
    // (RM-708; mongod 8.2.11's lines for that `find` read four at a time
    // say `docsExamined` 4, 4, 2): the cursor keeps where each document
    // left the count, for its `getMore`s.
    let cursor_id = reply
        .get_document("cursor")
        .and_then(|c| c.get_i64("id"))
        .unwrap_or(0);
    let store = ctx.storage.clone();
    if let (true, Some(store)) = (ctx.exec_stats.is_none() && !tailable, store) {
        // A `$geoWithin` / `$geoIntersects` read through a geo index is
        // counted the same way: no stream reads one, and `explain`'s run of
        // its plan examines what mongod's does (RM-363; mongod 8.2.11 counts
        // a `$box` over ten points under a `2d` index as `keysExamined: 5`,
        // `docsExamined: 4`).
        let counted = is_clustered(store.as_ref(), &ctx.db_name, &coll)
            || doc.get_document("filter").is_ok_and(reads_geo_region);
        let examined = counted
            .then(|| {
                crate::explain::summary::find_examined_marks(store.as_ref(), &ctx.db_name, doc)
            })
            .flatten();
        if let Some((marks, all)) = examined {
            if cursor_id == 0 {
                ctx.exec_stats = Some(crate::ExecStats {
                    keys_examined: all.0,
                    docs_examined: all.1,
                    exhausted: true,
                    ..Default::default()
                });
            } else if let Some(cursors) = ctx.cursors.clone() {
                let first = match &ctx.pending_batch {
                    Some(p) => p.batch.len(),
                    None => reply
                        .get_document("cursor")
                        .and_then(|c| c.get_array("firstBatch"))
                        .map_or(0, Vec::len),
                };
                let (keys, docs) = first
                    .checked_sub(1)
                    .and_then(|i| marks.get(i).copied())
                    .unwrap_or((0, 0));
                ctx.exec_stats = Some(crate::ExecStats {
                    keys_examined: keys,
                    docs_examined: docs,
                    cursor_id,
                    ..Default::default()
                });
                let summary = crate::explain::summary::plan_summary(doc, ctx);
                let command = doc.clone();
                cursors.update_counts(cursor_id, |c| {
                    c.examined = Some(crate::cursors::BatchExamined {
                        marks,
                        all,
                        returned: first,
                        plan_summary: summary,
                        command,
                    })
                });
            }
        }
    }
    Ok(reply)
}

/// `db.coll` is clustered: its records are keyed by `_id`.
/// Whether a filter names `$geoWithin` / `$geoIntersects` (or the legacy
/// `$within`) anywhere: a region read, which no stream reads. A `$near`
/// read is not one of them.
fn reads_geo_region(filter: &Document) -> bool {
    fn walk(v: &Bson) -> bool {
        match v {
            Bson::Document(d) => d.iter().any(|(k, v)| {
                matches!(k.as_str(), "$geoWithin" | "$geoIntersects" | "$within") || walk(v)
            }),
            Bson::Array(items) => items.iter().any(walk),
            _ => false,
        }
    }
    walk(&Bson::Document(filter.clone()))
}

fn is_clustered(storage: &dyn crate::storage::Storage, db: &str, coll: &str) -> bool {
    storage
        .get_collection_options(db, coll)
        .is_ok_and(|o| o.contains_key("clusteredIndex"))
}

/// The filter's errors a read that matched nothing never met: mongod parses
/// the whole filter, so an invalid one fails over an empty result too. The
/// matcher run once against an empty document (operator recognition does not
/// depend on the document) surfaces it -- except an error the evaluator
/// raises per document, which the empty document provokes and no stored one
/// did; a constant one is mongod's optimizer failure (measured 8.2.11,
/// 2026-10-16).
fn validate_empty_result(
    filter: &Document,
    let_vars: &Vars,
    collation: Option<&secantus_core::collation::Collation>,
) -> Result<(), CommandError> {
    if filter.is_empty() {
        return Ok(());
    }
    if let Err(fault) = secantus_core::query::matches(&Document::new(), filter, let_vars, collation)
    {
        match (fault.folded_verdict(), fault.as_mongo()) {
            (Some(false), _) => {}
            (Some(true), Some((code, errmsg))) => {
                return Err(CommandError::new(
                    code,
                    crate::util::error_code_name(code),
                    format!("Failed to optimize expression :: caused by :: {errmsg}"),
                ))
            }
            (None, Some((code, errmsg))) => {
                return Err(CommandError::new(
                    code,
                    crate::util::error_code_name(code),
                    errmsg,
                ))
            }
            _ => return Err(query_filter_error(filter)),
        }
    }
    Ok(())
}

/// What a streamed `find` reads.
struct StreamAsk<'a> {
    coll: &'a str,
    filter: &'a Document,
    sort: Option<&'a Document>,
    hint: Option<&'a Bson>,
    skip: usize,
    limit: usize,
    batch_size: i64,
    single_batch: bool,
    let_vars: &'a Vars,
    ns: &'a str,
    collation: Option<&'a secantus_core::collation::Collation>,
    min: Option<&'a Document>,
    max: Option<&'a Document>,
    return_key: bool,
    show_record_id: bool,
    /// The read runs in SBE (RM-418).
    sbe: bool,
}

/// A `find` cursor that reads on as `getMore` asks: the plan's read
/// (`explain::stream`), each batch projected as it is read.
struct FindStream {
    stream: crate::explain::stream::Stream,
    projection: Option<Document>,
    filter: Document,
    vars: Vars,
    ns: String,
    summary: Option<String>,
    command: Document,
    /// The command's collation, which every batch reads under.
    collation: Option<secantus_core::collation::Collation>,
    /// Each result is the key it was found at (`returnKey`).
    return_key: bool,
    /// Each result carries its RecordId (`showRecordId`).
    show_record_id: bool,
    /// The plan the stream runs, whose stages a profile entry reports.
    plan: crate::explain::Node,
    /// Each batch is read in SBE (RM-418).
    sbe: bool,
}

/// A streamed batch made what the `find` asked for: each document's key
/// (`returnKey`), or the document projected, with a projection's `$meta:
/// "recordId"` / `"indexKey"` filled from what the read kept, and its
/// RecordId after it (`showRecordId`). mongod ignores the projection under
/// `returnKey`.
fn shape_streamed(
    cursor: &FindStream,
    batch: crate::explain::stream::Batch,
) -> Result<Vec<Vec<u8>>, CommandError> {
    let crate::explain::stream::Batch {
        docs,
        rids,
        keys,
        covered,
        ..
    } = batch;
    if cursor.return_key {
        // An IDHACK reads no index entry: its key is the document's `_id`
        // (measured 8.2.11, RM-567: `{_id: 3}`).
        fn id_hack(node: &crate::explain::Node) -> bool {
            match node {
                crate::explain::Node::IdHack(_) => true,
                crate::explain::Node::ReturnKey(input)
                | crate::explain::Node::SortKeyGenerator(input) => id_hack(input),
                _ => false,
            }
        }
        let by_id = id_hack(&cursor.plan);
        let mut out: Vec<Document> = Vec::with_capacity(keys.len());
        for (i, key) in keys.into_iter().enumerate() {
            out.push(match (key, docs.get(i)) {
                (Some(key), _) => key,
                (None, Some(bytes)) if by_id => {
                    let raw = bson::RawDocument::from_bytes(bytes.as_slice())
                        .map_err(|e| CommandError::new(1, "InternalError", e.to_string()))?;
                    let mut key = Document::new();
                    if let Some(id) = raw.get("_id").ok().flatten() {
                        let id: Bson = id.try_into().map_err(|e: bson::raw::Error| {
                            CommandError::new(1, "InternalError", e.to_string())
                        })?;
                        key.insert("_id", id);
                    }
                    key
                }
                (None, _) => Document::new(),
            });
        }
        // A projection's `{$meta: "sortKey"}` fields stay, after the index
        // key, each the sort key as an array; one an index field already
        // names keeps that field's place (`extractSortKeyMetaFieldsFromProjection`;
        // measured 8.2.11, RM-567). A covered read has no document: its
        // index key holds the sort's fields.
        let fields = cursor
            .projection
            .as_ref()
            .map(sort_key_meta_fields)
            .unwrap_or_default();
        if let (false, Some(sort)) = (fields.is_empty(), cursor.command.get_document("sort").ok()) {
            for (i, o) in out.iter_mut().enumerate() {
                let key = match docs.get(i) {
                    Some(bytes) => {
                        let d = secantus_core::bsondoc::from_bytes(bytes.as_slice())
                            .map_err(|e| CommandError::new(1, "InternalError", e.to_string()))?;
                        sort_key_array(&d, sort, &cursor.ns)?
                    }
                    None => sort_key_array(o, sort, &cursor.ns)?,
                };
                for f in &fields {
                    o.insert(f.clone(), key.clone());
                }
            }
        }
        return crate::util::encode_docs(out);
    }
    let mut out: Vec<Document> = match &cursor.projection {
        None if !cursor.show_record_id => return Ok(docs),
        None => docs
            .iter()
            .map(|b| secantus_core::bsondoc::from_bytes(b.as_slice()))
            .collect::<Result<_, _>>()
            .map_err(|e| CommandError::new(1, "InternalError", e.to_string()))?,
        Some(spec) => {
            // A top-level `$meta` goes after the projected fields, where
            // mongod puts it; one inside an expression reads a field the
            // documents are given for the projection (`agg_meta`).
            let cursor_sort = cursor.command.get_document("sort").ok();
            let mut metas: Vec<(String, &str)> = Vec::new();
            let mut rewritten = Document::new();
            let mut nested = false;
            for (k, v) in spec {
                match secantus_core::projection::meta_spec(v) {
                    Some(m @ ("recordId" | "indexKey")) => metas.push((k.clone(), m)),
                    Some("sortKey") if cursor_sort.is_some() => metas.push((k.clone(), "sortKey")),
                    Some(_) => {}
                    None => {
                        let mut v = v.clone();
                        nested |= crate::agg_meta::replace(
                            &mut v,
                            "recordId",
                            crate::agg_meta::RECORD_ID,
                        );
                        nested |= crate::agg_meta::replace(
                            &mut v,
                            "indexKey",
                            crate::agg_meta::INDEX_KEY,
                        );
                        rewritten.insert(k.clone(), v);
                        continue;
                    }
                }
                rewritten.insert(k.clone(), v.clone());
            }
            let sort_keys: Option<Vec<Bson>> = match cursor_sort {
                Some(s) if metas.iter().any(|(_, m)| *m == "sortKey") => Some(
                    docs.iter()
                        .map(|b| {
                            let d =
                                secantus_core::bsondoc::from_bytes(b.as_slice()).map_err(|e| {
                                    CommandError::new(1, "InternalError", e.to_string())
                                })?;
                            sort_key_array(&d, s, &cursor.ns)
                        })
                        .collect::<Result<_, _>>()?,
                ),
                _ => None,
            };
            let mut projected = if nested {
                let mut originals: Vec<Document> = docs
                    .iter()
                    .map(|b| secantus_core::bsondoc::from_bytes(b.as_slice()))
                    .collect::<Result<_, _>>()
                    .map_err(|e| CommandError::new(1, "InternalError", e.to_string()))?;
                let ids: Vec<Option<crate::storage::RecordId>> =
                    rids.iter().cloned().map(Some).collect();
                for (doc, key) in originals.iter_mut().zip(&keys) {
                    if let Some(key) = key {
                        doc.insert(crate::agg_meta::INDEX_KEY, Bson::Document(key.clone()));
                    }
                }
                crate::agg_meta::attach(&mut originals, Some(&ids), None);
                let mut out = project_to_docs(
                    crate::util::encode_docs(originals)?,
                    &rewritten,
                    &cursor.filter,
                    &cursor.vars,
                    &cursor.ns,
                )?;
                for d in out.iter_mut() {
                    d.remove(crate::agg_meta::RECORD_ID);
                    d.remove(crate::agg_meta::INDEX_KEY);
                }
                out
            } else {
                project_to_docs(docs, spec, &cursor.filter, &cursor.vars, &cursor.ns)?
            };
            for (i, out) in projected.iter_mut().enumerate() {
                for (field, meta) in &metas {
                    let value = match *meta {
                        "recordId" => Some(rids[i].to_bson()),
                        "sortKey" => sort_keys.as_ref().map(|k| k[i].clone()),
                        _ => keys[i].clone().map(Bson::Document),
                    };
                    if let Some(v) = value {
                        out.insert(field.clone(), v);
                    }
                }
            }
            projected
        }
    };
    // A row a covered plan answered from an index key is built of the key:
    // its fields come in the key pattern's order, not the document's
    // (mongod 8.2.11: `{_id: 0, x: 1, y: 1}` over `{y: 1, x: 1}` returns
    // `{y, x}`, from one scan or an `$or`'s unfetched branch, RM-569).
    if cursor.projection.is_some() {
        for (doc, pattern) in out.iter_mut().zip(&covered) {
            if let Some(pattern) = pattern {
                *doc = in_key_order(std::mem::take(doc), pattern);
            }
        }
    }
    if cursor.show_record_id {
        for (doc, rid) in out.iter_mut().zip(&rids) {
            doc.insert("$recordId", rid.to_bson());
        }
    }
    crate::util::encode_docs(out)
}

impl crate::cursors::StreamCursor for FindStream {
    fn next_batch(
        &mut self,
        storage: &dyn Storage,
        want: usize,
        max_bytes: usize,
    ) -> Result<crate::cursors::StreamedBatch, CommandError> {
        let _active = secantus_core::collation::activate(self.collation.as_ref());
        let _engine = secantus_core::sbe::enter(self.sbe);
        let batch = self
            .stream
            .next_batch(storage, want, max_bytes)
            .map_err(|e| crate::util::read_exec_error(e, "find", &self.ns))?;
        let (exhausted, keys_examined, docs_examined) =
            (batch.exhausted, batch.keys_examined, batch.docs_examined);
        let docs = shape_streamed(self, batch)?;
        Ok(crate::cursors::StreamedBatch {
            docs,
            exhausted,
            keys_examined,
            docs_examined,
        })
    }

    fn plan_summary(&self) -> Option<String> {
        self.summary.clone()
    }

    fn originating_command(&self) -> Document {
        self.command.clone()
    }

    fn has_sort_stage(&self) -> bool {
        self.stream.has_sort_stage()
    }

    fn exec_stages(&self) -> Option<Document> {
        self.stream.exec_stats(&self.plan)
    }
}

/// A `find` read through a streaming cursor: its first batch now, the rest
/// as `getMore` asks. `None` when its plan does not stream.
fn stream_find(
    ctx: &mut CommandContext,
    doc: &Document,
    asked: &StreamAsk,
) -> Result<Option<Document>, CommandError> {
    use crate::cursors::StreamCursor;
    let storage = ctx
        .storage
        .clone()
        .ok_or_else(|| CommandError::new(1, "InternalError", "no storage configured"))?;
    let projection = doc
        .get_document("projection")
        .ok()
        .filter(|p| !p.is_empty())
        .cloned();
    let (skip, limit) = (asked.skip as i64, asked.limit as i64);
    let ask = crate::explain::order::Ask {
        db: &ctx.db_name,
        coll: asked.coll,
        filter: asked.filter,
        sort: asked.sort,
        hint: asked.hint,
        collation: asked.collation,
        vars: asked.let_vars,
        limit: if limit > 0 {
            skip.saturating_add(limit)
        } else {
            0
        },
        asked: crate::near::Asked {
            skip,
            limit,
            sort: asked.sort,
            projection: projection.as_ref(),
            // A contested plan is tried through the plan cache (RM-349).
            cached: true,
            sbe: asked.sbe,
            ..Default::default()
        },
    };
    let read_error = |e| crate::util::read_exec_error(e, "find", asked.ns);
    let flags = crate::explain::order::StreamFlags {
        min_max: asked.min.is_some() || asked.max.is_some(),
        return_key: asked.return_key,
        show_record_id: asked.show_record_id,
        sorts_documents: true,
    };
    // A `$near` is its ring search, read as `getMore` asks (RM-347). It
    // keeps no index key to return.
    let near = if crate::near::find_near(asked.filter)
        .map_err(read_error)?
        .is_some()
    {
        if asked.return_key || asked.min.is_some() || asked.max.is_some() {
            return Ok(None);
        }
        match crate::explain::order::near_stream(storage.as_ref(), &ask, skip, limit)
            .map_err(read_error)?
        {
            Some(stream) => Some(stream),
            None => return Ok(None),
        }
    } else {
        None
    };
    let (plan, trial) = match near {
        Some(_) => (crate::explain::Node::Eof("GEO_NEAR"), None),
        None => match crate::explain::order::stream_tried(
            storage.as_ref(),
            &ask,
            skip,
            limit,
            projection.as_ref(),
            doc.contains_key("batchSize"),
            flags,
        )
        .map_err(read_error)?
        {
            Some(planned) => planned,
            None => return Ok(None),
        },
    };
    fn asks_index_key(v: &Bson) -> bool {
        match v {
            Bson::Document(d) => {
                secantus_core::projection::meta_spec(v) == Some("indexKey")
                    || d.values().any(asks_index_key)
            }
            Bson::Array(items) => items.iter().any(asks_index_key),
            _ => false,
        }
    }
    let wants_index_key = projection
        .as_ref()
        .is_some_and(|p| p.values().any(asks_index_key));
    let opts = crate::explain::stream::Options {
        keys: asked.return_key || wants_index_key,
        min: asked.min,
        max: asked.max,
        collation: asked.collation,
        sort_budget: Some((
            crate::aggregate::budgets_of(ctx),
            doc.get_bool("allowDiskUse").unwrap_or(true),
        )),
        ..Default::default()
    };
    let mut stream = match near {
        Some(_) if wants_index_key => return Ok(None),
        Some(stream) => stream,
        None => match crate::explain::stream::Stream::of_plan_with(
            &plan,
            &ctx.db_name,
            asked.coll,
            asked.filter,
            asked.let_vars,
            &opts,
        )
        .map_err(read_error)?
        {
            Some(stream) => stream,
            None => return Ok(None),
        },
    };
    // Under a query setting's `queryFramework: "sbe"` the cursor is SBE's:
    // its pings are the slot-based stages' and its tracker goes on between
    // its batches.
    if asked.sbe {
        stream.finds_as_sbe();
    }
    // A plan mongod chose by trial: what the winner returned in it is
    // buffered when the command runs, and the read goes on from there.
    if let Some(trial) = trial {
        let _active = secantus_core::collation::activate(asked.collation);
        stream
            .buffer_trial(
                storage.as_ref(),
                trial.results,
                trial.ended,
                trial.cached.then_some(&plan),
            )
            .map_err(read_error)?;
    }
    let mut cursor = FindStream {
        stream,
        projection,
        filter: asked.filter.clone(),
        vars: asked.let_vars.clone(),
        ns: asked.ns.to_string(),
        // Planned again only for a cursor that outlives this batch, whose
        // `getMore` lines print it (RM-365): below.
        summary: None,
        command: doc.clone(),
        collation: asked.collation.cloned(),
        return_key: asked.return_key,
        show_record_id: asked.show_record_id,
        plan,
        sbe: asked.sbe,
    };
    // `batchSize: 0` asks for the cursor and no documents.
    let batch = if asked.batch_size == 0 {
        let (keys_examined, docs_examined) = cursor.stream.save_trial();
        crate::cursors::StreamedBatch {
            docs: Vec::new(),
            exhausted: false,
            keys_examined,
            docs_examined,
        }
    } else {
        cursor.next_batch(
            storage.as_ref(),
            asked.batch_size.max(0) as usize,
            MAX_GETMORE_BATCH_BYTES,
        )?
    };
    if batch.docs.is_empty() && batch.exhausted {
        validate_empty_result(asked.filter, asked.let_vars, asked.collation)?;
    }
    // The plan this read ran, as its profile entry, log line and `getMore`s
    // name it: the trial's winner where there was one (RM-576).
    let (db_name, coll_name) = asked.ns.split_once('.').unwrap_or((asked.ns, ""));
    let summary = crate::explain::summary::summary_of_plan(
        &cursor.plan,
        storage.as_ref(),
        db_name,
        coll_name,
    );
    // The plan of a collection that is not there sorts nothing.
    let mut has_sort_stage = cursor.stream.has_sort_stage();
    if has_sort_stage
        && !storage
            .collection_exists(db_name, coll_name)
            .unwrap_or(true)
    {
        has_sort_stage = false;
        secantus_core::memlimit::forget_sort_stage();
    }
    let exec_stages = ctx
        .profiling
        .is_some()
        .then(|| cursor.exec_stages())
        .flatten();
    let cursor_id = if batch.exhausted || asked.single_batch {
        0
    } else {
        cursor.summary = summary.clone();
        ctx.cursors()?
            .register_stream(asked.ns, Box::new(cursor))
            .map_err(|e| CommandError::new(1, "InternalError", format!("cursor registry: {e:?}")))?
    };
    ctx.exec_stats = Some(crate::ExecStats {
        keys_examined: batch.keys_examined,
        docs_examined: batch.docs_examined,
        cursor_id,
        exhausted: batch.exhausted,
        plan_summary: summary,
        originating_command: None,
        write_concern: false,
        has_sort_stage,
        exec_stages,
        write_run: None,
    });
    ctx.pending_batch = Some(crate::PendingBatch {
        batch_field: "firstBatch",
        batch: batch.docs,
    });
    Ok(Some(doc! {
        "cursor": {
            "id": Bson::Int64(cursor_id),
            "ns": asked.ns,
        },
        "ok": 1.0,
    }))
}

/// Register a cursor over `remaining`, whatever it holds.
pub(crate) fn open_cursor(
    cursors: &CursorRegistry,
    ns: &str,
    remaining: Vec<Vec<u8>>,
    bounded: bool,
) -> Result<i64, CommandError> {
    cursors
        .register_bounded(ns, remaining, bounded)
        .map_err(|e| CommandError::new(1, "InternalError", format!("cursor registry: {e:?}")))
}

/// The fields mongod's `find` takes (8.2.11); any other is 40415.
pub(crate) const FIND_FIELDS: &[&str] = &[
    "find",
    "filter",
    "sort",
    "projection",
    "hint",
    "skip",
    "limit",
    "batchSize",
    "singleBatch",
    "max",
    "min",
    "returnKey",
    "showRecordId",
    "tailable",
    "oplogReplay",
    "noCursorTimeout",
    "awaitData",
    "allowPartialResults",
    "collation",
    "allowDiskUse",
    "let",
    "term",
    "readOnce",
    "maxTimeMSOpOnly",
    "includeQueryStatsMetrics",
    "querySettings",
    "mirrored",
    "sampleId",
    "rawData",
];

/// Split the ordered result into `firstBatch` + a registered cursor for the
/// remainder (`commands.py::_split_into_cursor`). `batchSize == 0` is a real
/// value: an empty `firstBatch` with a live cursor the client drains via
/// `getMore`. Returns `(first_batch, cursor_id)` with `cursor_id == 0` when
/// everything fit. Shared with the `aggregate` handler.
pub(crate) fn split_into_cursor(
    mut docs: Vec<Vec<u8>>,
    batch_size: i64,
    ns: &str,
    cursors: &CursorRegistry,
    bounded: bool,
) -> Result<(Vec<Vec<u8>>, i64), CommandError> {
    let mut take = if batch_size < 0 {
        DEFAULT_BATCH_SIZE as usize
    } else {
        batch_size as usize
    }
    .min(docs.len());
    // Byte-budget the FIRST batch as well as getMore. mongod caps every reply at
    // 16MB and keeps the cursor open for the rest; capping on document count
    // alone made `find` with `batchSize: 25` over 1MB documents return a 25MB
    // reply with an exhausted cursor, where mongod returns 15MB and a live
    // cursor id (measured against 6.0.16). Blob lengths are already known here,
    // so this costs nothing. Always take at least one document, matching
    // `CursorRegistry::next_batch`, so an oversized document still makes
    // progress instead of returning an empty batch forever.
    let mut bytes = 0usize;
    let mut fitted = 0usize;
    for blob in docs.iter().take(take) {
        if fitted > 0 && bytes + blob.len() > MAX_GETMORE_BATCH_BYTES {
            break;
        }
        bytes += blob.len();
        fitted += 1;
    }
    take = fitted;
    let remaining = docs.split_off(take);
    // A batch that exactly fills the requested size proves nothing about what
    // follows, so an unbounded cursor stays open even with nothing left -- the
    // client spends one more getMore to see the empty batch, exactly as against
    // mongod. Closing early made our round-trip count differ, which drivers
    // observe directly.
    let filled_exactly = batch_size > 0 && docs.len() == batch_size as usize;
    if remaining.is_empty() && (bounded || !filled_exactly) {
        return Ok((docs, 0));
    }
    let cursor_id = cursors
        .register_bounded(ns, remaining, bounded)
        .map_err(|e| CommandError::new(1, "InternalError", format!("cursor registry: {e:?}")))?;
    Ok((docs, cursor_id))
}

/// Like [`split_into_cursor`], but for already-decoded result `Document`s (the
/// `aggregate` pipeline output, or a projected `find`). The `firstBatch` is
/// returned as `Bson` for direct embedding in the reply — never re-encoded —
/// while only the cursor remainder is encoded to bytes for the registry. Shared
/// with the `aggregate` handler.
pub(crate) fn split_docs_into_cursor(
    docs: Vec<Document>,
    batch_size: i64,
    ns: &str,
    cursors: &CursorRegistry,
    bounded: bool,
) -> Result<(Vec<Bson>, i64), CommandError> {
    split_docs_into_cursor_checked(docs, batch_size, ns, cursors, bounded, None)
}

/// mongod's internal BSON ceiling (16MB + 16KB): a result document past it
/// cannot be serialised into a reply at all.
pub(crate) const BSON_OBJ_MAX_INTERNAL_SIZE: usize = 16 * 1024 * 1024 + 16 * 1024;

/// A result of `size` bytes, too large to send.
pub(crate) fn oversize(prefix: &str, size: usize) -> CommandError {
    CommandError::new(
        10334,
        "BSONObjectTooLarge",
        format!(
            "{prefix} :: caused by :: Serializing Document failed :: caused by :: Size {size} \
             exceeds maximum {BSON_OBJ_MAX_INTERNAL_SIZE}"
        ),
    )
}

/// [`split_docs_into_cursor`], byte-budgeted like [`split_into_cursor`] and,
/// when `oversize_prefix` is given, refusing a document too large to send.
///
/// Both halves were missing for decoded results. Without the budget a first
/// batch of large projected / aggregated documents went out as one reply of
/// any size; without the refusal a single result over 16MB -- `{$range: [0,
/// 6553590]}` is 84MB -- was sent as an 84MB MESSAGE, past the 48MB wire
/// maximum, and the driver dropped the connection with a ProtocolError.
/// mongod answers 10334 `Serializing Document failed` under its executor
/// prefix (measured 8.2.11, 2026-09-30). Every result is encoded once here: the
/// size decides both, and the cursor remainder needs the bytes anyway.
pub(crate) fn split_docs_into_cursor_checked(
    mut docs: Vec<Document>,
    batch_size: i64,
    ns: &str,
    cursors: &CursorRegistry,
    bounded: bool,
    oversize_prefix: Option<&str>,
) -> Result<(Vec<Bson>, i64), CommandError> {
    let take = if batch_size < 0 {
        DEFAULT_BATCH_SIZE as usize
    } else {
        batch_size as usize
    }
    .min(docs.len());
    let mut encoded = encode_docs_ref(&docs)?;
    if let Some(prefix) = oversize_prefix {
        if let Some(big) = encoded
            .iter()
            .find(|b| b.len() > BSON_OBJ_MAX_INTERNAL_SIZE)
        {
            return Err(oversize(prefix, big.len()));
        }
    }
    // Same rule as the blob path: stop before the batch passes 16MB, but always
    // take one document so an oversized one still makes progress.
    let mut bytes = 0usize;
    let mut fitted = 0usize;
    for blob in encoded.iter().take(take) {
        if fitted > 0 && bytes + blob.len() > MAX_GETMORE_BATCH_BYTES {
            break;
        }
        bytes += blob.len();
        fitted += 1;
    }
    docs.truncate(fitted);
    let remaining = encoded.split_off(fitted);
    let filled_exactly = batch_size > 0 && docs.len() == batch_size as usize;
    let first: Vec<Bson> = docs.into_iter().map(Bson::Document).collect();
    if remaining.is_empty() && (bounded || !filled_exactly) {
        return Ok((first, 0));
    }
    let cursor_id = cursors
        .register_bounded(ns, remaining, bounded)
        .map_err(|e| CommandError::new(1, "InternalError", format!("cursor registry: {e:?}")))?;
    Ok((first, cursor_id))
}

/// Resolve a `hint` (index-name string or key-spec document) to the index's key
/// pattern (field → direction), for evaluating `min`/`max` bounds.
fn resolve_index_key(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    hint: &Bson,
) -> Result<Document, CommandError> {
    let indexes = storage.list_indexes(db, coll).map_err(command_error)?;
    match hint {
        Bson::String(name) => indexes
            .iter()
            .find(|ix| ix.get_str("name").ok() == Some(name.as_str()))
            .and_then(|ix| ix.get_document("key").ok().cloned())
            .ok_or_else(|| {
                CommandError::new(
                    2,
                    "BadValue",
                    format!("hint {name} does not match an index"),
                )
            }),
        Bson::Document(kd) => indexes
            .iter()
            .find(|ix| ix.get_document("key").ok() == Some(kd))
            .map(|_| kd.clone())
            .ok_or_else(|| CommandError::new(2, "BadValue", "hint does not match an index")),
        _ => Err(CommandError::new(
            2,
            "BadValue",
            "min/max requires a valid hint",
        )),
    }
}

/// The index keys `doc` has under the leading `fields` of an index: one tuple
/// per combination of array elements, with a missing field as null. This is
/// what `min` / `max` bound -- index KEYS, not documents -- so a document whose
/// array holds one value inside the bounds is returned, and so is one that
/// lacks the field when null is inside them.
fn index_key_tuples(doc: &Document, fields: &[&String]) -> Vec<Vec<Bson>> {
    let mut tuples: Vec<Vec<Bson>> = vec![Vec::new()];
    for field in fields {
        let (found, _) = secantus_core::get_path_values(doc, field);
        let mut values: Vec<Bson> = Vec::new();
        for v in found {
            match v {
                Bson::Array(items) if !items.is_empty() => values.extend(items.iter().cloned()),
                Bson::Array(_) => values.push(Bson::Undefined),
                other => values.push(other.clone()),
            }
        }
        if values.is_empty() {
            values.push(Bson::Null);
        }
        tuples = tuples
            .into_iter()
            .flat_map(|t| {
                values.iter().map(move |v| {
                    let mut next = t.clone();
                    next.push(v.clone());
                    next
                })
            })
            .collect();
    }
    tuples
}

/// Compare a key tuple with a bound, column by column in the index's
/// directions.
fn tuple_cmp(
    key: &[Bson],
    bound: &Document,
    key_spec: &Document,
) -> Result<std::cmp::Ordering, CommandError> {
    use std::cmp::Ordering;
    for (value, (field, bval)) in key.iter().zip(bound) {
        let descending = key_spec.get(field).and_then(as_i64).is_some_and(|d| d < 0);
        // ASCENDING encodings compared and then negated, never the INVERTED
        // bytes: inversion does not reverse a PREFIX relationship, so `""`
        // (whose key is a strict prefix of every string's) compared as the
        // LARGEST value on a descending column. See `storage::sort_key`.
        let enc = |v: &Bson| {
            secantus_core::sortkey::encode_value(v, None)
                .map_err(|_| CommandError::new(2, "BadValue", "min/max value not comparable"))
        };
        let ord = enc(value)?.cmp(&enc(bval)?);
        match if descending { ord.reverse() } else { ord } {
            Ordering::Equal => continue,
            other => return Ok(other),
        }
    }
    Ok(Ordering::Equal)
}

/// A `min` / `max` refusal, in mongod's planner's words for the query
/// (RM-345: the query tree, sort, projection and paging it prints).
fn min_max_error(code: i32, query: &crate::explain::CanonicalQuery, reason: &str) -> CommandError {
    CommandError::new(
        code,
        crate::util::error_code_name(code),
        query.planner_error(reason),
    )
}

/// Filter `docs` (already index-ordered) by the `min` (inclusive) / `max`
/// (exclusive) bounds on the hinted index's keys.
fn apply_min_max(
    docs: Vec<Vec<u8>>,
    min: Option<&Document>,
    max: Option<&Document>,
    key_spec: &Document,
) -> Result<Vec<Vec<u8>>, CommandError> {
    use std::cmp::Ordering;
    let index_fields: Vec<&String> = key_spec.keys().collect();
    let width = min
        .map_or(0, Document::len)
        .max(max.map_or(0, Document::len));
    let fields = &index_fields[..width.min(index_fields.len())];
    let mut out = Vec::with_capacity(docs.len());
    for bytes in docs {
        let d = secantus_core::bsondoc::from_bytes(bytes.as_slice()).map_err(|e| {
            CommandError::new(
                1,
                "InternalError",
                format!("failed to decode document: {e}"),
            )
        })?;
        // min is inclusive, max exclusive; one key inside both keeps the
        // document.
        let mut keep = false;
        for key in index_key_tuples(&d, fields) {
            let above = match min {
                Some(m) => tuple_cmp(&key, m, key_spec)? != Ordering::Less,
                None => true,
            };
            let below = match max {
                Some(m) => tuple_cmp(&key, m, key_spec)? == Ordering::Less,
                None => true,
            };
            if above && below {
                keep = true;
                break;
            }
        }
        if keep {
            out.push(bytes);
        }
    }
    Ok(out)
}

/// The text index of `coll` with this key pattern.
fn text_index_of(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    key_spec: &Document,
) -> Result<Option<secantus_core::fts::TextSpec>, CommandError> {
    if !secantus_core::fts::is_text_key(key_spec) {
        return Ok(None);
    }
    Ok(storage
        .list_indexes(db, coll)
        .map_err(command_error)?
        .iter()
        .find(|ix| ix.get_document("key") == Ok(key_spec))
        .and_then(|ix| secantus_core::fts::TextSpec::parse(key_spec, ix)))
}

/// [`apply_min_max`] over a text index's keys, which are its terms and
/// scores and no field's value: the documents with a key inside the bounds,
/// by the first of them.
fn apply_text_min_max(
    docs: Vec<Vec<u8>>,
    min: Option<&Document>,
    max: Option<&Document>,
    key_spec: &Document,
    spec: &secantus_core::fts::TextSpec,
) -> Result<Vec<Vec<u8>>, CommandError> {
    use std::cmp::Ordering;
    let mut found: Vec<(Document, Vec<u8>)> = Vec::with_capacity(docs.len());
    for bytes in docs {
        let d = secantus_core::bsondoc::from_bytes(bytes.as_slice())
            .map_err(|e| CommandError::new(1, "InternalError", e.to_string()))?;
        let mut first: Option<Vec<Bson>> = None;
        for key in spec.keys(&d).unwrap_or_default() {
            let named = |key: &[Bson]| -> Document {
                key_spec.keys().cloned().zip(key.iter().cloned()).collect()
            };
            let inside = match min {
                Some(m) => tuple_cmp(&key, m, key_spec)? != Ordering::Less,
                None => true,
            } && match max {
                Some(m) => tuple_cmp(&key, m, key_spec)? == Ordering::Less,
                None => true,
            };
            let sooner = match &first {
                Some(held) => tuple_cmp(&key, &named(held), key_spec)? == Ordering::Less,
                None => true,
            };
            if inside && sooner {
                first = Some(key);
            }
        }
        if let Some(key) = first {
            found.push((key_spec.keys().cloned().zip(key).collect(), bytes));
        }
    }
    let mut failed = None;
    found.sort_by(|(a, _), (b, _)| {
        let a: Vec<Bson> = a.values().cloned().collect();
        tuple_cmp(&a, b, key_spec).unwrap_or_else(|e| {
            failed.get_or_insert(e);
            Ordering::Equal
        })
    });
    match failed {
        Some(e) => Err(e),
        None => Ok(found.into_iter().map(|(_, bytes)| bytes).collect()),
    }
}

/// What mongod refuses about `min` / `max` before it reads: no hint, a
/// `$natural` hint, bounds that do not name the hinted index's key fields in
/// its order, and a `min` not below `max`. The hinted index's key pattern
/// when they pass.
fn check_min_max(
    min: Option<&Document>,
    max: Option<&Document>,
    hint: Option<&Bson>,
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    query: &crate::explain::CanonicalQuery,
) -> Result<Document, CommandError> {
    use std::cmp::Ordering;
    let hint = hint.ok_or_else(|| {
        min_max_error(
            291,
            query,
            "When using min()/max() a hint of which index to use must be provided",
        )
    })?;
    if matches!(hint, Bson::Document(h) if h.contains_key("$natural")) {
        return Err(min_max_error(
            291,
            query,
            "min and max are incompatible with $natural",
        ));
    }
    let key_spec = resolve_index_key(storage, db, coll, hint)?;
    // Each bound names every field of the hinted index's key, in its order:
    // mongod 8.2.11 refuses a prefix with 51174 too (RM-345).
    let index_fields: Vec<&String> = key_spec.keys().collect();
    for bound in [min, max].into_iter().flatten() {
        let bf: Vec<&String> = bound.keys().collect();
        if bf != index_fields {
            return Err(min_max_error(
                51174,
                query,
                "The index chosen is not compatible with min/max",
            ));
        }
    }
    if let (Some(lo), Some(hi)) = (min, max) {
        let low: Vec<Bson> = lo.values().cloned().collect();
        if lo.len() == hi.len() && tuple_cmp(&low, hi, &key_spec)? != Ordering::Less {
            return Err(min_max_error(
                51175,
                query,
                "The value provided for min() does not come before the value provided for \
                 max() in the hinted index",
            ));
        }
    }
    Ok(key_spec)
}

/// mongod's mixed-inclusion/exclusion projection error, if the spec mixes the
/// two modes. `_id` is exempt (it may be excluded in an inclusion projection and
/// included in an exclusion one). The first non-`_id` field sets the mode; the
/// first field that contradicts it loses, with mongod's per-field wording
/// (`Cannot do exclusion on field X in inclusion projection`, 31254 — or the
/// inclusion-in-exclusion mirror, 31253). Operator specs (`$slice` / `$elemMatch`)
/// are neutral here (handled by `apply_projection`). Mirrors mongod's parse-time
/// validation that mongo-node-driver's projection-error tests assert.
/// What mongod refuses about a projection's field names and operators when it
/// parses it: a field that starts with `$`, and an operator it does not know.
/// Measured on `findAndModify`'s `fields`, 8.2.11, 2026-10-12.
pub(crate) fn projection_name_error(spec: &Document) -> Option<CommandError> {
    for (field, value) in spec {
        if field.starts_with('$') {
            return Some(CommandError::new(
                16410,
                "Location16410",
                format!(
                    "Consider using $getField or $setField for a field path with '.' or '$'. \
                     :: caused by :: FieldPath field names may not start with '$', given \
                     '{field}'."
                ),
            ));
        }
        if let Bson::Document(d) = value {
            if let Some(refused) = elem_match_error(d) {
                return Some(refused);
            }
            if let Some(op) = d.keys().next().filter(|k| k.starts_with('$')) {
                let known = matches!(op.as_str(), "$slice" | "$elemMatch" | "$meta")
                    || secantus_core::expressions::KNOWN_EXPR_OPS.contains(&op.as_str());
                if !known {
                    return Some(CommandError::new(
                        31325,
                        "Location31325",
                        format!("Unknown expression {op}"),
                    ));
                }
            }
        }
    }
    None
}

/// The projection of a `find` or a `findAndModify`, parsed. The filter in an
/// `$elemMatch` may hold no `$jsonSchema` (measured 8.2.11, 2026-12-30).
pub(crate) fn projection_parse(spec: &Document) -> Result<(), secantus_core::fallback::Fallback> {
    use secantus_core::expr_parse::{projection_spec, ProjectionKind};
    secantus_core::query::without_schemas(|| projection_spec(spec, ProjectionKind::Find))
}

/// The refusal of a projected field's `{$elemMatch: condition}`.
fn elem_match_error(value: &Document) -> Option<CommandError> {
    let cond = value.get_document("$elemMatch").ok()?;
    let (code, message) = secantus_core::query::elem_match_projection_refusal(cond)?;
    let name = crate::util::error_code_name(code);
    Some(CommandError::new(code, name, message))
}

pub(crate) fn projection_mix_error(spec: &Document) -> Option<CommandError> {
    let field_inclusion = |v: &Bson| -> Option<bool> {
        match v {
            Bson::Int32(0) | Bson::Int64(0) | Bson::Boolean(false) => Some(false),
            Bson::Int32(_) | Bson::Int64(_) | Bson::Boolean(true) => Some(true),
            Bson::Double(d) => Some(*d != 0.0),
            // A COMPUTED field (`"$a"`, `{$add: [...]}`, a literal constant)
            // forces INCLUSION mode, so a companion `b: 0` is the 31254 mix.
            // Measured against mongod 8.2.11 (2026-09-07):
            //   {x: {$add: ["$a", 1]}, b: 0}
            //     -> Cannot do exclusion on field b in inclusion projection
            // The three projection operators stay neutral.
            _ if secantus_core::projection::is_computed_spec(v) => Some(true),
            _ => None, // operator spec ($slice / $elemMatch / $meta) — neutral
        }
    };
    let mut mode: Option<bool> = None;
    for (field, v) in spec {
        if field == "_id" {
            continue;
        }
        let Some(incl) = field_inclusion(v) else {
            continue;
        };
        match mode {
            None => mode = Some(incl),
            Some(m) if m != incl => {
                return Some(if m {
                    CommandError::new(
                        31254,
                        "Location31254",
                        format!("Cannot do exclusion on field {field} in inclusion projection"),
                    )
                } else {
                    CommandError::new(
                        31253,
                        "Location31253",
                        format!("Cannot do inclusion on field {field} in exclusion projection"),
                    )
                });
            }
            _ => {}
        }
    }
    None
}

/// Whether `query` carries a `$text` clause (top-level or nested inside a
/// `$and` / `$or` / `$nor` array). mongod requires a `$text` predicate before a
/// `{$meta: "textScore"}` projection is legal. Mirrors `projection._query_has_text`.
fn query_has_text(query: &Document) -> bool {
    for (key, val) in query {
        if key == "$text" {
            return true;
        }
        if matches!(key.as_str(), "$and" | "$or" | "$nor") {
            if let Bson::Array(arr) = val {
                if arr.iter().filter_map(Bson::as_document).any(query_has_text) {
                    return true;
                }
            }
        }
    }
    false
}

/// mongod's parse-time `$meta` projection errors, if the spec carries a faulty
/// `{$meta: ...}` value. Oracle-pinned against mongod 6.0: an unrecognized
/// argument is a Location17308 (`Unsupported argument to $meta: <arg>`), and
/// `{$meta: "textScore"}` without a `$text` query is a Location40218 (`query
/// requires text score metadata, but it is not available`). Recognized-but-
/// unsupported args (`indexKey` / `recordId` / `sortKey` / …) validate clean and
/// are omitted from the result by `secantus_core::projection::apply_projection`.
/// `d`'s `{$meta: "sortKey"}` under `sort`: the value of each sort field,
/// as an array (mongod 8.2.11, RM-567).
fn sort_key_array(d: &Document, sort: &Document, ns: &str) -> Result<Bson, CommandError> {
    let fields =
        secantus_core::aggregate::sort_fields(&Bson::Document(sort.clone())).map_err(|_| {
            CommandError::new(2, "BadValue", "sort is not supported by the Rust server")
        })?;
    let key =
        secantus_core::aggregate::sort_key_values(d, &fields).map_err(|f| match f.as_mongo() {
            Some((code, msg)) => CommandError::new(
                code,
                crate::util::error_code_name(code),
                format!("Executor error during find command: {ns} :: caused by :: {msg}"),
            ),
            None => CommandError::new(
                2,
                "BadValue",
                "sort key is not supported by the Rust server",
            ),
        })?;
    Ok(Bson::Array(key))
}

/// The fields a projection gives `{$meta: "sortKey"}`, in its order.
fn sort_key_meta_fields(spec: &Document) -> Vec<String> {
    spec.iter()
        .filter(|(_, v)| secantus_core::projection::meta_spec(v) == Some("sortKey"))
        .map(|(k, _)| k.clone())
        .collect()
}

fn projection_meta_error(spec: &Document, filter: &Document) -> Option<CommandError> {
    for v in spec.values() {
        let Some(arg) = secantus_core::projection::meta_spec(v) else {
            continue;
        };
        if arg == "stream" {
            // A field of a stream processor's documents, which mongod knows
            // by name (measured 8.2.11, 2026-12-29).
            return Some(CommandError::new(
                9692105,
                "Location9692105",
                "Unsupported $meta field: stream",
            ));
        }
        if !secantus_core::projection::META_KEYWORDS.contains(&arg) {
            return Some(CommandError::new(
                17308,
                "Location17308",
                format!("Unsupported $meta field: {arg}"),
            ));
        }
        let missing = match arg {
            "textScore" if !query_has_text(filter) => "text score",
            "score" if !query_has_text(filter) => "score",
            "scoreDetails" => "scoreDetails",
            _ => continue,
        };
        return Some(CommandError::new(
            40218,
            "Location40218",
            format!("query requires {missing} metadata, but it is not available"),
        ));
    }
    None
}

/// What mongod's projection parser refuses inside a computed field, for
/// `find` and `findAndModify`: an undefined `$$variable` (17276), then a
/// constant sub-expression that fails, folded with the command's `let`
/// substituted -- bare, over an empty collection too (mongod 8.2.11,
/// 2026-10-22 and 2026-10-24; RM-251). find's own operators are not
/// expressions; a `$slice` that is not find's `[skip, limit]` is one.
pub(crate) fn projection_expression_error(
    spec: &Document,
    let_field: Option<&Bson>,
    ctx: &CommandContext,
) -> Option<CommandError> {
    let is_find_operator = |v: &&Bson| match v {
        Bson::Document(d) if d.len() == 1 => match d.iter().next() {
            Some((k, arg)) if k == "$slice" => {
                secantus_core::projection::find_slice_problem(arg).is_none()
            }
            Some((k, _)) => matches!(k.as_str(), "$elemMatch" | "$meta"),
            None => false,
        },
        _ => false,
    };
    let bound: Vec<String> = match let_field {
        Some(Bson::Document(d)) => d.keys().cloned().collect(),
        _ => Vec::new(),
    };
    if let Some((code, msg)) = spec
        .values()
        .filter(|v| !is_find_operator(v))
        .find_map(|v| argtypes::expression_problem(v, &bound))
    {
        return Some(CommandError::new(
            code,
            crate::util::error_code_name(code),
            msg,
        ));
    }
    let fold_vars = crate::util::command_let_vars(let_field, ctx);
    let fault = spec
        .values()
        .filter(|v| !is_find_operator(v))
        .filter_map(|v| secantus_core::expr_rewrite::constant_expr_fault_with(v, &fold_vars))
        .find(|f| f.folded_verdict() != Some(false))?;
    let (code, msg) = fault.as_mongo()?;
    Some(CommandError::new(
        code,
        crate::util::error_code_name(code),
        msg.to_string(),
    ))
}

/// Apply a projection spec to each result doc via `secantus_core::projection`.
/// A `Fallback` (a projection the Rust engine can't reproduce exactly) surfaces
/// as `BadValue` — the Rust server only ships what the Rust engine supports.
/// `doc`'s fields in the order of `pattern`, an index's key pattern: the
/// top-level field each key field is in, first come first, then the fields
/// no key field names, as they were.
fn in_key_order(mut doc: Document, pattern: &Document) -> Document {
    let mut out = Document::new();
    for field in pattern.keys() {
        let top = field.split('.').next().unwrap_or(field);
        if let Some(v) = doc.remove(top) {
            out.insert(top, v);
        }
    }
    out.extend(doc);
    out
}

fn project_to_docs(
    docs: Vec<Vec<u8>>,
    spec: &Document,
    filter: &Document,
    vars: &Vars,
    ns: &str,
) -> Result<Vec<Document>, CommandError> {
    let query = if filter.is_empty() {
        None
    } else {
        Some(filter)
    };
    docs.iter()
        .map(|bytes| {
            // Fast path: a pure top-level inclusion spec projects straight off
            // the raw BSON, decoding only the included fields (not the whole
            // document). Anything else — exclusion, dotted, operators,
            // positional — falls back to the full decode + `apply_projection`.
            if let Ok(raw) = bson::RawDocument::from_bytes(bytes) {
                if let Some(projected) = secantus_core::projection::apply_projection_raw(raw, spec)
                {
                    return Ok(projected);
                }
            }
            let d = secantus_core::bsondoc::from_bytes(bytes.as_slice()).map_err(|e| {
                CommandError::new(
                    1,
                    "InternalError",
                    format!("failed to decode document: {e}"),
                )
            })?;
            secantus_core::projection::apply_projection_with(&d, spec, query, vars).map_err(|f| {
                // A Fallback carrying a mongod code is a real server error and
                // must be surfaced with it. The spec was parsed before any
                // document was read, so what fails here fails on a document:
                // mongod's executor error (measured 8.2.11, 2026-10-24).
                // Only a bare Defer, which has no Python behind it here,
                // becomes the generic refusal.
                match f.as_mongo() {
                    Some((code, msg)) => CommandError::new(
                        code,
                        crate::util::error_code_name(code),
                        format!("Executor error during find command: {ns} :: caused by :: {msg}"),
                    ),
                    None => CommandError::new(
                        2,
                        "BadValue",
                        "projection is not supported by the Rust server",
                    ),
                }
            })
        })
        .collect()
}

#[cfg(test)]
mod first_batch_byte_cap_tests {
    use super::split_into_cursor;
    use crate::cursors::CursorRegistry;
    use crate::MAX_GETMORE_BATCH_BYTES;

    /// A blob of `n` bytes standing in for an encoded document.
    fn blob(n: usize) -> Vec<u8> {
        vec![0u8; n]
    }

    #[test]
    fn first_batch_stops_under_the_reply_cap() {
        // 25 x 1MiB with batchSize 25: the count cap alone would return all 25
        // and exhaust the cursor. mongod 6.0.16, measured, returns 15 documents
        // (15.0 MiB) and a live cursor id.
        let reg = CursorRegistry::new();
        let docs: Vec<Vec<u8>> = (0..25).map(|_| blob(1024 * 1024)).collect();
        let (first, cursor_id) = split_into_cursor(docs, 25, "t.big", &reg, false).unwrap();

        let bytes: usize = first.iter().map(|b| b.len()).sum();
        assert!(
            bytes <= MAX_GETMORE_BATCH_BYTES,
            "reply exceeded the 16MB cap"
        );
        assert!(
            first.len() < 25,
            "the count cap alone would have taken all 25"
        );
        assert_ne!(cursor_id, 0, "the remainder must stay behind a live cursor");
    }

    #[test]
    fn a_single_oversized_document_still_makes_progress() {
        // Never hand back an empty batch with documents pending — that hangs a
        // client. Matches CursorRegistry::next_batch's "at least one" rule.
        let reg = CursorRegistry::new();
        let docs: Vec<Vec<u8>> = (0..2).map(|_| blob(12 * 1024 * 1024)).collect();
        let (first, cursor_id) = split_into_cursor(docs, 2, "t.huge", &reg, false).unwrap();
        assert_eq!(first.len(), 1);
        assert_ne!(cursor_id, 0);
    }

    #[test]
    fn small_documents_are_governed_by_the_count_cap() {
        let reg = CursorRegistry::new();
        let docs: Vec<Vec<u8>> = (0..500).map(|_| blob(64)).collect();
        let (first, cursor_id) = split_into_cursor(docs, 101, "t.small", &reg, false).unwrap();
        assert_eq!(first.len(), 101, "the common path must not change");
        assert_ne!(cursor_id, 0);
    }

    #[test]
    fn everything_fitting_exhausts_the_cursor() {
        let reg = CursorRegistry::new();
        let docs: Vec<Vec<u8>> = (0..5).map(|_| blob(64)).collect();
        let (first, cursor_id) = split_into_cursor(docs, 101, "t.small", &reg, false).unwrap();
        assert_eq!(first.len(), 5);
        assert_eq!(cursor_id, 0);
    }
}

#[cfg(test)]
mod aggregation_refusal_tests {
    use super::aggregation_refusal;
    use bson::doc;

    fn refused(cmd: bson::Document) -> Option<String> {
        aggregation_refusal(&cmd).map(|e| {
            assert_eq!(e.code, 168);
            e.errmsg
        })
    }

    /// mongod 8.2.11's order of checks, and what it lets through.
    #[test]
    fn refuses_in_mongods_order() {
        let option = |f: &str| Some(format!("Option {f} not supported in aggregation."));
        let tailable = Some("Tailable cursors are not supported in aggregation.".to_string());
        assert_eq!(
            refused(doc! {"find": "v", "tailable": true, "min": {"x": 1}}),
            option("min")
        );
        assert_eq!(
            refused(doc! {"find": "v", "tailable": true, "returnKey": true}),
            option("returnKey")
        );
        assert_eq!(
            refused(doc! {"find": "v", "tailable": true, "noCursorTimeout": true}),
            tailable
        );
        assert_eq!(
            refused(doc! {"find": "v", "singleBatch": true, "readOnce": true}),
            option("singleBatch")
        );
        assert_eq!(
            refused(doc! {"find": "v", "readOnce": true}),
            option("readOnce")
        );
        assert_eq!(
            refused(doc! {"find": "v", "singleBatch": true, "limit": 1}),
            None
        );
        assert_eq!(
            refused(doc! {"find": "v", "returnKey": false, "min": {}}),
            None
        );
    }
}
