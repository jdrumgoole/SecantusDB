//! The `distinct` command — distinct values of a field across matching docs.
//!
//! Port of `commands.py::_distinct`: fetch the matching documents, resolve the
//! dotted `key` path on each (flattening one array level, as mongod does), and
//! collect the distinct values. A command `collation` applies to both the query
//! filter (collation-aware COLLSCAN) and the value dedup (collation-equal strings
//! collapse to one).

use bson::{doc, Bson, Document};
use secantus_core::vars::Vars;

use crate::argtypes;
use crate::util::{coll_arg, doc_field};
use crate::{CommandContext, CommandError, HandlerResult};

/// The fields mongod's `distinct` takes beside the generic arguments.
pub(crate) const DISTINCT_FIELDS: &[&str] = &[
    "distinct",
    "key",
    "query",
    "collation",
    "hint",
    "mirrored",
    "sampleId",
    "rawData",
    "includeQueryStatsMetrics",
    "querySettings",
];

/// The `key` of a `distinct`, which mongod requires.
pub(crate) fn key_of(doc: &Document) -> Result<String, CommandError> {
    match doc.get("key") {
        Some(Bson::String(s)) => Ok(s.clone()),
        // An explicit null is MISSING to mongod, not wrong-typed: a required
        // field that is absent answers 40414, not a TypeMismatch. Probed.
        None | Some(Bson::Null) => Err(CommandError::new(
            40414,
            "IDLFailedToParse",
            "BSON field 'distinctCommandRequest.key' is missing but a required field",
        )),
        Some(v) => Err(CommandError::new(
            14,
            "TypeMismatch",
            format!(
                "BSON field 'distinctCommandRequest.key' is the wrong type '{}', expected type \
                 'string'",
                secantus_core::query::bson_type_name(v)
            ),
        )),
    }
}

/// `distinct` — return the distinct values of `key` over docs matching `query`.
pub fn distinct(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let coll = coll_arg(doc, "distinct")?;
    const FIELDS: &[&str] = DISTINCT_FIELDS;
    if let Some(key) = argtypes::unknown_field(doc, FIELDS) {
        return Err(CommandError::new(
            40415,
            "IDLUnknownField",
            format!("BSON field 'distinctCommandRequest.{key}' is an unknown field."),
        ));
    }
    // mongod 8.2 reports every field under the IDL struct name
    // (`distinctCommandRequest`), `key` included -- an older probe had `key` as
    // `distinct.key`; re-measured 8.2.11, 2026-10-01.
    // mongod will not read a collection of a name it could not create
    // (measured 8.2.11, 2026-10-12); these answered an empty list.
    if coll.starts_with('.') {
        return Err(CommandError::new(
            73,
            "InvalidNamespace",
            format!("Collection names cannot start with '.': {coll}"),
        ));
    }
    if coll.contains('$') {
        return Err(CommandError::new(
            73,
            "InvalidNamespace",
            format!("Invalid collection name specified '{}.{coll}'", ctx.db_name),
        ));
    }
    argtypes::require_object(doc, "query", "distinctCommandRequest.query")?;
    argtypes::require_object(doc, "collation", "distinctCommandRequest.collation")?;
    // An undefined `$$variable` is a PARSE error (17276), not the storage
    // layer's generic "unsupported construct" BadValue.
    {
        let bound: Vec<String> = match doc.get("let") {
            Some(Bson::Document(d)) => d.keys().cloned().collect(),
            _ => Vec::new(),
        };
        if let Some(Bson::Document(f)) = doc.get("query") {
            if let Some((code, msg)) = argtypes::expression_problem_in_filter(f, &bound) {
                return Err(CommandError::new(
                    code,
                    crate::util::error_code_name(code),
                    msg,
                ));
            }
        }
    }

    let key = key_of(doc)?;
    if key.contains('\0') {
        return Err(CommandError::new(
            31032,
            "Location31032",
            "Key field cannot contain an embedded null byte",
        ));
    }
    let filter = doc_field(doc, "query");
    if let Some((code, msg)) =
        crate::crud::parsed_text_problem(ctx.storage()?, &ctx.db_name, &coll, &filter)
            .or_else(|| crate::text::read_problem(&filter, argtypes::given_hint(doc), None, false))
    {
        return Err(CommandError::new(
            code,
            crate::util::error_code_name(code),
            msg,
        ));
    }
    let collation = crate::util::effective_collation(ctx.storage()?, &ctx.db_name, &coll, doc)?;
    crate::collection_uuid::sample_id_problem(doc)?;
    let _active = secantus_core::collation::activate(collation.as_ref());
    // `distinct` takes a hint like every other read, and mongod REFUSES the
    // command when it names no index rather than scanning (probed 8.2.11,
    // 2026-08-31: code 2; a valid index name or key spec is accepted). This
    // handler passed `None` here, so a bogus hint silently returned full
    // results -- the only hint-bearing command that did not resolve the field.
    // Passing it validates AND honours the hint, including a sparse index's
    // reduced document set, the way `find` does.
    argtypes::require_hint(doc, "hint")?;
    let hint = argtypes::given_hint(doc);
    let storage = ctx.storage()?;
    // mongod 8.2.11 plans nothing, and so checks no `$natural` hint, for a
    // collection that is not there (2026-12-01).
    if crate::util::is_oplog(&ctx.db_name, &coll)
        || storage
            .collection_exists(&ctx.db_name, &coll)
            .unwrap_or(true)
    {
        argtypes::require_natural_hint(hint)?;
    }
    // A time-series collection is a view over its buckets on mongod, and
    // answers as one.
    crate::timeseries::check_hint(storage, &ctx.db_name, &coll, &filter, hint)?;
    crate::opdebug::note_resolved_views(storage, &ctx.db_name, Some(&coll), &[]);
    let on_view = crate::views::is_view(storage, &ctx.db_name, &coll);
    // Under a query setting's `queryFramework: "sbe"` mongod runs the
    // query in SBE, which decides how its expressions answer (RM-542).
    let sbe = !on_view
        && crate::explain::find_runs_in_sbe(
            storage,
            &ctx.db_name,
            &coll,
            &filter,
            None,
            0,
            hint,
            collation.as_ref(),
        );
    let _engine = secantus_core::sbe::enter(sbe);
    let as_view = on_view
        || storage
            .get_collection_options(&ctx.db_name, &coll)
            .is_ok_and(|o| o.contains_key("timeseries"));
    // A view has no rows of its own: its documents are its pipeline's output
    // over the collection it is defined on. Reading the view's own (empty)
    // storage answered `[]` for every `distinct` on a view.
    // What the plan examined as it read (RM-023).
    let mut examined: Option<(i64, i64)> = None;
    let mut stages: Option<Document> = None;
    // The plan a stream ran, which a trial may have chosen (RM-939).
    let mut summary: Option<String> = None;
    let values: Vec<Bson> = if as_view {
        if on_view {
            crate::views::check_hint(storage, &ctx.db_name, &coll, hint, &filter)?;
        }
        match view_values(ctx, &coll, &key, &filter, hint, collation.as_ref())? {
            Ok(values) => values,
            Err(refused) => return Ok(refused),
        }
    } else {
        let read = crate::notablescan::Read {
            coll: &coll,
            filter: &filter,
            sort: None,
            hint,
            collation: collation.as_ref(),
            shown: crate::notablescan::Shown {
                collation: doc.get_document("collation").ok().cloned(),
                ..Default::default()
            },
        };
        read.check_hint(storage, &ctx.db_name)?;
        crate::notablescan::check(ctx, &read)?;
        let filter = crate::text::bind(storage, &ctx.db_name, &coll, &filter, false)
            .map_err(crate::util::command_error)?;
        let text = crate::text::holds(&filter);
        let ask = crate::explain::order::Ask {
            db: &ctx.db_name,
            coll: &coll,
            filter: &filter,
            sort: None,
            hint,
            collation: collation.as_ref(),
            vars: &Vars::new(),
            limit: 0,
            asked: crate::near::Asked {
                cached: true,
                distinct: Some(&key),
                ..Default::default()
            },
        };
        let read_error = |e| {
            crate::util::read_error_on_namespace(e, "distinct", &format!("{}.{coll}", ctx.db_name))
        };
        let mut found = Values::new(&key);
        // A plan that is a DISTINCT_SCAN answers from the index's keys.
        let streamed = match text {
            true => None,
            false => streamed_values(storage, &ask, &mut found).map_err(read_error)?,
        };
        match streamed {
            Some((keys, docs, run, plan)) => {
                examined = Some((keys, docs));
                stages = run;
                summary = plan;
            }
            None => {
                let scanned = match text {
                    true => None,
                    false => crate::explain::distinct::scan_values(storage, &ask, &key)
                        .map_err(read_error)?,
                };
                match scanned {
                    Some(values) => values.into_iter().for_each(|v| found.add(v)),
                    None => {
                        let bytes =
                            crate::explain::order::find(storage, &ask).map_err(read_error)?;
                        found.add_documents(&bytes).map_err(read_error)?;
                    }
                }
            }
        }
        crate::explain::order::count_index_use(
            storage,
            &ask,
            crate::explain::order::Uses::Distinct(&key),
        );
        // The EOF plan of a collection that is not there ends without the
        // check a read makes (mongod 8.2.11).
        if !storage
            .collection_exists(&ctx.db_name, &coll)
            .unwrap_or(true)
        {
            secantus_core::deadline::count_checks(-1);
        }
        found.finish(&format!("{}.{coll}", ctx.db_name))?
    };
    if as_view {
        // mongod runs a view's `distinct` as an aggregation and answers
        // `ok` as an int32 there, where a collection's is a double.
        return Ok(doc! { "values": values, "ok": 1_i32 });
    }
    if let Some((keys_examined, docs_examined)) = examined {
        ctx.exec_stats = Some(crate::ExecStats {
            keys_examined,
            docs_examined,
            exec_stages: stages,
            plan_summary: summary,
            ..Default::default()
        });
    }
    Ok(doc! { "values": values, "ok": 1.0 })
}

/// A `distinct` of a view, run as mongod 8.2.11 runs it: the aggregation
/// over the view that `ParsedDistinctCommand::asAggregationCommand` builds
/// (the query's `$match`, then every value at `key` as one document each,
/// gathered by a `$group`; its `explain` prints it, measured 2026-11-13),
/// under the view's collation. Its plan is the one the line names, and what
/// that plan examined and its exhausted cursor are the command's (RM-493).
/// `Err`: the aggregation's refusal, as its reply.
fn view_values(
    ctx: &mut CommandContext,
    view: &str,
    key: &str,
    filter: &Document,
    hint: Option<&Bson>,
    collation: Option<&secantus_core::collation::Collation>,
) -> Result<Result<Vec<Bson>, Document>, CommandError> {
    let mut pipeline: Vec<Bson> = Vec::new();
    if !filter.is_empty() {
        pipeline.push(Bson::Document(doc! { "$match": filter.clone() }));
    }
    pipeline.extend([
        Bson::Document(doc! { "$replaceRoot": { "newRoot": {
            "_internalUnwoundArray": { "$_internalFindAllValuesAtPath": key }
        } } }),
        Bson::Document(doc! { "$unwind": {
            "path": "$_internalUnwoundArray",
            "preserveNullAndEmptyArrays": true,
        } }),
        Bson::Document(doc! { "$group": {
            "_id": Bson::Null,
            "distinct": { "$addToSet": "$_internalUnwoundArray" },
        } }),
    ]);
    let mut agg = doc! {
        "aggregate": view,
        "pipeline": pipeline,
        "cursor": {},
        "collation": match collation {
            Some(c) => c.spec().clone(),
            None => doc! { "locale": "simple" },
        },
    };
    if let Some(hint) = hint {
        agg.insert("hint", hint.clone());
    }
    let reply = crate::aggregate::aggregate_inline(&agg, ctx)?;
    if !crate::util::reply_ok(&reply) {
        return Ok(Err(reply));
    }
    let cursor = reply.get_document("cursor").ok();
    let values = cursor
        .and_then(|c| c.get_array("firstBatch").ok())
        .and_then(|b| b.first())
        .and_then(Bson::as_document)
        .and_then(|d| d.get_array("distinct").ok())
        .cloned()
        .unwrap_or_default();
    let values = sorted(values.into_iter().map(|v| (v, 0)).collect());
    let values = values.into_iter().map(|(v, _)| v).collect();
    // A `$group` answers in one batch: the cursor is exhausted, and the
    // read's counts are the command's, not a cursor's.
    let mut stats = ctx
        .exec_stats
        .take()
        .or_else(crate::opdebug::take_examined)
        .unwrap_or_default();
    stats.exhausted = cursor.and_then(|c| c.get_i64("id").ok()).unwrap_or(0) == 0;
    stats.cursor_id = 0;
    ctx.exec_stats = Some(stats);
    Ok(Ok(values))
}

/// The values one `distinct` has met: each once, and those of the documents
/// read since it last looked for repeats.
struct Values<'a> {
    key: &'a str,
    /// Each with the length of its element's name where it was met: the
    /// first `distinct` of them sorted, and no two equal.
    held: Vec<(Bson, u32)>,
    distinct: usize,
    /// What the ones met since then come to.
    pending: usize,
    /// They have passed [`MOST`].
    over: bool,
}

/// What mongod lets the values of one `distinct` come to: 16 MB, less the
/// 4 KB it keeps for the rest of a reply (measured 8.2.11, 2026-12-29).
const MOST: usize = (16 << 20) - (4 << 10);

/// What stands ahead of the values in the reply's message: its header, the
/// flags, the section's kind, the document's length and the field's type and
/// name.
const AHEAD: usize = 16 + 4 + 1 + 4 + 8;

/// How much is met before repeats are looked for.
const LOOK: usize = 16 << 20;

/// How many digits the name of an array's element at `n` has.
fn digits(n: usize) -> u32 {
    n.checked_ilog10().unwrap_or(0) + 1
}

/// `values` in BSON's order, each once. "distinct" is BSON equality: 1, 1.0
/// and a Decimal128 1.0 are one value, as are 0 and -0.0, and two strings the
/// collation holds equal; the first one met is the one kept (the sort is
/// stable). Comparing with `==` kept one of each TYPE.
fn sorted(mut values: Vec<(Bson, u32)>) -> Vec<(Bson, u32)> {
    use secantus_core::order::cmp;
    values.sort_by(|(a, _), (b, _)| cmp(a, b));
    values.dedup_by(|(later, _), (first, _)| cmp(later, first) == std::cmp::Ordering::Equal);
    values
}

impl<'a> Values<'a> {
    fn new(key: &'a str) -> Self {
        Values {
            key,
            held: Vec::new(),
            distinct: 0,
            pending: 0,
            over: false,
        }
    }

    /// The value at the key's path; an array's are its elements.
    fn add(&mut self, value: Bson) {
        match value {
            Bson::Array(items) => {
                for (at, item) in items.into_iter().enumerate() {
                    self.hold(item, digits(at));
                }
            }
            value => {
                let name = self.key.rsplit('.').next().unwrap_or_default().len();
                self.hold(value, name as u32);
            }
        }
    }

    fn hold(&mut self, value: Bson, name: u32) {
        self.pending += secantus_core::memlimit::element_len("", &value);
        self.held.push((value, name));
        let fresh = self.held.len() - self.distinct;
        let many = self.pending > LOOK || fresh > LOOK / 64;
        if many && (fresh > self.distinct / 8 || self.pending > 4 * LOOK) {
            self.look();
        }
    }

    /// Drop the repeats, and measure what is left.
    fn look(&mut self) {
        self.held = sorted(std::mem::take(&mut self.held));
        self.distinct = self.held.len();
        self.pending = 0;
        let sizes = self.held.iter();
        let own: usize = sizes
            .map(|(v, name)| secantus_core::memlimit::element_len("", v) + *name as usize)
            .sum();
        self.over = own >= MOST;
    }

    /// Every value the key reaches in `documents`, through arrays of
    /// documents on the way and one level into an array at the end.
    fn add_documents(&mut self, documents: &[Vec<u8>]) -> Result<(), crate::storage::StorageError> {
        for blob in documents {
            let doc = secantus_core::bsondoc::from_bytes(blob)
                .map_err(|e| crate::storage::StorageError::Internal(format!("decode: {e}")))?;
            let (found, _) = secantus_core::get_path_values(&doc, self.key);
            for value in found {
                self.add(value.clone());
            }
        }
        Ok(())
    }

    /// The values as mongod answers them, in BSON's order, or its refusal:
    /// the elements as they were met are held to [`MOST`], and then the
    /// reply they are written to.
    fn finish(mut self, ns: &str) -> Result<Vec<Bson>, CommandError> {
        const TOO_BIG: &str = "distinct too big, 16mb cap";
        if !self.over {
            self.look();
        }
        if self.over {
            let why =
                format!("Executor error during distinct command on namespace: {ns} :: caused by :: {TOO_BIG}");
            return Err(CommandError::new(17217, "Location17217", why));
        }
        let written: usize = (self.held.iter().enumerate())
            .map(|(at, (v, _))| secantus_core::memlimit::element_len("", v) + digits(at) as usize)
            .sum();
        if AHEAD + 5 + written >= MOST {
            return Err(CommandError::new(31299, "Location31299", TOO_BIG));
        }
        Ok(self.held.into_iter().map(|(v, _)| v).collect())
    }
}

/// Adds to `found` the values of its key, read as mongod's plan for the
/// `distinct` reads them (RM-023), and answers the keys and documents it
/// examined, its stages and the plan's summary: a DISTINCT_SCAN's
/// from its keys (or, through a collated index, from the first document of
/// each), any other plan's from the documents it returns. `None`: the plan
/// is not one a stream runs, and the values are read as before.
#[allow(clippy::type_complexity)]
fn streamed_values(
    storage: &dyn crate::Storage,
    ask: &crate::explain::order::Ask,
    found: &mut Values,
) -> Result<Option<(i64, i64, Option<Document>, Option<String>)>, crate::storage::StorageError> {
    use crate::explain::Node;
    let key = found.key;
    let planned = crate::explain::order::Planned::Distinct(key);
    let Some(plan) = crate::explain::order::counted_plan(storage, ask, planned)? else {
        return Ok(None);
    };
    let scan = match &plan {
        Node::Projection { input, .. } => input.as_ref(),
        other => other,
    };
    // A covered DISTINCT_SCAN answers from its keys.
    let from_keys = matches!(scan, Node::DistinctScan(_, _, false));
    let opts = crate::explain::stream::Options {
        keys: from_keys,
        collation: ask.collation,
        ..Default::default()
    };
    let Some(mut stream) = crate::explain::stream::Stream::of_plan_with(
        &plan, ask.db, ask.coll, ask.filter, ask.vars, &opts,
    )?
    else {
        return Ok(None);
    };
    let (keys_examined, docs_examined) = stream.read_through(storage, |batch| {
        if from_keys {
            for k in batch.keys {
                let value = k.and_then(|mut d| d.remove(key));
                found.add(value.unwrap_or(Bson::Null));
            }
        } else {
            found.add_documents(&batch.docs)?;
        }
        Ok(!found.over)
    })?;
    // Its stages, as its profile entry gives them (RM-359).
    let stages = crate::profiler::profiled()
        .then(|| stream.exec_stats(&plan))
        .flatten();
    let summary = crate::explain::summary::summary_of_plan(&plan, storage, ask.db, ask.coll);
    Ok(Some((keys_examined, docs_examined, stages, summary)))
}
