//! `$setWindowFields` (5.0+): partition + sort + per-row windowed accumulators.
//! A storage-free transform, a bounded port of
//! `aggregate._stage_set_window_fields`.
//!
//! Supported: `partitionBy` (an expression, or absent → one partition), an
//! optional `sortBy`, and an `output` map of `{field: {<accumulator>: arg,
//! window?: {...}}}`. The three rank functions (`$rank` / `$denseRank` /
//! `$documentNumber`), the position-based `$shift` (`{output, by, default?}`),
//! the prefix-accumulated `$expMovingAvg` (`{input, N|alpha}`), the gap-fill
//! `$locf` / `$linearFill` (`<expr>`), the window `$derivative` / `$integral`
//! (`{input, unit?}` — slope / trapezoidal area over the sortBy x-axis; a
//! fixed-duration `unit` scales the x-axis against a date sortBy so the rate is
//! *per unit*), plus every
//! `$group` accumulator the shared `group` module knows
//! (`$sum`/`$avg`/`$min`/`$max`/`$first`/`$last`/`$push`/`$addToSet`/
//! `$count`) evaluate over document-based windows (`documents: [lo, hi]`, with
//! `"unbounded"` / `"current"` / integer bounds; a missing/empty window → the
//! whole partition, matching mongod's default) and value-based windows
//! (`range: [lo, hi]` over a single ascending numeric sortBy — rows whose value
//! is in `[cur+lo, cur+hi]`, with `"unbounded"` / `"current"` / numeric bounds).
//! A range window with a fixed-duration time `unit` (`week`/`day`/`hour`/
//! `minute`/`second`/`millisecond`) offsets against a date sortBy's epoch millis.
//!
//! Defers (`Err(Fallback::Defer)` → Python) on: range windows or `$derivative` / `$integral`
//! with a variable-length `unit` (`month`/`quarter`/`year`), a non-ascending /
//! multi-field / non-numeric sortBy, a `unit` without a date sortBy, any
//! unsupported accumulator, a non-document/empty `output`, an unsortable
//! `sortBy` value, and a `partitionBy` expression the evaluator can't reproduce.
//! Output preserves the *original* input order (only per-partition ordering
//! drives the windows).

use crate::vars::Vars;
use std::cmp::Ordering;
use std::collections::HashMap;

use bson::{Bson, Document};

use crate::fallback::Fallback;
use crate::pages::Docs;
use crate::summation::DoubleDoubleSum;
use crate::{decimal, expressions, group, order, paths};

/// Carries `Fallback` rather than `()` so an error the expression engine NAMED
/// survives to the client instead of being flattened into the generic
/// "not supported by the Rust server". `Fallback::Defer` is the same
/// "cannot reproduce this" signal the unit `()` used to be.
type R<T> = Result<T, Fallback>;

const RANK_FUNCS: [&str; 3] = ["$rank", "$denseRank", "$documentNumber"];

/// The field the command layer hands a document's sort-key metadata over
/// in, as the `$sort` in reach left it (`agg_meta::rewrite_sort_metadata`).
pub const SORT_KEY_FIELD: &str = "__secantus_meta_sortKey";
/// The field the command layer marks a document with when it carries no
/// sort key at all -- not the empty key a read with no `$sort` gives, but
/// none: a `$group` made it, or a `$unionWith` added it (RM-522). A rank
/// that reaches it is refused (`agg_meta::rewrite_sort_metadata`).
pub const NO_SORT_KEY_FIELD: &str = "__secantus_meta_noSortKey";
/// Ops whose output is a per-slot vector precomputed once over the sorted
/// partition (prefix accumulation / gap-fill), rather than a window accumulator.
const PREFIX_OPS: [&str; 3] = ["$expMovingAvg", "$locf", "$linearFill"];

/// The covariances, which run their own removable state whatever the window.
const COVARIANCE_OPS: [&str; 2] = ["$covariancePop", "$covarianceSamp"];

/// The window functions mongod runs as removable state over a window that
/// drops documents.
const REMOVABLE_OPS: [&str; 4] = ["$sum", "$avg", "$stdDevPop", "$stdDevSamp"];

fn field_value(doc: &Document, field: &str) -> Bson {
    paths::get_path(doc, field).cloned().unwrap_or(Bson::Null)
}

struct OutField<'a> {
    field: &'a str,
    op: &'a str,
    arg: &'a Bson,
    window: Option<&'a Document>,
    /// `$minMaxScaler`'s output domain, `(sMin, sMax)`, as the parser left
    /// them.
    scaler: Option<(Bson, Bson)>,
}

/// `$setWindowFields` over `docs`, every output document collected.
pub fn set_window_fields_stage(spec: &Bson, docs: Vec<Document>, vars: &Vars) -> R<Vec<Document>> {
    let mut out = Vec::with_capacity(docs.len());
    set_window_fields_each(spec, docs, vars, None, None, None, &mut |d| {
        out.push(d);
        Ok(())
    })?;
    Ok(out)
}

/// `$setWindowFields` over `docs`, each output document handed to `sink`
/// as it is made, partition by partition in `sortBy` order -- so the stages
/// after it can run on one document at a time, as mongod's do, instead of
/// every document holding its window's values at once (RM-211: an unbounded
/// `$push` over 110 MB of documents held 110 copies of it).
///
/// `downstream`: the top-level fields the stages after this one read, or
/// `None` when they need whole documents. With the fields this stage reads
/// it is what mongod keeps of each document in the partition's cache, which
/// is held to 100 MiB (`internalDocumentSourceSetWindowFieldsMaxMemoryBytes`):
/// past it, with `allowDiskUse: false`, mongod refuses with 5643011, and
/// otherwise spills the cache. Only a window that reads to the end of its
/// partition is counted -- one with an `"unbounded"` upper bound, or none --
/// which holds the whole partition; a bounded window holds less, and is not
/// refused here.
///
/// `reads`: when given, how many of `docs` mongod's partition iterator has
/// read, in the order the stage takes them, once it has answered each
/// output (RM-326).
pub(crate) fn set_window_fields_each(
    spec: &Bson,
    docs: Vec<Document>,
    vars: &Vars,
    downstream: Option<&std::collections::BTreeSet<String>>,
    sizes: Option<Cached<'_>>,
    reads: Option<&mut Vec<usize>>,
    sink: &mut dyn FnMut(Document) -> R<()>,
) -> R<()> {
    window_fields_each(spec, docs, vars, downstream, sizes, false, reads, sink)
}

/// The refusal `$setWindowFields` (or, with `presorted`,
/// `$_internalSetWindowFields`) makes from its spec alone, or `None`.
///
/// mongod makes these when it parses the stage, so they come before anything
/// a document can raise -- before the `$sort` the stage runs behind refuses a
/// document with parallel arrays (`$documentNumber` over a two-field
/// `sortBy` is 5371602 whatever the documents; measured 8.2.1, 2026-11-08,
/// RM-332). The stage is run over no documents, and only a refusal made
/// without one (a `bare` one) is kept: a shape this server defers on is the
/// stage's to report when it runs.
pub fn set_window_fields_spec_refusal(spec: &Bson, presorted: bool) -> Option<Fallback> {
    match window_fields_each(
        spec,
        Vec::new(),
        &Vars::new(),
        None,
        None,
        presorted,
        None,
        &mut |_| Ok(()),
    ) {
        Err(f) if f.is_bare() => Some(f),
        _ => None,
    }
}

/// `$_internalSetWindowFields`, the stage mongod 8.2 parses
/// `$setWindowFields` into behind a `$sort` on its partition and `sortBy`
/// (and runs when a pipeline names it): the documents are taken in the
/// order they come, and a partition is a run of them with one key -- a key
/// seen again after another starts a new partition (measured 8.2.1,
/// 2026-11-08, RM-328).
pub(crate) fn internal_set_window_fields_each(
    spec: &Bson,
    docs: Vec<Document>,
    vars: &Vars,
    downstream: Option<&std::collections::BTreeSet<String>>,
    sizes: Option<Cached<'_>>,
    reads: Option<&mut Vec<usize>>,
    sink: &mut dyn FnMut(Document) -> R<()>,
) -> R<()> {
    window_fields_each(spec, docs, vars, downstream, sizes, true, reads, sink)
}

/// What a caller that kept the documents' storage hands the window: each
/// document's size, and the sort key each holds as metadata when it is not
/// a hidden field of the document.
pub(crate) type Cached<'a> = (&'a [usize], Option<&'a [Option<Bson>]>);

/// A `$setWindowFields`, its arguments checked.
struct Window<'a> {
    spec: &'a Document,
    partition_by: Option<&'a Bson>,
    sort_by: Option<&'a Document>,
    fields: Vec<OutField<'a>>,
    /// It takes the documents in the order they come.
    presorted: bool,
    needs_rank: bool,
    /// Range windows, `$linearFill`, and `$derivative`/`$integral` all need
    /// the single-ascending-numeric sortBy values (window bounds / interp /
    /// rate x-axis).
    needs_range: bool,
    /// A `{$meta: "sortKey"}` in an output reads the key of each document in
    /// the window (mongod 8.2.11, RM-621); the command layer rewrites it to a
    /// read of the hidden field, which then stays on the documents.
    reads_key: bool,
}

/// The windows of a stage's outputs ([`parsed_windows`]).
type Windows = Vec<Option<R<Document>>>;

/// Each output's window, parsed as mongod's `WindowBounds::parse` does
/// (the functions that take no window are refused on their own). A
/// refusal is held until the parse reaches its output, after the
/// refusals the function's own parser makes first.
fn parsed_windows(spec: &Bson, vars: &Vars) -> Windows {
    let spec = spec.as_document();
    let sort_by = spec.and_then(|s| s.get_document("sortBy").ok());
    spec.and_then(|s| s.get_document("output").ok())
        .into_iter()
        .flat_map(Document::values)
        .map(|fs| {
            let fs = fs.as_document()?;
            let Bson::Document(w) = fs.get("window")? else {
                return None;
            };
            let op = fs.keys().find(|k| k.starts_with('$'))?;
            if RANK_FUNCS.contains(&op.as_str())
                || PREFIX_OPS.contains(&op.as_str())
                || op == "$shift"
            {
                return None;
            }
            Some(parse_window_bounds(w, sort_by, vars))
        })
        .collect()
}

impl<'a> Window<'a> {
    /// `windows`: [`parsed_windows`] of `spec`.
    fn parse(spec: &'a Bson, windows: &'a Windows, presorted: bool, vars: &Vars) -> R<Window<'a>> {
        let spec = spec.as_document().ok_or(Fallback::Defer)?;
        let partition_by = spec.get("partitionBy");
        let sort_by = match spec.get("sortBy") {
            None => None,
            Some(Bson::Document(d)) => Some(d),
            // Measured 8.2.11, 2026-11-06: a non-document `sortBy` is refused by
            // the command parser, naming the type it got.
            Some(other) => {
                return Err(Fallback::mongo(
                    14,
                    format!(
                        "BSON field '{}.sortBy' is the wrong type '{}', expected type 'object'",
                        if presorted {
                            "$_internalSetWindowFields"
                        } else {
                            "$setWindowFields"
                        },
                        crate::query::bson_type_name(other)
                    ),
                )
                .bare())
            }
        };
        // An EMPTY `output` is accepted: mongod answers the partition's documents
        // unchanged, in sortBy order when there is one (measured 8.2.11,
        // 2026-11-06), so it runs the ordinary machinery with no output fields.
        let output = spec
            .get("output")
            .and_then(Bson::as_document)
            .ok_or(Fallback::Defer)?;

        // Compile the output fields: each is `{<$accumulator>: arg, window?: {...}}`.
        let mut compiled: Vec<OutField> = Vec::new();
        for (index, (field, field_spec)) in output.iter().enumerate() {
            if let Some((code, message)) = output_field_refusal(field, field_spec) {
                return Err(Fallback::mongo(code, message).bare());
            }
            let fs = field_spec.as_document().ok_or(Fallback::Defer)?;
            // mongod hands the whole spec to the parser of the first function
            // it finds, and `$minMaxScaler`'s is strict (an IDL struct), so a
            // second function after it is an unknown field there, not a
            // second function.
            if fs
                .keys()
                .find(|k| k.starts_with('$'))
                .is_some_and(|k| k == MIN_MAX_SCALER)
            {
                let (arg, window, domain) = min_max_scaler_spec(fs, windows[index].as_ref(), vars)?;
                compiled.push(OutField {
                    field,
                    op: MIN_MAX_SCALER,
                    arg,
                    window,
                    scaler: Some(domain),
                });
                continue;
            }
            let window = match fs.get("window") {
                None => None,
                Some(Bson::Document(w)) => Some(w),
                Some(_) => return Err(Fallback::Defer),
            };
            // The accumulator is the single `$`-prefixed key (the optional `window`
            // key is the only other key mongod allows here).
            let mut acc: Option<(&String, &Bson)> = None;
            for (k, v) in fs {
                if !k.starts_with('$') {
                    continue;
                }
                if acc.is_some() {
                    // Measured 8.2.11, 2026-11-06.
                    return Err(Fallback::mongo(
                        9,
                        "Cannot specify two functions in window function spec",
                    )
                    .bare());
                }
                acc = Some((k, v));
            }
            let (op, arg) = acc.ok_or(Fallback::Defer)?;
            let op = op.as_str();
            if RANK_FUNCS.contains(&op) {
                // Rank functions take no argument and no window; `$rank`/`$denseRank`
                // additionally require a `sortBy`.
                let arg_empty =
                    matches!(arg, Bson::Null) || matches!(arg, Bson::Document(d) if d.is_empty());
                if !arg_empty || window.is_some() {
                    return Err(Fallback::Defer);
                }
                // Measured 8.2.1 and 8.2.12, 2026-11-08: all three read the sort
                // key, and mongod refuses one without a single-field `sortBy`
                // before it reads a document.
                if sort_by.is_none_or(|sb| sb.len() != 1) {
                    return Err(Fallback::mongo(
                        5371602,
                        format!(
                            "{op} must be specified with a top level sortBy expression with \
                         exactly one element"
                        ),
                    )
                    .bare());
                }
            } else if op == "$shift" {
                // Position-based (like the rank funcs): requires a sortBy, no window,
                // and an `{output, by: <int>, default?}` spec.
                let spec = arg.as_document().ok_or(Fallback::Defer)?;
                // Measured 8.2.11, 2026-11-06: the `window` refusal comes first --
                // a spec with both a window and no sortBy names the window.
                if window.is_some() {
                    return Err(
                        Fallback::mongo(9, "$shift does not accept a 'window' field").bare(),
                    );
                }
                if sort_by.is_none() {
                    return Err(Fallback::mongo(9, "'$shift' requires a sortBy").bare());
                }
                if !spec.contains_key("output") {
                    return Err(Fallback::Defer);
                }
                if !matches!(spec.get("by"), Some(Bson::Int32(_)) | Some(Bson::Int64(_))) {
                    return Err(Fallback::Defer);
                }
            } else if op == "$expMovingAvg" {
                // Prefix accumulation: requires a sortBy, no window, `{input, N|alpha}`.
                let spec = arg.as_document().ok_or(Fallback::Defer)?;
                if window.is_some() || sort_by.is_none() || !spec.contains_key("input") {
                    return Err(Fallback::Defer);
                }
                ema_alpha(spec)?; // validates exactly-one-of N/alpha and their ranges
            } else if op == "$locf" || op == "$linearFill" {
                // Gap-fill over the sorted partition; `arg` is the input expression.
                // No window ($linearFill's x-axis is checked when the vector is
                // built). Measured 8.2.11, 2026-11-06: the `window` refusal comes
                // before the sortBy one, and $linearFill -- unlike $locf -- needs a
                // top-level sortBy of exactly one element.
                if window.is_some() {
                    return Err(Fallback::mongo(
                        9,
                        format!("'window' field is not allowed in {op}"),
                    )
                    .bare());
                }
                if op == "$linearFill" && sort_by.is_none_or(|sb| sb.len() != 1) {
                    return Err(Fallback::mongo(
                        605001,
                        "$linearFill must be specified with a top level sortBy expression with \
                     exactly one element",
                    )
                    .bare());
                }
            } else if op == "$derivative" || op == "$integral" {
                // Window operators over the sortBy value (x) and input (y). Requires a
                // sortBy; a time `unit` scales the x-axis against a date sortBy
                // (validated in `ts_window_value` where the partition values are known).
                let spec = arg.as_document().ok_or(Fallback::Defer)?;
                if sort_by.is_none() || !spec.contains_key("input") {
                    return Err(Fallback::Defer);
                }
                // Measured 8.2.11, 2026-10-20: this answered over the whole
                // partition.
                if op == "$derivative" && window.is_none() {
                    return Err(
                        Fallback::mongo(9, "$derivative requires explicit window bounds").bare(),
                    );
                }
            } else if COVARIANCE_OPS.contains(&op) {
                // `[x, y]`, evaluated per document; any window.
            } else if op == "$mergeObjects" || op == "$accumulator" {
                // $group-only accumulators. Measured 8.2.11, 2026-11-06: mongod
                // refuses them as window functions by name, as it does an unknown
                // one.
                return Err(
                    Fallback::mongo(9, format!("Unrecognized window function, {op}")).bare(),
                );
            } else if !group::is_accumulator(op) {
                // Not an accumulator at all, so not a window function either --
                // mongod names it (measured 8.2.11, 2026-11-06: every accumulator
                // but $mergeObjects and $accumulator IS a window function).
                return Err(
                    Fallback::mongo(9, format!("Unrecognized window function, {op}")).bare(),
                );
            } else {
                group::new_acc(op)?; // an accumulator this server cannot run yet → defer
            }
            let window = match windows[index].as_ref() {
                Some(Ok(parsed)) => Some(parsed),
                Some(Err(refusal)) => return Err(refusal.clone()),
                None => window,
            };
            compiled.push(OutField {
                field,
                op,
                arg,
                window,
                scaler: None,
            });
        }

        // Range-based bounds need one ascending sortBy field, and mongod says so
        // before it reads a document: both refusals fire on an empty collection
        // (measured 8.2.11, 2026-11-06).
        if compiled
            .iter()
            .any(|c| c.window.is_some_and(|w| w.contains_key("range")))
        {
            match sort_by {
                None => return Err(Fallback::Defer),
                Some(sb) if sb.len() != 1 => {
                    return Err(Fallback::mongo(
                        5339902,
                        "Range-based bounds require sortBy a single field",
                    )
                    .bare())
                }
                Some(sb) => {
                    let (_, dir) = sb.iter().next().unwrap();
                    if !matches!(dir, Bson::Int32(1) | Bson::Int64(1)) {
                        return Err(Fallback::mongo(
                            8947401,
                            "Range-based bounds require an ascending sortBy",
                        )
                        .bare());
                    }
                }
            }
        }

        let needs_rank = compiled.iter().any(|c| RANK_FUNCS.contains(&c.op));
        let reads_key = output.values().any(|f| {
            f.as_document()
                .is_some_and(|f| f.iter().any(|(k, v)| k != "window" && reads_key_field(v)))
        });
        let needs_range = compiled.iter().any(|c| {
            c.window.is_some_and(|w| w.contains_key("range"))
                || matches!(c.op, "$linearFill" | "$derivative" | "$integral")
        });
        Ok(Window {
            spec,
            partition_by,
            sort_by,
            fields: compiled,
            presorted,
            needs_rank,
            needs_range,
            reads_key,
        })
    }

    /// The sort key `d` came with.
    ///
    /// `$_internalSetWindowFields` ranks by the sort key a `$sort` in front
    /// attached (`ExpressionInternalRawSortKey`), not by its `sortBy`: with no
    /// `$sort` in reach the key is empty and every document ties (mongod
    /// 8.2.1 and 8.2.11, 2026-11-10, RM-410). The key is taken off each
    /// document while the stage runs, so the partition cache does not count
    /// it as a field, and put back on as it leaves for the stages after.
    ///
    /// A `$setWindowFields` passes on the key it was handed, or (sorting)
    /// the key of the `$sort` it runs behind, which the command layer writes
    /// in front (RM-520). It ranks by its own `sortBy`, so the key is only
    /// carried: off each document while the stage runs, where `$$ROOT` and
    /// the partition cache would see it as a field, and back on as it leaves.
    fn take_key(&self, d: &mut Document) -> Option<Bson> {
        if self.reads_key {
            d.get(SORT_KEY_FIELD).cloned()
        } else {
            d.remove(SORT_KEY_FIELD)
        }
    }

    /// `doc`'s partition: the key, and the bytes the documents of one
    /// partition share.
    fn partition_of(&self, doc: &Document, vars: &Vars) -> R<(Bson, Vec<u8>)> {
        let key = match self.partition_by {
            Some(by) => expressions::evaluate(doc, by, vars)?,
            None => Bson::Null,
        };
        if matches!(key, Bson::Array(_)) {
            return Err(Fallback::mongo(
                14,
                "An expression used to partition cannot evaluate to value of type array",
            )
            .exec());
        }
        let mut wrap = Document::new();
        wrap.insert("k", crate::collation::fold_active(key.clone()));
        let bytes = crate::bsondoc::to_vec(&wrap).map_err(|_| Fallback::Defer)?;
        Ok((key, bytes))
    }

    /// How the partition cache counts its documents. `cached`: what of each
    /// it holds ([`cache_fields`]); `metadata`: the sort keys they came with,
    /// for a stage that ranks by them.
    fn sizer<'s>(
        &'s self,
        sizes: Option<Cached<'s>>,
        metadata: Option<&'s [Option<Bson>]>,
        cached: Option<&'s std::collections::BTreeSet<String>>,
        vars: &'s Vars,
    ) -> CacheSize<'s> {
        match (self.sort_by, metadata) {
            _ if sizes.is_some() => {
                let (sizes, keys) = sizes.unwrap_or_default();
                CacheSize::Sized(sizes, keys.or(metadata))
            }
            (_, Some(m)) if self.needs_rank => CacheSize::Metadata(m),
            (Some(sort_by), _) if self.needs_rank => CacheSize::SortKey {
                partition_by: self.partition_by,
                sort_by,
                vars,
            },
            _ => CacheSize::Fields(cached),
        }
    }

    /// The field of a `sortBy` of one.
    fn sort_field(&self) -> Option<&'a str> {
        self.sort_by
            .filter(|sb| sb.len() == 1)
            .and_then(|sb| sb.keys().next())
            .map(String::as_str)
    }
}

/// A partition of a stage on its way out: what each output was worked out
/// from beforehand, and what its state is now.
struct Answers {
    /// The places of the partition's documents, in the order they go out.
    slots: Vec<usize>,
    ranks: Option<Ranks>,
    range_vals: Option<Axes>,
    range_dates: Option<Axes>,
    /// Per output field: `$expMovingAvg` / `$locf` / `$linearFill`'s values.
    prefixes: Vec<Option<Vec<Bson>>>,
    /// Those of a function with a removable state.
    removable: Vec<Option<Vec<Bson>>>,
    /// The last window each accumulator output was computed over, and its
    /// value: a window that does not move (the whole partition, say) is
    /// computed once, not once per document.
    last_window: Vec<Option<(i64, i64, Bson)>>,
    /// The accumulator over that window, when all the window will ever do is
    /// take more documents in.
    growing: Vec<Option<(i64, i64, group::Acc)>>,
    filled: Vec<Option<Vec<bool>>>,
    scalers: Vec<ScalerState>,
    /// How many have gone out.
    at: usize,
}

impl Answers {
    /// The partition at `slots` of `docs`, taken through the partition cache.
    /// `metadata`: the sort keys its documents came with, for a stage that
    /// ranks by them.
    #[allow(clippy::too_many_arguments)]
    fn begin(
        window: &Window,
        slots: Vec<usize>,
        docs: Docs,
        metadata: Option<&[Option<Bson>]>,
        sizer: &CacheSize,
        token: PartitionToken,
        vars: &Vars,
        spill: &mut CacheSpill,
        stats: &mut WindowMemory,
    ) -> R<Answers> {
        let (compiled, sort_by) = (&window.fields, window.sort_by);
        let ranks = if window.needs_rank {
            let keys = match metadata {
                Some(m) => RankKeys::Metadata(m),
                None => RankKeys::SortBy(sort_by),
            };
            Some(compute_ranks(&slots, docs, &keys)?)
        } else {
            None
        };
        // Range windows resolve bounds against the single ascending numeric
        // sortBy value; `None` (multi-field / descending / non-numeric) makes a
        // range window defer.
        let range_vals = if window.needs_range {
            range_values(&slots, docs, sort_by)?.map(Axes::new)
        } else {
            None
        };
        // Epoch-millis of a date sortBy — the x-axis for a time-`unit` range
        // window (mutually exclusive with the numeric `range_vals`).
        let range_dates = if window.needs_range {
            range_dates(&slots, docs, sort_by)?.map(Axes::new)
        } else {
            None
        };
        // The first of the partition's sortBy values that is not one a range
        // window can measure from.
        let stray = |fits: &dyn Fn(&Bson) -> bool| -> R<Option<Bson>> {
            let Some(field) = window.sort_field() else {
                return Ok(None);
            };
            for &i in &slots {
                let v = field_value(&*docs.at(i)?, field);
                if !fits(&v) {
                    return Ok(Some(v));
                }
            }
            Ok(None)
        };
        // A plain (unitless) range window reads its bounds off the sortBy
        // value, and mongod refuses a non-numeric one per partition, naming
        // the type it found: `Invalid range: Expected the sortBy field to be a
        // number, but it was null` under the executor wrapper (measured 8.2.11,
        // 2026-11-06 -- an empty collection answers nothing at all, so this is
        // execution-time, not parse-time).
        if range_vals.is_none()
            && range_dates.is_none()
            && compiled.iter().any(|c| {
                c.window
                    .is_some_and(|w| w.contains_key("range") && !w.contains_key("unit"))
            })
        {
            if let Some(bad) = stray(&|v| as_number(v).is_some())? {
                return Err(Fallback::mongo(
                    5429414,
                    format!(
                        "Invalid range: Expected the sortBy field to be a number, but it \
                         was {}",
                        crate::query::bson_type_name(&bad)
                    ),
                )
                .exec());
            }
        }
        // A window with a time `unit` offsets a DATE: any other sortBy value
        // is refused, naming its type (measured 8.2.11, 2026-12-15).
        if range_dates.is_none()
            && compiled.iter().any(|c| {
                c.window
                    .is_some_and(|w| w.contains_key("range") && w.contains_key("unit"))
            })
        {
            if let Some(bad) = stray(&|v| matches!(v, Bson::DateTime(_)))? {
                return Err(Fallback::mongo(
                    5429513,
                    format!(
                        "Invalid range: Expected the sortBy field to be a Date, but it was {}",
                        crate::query::bson_type_name(&bad)
                    ),
                )
                .exec());
            }
        }
        // mongod's partition cache over this partition: held to its budget,
        // spilled or refused (RM-211).
        let sort_field = window.sort_field();
        let (vals, dates) = (
            range_vals.as_ref().map(Axes::axis),
            range_dates.as_ref().map(Axes::axis),
        );
        run_cache(
            compiled,
            &slots,
            docs,
            sort_field,
            sizer,
            ranks.as_ref(),
            token,
            vals,
            dates,
            vars,
            spill,
            stats,
        )?;
        // $expMovingAvg / $locf / $linearFill each produce a per-slot vector —
        // precompute once per partition per output field (parallel to `compiled`).
        let mut prefixes: Vec<Option<Vec<Bson>>> = Vec::with_capacity(compiled.len());
        for c in compiled {
            prefixes.push(if PREFIX_OPS.contains(&c.op) {
                Some(window_vector(c.op, &slots, docs, c.arg, sort_field, vars)?)
            } else {
                None
            });
        }
        // `$sum` / `$avg` / `$stdDevPop` / `$stdDevSamp` over a window that
        // drops documents run mongod's removable state along the partition; a
        // whole-partition or `unbounded`-lower window takes the accumulator
        // path below, as on mongod.
        let mut removable: Vec<Option<Vec<Bson>>> = Vec::with_capacity(compiled.len());
        for c in compiled {
            removable.push(
                if COVARIANCE_OPS.contains(&c.op)
                    || c.op == "$integral"
                    || (REMOVABLE_OPS.contains(&c.op) && window_removes(c.window))
                {
                    Some(removable_window(
                        c, &slots, docs, vals, dates, sort_field, vars,
                    )?)
                } else {
                    None
                },
            );
        }
        let filled = compiled
            .iter()
            .map(|c| filled_slots(c, &slots, docs, vars))
            .collect::<R<_>>()?;
        Ok(Answers {
            slots,
            ranks,
            range_vals,
            range_dates,
            prefixes,
            removable,
            last_window: vec![None; compiled.len()],
            growing: compiled.iter().map(|_| None).collect(),
            filled,
            scalers: compiled.iter().map(|_| ScalerState::default()).collect(),
            at: 0,
        })
    }

    /// The documents of `c`'s window for the one at `pos`.
    fn bounds(&self, c: &OutField, pos: usize) -> R<(i64, i64)> {
        let n = self.slots.len();
        match c.window {
            Some(w) if w.contains_key("range") => range_window_bounds(
                pos,
                n,
                w,
                self.range_vals.as_ref().map(Axes::axis),
                self.range_dates.as_ref().map(Axes::axis),
            ),
            w => window_bounds(pos, n, w),
        }
    }

    /// How many of the partition's documents, and the first after it, the
    /// iterator has read once it has answered the next.
    ///
    /// mongod's iterator reads what each function's window asks for, the next
    /// partition's first document when one runs off the end, and, as it
    /// advances past the document it answered, the next one (measured 8.2.11,
    /// 2026-11-10: a running total read 33 for a batch of 32, a `[-1, 2]`
    /// window 33 for 31, a partition's total its partition and one more).
    fn asked(&self, window: &Window) -> R<usize> {
        let n = self.slots.len();
        let mut asked = self.at as i64 + 1;
        for (c, filled) in window.fields.iter().zip(&self.filled) {
            let (_, hi) = reach(
                c,
                self.at,
                n,
                self.range_vals.as_ref().map(Axes::axis),
                self.range_dates.as_ref().map(Axes::axis),
                filled.as_deref(),
            )?;
            asked = asked.max(hi);
        }
        Ok(usize::try_from(asked).unwrap_or(0).min(n) + 1)
    }

    /// The next document, its outputs set; `None` once the last has gone.
    /// `keys`: the sort keys the documents carry.
    fn next(
        &mut self,
        window: &Window,
        docs: Docs,
        keys: Option<&[Option<Bson>]>,
        vars: &Vars,
    ) -> R<Option<Document>> {
        let (pos, n) = (self.at, self.slots.len());
        let Some(&orig_i) = self.slots.get(pos) else {
            return Ok(None);
        };
        self.at += 1;
        let mut out_doc = docs.at(orig_i)?.clone();
        for (ci, c) in window.fields.iter().enumerate() {
            let value = if RANK_FUNCS.contains(&c.op) {
                let r = self.ranks.as_ref().ok_or(Fallback::Defer)?;
                Bson::Int32(match c.op {
                    "$documentNumber" => r.doc_number[pos],
                    "$rank" => r.rank[pos],
                    _ => r.dense[pos], // "$denseRank"
                })
            } else if let Some(v) = &mut self.prefixes[ci] {
                std::mem::replace(&mut v[pos], Bson::Null)
            } else if let Some(v) = &mut self.removable[ci] {
                std::mem::replace(&mut v[pos], Bson::Null)
            } else if c.op == MIN_MAX_SCALER {
                let range = c.window.is_some_and(|w| w.contains_key("range"));
                let bounds = self.bounds(c, pos)?;
                self.scalers[ci].answer(c, pos, bounds, &self.slots, docs, range, vars)?
            } else if c.op == "$shift" {
                shift_value(
                    c.arg.as_document().ok_or(Fallback::Defer)?,
                    pos,
                    &self.slots,
                    docs,
                    vars,
                )?
            } else if c.op == "$derivative" {
                let (low, high) = self.bounds(c, pos)?;
                derivative_value(
                    c.arg.as_document().ok_or(Fallback::Defer)?,
                    low,
                    high,
                    &self.slots,
                    docs,
                    window.sort_field().ok_or(Fallback::Defer)?,
                    vars,
                )?
            } else {
                let (low, high) = self.bounds(c, pos)?;
                match &self.last_window[ci] {
                    Some((l, h, v)) if *l == low && *h == high => v.clone(),
                    _ => {
                        self.last_window[ci] = None;
                        let (mut acc, from) = match self.growing[ci].take() {
                            Some((l, h, acc)) if l == low && h <= high => (acc, h + 1),
                            _ => {
                                let mut acc = group::new_acc(c.op)?;
                                group::keep_values(&mut acc);
                                (acc, low)
                            }
                        };
                        if high >= low {
                            for &s in &self.slots[from as usize..=high as usize] {
                                group::apply_acc(&mut acc, c.arg, &*docs.at(s)?, vars)?;
                            }
                        }
                        let grows = !window_removes(c.window) && high >= low && high + 1 < n as i64;
                        let v = if grows {
                            let v = group::finalize_window_value(acc.clone())?;
                            self.growing[ci] = Some((low, high, acc));
                            v
                        } else {
                            group::finalize_window_value(acc)?
                        };
                        // A window that moves on with each document is not
                        // asked for again.
                        if pos + 1 < n && self.bounds(c, pos + 1).ok() == Some((low, high)) {
                            self.last_window[ci] = Some((low, high, v.clone()));
                        }
                        v
                    }
                }
            };
            paths::set_path(&mut out_doc, c.field, value).map_err(|_| Fallback::Defer)?;
        }
        // A document with no sort key at all has nothing to rank by: mongod
        // refuses as the rank reads it, `$documentNumber` too, so the documents
        // before it are emitted first (8.2.11, 2026-11-13, RM-522).
        if window.presorted && window.needs_rank && docs.at(orig_i)?.contains_key(NO_SORT_KEY_FIELD)
        {
            return Err(Fallback::mongo(
                9973200,
                "Attempt to get sort key which has not been populated",
            )
            .exec());
        }
        if let Some(Some(key)) = keys.map(|m| &m[orig_i]) {
            out_doc.insert(SORT_KEY_FIELD, key.clone());
        }
        Ok(Some(out_doc))
    }
}

/// `sizes`: when given, each of `docs`' size as mongod's partition cache
/// counts it (`Document::getApproximateSize` of its storage, RM-408).
#[allow(clippy::too_many_arguments)]
fn window_fields_each(
    spec: &Bson,
    docs: Vec<Document>,
    vars: &Vars,
    downstream: Option<&std::collections::BTreeSet<String>>,
    sizes: Option<Cached<'_>>,
    presorted: bool,
    mut reads: Option<&mut Vec<usize>>,
    sink: &mut dyn FnMut(Document) -> R<()>,
) -> R<()> {
    let windows = parsed_windows(spec, vars);
    let window = Window::parse(spec, &windows, presorted, vars)?;
    let mut docs = docs;
    let metadata: Option<Vec<Option<Bson>>> =
        presorted.then(|| docs.iter_mut().map(|d| window.take_key(d)).collect());
    let carried: Option<Vec<Option<Bson>>> = (!presorted
        && docs.iter().any(|d| d.contains_key(SORT_KEY_FIELD)))
    .then(|| docs.iter_mut().map(|d| window.take_key(d)).collect());

    // Partition; each partition holds the *original* indices of its members
    // (in input order), and the key it was found under.
    let mut partitions: Vec<Vec<usize>> = Vec::new();
    let mut keys: Vec<Bson> = Vec::new();
    let mut key_index: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut last_key: Option<(Bson, Vec<u8>)> = None;
    for (i, doc) in docs.iter().enumerate() {
        let (key_val, key) = window.partition_of(doc, vars)?;
        if presorted {
            // A partition ends where the key changes.
            let of = (key_val, key);
            if !last_key.is_some_and(|last| same_partition(&last, &of)) {
                partitions.push(Vec::new());
                keys.push(of.0.clone());
            }
            last_key = Some(of);
            partitions.last_mut().expect("pushed above").push(i);
            continue;
        }
        let idx = *key_index.entry(key).or_insert_with(|| {
            partitions.push(Vec::new());
            keys.push(key_val);
            partitions.len() - 1
        });
        partitions[idx].push(i);
    }
    // mongod sorts by the partition key first (`$setWindowFields` is a
    // `$sort` on the key and `sortBy`), so the partitions come out in key
    // order -- under the collation, null and missing as one -- and stay in
    // the order they were found when keys compare equal. Measured 8.2.11,
    // 2026-10-16, on five specs with and without a collation. (An earlier
    // note here recorded first-seen order; it was not re-measured then.)
    if !presorted && keys.iter().all(order::is_comparable) {
        let mut by_key: Vec<usize> = (0..partitions.len()).collect();
        by_key.sort_by(|&a, &b| order::cmp(&keys[a], &keys[b]));
        let mut taken: Vec<Option<Vec<usize>>> = partitions.into_iter().map(Some).collect();
        // Keys that compare equal are one partition's: `1` and `1.0`, two
        // NaNs, `{a: 1}` and `{a: 1.0}` (measured 8.2.11, 2026-12-29).
        partitions = by_key
            .chunk_by(|&a, &b| order::cmp(&keys[a], &keys[b]) == Ordering::Equal)
            .map(|of| {
                let mut members: Vec<usize> = of
                    .iter()
                    .flat_map(|&i| taken[i].take().unwrap_or_default())
                    .collect();
                members.sort_unstable();
                members
            })
            .collect();
    }

    // What of each document the partition cache holds.
    let cached = cache_fields(window.spec, &window.fields, downstream);
    let sizer = window.sizer(sizes, metadata.as_deref(), cached.as_ref(), vars);
    let mut spill = CacheSpill::default();
    spill.fields = cached.clone();
    let docs = Docs::Held(&docs);

    // mongod emits PARTITION BY PARTITION, in partition-key order (above),
    // and within each partition in `sortBy` order -- not the input order.
    // Wrong order is wrong RESULTS as soon as a `$limit` follows, so this is
    // not cosmetic. `sorted_slots` yields exactly that sequence.
    let ordered = partitions
        .iter()
        .map(|part| sorted_slots(part, docs, window.sort_by.filter(|_| !presorted)))
        .collect::<R<Vec<_>>>()?;
    let mut stats = WindowMemory::of(&window);
    // The documents of the partitions before this one, and the most the
    // partition iterator has read so far (RM-326).
    let (mut base, mut read) = (0usize, 0usize);
    for (pi, slots) in ordered.iter().enumerate() {
        let token = match window.partition_by {
            Some(by) => {
                let key = |slots: &[usize]| -> R<usize> {
                    let first = docs.at(slots[0])?;
                    Ok(crate::memlimit::classic_size(&partition_key(
                        &first, by, vars,
                    )))
                };
                PartitionToken {
                    key: match slots.is_empty() {
                        true => 0,
                        false => key(slots)?,
                    },
                    next: match ordered.get(pi + 1).filter(|next| !next.is_empty()) {
                        Some(next) => Some((sizer.of(docs, next[0])?, key(next)?)),
                        None => None,
                    },
                }
            }
            None => PartitionToken::default(),
        };
        let mut answers = Answers::begin(
            &window,
            slots.clone(),
            docs,
            metadata.as_deref(),
            &sizer,
            token,
            vars,
            &mut spill,
            &mut stats,
        )?;
        let keys = metadata.as_deref().or(carried.as_deref());
        for _ in slots {
            if let Some(reads) = reads.as_deref_mut() {
                read = read.max(base + answers.asked(&window)?);
                reads.push(read);
            }
            if let Some(d) = answers.next(&window, docs, keys, vars)? {
                sink(d)?;
            }
        }
        base += slots.len();
    }
    stats.record(&window, &mut spill)?;
    spill.finish()
}

/// `$setWindowFields` over documents pulled one at a time in the order of
/// its partitions and `sortBy`: one partition is taken in at a time, on
/// pages past what a stage may hold ([`crate::pages`]).
pub struct Windowed {
    spec: Bson,
    presorted: bool,
    /// The top-level fields the stages after it read.
    downstream: Option<std::collections::BTreeSet<String>>,
    /// The partition going out.
    out: Option<Partition>,
    /// The first document after it, and its size where the caller counted it.
    ahead: Option<(Document, Option<usize>)>,
    begun: bool,
    spill: Option<CacheSpill>,
    stats: Option<WindowMemory>,
}

struct Partition {
    docs: crate::pages::Pages,
    metadata: Option<Vec<Option<Bson>>>,
    carried: Option<Vec<Option<Bson>>>,
    answers: Answers,
}

/// The documents a [`Windowed`] takes, each with its size in the partition
/// cache where a stage before the window changed its storage.
pub type WindowSource<'a> = &'a mut dyn FnMut() -> R<Option<(Document, Option<usize>)>>;

impl Windowed {
    /// The stage by `spec`; `presorted`: a `$_internalSetWindowFields`.
    pub fn new(
        spec: &Bson,
        presorted: bool,
        downstream: Option<std::collections::BTreeSet<String>>,
    ) -> Windowed {
        Windowed {
            spec: spec.clone(),
            presorted,
            downstream,
            out: None,
            ahead: None,
            begun: false,
            spill: Some(CacheSpill::default()),
            stats: None,
        }
    }

    /// The next documents, coming to about `bytes`; none once it has given
    /// its last.
    pub fn next(&mut self, source: WindowSource, vars: &Vars, bytes: usize) -> R<Vec<Document>> {
        let spec = std::mem::replace(&mut self.spec, Bson::Null);
        let done = self.of(&spec, source, vars, bytes);
        self.spec = spec;
        done
    }

    fn of(
        &mut self,
        spec: &Bson,
        source: WindowSource,
        vars: &Vars,
        bytes: usize,
    ) -> R<Vec<Document>> {
        let windows = parsed_windows(spec, vars);
        let window = Window::parse(spec, &windows, self.presorted, vars)?;
        if !self.begun {
            self.begun = true;
            self.ahead = source()?;
            self.stats = Some(WindowMemory::of(&window));
        }
        let (mut docs, mut made) = (Vec::new(), 0);
        while made < bytes {
            if self.out.is_none() {
                self.out = self.partition(&window, source, vars)?;
            }
            let Some(p) = &mut self.out else {
                if let Some(mut spill) = self.spill.take() {
                    if let Some(stats) = self.stats.take() {
                        stats.record(&window, &mut spill)?;
                    }
                    spill.finish()?;
                }
                break;
            };
            let keys = p.metadata.as_deref().or(p.carried.as_deref());
            match p.answers.next(&window, Docs::Paged(&p.docs), keys, vars)? {
                Some(d) => {
                    made += crate::memlimit::bson_len(&d);
                    docs.push(d);
                }
                None => self.out = None,
            }
        }
        Ok(docs)
    }

    /// Take in the partition [`Self::ahead`] begins.
    fn partition(
        &mut self,
        window: &Window,
        source: WindowSource,
        vars: &Vars,
    ) -> R<Option<Partition>> {
        let Some((mut doc, mut size)) = self.ahead.take() else {
            return Ok(None);
        };
        let (Some(spill), Some(stats)) = (&mut self.spill, &mut self.stats) else {
            return Ok(None);
        };
        let of = window.partition_of(&doc, vars)?;
        let mut docs = crate::pages::Pages::default();
        let (mut metadata, mut carried) = (window.presorted.then(Vec::new), None);
        let mut sizes = size.is_some().then(Vec::new);
        loop {
            let held = window.presorted || doc.contains_key(SORT_KEY_FIELD);
            let key = held.then(|| window.take_key(&mut doc)).flatten();
            match &mut metadata {
                Some(keys) => keys.push(key),
                None if held => carried.get_or_insert_with(Vec::new).push(key),
                None => {}
            }
            docs.push(&doc)?;
            if let Some(sizes) = &mut sizes {
                sizes.push(size.unwrap_or_default());
            }
            let Some((next, next_size)) = source()? else {
                break;
            };
            let next_of = window.partition_of(&next, vars)?;
            if !same_partition(&next_of, &of) {
                self.ahead = Some((next, next_size));
                break;
            }
            (doc, size) = (next, next_size);
        }
        let cached = cache_fields(window.spec, &window.fields, self.downstream.as_ref());
        spill.fields = cached.clone();
        let sizer = window.sizer(
            sizes.as_deref().map(|s| (s, None)),
            metadata.as_deref(),
            cached.as_ref(),
            vars,
        );
        let token = match window.partition_by {
            Some(by) => {
                let key = |d: &Document| crate::memlimit::classic_size(&partition_key(d, by, vars));
                let next = match &self.ahead {
                    Some((d, size)) => {
                        let mut d = d.clone();
                        let of = [window.take_key(&mut d)];
                        let of_key = window.presorted.then_some(&of[..]);
                        let size = match size {
                            Some(size) => *size,
                            None => window
                                .sizer(None, of_key, cached.as_ref(), vars)
                                .of(Docs::Held(std::slice::from_ref(&d)), 0)?,
                        };
                        Some((size, key(&d)))
                    }
                    None => None,
                };
                PartitionToken {
                    key: key(&*Docs::Paged(&docs).at(0)?),
                    next,
                }
            }
            None => PartitionToken::default(),
        };
        let answers = Answers::begin(
            window,
            (0..docs.len()).collect(),
            Docs::Paged(&docs),
            metadata.as_deref(),
            &sizer,
            token,
            vars,
            spill,
            stats,
        )?;
        Ok(Some(Partition {
            docs,
            metadata,
            carried,
            answers,
        }))
    }
}

/// The most a stage's functions, and the stage as a whole, held at once
/// (`maxFunctionMemoryUsageBytes`, `maxTotalMemoryUsageBytes`; RM-328).
struct WindowMemory {
    functions: Vec<usize>,
    total: usize,
}

impl WindowMemory {
    fn of(window: &Window) -> WindowMemory {
        WindowMemory {
            functions: vec![0; window.fields.len()],
            total: 0,
        }
    }

    /// Report the stage's run, at its end.
    fn record(self, window: &Window, spill: &mut CacheSpill) -> R<()> {
        // mongod measures the spill table once more as the stage ends
        // (`SpillableDeque::finalize`), by when the engine may have written out
        // pages it held at the last spill, and reports the larger size (RM-611).
        spill.measure_final()?;
        let wide = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
        crate::memlimit::record_window(|| crate::memlimit::WindowStats {
            max_function_memory: window
                .fields
                .iter()
                .zip(&self.functions)
                .map(|(c, m)| (c.field.to_string(), wide(*m)))
                .collect(),
            max_total_memory: wide(self.total),
            spills: spill.spills,
            spilled_records: spill.records,
            spilled_bytes: spill.bytes,
            spilled_data_storage_size: spill.stored,
        });
        Ok(())
    }
}

/// A partition's sortBy values, and whether they never go down, as a sort
/// leaves them.
struct Axes(Vec<f64>, bool);

impl Axes {
    fn new(values: Vec<f64>) -> Axes {
        let rising = values.windows(2).all(|w| w[0] <= w[1]) && !values.iter().any(|v| v.is_nan());
        Axes(values, rising)
    }

    fn axis(&self) -> Axis<'_> {
        Axis {
            values: &self.0,
            rising: self.1,
        }
    }
}

/// The values of [`Axes`].
#[derive(Clone, Copy)]
struct Axis<'a> {
    values: &'a [f64],
    rising: bool,
}

/// The top-level fields of each document the partition cache keeps (`None`:
/// whole documents): what this stage reads, and what the stages after it do.
fn cache_fields(
    spec: &Document,
    compiled: &[OutField],
    downstream: Option<&std::collections::BTreeSet<String>>,
) -> Option<std::collections::BTreeSet<String>> {
    let mut fields = downstream?.clone();
    if let Some(by) = spec.get("partitionBy") {
        if !group::collect_fields(by, &mut fields) {
            return None;
        }
    }
    if let Some(Bson::Document(sb)) = spec.get("sortBy") {
        for k in sb.keys() {
            fields.insert(k.split('.').next().unwrap_or(k).to_string());
        }
    }
    for c in compiled {
        if !group::collect_fields(c.arg, &mut fields) {
            return None;
        }
    }
    Some(fields)
}

/// The documents mongod's partition iterator needs for `c` to answer `pos`
/// (of `n`): the first it must still hold, and the last index it asks for --
/// past `n - 1` when the window runs off the partition's end, which makes
/// the iterator read the next partition's first document to find that end.
/// Measured on mongod 8.2.11 (2026-10-26, `maxTotalMemoryUsageBytes` and
/// the budget bisected over a hundred documents): a window that drops
/// documents needs the one answered and those its upper end reaches
/// (`[-5, 5]`: six); `$first` / `$last` and a `range` window hold their
/// whole window and the document leaving it, and a `range` window reads
/// one past its end; a window with no upper end reads the partition and
/// past it; `$shift` back holds the document leaving its endpoint, as
/// `$first` does. A rank function's window is
/// `["unbounded", "current"]`: it reads only the document it answers
/// (`ExpressionFromRankAccumulator`; 8.2.1 and 8.2.12, RM-327).
fn reach(
    c: &OutField,
    pos: usize,
    n: usize,
    range_vals: Option<Axis>,
    range_dates: Option<Axis>,
    filled: Option<&[bool]>,
) -> R<(usize, i64)> {
    let last = (n - 1) as i64;
    let p = pos as i64;
    let clamp = |i: i64| i.clamp(0, last) as usize;
    if RANK_FUNCS.contains(&c.op) || matches!(c.op, "$expMovingAvg" | "$locf") {
        return Ok((pos, p));
    }
    // `$linearFill` expires by hand (`kManual`): a document with a value
    // lets go of those before it, so the one it needs most is the last with
    // a value; a document with none reads ahead to the next with one, or
    // past the partition's end, but only once some document before it had
    // one to fill from (`WindowFunctionExecLinearFill::getNext`, r8.2.11;
    // RM-10051: twelve documents with values hold three).
    if c.op == "$linearFill" {
        let Some(filled) = filled else {
            return Ok((pos, last));
        };
        let from = filled[..pos].iter().rposition(|f| *f).unwrap_or(0);
        if filled[pos] || !filled[..pos].contains(&true) {
            return Ok((from, p));
        }
        let next = filled[pos + 1..].iter().position(|f| *f);
        return Ok((from, next.map_or(last + 1, |k| p + 1 + k as i64)));
    }
    if c.op == "$shift" {
        let by = c
            .arg
            .as_document()
            .and_then(|d| d.get("by"))
            .and_then(|b| match b {
                Bson::Int32(i) => Some(i64::from(*i)),
                Bson::Int64(i) => Some(*i),
                _ => None,
            })
            .unwrap_or(0);
        // `$shift` reads its endpoint (`[by, by]`); back, it holds the
        // document leaving it too, as `$first` does (`kEndpoints` expires
        // what lies left of the endpoint it found the time before).
        return Ok(if by > 0 {
            (pos, p + by)
        } else {
            (clamp(p + by - 1), p)
        });
    }
    let Some(w) = c.window else {
        return Ok((pos, last + 1));
    };
    let range = w.contains_key("range");
    let (lo, hi) = if range {
        range_window_bounds(pos, n, w, range_vals, range_dates)?
    } else {
        window_bounds(pos, n, Some(w))?
    };
    let upper = w
        .get("documents")
        .or_else(|| w.get("range"))
        .and_then(Bson::as_array)
        .and_then(|b| b.get(1));
    let current = matches!(upper, Some(Bson::String(s)) if s == "current");
    let hi = match upper {
        Some(Bson::String(s)) if s == "unbounded" => last + 1,
        // `"current"` is the document answered: a `range` window looks no
        // further for its end (`getEndpointsRangeBased`; RM-404).
        _ if current => p,
        _ if range => hi + 1,
        // A document window asks for its upper bound, which `window_bounds`
        // clamps to the partition.
        Some(Bson::Int32(k)) => p + i64::from(*k),
        Some(Bson::Int64(k)) => p + k,
        _ => hi,
    };
    // A window with no lower end runs an accumulator that never lets a value
    // go (`WindowFunctionExecNonRemovable[Range]`; `$first`, `$last` and
    // `$derivative` run their own executors), so it holds only what it has
    // still to read. A `documents` one reads its upper end and lets go of
    // what lies left of it (`kDefaultSequential`): `[-4]` keeps the four
    // documents behind the one answered. A `range` one lets go of what lies
    // left of the right endpoint it found answering the document before
    // (`kRightEndpoint`), nothing while its window is empty (macOS 8.2.1
    // and Linux 8.2.12, RM-404: `["unbounded", 4]` over values two apart
    // holds four documents, `["unbounded", -9]` seven).
    if !window_removes(Some(w)) && !matches!(c.op, "$first" | "$last" | "$derivative") {
        let keep = if range {
            match pos.checked_sub(1) {
                Some(before) if current => before,
                Some(before) => {
                    let (lo, hi) = range_window_bounds(before, n, w, range_vals, range_dates)?;
                    if hi >= lo {
                        clamp(hi).min(pos)
                    } else {
                        0
                    }
                }
                None => 0,
            }
        } else {
            match upper {
                Some(Bson::Int32(k)) if *k < 0 => clamp(p + i64::from(*k)),
                Some(Bson::Int64(k)) if *k < 0 => clamp(p + k),
                _ => pos,
            }
        };
        return Ok((keep, hi.max(p)));
    }
    // `$derivative`, `$first` and `$last` read their window's endpoints
    // through a `kEndpoints` accessor, which lets go only of what lies left
    // of the endpoint it found the time before -- with no lower end,
    // nothing (measured 8.2.11, RM-618: ten documents hold ten, `[-3, 3]`
    // eight, `[0, 0]` three; RM-10051: a `$first` up to the current
    // document of twelve holds all twelve).
    if range || matches!(c.op, "$derivative" | "$first" | "$last") {
        return Ok((clamp((lo - 1).min(p)), hi.max(p)));
    }
    // A window that drops documents reads its upper end and expires what
    // lies left of it, so one that ends behind the document answered keeps
    // the document it read last until the next advance has read another
    // (RM-10051, 8.2.11 Linux and Windows: a `[-3, -1]` window over twelve
    // documents holds three at once, `[-1, 1]` two).
    let behind = match upper {
        Some(Bson::Int32(k)) if *k < 0 => clamp(p + i64::from(*k)),
        Some(Bson::Int64(k)) if *k < 0 => clamp(p + k),
        _ => pos,
    };
    Ok((behind, hi.max(p)))
}

/// For a `$linearFill`, whether each document has a value to fill from:
/// one that is not nullish.
fn filled_slots(c: &OutField, slots: &[usize], docs: Docs, vars: &Vars) -> R<Option<Vec<bool>>> {
    (c.op == "$linearFill")
        .then(|| {
            slots
                .iter()
                .map(|&i| {
                    Ok(!matches!(
                        expressions::evaluate(&*docs.at(i)?, c.arg, vars),
                        Ok(Bson::Null | Bson::Undefined) | Err(_)
                    ))
                })
                .collect()
        })
        .transpose()
}

/// What one window function holds while `pos` is answered, as mongod's
/// tracker counts it (measured 8.2.11, `maxFunctionMemoryUsageBytes`): a
/// window that drops documents runs a removable function of a fixed size;
/// one that only grows runs the `$group` accumulator over what it has read,
/// counted as `$group` counts it; a rank function holds its accumulator;
/// `$first` / `$last` and the other position functions hold nothing of
/// their own.
enum FunctionMemory {
    Nothing,
    /// `AccumulatorRank` / `AccumulatorDenseRank` /
    /// `AccumulatorDocumentNumber`: `sizeof(*this)`, and for `$rank` and
    /// `$denseRank` the last distinct sort key, beyond the `Value` held
    /// inline (the build's own, `memlimit::LAYOUT`: Linux 8.2.12 376, 368,
    /// 368; macOS arm64 32 less).
    Rank {
        base: usize,
        keeps_key: bool,
    },
    /// A removable function: its own size, and each value in its window --
    /// once for a value a `Value` holds inline, twice for one on the heap,
    /// and `$push` every value twice (Linux x86-64 8.2.11, five ints in a
    /// `[-5, 5]` window: `$sum` 376, `$avg` 384, `$push` 320, `$stdDevPop`
    /// 552; its own size is the build's, `memlimit::LAYOUT`: macOS arm64
    /// counts 8 more for `$sum` and `$avg`, 16 for `$stdDevPop`, and 32
    /// less for `$push`).
    Removable {
        base: usize,
        sizes: Vec<Option<usize>>,
        /// The window it answered last, as `(from, upto)`; `None` before
        /// its first answer and while its window was empty.
        last: Option<(usize, usize)>,
        /// `$stdDevPop` / `$stdDevSamp`: their own size counts their two
        /// sums only from their second value on.
        std_dev: Option<StdDevCount>,
        /// What the values in that window count.
        values: usize,
        /// `$top` / `$bottom` (N): the items its accumulator keeps, one for
        /// every document in the window, which
        /// `internalQueryTopNAccumulatorBytes` limits.
        items: usize,
    },
    /// A function that only grows: the accumulator `$group` runs, counted
    /// as `$group` counts it, measured when a value is added
    /// (`WindowFunctionExecNonRemovableCommon` sets its tracker after
    /// `updateWindow` only). `held` is that measure.
    Growing {
        acc: group::Acc,
        fed: usize,
        held: usize,
    },
    /// `AccumulatorExpMovingAvg`: its own size alone, whatever it averages
    /// (136, measured macOS 8.2.1 over ints, decimals and missing values;
    /// Linux 8.2.12's least budgets agree; RM-404).
    ExpMovingAvg,
    /// `AccumulatorLocf`: its own size (128), and what the last value it
    /// carries holds beyond its inline `Value` -- nothing for an int, a
    /// string's buffer (measured macOS 8.2.1; Linux 8.2.12's least budgets
    /// agree; RM-404).
    Locf {
        last: Option<usize>,
        fed: usize,
    },
    /// `$integral` or a covariance with no lower end: `AccumulatorIntegral`
    /// / `AccumulatorCovariance` run by the non-removable executor. The
    /// covariance holds its own size; `$integral` adds every point it is
    /// given, as its `WindowFunctionIntegral` never lets one go (its
    /// `isNonremovable` member is never set from the constructor's
    /// argument, r8.2.11). Nothing at all until a value is given: mongod
    /// counts a function whose window has stayed empty as 0 (RM-509,
    /// measured macOS 8.2.11).
    Accumulated {
        base: usize,
        keeps_points: bool,
        fed: usize,
        points: usize,
    },
}

/// What `WindowFunctionStdDev` has been given: it counts its two
/// `AccumulatorSum`s from its second value on (`update` sets its tracker
/// only past the first) and drops them when its window empties (`reset`;
/// r8.2.11, RM-10050: over one document 136, not 472 and the value).
#[derive(Clone, Copy)]
struct StdDevCount {
    count: i64,
    summed: bool,
}

impl StdDevCount {
    /// `WindowFunctionStdDev::update`: a value that is not a finite number
    /// leaves the count as it was.
    fn update(&mut self, v: &Bson, quantity: i64) {
        let finite = match v {
            Bson::Int32(_) | Bson::Int64(_) => true,
            Bson::Double(d) => d.is_finite(),
            Bson::Decimal128(_) => matches!(decimal::from_bson(v), Some(decimal::Dec::Fin { .. })),
            _ => false,
        };
        if !finite {
            return;
        }
        if self.count == 0 {
            self.count = 1;
        } else if self.count + quantity == 0 {
            self.count = 0;
            self.summed = false;
        } else {
            self.count += quantity;
            self.summed = true;
        }
    }
}

/// `sizeof(WindowFunctionState)` ([`crate::memlimit::Layout`]).
const STATE: usize = crate::memlimit::LAYOUT.window_function_state;
/// `sizeof(std::vector<T>)` and of `boost::container::vector`, every build.
const VECTOR: usize = 24;
/// `sizeof(WindowFunctionStdDev)`: the state, two pointers to its sums, a
/// count and a flag (Linux 120, Windows 152; RM-10050).
const STD_DEV_ALONE: usize =
    crate::memlimit::LAYOUT.removable_std_dev - 2 * crate::memlimit::LAYOUT.sum;

/// How many percentiles a `$percentile` asks for.
fn percentiles(arg: &Bson) -> usize {
    arg.as_document()
        .and_then(|d| d.get_array("p").ok())
        .map_or(0, Vec::len)
}

/// What a removable function and its executor count for `v` in its window
/// (RM-10050, r8.2.11): the executor's queue holds every value at its size
/// (`WindowFunctionExecRemovable::addValue`), and the functions that keep
/// values count them again, each as it keeps them -- `$min` / `$max` (and
/// `$minN` / `$maxN`, `$minMaxScaler`) any that is not nullish, `$addToSet`,
/// `$push`, `$firstN` / `$lastN` and `$integral` every one, `$setUnion`
/// each element of its array, `$concatArrays` the array, `$median` /
/// `$percentile` a double for each number. The others keep none; a value
/// they hold on the heap counts twice (Linux x86-64 8.2.11, RM-404), a
/// string not (8.2.11, Linux and Windows, RM-10050).
fn removable_value_size(op: &str, v: &Bson, missing: bool) -> usize {
    let size = crate::memlimit::classic_size(v);
    let nullish = matches!(v, Bson::Null | Bson::Undefined);
    size + match op {
        // `WindowFunctionPush::add` skips a missing value; the queue keeps it.
        "$push" if missing => 0,
        "$addToSet" | "$push" | "$integral" | "$firstN" | "$lastN" => size,
        "$min" | "$max" | "$minN" | "$maxN" | MIN_MAX_SCALER if !nullish => size,
        "$setUnion" => match v {
            Bson::Array(a) => a.iter().map(crate::memlimit::classic_size).sum(),
            _ => 0,
        },
        "$concatArrays" if matches!(v, Bson::Array(_)) => size,
        "$median" | "$percentile" if is_numeric(v) => std::mem::size_of::<f64>(),
        "$covariancePop" | "$covarianceSamp" | "$min" | "$max" | "$minN" | "$maxN"
        | MIN_MAX_SCALER | "$concatArrays" | "$median" | "$percentile" => 0,
        _ if size > 16 && !matches!(v, Bson::String(_)) => size,
        _ => 0,
    }
}

/// `AccumulatorExpMovingAvg`'s size (RM-404).
const EXP_MOVING_AVG: usize = crate::memlimit::LAYOUT.exp_moving_avg;
/// `AccumulatorLocf`'s size, before the value it carries (RM-404).
const LOCF: usize = crate::memlimit::LAYOUT.locf;
/// `sizeof(WindowFunctionCovariance)`: the state, a count and three
/// running sums (two `WindowFunctionAvg`s and a `WindowFunctionSum`)
/// (RM-509: 472, macOS 8.2.11, which r8.2.11's members reproduce; Windows
/// 600, RM-10036).
const REMOVABLE_COVARIANCE: usize = crate::memlimit::LAYOUT.removable_covariance;
/// `sizeof(AccumulatorCovariance)`: the accumulator's 96 bytes around the
/// window function (RM-509: 568, macOS 8.2.11).
const COVARIANCE: usize = crate::memlimit::LAYOUT.covariance;

/// The value a window function is given for the document at `doc`, as
/// mongod's executors build it: `$integral`'s point is `[sortBy value,
/// input]`, the others' their argument evaluated (a covariance's is the
/// `[x, y]` array). An error is sized as `null`: the answer pass reports it.
fn function_input(c: &OutField, doc: &Document, sort_field: Option<&str>, vars: &Vars) -> Bson {
    if c.op == "$integral" {
        let input = c
            .arg
            .as_document()
            .and_then(|d| d.get("input"))
            .map_or(Bson::Null, |e| {
                expressions::evaluate(doc, e, vars).unwrap_or(Bson::Null)
            });
        let x = sort_field.map_or(Bson::Null, |f| field_value(doc, f));
        return Bson::Array(vec![x, input]);
    }
    if matches!(
        c.op,
        MIN_MAX_SCALER | "$firstN" | "$lastN" | "$minN" | "$maxN" | "$median" | "$percentile"
    ) {
        return c
            .arg
            .as_document()
            .and_then(|d| d.get("input"))
            .map_or(Bson::Null, |e| {
                expressions::evaluate(doc, e, vars).unwrap_or(Bson::Null)
            });
    }
    if c.op == "$count" {
        return Bson::Int32(1);
    }
    expressions::evaluate(doc, c.arg, vars).unwrap_or(Bson::Null)
}

impl FunctionMemory {
    fn of(c: &OutField) -> R<FunctionMemory> {
        match c.op {
            "$rank" => {
                return Ok(FunctionMemory::Rank {
                    base: crate::memlimit::LAYOUT.rank,
                    keeps_key: true,
                })
            }
            "$denseRank" => {
                return Ok(FunctionMemory::Rank {
                    base: crate::memlimit::LAYOUT.dense_rank,
                    keeps_key: true,
                })
            }
            "$documentNumber" => {
                return Ok(FunctionMemory::Rank {
                    base: crate::memlimit::LAYOUT.document_number,
                    keeps_key: false,
                })
            }
            _ => {}
        }
        match c.op {
            "$expMovingAvg" => return Ok(FunctionMemory::ExpMovingAvg),
            "$locf" => return Ok(FunctionMemory::Locf { last: None, fed: 0 }),
            _ => {}
        }
        let integral = c.op == "$integral";
        let scaler = c.op == MIN_MAX_SCALER;
        if (integral || scaler || COVARIANCE_OPS.contains(&c.op)) && !window_removes(c.window) {
            return Ok(FunctionMemory::Accumulated {
                base: if integral {
                    crate::memlimit::LAYOUT.integral
                } else if scaler {
                    2 * MIN_AND_MAX
                } else {
                    COVARIANCE
                },
                keeps_points: integral,
                fed: 0,
                points: 0,
            });
        }
        if matches!(c.op, "$first" | "$last")
            || PREFIX_OPS.contains(&c.op)
            || matches!(c.op, "$shift" | "$derivative")
        {
            return Ok(FunctionMemory::Nothing);
        }
        if window_removes(c.window) {
            return Ok(FunctionMemory::Removable {
                base: match c.op {
                    "$integral" => crate::memlimit::LAYOUT.removable_integral,
                    "$covariancePop" | "$covarianceSamp" => REMOVABLE_COVARIANCE,
                    "$avg" => crate::memlimit::LAYOUT.removable_avg,
                    "$push" => crate::memlimit::LAYOUT.removable_push,
                    "$min" | "$max" => crate::memlimit::LAYOUT.removable_min_max,
                    MIN_MAX_SCALER => crate::memlimit::LAYOUT.removable_min_max + MIN_AND_MAX,
                    // A multiset of values, as `$min`'s; `$minN` / `$maxN`
                    // and `n` beside it (RM-10050).
                    "$addToSet" | "$setUnion" => crate::memlimit::LAYOUT.removable_min_max,
                    "$minN" | "$maxN" => crate::memlimit::LAYOUT.removable_min_max + 8,
                    "$firstN" | "$lastN" => STATE + VECTOR + 8,
                    "$concatArrays" => STATE + crate::memlimit::LAYOUT.deque + 8,
                    "$median" => STATE + VECTOR + 8,
                    // And its `ps`, a vector copied to their number.
                    "$percentile" => STATE + 2 * VECTOR + 8 + 8 * percentiles(c.arg),
                    "$top" | "$bottom" | "$topN" | "$bottomN" => {
                        STATE + 2 * crate::memlimit::LAYOUT.top_bottom_n
                    }
                    "$stdDevPop" | "$stdDevSamp" => STD_DEV_ALONE,
                    _ => crate::memlimit::LAYOUT.removable,
                },
                sizes: Vec::new(),
                last: None,
                std_dev: matches!(c.op, "$stdDevPop" | "$stdDevSamp").then_some(StdDevCount {
                    count: 0,
                    summed: false,
                }),
                values: 0,
                items: 0,
            });
        }
        Ok(FunctionMemory::Growing {
            acc: group::new_acc(c.op)?,
            fed: 0,
            held: 0,
        })
    }

    /// What the function holds before its first answer in a partition.
    fn at_start(&self) -> usize {
        match self {
            FunctionMemory::Removable { base, .. } => *base,
            _ => 0,
        }
    }

    /// The bytes held once the window covers indices `from..=upto` of
    /// `slots`, answering `pos`, and the most held on the way there. A
    /// removable function takes in the values entering its window before
    /// it lets go of those leaving (`WindowFunctionExecRemovableDocument`
    /// and `...Range::update`, r8.2.1), so for a moment it holds both
    /// windows: mongod's tracker keeps that as its maximum, while its
    /// budget is checked once the update is done (measured 8.2.1 and
    /// 8.2.11: a `[-5, 5]` `$sum` of ints peaks at 12 values).
    #[allow(clippy::too_many_arguments)]
    fn held(
        &mut self,
        c: &OutField,
        pos: usize,
        (from, upto): (usize, usize),
        empty: bool,
        slots: &[usize],
        docs: Docs,
        sort_field: Option<&str>,
        vars: &Vars,
        sizer: &CacheSize,
        ranks: Option<&Ranks>,
    ) -> R<(usize, usize)> {
        Ok(match self {
            FunctionMemory::Nothing => (0, 0),
            FunctionMemory::Rank { base, keeps_key } => {
                // The key the accumulator kept: the first of the documents
                // tied with this one.
                let first_tied = ranks.map_or(pos, |r| r.rank[pos] as usize - 1);
                let held = match sizer.sort_key(docs, slots[first_tied])? {
                    Some(key) if *keeps_key => {
                        *base + crate::memlimit::classic_size(&key) - crate::memlimit::VALUE
                    }
                    _ => *base,
                };
                (held, held)
            }
            FunctionMemory::Removable {
                base,
                sizes,
                last,
                std_dev,
                values,
                items,
            } => {
                let tops = matches!(c.op, "$top" | "$bottom" | "$topN" | "$bottomN");
                if sizes.is_empty() {
                    sizes.resize(slots.len(), None);
                }
                let mut value_size = |i: usize| -> R<usize> {
                    if let Some(s) = sizes[i] {
                        return Ok(s);
                    }
                    let s = if matches!(c.op, "$top" | "$bottom" | "$topN" | "$bottomN") {
                        group::window_top_bottom_sizes(c.arg, &*docs.at(slots[i])?, vars)
                            .unwrap_or(0)
                    } else {
                        let doc = &docs.at(slots[i])?;
                        let missing = c.op == "$push"
                            && matches!(group::eval_or_missing(c.arg, doc, vars), Ok(None));
                        removable_value_size(
                            c.op,
                            &function_input(c, doc, sort_field, vars),
                            missing,
                        )
                    };
                    sizes[i] = Some(s);
                    Ok(s)
                };
                // The executor adds the values entering its window, then
                // removes those leaving, so for a moment it holds both:
                // mongod's tracker keeps that as its maximum, while its
                // budget is checked once the update is done (measured 8.2.1
                // and 8.2.11: a `[-5, 5]` `$sum` of ints peaks at 12 values).
                let end = slots.len() - 1;
                let now = (!empty && from <= end).then_some((from, upto.min(end)));
                // The places of one window outside another.
                let beyond = |w: Option<(usize, usize)>, other: Option<(usize, usize)>| {
                    let (a, b) = w.map_or((0, 0), |(a, b)| (a, b + 1));
                    let (c, d) = other.map_or((b, b), |(c, d)| (c, d + 1));
                    (a..b.min(c)).chain(a.max(d)..b)
                };
                let was = *last;
                let (entering, leaving) = (beyond(now, was), beyond(was, now));
                let mut entered = false;
                let own = |count: &mut Option<StdDevCount>, i: usize, quantity: i64| -> R<()> {
                    if let Some(count) = count {
                        count.update(
                            &function_input(c, &*docs.at(slots[i])?, sort_field, vars),
                            quantity,
                        );
                    }
                    Ok(())
                };
                let item_size = |i: usize| -> R<usize> {
                    let doc = docs.at(slots[i])?;
                    Ok(group::window_top_bottom_item(c.arg, &doc, vars).unwrap_or(0))
                };
                for i in entering {
                    own(&mut *std_dev, i, 1)?;
                    *values += value_size(i)?;
                    entered = true;
                    if tops {
                        *items += item_size(i)?;
                        group::n_memory_refusal(
                            c.op,
                            crate::memlimit::LAYOUT.top_bottom_n + *items,
                        )?;
                    }
                }
                let base = *base;
                let size_of = |count: &Option<StdDevCount>| match count {
                    Some(StdDevCount { summed: true, .. }) => {
                        base + 2 * crate::memlimit::LAYOUT.sum
                    }
                    _ => base,
                };
                let peak = size_of(&*std_dev) + *values;
                for i in leaving {
                    own(&mut *std_dev, i, -1)?;
                    *values -= value_size(i)?;
                    if tops {
                        *items -= item_size(i)?;
                    }
                }
                *last = now;
                let held = size_of(&*std_dev) + *values;
                (held, if entered { peak } else { held })
            }
            FunctionMemory::Growing { acc, fed, held } => {
                // A window that has held no document yet (no lower end and
                // an upper end before the partition's first) gives the
                // accumulator nothing, and mongod counts it as 0 until it
                // does (RM-619, measured macOS 8.2.11).
                let before = (*fed, group::values_taken(acc));
                if !empty {
                    while *fed <= upto && *fed < slots.len() {
                        group::apply_acc(acc, c.arg, &*docs.at(slots[*fed])?, vars)?;
                        {
                            let _classic = crate::sbe::enter(false);
                            group::check_n_memory(acc, group::NHost::AsWritten)?;
                        }
                        *fed += 1;
                    }
                }
                let moved = match (before.1, group::values_taken(acc)) {
                    (Some(was), Some(now)) => now > was,
                    _ => *fed > before.0,
                };
                if moved {
                    *held = group::acc_memory_classic(acc);
                }
                // The answer is the accumulator's value, and a `$median`'s
                // merges what its digest buffered: the next value is
                // counted with the merged centroids (RM-10050, 8.2.11: up
                // to the current document of twelve, 256 + 8 + 11 x 16).
                group::answered(acc);
                (*held, *held)
            }
            FunctionMemory::ExpMovingAvg => (EXP_MOVING_AVG, EXP_MOVING_AVG),
            FunctionMemory::Locf { last, fed } => {
                while *fed <= pos && *fed < slots.len() {
                    let v = expressions::evaluate(&*docs.at(slots[*fed])?, c.arg, vars)
                        .unwrap_or(Bson::Null);
                    if !matches!(v, Bson::Null | Bson::Undefined) {
                        *last = Some(crate::memlimit::classic_size(&v) - crate::memlimit::VALUE);
                    }
                    *fed += 1;
                }
                let held = LOCF + last.unwrap_or(0);
                (held, held)
            }
            FunctionMemory::Accumulated {
                base,
                keeps_points,
                fed,
                points,
            } => {
                if !empty {
                    while *fed <= upto && *fed < slots.len() {
                        if *keeps_points {
                            let v = function_input(c, &*docs.at(slots[*fed])?, sort_field, vars);
                            *points += crate::memlimit::classic_size(&v);
                        }
                        *fed += 1;
                    }
                }
                let held = if *fed == 0 { 0 } else { *base + *points };
                (held, held)
            }
        })
    }
}

/// What spilling the partition cache wrote, across the stage's partitions.
#[derive(Default)]
struct CacheSpill {
    to: Option<SpillTo>,
    /// The fields of each document the cache holds, and writes; `None`: all.
    fields: Option<std::collections::BTreeSet<String>>,
    /// The record ids the current partition's spills have used: they start
    /// over at each partition, whose start truncates the table, as mongod's
    /// `SpillableDeque::clear` does.
    next_id: i64,
    /// The spill table's size so far.
    stored: i64,
    /// How many times the cache spilled, and what it wrote.
    spills: i64,
    records: i64,
    bytes: i64,
}

/// Where the cache spills: a table of the server's spill engine, as
/// mongod 8.2's `SpillableDeque` writes to its spill WiredTiger
/// (`spill_table`), or, for the engine run with no server, a file.
enum SpillTo {
    Table(Box<dyn crate::spill_table::SpillTable>),
    File(std::path::PathBuf, std::io::BufWriter<std::fs::File>),
}

impl CacheSpill {
    /// Write the ones of `docs` at `places` (each counted with the 32 bytes of metadata mongod's
    /// `toBsonWithMetaData` adds for a sorted document; measured 8.2.11) to
    /// the stage's spill table, as records keyed by their record id.
    fn write(&mut self, docs: Docs, places: &mut dyn Iterator<Item = usize>) -> R<()> {
        use std::io::Write;
        let io = |what: &str, e: &dyn std::fmt::Display| {
            Fallback::mongo(
                1,
                format!("$setWindowFields could not {what} its spill table: {e}"),
            )
        };
        crate::memlimit::room_to_spill()?;
        if self.to.is_none() {
            self.to = Some(match crate::spill_table::create() {
                Some(table) => SpillTo::Table(table.map_err(|e| io("create", &e))?),
                None => {
                    let dir = crate::memlimit::spill_dir();
                    std::fs::create_dir_all(&dir)
                        .map_err(|e| io("create the directory for", &e))?;
                    static NEXT: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    let path = dir.join(format!(
                        "secantus-window-{}-{}.bson",
                        std::process::id(),
                        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    ));
                    let file =
                        crate::memlimit::create_spill_file(&path).map_err(|e| io("create", &e))?;
                    SpillTo::File(path, std::io::BufWriter::new(file))
                }
            });
        }
        /// How much goes to the table at a time.
        const AT_ONCE: i64 = 16 << 20;
        let (mut bytes, mut written) = (0i64, 0i64);
        let mut spilling = crate::memlimit::Spilling::default();
        loop {
            let (mut records, mut some) = (Vec::new(), 0i64);
            for i in &mut *places {
                let mut buf = Vec::new();
                let doc = docs.at(i)?;
                let kept = self.fields.as_ref().map(|fields| {
                    let kept = doc.iter().filter(|(name, _)| fields.contains(*name));
                    kept.map(|(name, v)| (name.clone(), v.clone())).collect()
                });
                crate::bsondoc::write(kept.as_ref().unwrap_or(&doc), &mut buf)
                    .map_err(|e| io("encode a document for", &e))?;
                some += buf.len() as i64 + 32;
                written += 1;
                records.push((self.next_id + written, buf));
                if some >= AT_ONCE {
                    break;
                }
            }
            if records.is_empty() {
                break;
            }
            bytes += some;
            spilling.at(bytes)?;
            match self.to.as_mut().expect("opened above") {
                SpillTo::Table(table) => table.insert(&records).map_err(|e| io("write", &e))?,
                SpillTo::File(_, out) => {
                    for (_, buf) in &records {
                        out.write_all(buf).map_err(|e| io("write", &e))?;
                    }
                }
            }
        }
        let stored = match self.to.as_mut().expect("opened above") {
            SpillTo::Table(table) => table.storage_size().map_err(|e| io("measure", &e))?,
            SpillTo::File(_, out) => {
                out.flush().map_err(|e| io("write", &e))?;
                out.get_ref()
                    .metadata()
                    .map_err(|e| io("measure", &e))?
                    .len() as i64
            }
        };
        crate::memlimit::record_window_spill(written, bytes, stored - self.stored);
        self.stored = stored;
        self.spills += 1;
        self.next_id += written;
        self.records += written;
        self.bytes += bytes;
        Ok(())
    }

    /// A new partition begins: mongod's `PartitionIterator::resetCache`
    /// clears its `SpillableDeque`, which truncates the spill table it has
    /// (`truncateSpillTable`, in its own transaction) and numbers the next
    /// partition's records from 1 again. A file spill only renumbers.
    fn new_partition(&mut self) -> R<()> {
        if let Some(SpillTo::Table(table)) = self.to.as_mut() {
            table.truncate().map_err(|e| {
                Fallback::mongo(
                    1,
                    format!("$setWindowFields could not truncate its spill table: {e}"),
                )
            })?;
        }
        self.next_id = 0;
        Ok(())
    }

    /// Measure the spill table as mongod's `SpillableDeque::finalize` does
    /// when the stage ends (`updateStorageSizeStat`), keeping the larger of
    /// that and what the spills measured (`SpillingStats::
    /// updateSpilledDataStorageSize` keeps the maximum). A file spill has
    /// nothing more to say.
    fn measure_final(&mut self) -> R<()> {
        if let Some(SpillTo::Table(table)) = self.to.as_ref() {
            let now = table.storage_size().map_err(|e| {
                Fallback::mongo(
                    1,
                    format!("$setWindowFields could not measure its spill table: {e}"),
                )
            })?;
            self.stored = self.stored.max(now);
        }
        Ok(())
    }

    /// Drop the spill table.
    fn finish(mut self) -> R<()> {
        let gone = |e: &dyn std::fmt::Display| {
            Fallback::mongo(
                1,
                format!("$setWindowFields could not drop its spill table: {e}"),
            )
        };
        match self.to.take() {
            Some(SpillTo::Table(table)) => table.drop_table().map_err(|e| gone(&e)),
            Some(SpillTo::File(path, out)) => {
                drop(out);
                std::fs::remove_file(&path).map_err(|e| gone(&e))
            }
            None => Ok(()),
        }
    }
}

impl Drop for CacheSpill {
    fn drop(&mut self) {
        let failed = match self.to.take() {
            Some(SpillTo::Table(table)) => table.drop_table().err(),
            Some(SpillTo::File(path, out)) => {
                drop(out);
                std::fs::remove_file(&path)
                    .err()
                    .map(|e| format!("{}: {e}", path.display()))
            }
            None => None,
        };
        if let Some(e) = failed {
            eprintln!("secantus: could not drop a $setWindowFields spill table: {e}");
        }
    }
}

/// How mongod's partition cache counts a document
/// (`Document::getApproximateSize`).
enum CacheSize<'a> {
    /// Cut down to the top-level fields this stage and the ones after it
    /// read (`None`: whole documents).
    Fields(Option<&'a std::collections::BTreeSet<String>>),
    /// A rank function reads the sort key `$sort` attaches as metadata
    /// (`ExpressionInternalRawSortKey`): mongod caches whole documents, each
    /// carrying that key -- the partition key first when there is one, then
    /// the `sortBy` value, an array when there are two (measured 8.2.1 and
    /// 8.2.12, RM-327).
    SortKey {
        partition_by: Option<&'a Bson>,
        sort_by: &'a Document,
        vars: &'a Vars,
    },
    /// `$_internalSetWindowFields`' rank functions read the sort key the
    /// documents came with, by their index in the stage's input: one value
    /// for a one-field `$sort`, an array for more, and the empty array with
    /// no `$sort` in reach (mongod 8.2.11 holds 40 bytes more for it than
    /// for an int, 2026-11-10, RM-410).
    Metadata(&'a [Option<Bson>]),
    /// Each document's size, by its place in the stage's input, from the
    /// storage the stages before it left it ([`crate::docstore`]).
    Sized(&'a [usize], Option<&'a [Option<Bson>]>),
}

impl CacheSize<'_> {
    /// What the cache counts for `docs[i]`.
    fn of(&self, docs: Docs, i: usize) -> R<usize> {
        let doc = &docs.at(i)?;
        Ok(match self {
            CacheSize::Sized(sizes, _) => sizes[i],
            CacheSize::Fields(Some(f)) => crate::memlimit::fields_size(doc, f),
            CacheSize::Fields(None) => crate::memlimit::document_size(doc),
            CacheSize::SortKey { .. } | CacheSize::Metadata(_) => {
                let key = self.sort_key(docs, i)?.unwrap_or(Bson::Null);
                crate::memlimit::document_size(doc)
                    + crate::memlimit::SORT_KEY_METADATA
                    + crate::memlimit::classic_size(&key)
            }
        })
    }

    /// The sort key `$sort` attaches to `docs[i]`, when the cache keeps it.
    fn sort_key(&self, docs: Docs, i: usize) -> R<Option<Bson>> {
        // A rank keeps the key it was handed, whatever sized the cache.
        if let CacheSize::Metadata(keys) | CacheSize::Sized(_, Some(keys)) = self {
            return Ok(Some(match &keys[i] {
                Some(Bson::Array(parts)) if parts.len() == 1 => parts[0].clone(),
                Some(key) => key.clone(),
                None => Bson::Array(Vec::new()),
            }));
        }
        let CacheSize::SortKey {
            partition_by,
            sort_by,
            vars,
        } = self
        else {
            return Ok(None);
        };
        Ok(Some(sort_key(
            &*docs.at(i)?,
            *partition_by,
            Some(sort_by),
            vars,
        )))
    }
}

/// The sort key the `$sort` a window runs behind attaches to `doc`: the
/// partition key first when there is one, then the `sortBy` values, an
/// array when there are two or more.
pub(crate) fn sort_key(
    doc: &Document,
    partition_by: Option<&Bson>,
    sort_by: Option<&Document>,
    vars: &Vars,
) -> Bson {
    let mut parts = Vec::new();
    if let Some(by) = partition_by {
        parts.push(partition_key(doc, by, vars));
    }
    for (field, dir) in sort_by.into_iter().flatten() {
        let desc = matches!(dir, Bson::Int32(-1) | Bson::Int64(-1));
        parts.push(order::sort_repr(field_value(doc, field), desc));
    }
    if parts.len() == 1 {
        parts.pop().expect("one part")
    } else {
        Bson::Array(parts)
    }
}

/// Whether one of the stage's functions ranks, reading the sort key the
/// `$sort` in front of it attaches to each document.
pub(crate) fn reads_sort_key(spec: &Bson) -> bool {
    spec.as_document()
        .and_then(|s| s.get_document("output").ok())
        .is_some_and(|out| {
            out.values().any(|f| {
                f.as_document()
                    .is_some_and(|f| f.keys().any(|op| RANK_FUNCS.contains(&op.as_str())))
            })
        })
}

/// Whether `value` reads the hidden sort-key field (`$<SORT_KEY_FIELD>`).
fn reads_key_field(value: &Bson) -> bool {
    match value {
        Bson::String(s) => s.strip_prefix('$') == Some(SORT_KEY_FIELD),
        Bson::Document(d) => d.values().any(reads_key_field),
        Bson::Array(a) => a.iter().any(reads_key_field),
        _ => false,
    }
}

/// `doc`'s partition key as `PartitionKeyComparator` holds it: missing is
/// null.
fn partition_key(doc: &Document, by: &Bson, vars: &Vars) -> Bson {
    match expressions::evaluate_field(doc, by, vars) {
        Ok(expressions::Field::Value(v)) => v,
        Ok(expressions::Field::Missing) | Err(_) => Bson::Null,
    }
}

/// What mongod's `PartitionIterator` counts besides its cache
/// (`getNextPartitionStateSize`), for one partition: the partition key its
/// comparator holds, and -- once a window asks past the partition's end --
/// the next partition's first document, which it read to find that end,
/// with the comparator now holding that partition's key. Nothing when
/// there is no `partitionBy` (measured 8.2.1 and 8.2.12, RM-327).
#[derive(Clone, Copy, Default)]
struct PartitionToken {
    key: usize,
    /// The next partition's first document and key, if there is one.
    next: Option<(usize, usize)>,
}

impl PartitionToken {
    fn bytes(&self, read_next: bool) -> usize {
        match self.next {
            Some((doc, key)) if read_next => doc + key,
            _ => self.key,
        }
    }
}

// mongod's iterator counts its state through one `MemoryUsageToken`, and
// `updateNextPartitionStateSize` replaces it by assigning a new token over
// the old: the new one is added to the tracker before the old one is let
// go, so for that moment the tracker holds both, and its largest total sees
// them (`partition_iterator.cpp`, r8.2.1). It does so at two moments:
//
// - reading the next partition's first document (`getNextDocument`): the
//   old token (this partition's key) and the new (that document and its
//   key, which the comparator already holds), while the cache holds what
//   it read and the functions what they held when the read happened;
// - starting that partition (`advanceToNextPartition`): the cache is
//   cleared and given that document, the old token still counts it and its
//   key, the new one counts the key again, and the functions still hold the
//   last partition's state (`doGetNext` resets them after `advance`).
//
// The first partition's start replaces an empty token, so it counts its key
// once. Measured 8.2.11 (2026-11-13, RM-510): partitions of 1-20 documents
// with keys of 16, 152 and 440 bytes, over range, document, running and
// whole-partition windows.

/// What a function held when the partition iterator read past the
/// partition's end for it. A range window finds its endpoints before it
/// adds a value (`getEndpoints`, then `addValue`), and so does a document
/// window after its first answer (`update` reads its upper bound first);
/// a document window's first answer (`initialize`) adds each document it
/// reads before reading the next, so it holds the whole window by then.
fn held_at_read(c: &OutField, pos: usize, before: usize, after: usize) -> usize {
    let range = c.window.is_some_and(|w| w.contains_key("range"));
    if pos == 0 && !range && c.op != "$derivative" {
        after
    } else {
        before
    }
}

/// mongod's partition cache (`SpillableDeque`) over `slots`, as
/// `DocumentSourceInternalSetWindowFields::doGetNext` drives it: for each
/// document it reads what the windows need, answers, counts its cache and
/// its functions together -- spilling the cache if that is over the budget,
/// refusing (5414201) if it still is -- then advances, reading the next
/// document and dropping those no window needs any more. Each document read
/// is counted at its size with only the fields kept; past the budget the
/// cache spills all it holds, or with `allowDiskUse: false` refuses
/// (5643011). The cache's own check counts the cache alone; the stage's
/// counts the iterator's `token` too, and its message what is left once the
/// cache is let go: the functions and the token.
#[allow(clippy::too_many_arguments)]
fn run_cache(
    compiled: &[OutField],
    slots: &[usize],
    docs: Docs,
    sort_field: Option<&str>,
    sizer: &CacheSize,
    ranks: Option<&Ranks>,
    token: PartitionToken,
    range_vals: Option<Axis>,
    range_dates: Option<Axis>,
    vars: &Vars,
    spill: &mut CacheSpill,
    stats: &mut WindowMemory,
) -> R<()> {
    let n = slots.len();
    if n == 0 {
        return Ok(());
    }
    spill.new_partition()?;
    let last = n as i64 - 1;
    let budget = crate::memlimit::budgets().window_fields;
    let size = |i: usize| sizer.of(docs, slots[i]);
    let mut read_next = false;
    let mut functions = compiled
        .iter()
        .map(FunctionMemory::of)
        .collect::<R<Vec<_>>>()?;
    struct Cache {
        held: std::collections::VecDeque<(usize, usize)>,
        used: usize,
        next: usize,
    }
    let mut cache = Cache {
        held: std::collections::VecDeque::new(),
        used: 0,
        next: 0,
    };
    let spill_all = |cache: &mut Cache, spill: &mut CacheSpill| -> R<()> {
        if !cache.held.is_empty() {
            spill.write(docs, &mut cache.held.iter().map(|(i, _)| slots[*i]))?;
            cache.held.clear();
        }
        cache.used = 0;
        Ok(())
    };
    // mongod's tracker keeps its largest total at every change, so it sees
    // what the cache held for a moment: a document read before the one
    // behind it is let go, and a cache over its budget before it spills
    // (`maxTotalMemoryUsageBytes`, measured 8.2.1, 2026-11-08).
    let read_to = |cache: &mut Cache,
                   upto: usize,
                   spill: &mut CacheSpill,
                   outside: usize,
                   total: &mut usize|
     -> R<()> {
        while cache.next <= upto && cache.next < n {
            let s = size(cache.next)?;
            cache.held.push_back((cache.next, s));
            cache.used += s;
            cache.next += 1;
            *total = (*total).max(cache.used + outside);
            if cache.used > budget {
                if !crate::memlimit::disk_allowed() {
                    let used = cache.used;
                    return Err(Fallback::mongo(
                        5643011,
                        format!(
                            "Exceeded max memory. Current memory: {used} bytes. Max allowed \
                             memory: {budget} bytes. Set 'allowDiskUse: true' to spill to disk"
                        ),
                    ));
                }
                spill_all(cache, spill)?;
            }
        }
        Ok(())
    };
    // What each function holds before its first answer: a removable one its
    // own size (`WindowFunctionExecRemovable` sets it on construction and on
    // `reset`), the others nothing (r8.2.1; measured 8.2.11, RM-510).
    let filled: Vec<Option<Vec<bool>>> = compiled
        .iter()
        .map(|c| filled_slots(c, slots, docs, vars))
        .collect::<R<_>>()?;
    let mut held_before: Vec<usize> = functions.iter().map(FunctionMemory::at_start).collect();
    let mut outside_before = token.bytes(false) + held_before.iter().sum::<usize>();
    for pos in 0..n {
        let mut ahead = pos as i64;
        let mut reads = Vec::with_capacity(compiled.len());
        let mut empties = Vec::with_capacity(compiled.len());
        let mut reaches = Vec::with_capacity(compiled.len());
        for (c, filled) in compiled.iter().zip(&filled) {
            let hi = reach(c, pos, n, range_vals, range_dates, filled.as_deref())?.1;
            reaches.push(hi);
            ahead = ahead.max(hi);
            // A function reads its window, not the iterator's look-ahead.
            let (from, upto) = match c.window {
                None => (0, n as i64 - 1),
                Some(w) if w.contains_key("range") => {
                    range_window_bounds(pos, n, w, range_vals, range_dates)?
                }
                Some(w) => window_bounds(pos, n, Some(w))?,
            };
            reads.push((from.max(0) as usize, upto.max(0) as usize));
            empties.push(upto < from);
        }
        read_to(
            &mut cache,
            ahead.min(last) as usize,
            spill,
            outside_before,
            &mut stats.total,
        )?;
        // The functions update one after another: while one holds its
        // peak, those before it hold their new windows and those after it
        // their old ones. The first to ask past the partition's end makes
        // the iterator read the next partition's first document.
        let mut functions_held = 0usize;
        let mut not_yet: usize = held_before.iter().sum();
        for ((((((f, c), window), max), before), empty), hi) in functions
            .iter_mut()
            .zip(compiled)
            .zip(&reads)
            .zip(stats.functions.iter_mut())
            .zip(held_before.iter_mut())
            .zip(&empties)
            .zip(&reaches)
        {
            let (held, peak) = f.held(
                c, pos, *window, *empty, slots, docs, sort_field, vars, sizer, ranks,
            )?;
            *max = (*max).max(peak);
            not_yet -= *before;
            if *hi > last && !read_next {
                if let Some((doc, key)) = token.next {
                    let at_read = held_at_read(c, pos, *before, held);
                    stats.total = stats.total.max(
                        cache.used + functions_held + at_read + not_yet + token.key + doc + key,
                    );
                }
                read_next = true;
            }
            stats.total = stats
                .total
                .max(cache.used + functions_held + peak + not_yet + token.bytes(read_next));
            *before = held;
            functions_held += held;
        }
        let outside = functions_held + token.bytes(read_next);
        stats.total = stats
            .total
            .max(cache.used + functions_held + token.bytes(read_next));
        outside_before = outside;
        if cache.used + outside > budget {
            if crate::memlimit::disk_allowed() {
                spill_all(&mut cache, spill)?;
            }
            // mongod names what is left once it lets the cache go: the
            // functions and the iterator's token (measured 8.2.1, 8.2.12).
            if cache.used + outside > budget {
                return Err(Fallback::mongo(
                    5414201,
                    format!(
                        "Exceeded memory limit in DocumentSourceSetWindowFields, used {outside} \
                         bytes but max allowed is {budget}"
                    ),
                ));
            }
        }
        // Advance: read the next document, then let go of what the next
        // answer does not need.
        if pos + 1 < n {
            read_to(&mut cache, pos + 1, spill, outside, &mut stats.total)?;
            let mut keep = pos + 1;
            for (c, filled) in compiled.iter().zip(&filled) {
                keep =
                    keep.min(reach(c, pos + 1, n, range_vals, range_dates, filled.as_deref())?.0);
            }
            while cache.held.front().is_some_and(|(i, _)| *i < keep) {
                let (_, s) = cache.held.pop_front().expect("a front");
                cache.used -= s;
            }
        } else if let Some((doc, key)) = token.next {
            // Advancing past the last document reads the next partition's
            // first, if no window did, and then starts that partition.
            if !read_next {
                stats.total = stats
                    .total
                    .max(cache.used + functions_held + token.key + doc + key);
            }
            stats.total = stats.total.max(2 * (doc + key) + functions_held);
        }
    }
    Ok(())
}

/// The partition's original indices, reordered by `sortBy` (BSON order, stable,
/// reversed multi-pass so earlier fields win; ties keep input order). No
/// `sortBy` → input order unchanged.
fn sorted_slots(part: &[usize], docs: Docs, sort_by: Option<&Document>) -> R<Vec<usize>> {
    let mut slots = part.to_vec();
    let Some(sb) = sort_by else {
        return Ok(slots);
    };
    let fields: Vec<(&String, bool)> = sb
        .iter()
        .map(|(f, dir)| (f, matches!(dir, Bson::Int32(-1) | Bson::Int64(-1))))
        .collect();
    for (field, desc) in fields.iter().rev() {
        let mut keyed = Vec::with_capacity(slots.len());
        for &i in &slots {
            let v = field_value(&*docs.at(i)?, field);
            if !order::is_sortable(&v) {
                return Err(Fallback::Defer); // order::cmp's precondition
            }
            // An array sorts by its smallest element (largest, descending).
            keyed.push((order::sort_repr(v, *desc), i));
        }
        keyed.sort_by(|(a, _), (b, _)| {
            let o = order::cmp(a, b);
            if *desc {
                o.reverse()
            } else {
                o
            }
        });
        slots = keyed.into_iter().map(|(_, i)| i).collect();
    }
    Ok(slots)
}

/// What a rank function compares to find ties.
enum RankKeys<'a> {
    /// `$setWindowFields`: the `sortBy` values its own `$sort` ordered by.
    SortBy(Option<&'a Document>),
    /// `$_internalSetWindowFields`: each document's sort-key metadata, by
    /// its index in the stage's input; `None` (no `$sort` in reach) is the
    /// empty key.
    Metadata(&'a [Option<Bson>]),
}

struct Ranks {
    doc_number: Vec<i32>,
    rank: Vec<i32>,
    dense: Vec<i32>,
}

/// Per-slot rank vectors over a sorted partition. `$documentNumber` is the
/// 1-indexed slot; `$rank` restarts at the tie-group's first slot (gaps on
/// ties); `$denseRank` increments once per distinct sort key (no gaps). Ties are
/// consecutive slots whose keys compare `Equal`.
fn compute_ranks(slots: &[usize], docs: Docs, keys: &RankKeys) -> R<Ranks> {
    let n = slots.len();
    let mut doc_number = vec![0i32; n];
    let mut rank = vec![0i32; n];
    let mut dense = vec![0i32; n];
    if n == 0 {
        return Ok(Ranks {
            doc_number,
            rank,
            dense,
        });
    }
    doc_number[0] = 1;
    rank[0] = 1;
    dense[0] = 1;
    let mut cur_rank = 1i32;
    let mut cur_dense = 1i32;
    for i in 1..n {
        doc_number[i] = i as i32 + 1;
        let tied = match keys {
            RankKeys::SortBy(Some(sb)) => {
                let (this, before) = (docs.at(slots[i])?, docs.at(slots[i - 1])?);
                sb.iter().all(|(f, dir)| {
                    let desc = matches!(dir, Bson::Int32(-1) | Bson::Int64(-1));
                    order::cmp(
                        &order::sort_repr(field_value(&this, f), desc),
                        &order::sort_repr(field_value(&before, f), desc),
                    ) == Ordering::Equal
                })
            }
            RankKeys::SortBy(None) => false,
            RankKeys::Metadata(m) => {
                let empty = Bson::Array(Vec::new());
                let key = |slot: usize| m[slot].as_ref().unwrap_or(&empty);
                order::cmp(key(slots[i]), key(slots[i - 1])) == Ordering::Equal
            }
        };
        if !tied {
            cur_rank = i as i32 + 1;
            cur_dense += 1;
        }
        rank[i] = cur_rank;
        dense[i] = cur_dense;
    }
    Ok(Ranks {
        doc_number,
        rank,
        dense,
    })
}

/// Whether two documents' keys ([`Window::partition_of`]) are one to mongod's
/// sort and its comparator.
fn same_partition((a, of_a): &(Bson, Vec<u8>), (b, of_b): &(Bson, Vec<u8>)) -> bool {
    of_a == of_b
        || order::is_comparable(a) && order::is_comparable(b) && order::cmp(a, b) == Ordering::Equal
}

/// Inclusive `(low, high)` document-window indices into the sorted partition for
/// the row at `slot`. Missing/empty `window` or one without `documents` → the
/// whole partition. Bounds: `"unbounded"` → partition edge, `"current"` →
/// `slot`, integer `b` → `slot + b`; anything else (incl. bool) → defer.
/// `high < low` signals an empty window (caller uses the empty value). Range
/// windows are routed to [`range_window_bounds`] before this is reached.
/// Whether mongod runs this window through a removable executor: a
/// `documents` or `range` window whose lower bound is not `unbounded`.
fn window_removes(window: Option<&Document>) -> bool {
    let Some(w) = window else {
        return false;
    };
    match w.get("documents").or_else(|| w.get("range")) {
        Some(Bson::Array(b)) if b.len() == 2 => {
            !matches!(&b[0], Bson::String(s) if s == "unbounded")
        }
        _ => false,
    }
}

/// A removable window function per position, moving one state along the
/// partition as mongod's removable executors do
/// (`window_function_exec_removable_{document,range}.cpp`, 8.2): the window
/// is an index interval that never moves back; the documents past its old
/// upper end are added, in order, then as many values as its lower end
/// moved are dropped from the front of the queue. A window that skips ahead
/// adds the documents it skipped and drops them again, as mongod does, and
/// an empty window drops everything.
fn removable_window(
    c: &OutField,
    slots: &[usize],
    docs: Docs,
    range_vals: Option<Axis>,
    range_dates: Option<Axis>,
    sort_field: Option<&str>,
    vars: &Vars,
) -> R<Vec<Bson>> {
    let n = slots.len();
    let mut values: Vec<Bson> = Vec::with_capacity(n);
    for &s in slots {
        values.push(if c.op == "$integral" {
            // `[sortBy value, input]`, the point mongod's `$integral` adds.
            let spec = c.arg.as_document().ok_or(Fallback::Defer)?;
            let input = spec.get("input").ok_or(Fallback::Defer)?;
            Bson::Array(vec![
                field_value(&*docs.at(s)?, sort_field.ok_or(Fallback::Defer)?),
                expressions::evaluate(&*docs.at(s)?, input, vars)?,
            ])
        } else {
            expressions::evaluate(&*docs.at(s)?, c.arg, vars)?
        });
    }
    let mut state = match c.op {
        "$sum" => Removable::Sum(RemovableSum::new()),
        "$avg" => Removable::Avg(RemovableSum::new(), 0),
        "$covariancePop" | "$covarianceSamp" => {
            Removable::Covariance(Box::new(Covariance::new(c.op == "$covarianceSamp")))
        }
        "$integral" => Removable::Integral(Box::new(Integral::new(
            c.arg.as_document().ok_or(Fallback::Defer)?,
        )?)),
        _ => Removable::StdDev(RemovableStdDev::new(c.op == "$stdDevSamp")),
    };
    let mut queue: std::collections::VecDeque<usize> = std::collections::VecDeque::new();
    let mut last: Option<(i64, i64)> = None;
    let mut out = Vec::with_capacity(n);
    for pos in 0..n {
        let (lo, hi) = if c.window.is_some_and(|w| w.contains_key("range")) {
            range_window_bounds(pos, n, c.window.unwrap(), range_vals, range_dates)?
        } else {
            window_bounds(pos, n, c.window)?
        };
        let current = (hi >= lo).then_some((lo, hi));
        let (add, remove) = match (last, current) {
            (None, None) => (None, 0),
            (None, Some(w)) => (Some(w), 0),
            (Some((ol, ou)), None) => (None, ou - ol + 1),
            (Some((ol, ou)), Some((l, u))) => ((ou < u).then_some((ou + 1, u)), (l - ol).max(0)),
        };
        if let Some((a, b)) = add {
            for i in a..=b {
                state.update(&values[i as usize], 1)?;
                queue.push_back(i as usize);
            }
        }
        for _ in 0..remove {
            if let Some(i) = queue.pop_front() {
                state.update(&values[i], -1)?;
            }
        }
        last = current;
        out.push(state.value()?);
    }
    Ok(out)
}

enum Removable {
    StdDev(RemovableStdDev),
    Covariance(Box<Covariance>),
    Integral(Box<Integral>),
    Sum(RemovableSum),
    /// `WindowFunctionAvg`: the sum and a count of the numeric values.
    Avg(RemovableSum, i64),
}

impl Removable {
    fn update(&mut self, v: &Bson, q: i64) -> R<()> {
        match self {
            Removable::StdDev(s) => s.update(v, q),
            Removable::Covariance(s) if q > 0 => s.add(v),
            Removable::Covariance(s) => s.remove(v),
            Removable::Integral(s) if q > 0 => s.add(v),
            Removable::Integral(s) => s.remove(v),
            Removable::Sum(s) => s.update(v, q),
            Removable::Avg(s, count) => {
                if is_numeric(v) {
                    s.update(v, q)?;
                    *count += q;
                }
                Ok(())
            }
        }
    }

    fn value(&mut self) -> R<Bson> {
        match self {
            Removable::StdDev(s) => Ok(s.value()),
            Removable::Covariance(s) => s.value(),
            Removable::Integral(s) => s.value(),
            Removable::Sum(s) => s.value(),
            Removable::Avg(s, count) => {
                if *count == 0 {
                    return Ok(Bson::Null);
                }
                let n = *count;
                Ok(match s.value()? {
                    Bson::Int32(i) => Bson::Double(f64::from(i) / n as f64),
                    Bson::Int64(i) => Bson::Double(i as f64 / n as f64),
                    Bson::Double(d) if d.is_finite() => Bson::Double(d / n as f64),
                    Bson::Decimal128(d) => {
                        let x = decimal::from_bson(&Bson::Decimal128(d)).ok_or(Fallback::Defer)?;
                        if matches!(x, decimal::Dec::Fin { .. }) {
                            decimal::to_bson(&decimal::div_int(&x, n).ok_or(Fallback::Defer)?)
                                .ok_or(Fallback::Defer)?
                        } else {
                            Bson::Decimal128(d)
                        }
                    }
                    other => other,
                })
            }
        }
    }
}

/// mongod's `WindowFunctionCovariance` (`window_function_covariance.cpp`,
/// r8.2.1), transcribed: Welford's online update over two windowed means
/// and a removable sum of co-moments, with mongod's own value arithmetic.
/// A value that is not a two-number array is ignored, and NaN and the
/// infinities go straight to the co-moment sum.
struct Covariance {
    samp: bool,
    count: i64,
    mean_x: Removable,
    mean_y: Removable,
    cxy: RemovableSum,
}

impl Covariance {
    fn new(samp: bool) -> Self {
        Covariance {
            samp,
            count: 0,
            mean_x: Removable::Avg(RemovableSum::new(), 0),
            mean_y: Removable::Avg(RemovableSum::new(), 0),
            cxy: RemovableSum::new(),
        }
    }

    fn pair(v: &Bson) -> Option<(&Bson, &Bson)> {
        match v {
            Bson::Array(a) if a.len() == 2 && is_numeric(&a[0]) && is_numeric(&a[1]) => {
                Some((&a[0], &a[1]))
            }
            _ => None,
        }
    }

    fn arith(op: &str, a: &Bson, b: &Bson) -> R<Bson> {
        value_arith(op, a, b)
    }

    fn add(&mut self, v: &Bson) -> R<()> {
        let Some((x, y)) = Self::pair(v) else {
            return Ok(());
        };
        if let Some(special) = non_finite_pair(x, y) {
            return self.cxy.update(&special, 1);
        }
        self.count += 1;
        let delta_x = Self::arith("$subtract", x, &self.mean_x.value()?)?;
        self.mean_x.update(x, 1)?;
        self.mean_y.update(y, 1)?;
        let delta_y = Self::arith("$subtract", y, &self.mean_y.value()?)?;
        self.cxy
            .update(&Self::arith("$multiply", &delta_x, &delta_y)?, 1)
    }

    fn remove(&mut self, v: &Bson) -> R<()> {
        let Some((x, y)) = Self::pair(v) else {
            return Ok(());
        };
        if let Some(special) = non_finite_pair(x, y) {
            return self.cxy.update(&special, -1);
        }
        self.count -= 1;
        if self.count == 0 {
            *self = Covariance::new(self.samp);
            return Ok(());
        }
        self.mean_x.update(x, -1)?;
        let delta_x = Self::arith("$subtract", x, &self.mean_x.value()?)?;
        let delta_y = Self::arith("$subtract", y, &self.mean_y.value()?)?;
        self.cxy
            .update(&Self::arith("$multiply", &delta_x, &delta_y)?, -1)?;
        self.mean_y.update(y, -1)
    }

    fn value(&mut self) -> R<Bson> {
        if self.count == 1 && !self.samp {
            return Ok(Bson::Double(0.0));
        }
        let adjusted = if self.samp {
            self.count - 1
        } else {
            self.count
        };
        if adjusted <= 0 {
            return Ok(Bson::Null);
        }
        Ok(match self.cxy.value()? {
            Bson::Decimal128(d) => Self::arith(
                "$divide",
                &Bson::Decimal128(d),
                &Bson::Double(adjusted as f64),
            )?,
            Bson::Int32(n) => Bson::Double(f64::from(n) / adjusted as f64),
            Bson::Int64(n) => Bson::Double(n as f64 / adjusted as f64),
            Bson::Double(d) => Bson::Double(d / adjusted as f64),
            other => other,
        })
    }
}

/// `exec::expression::evaluate<op>` on two values: the engine's own
/// arithmetic, so the types (a date difference, a decimal, a null) behave as
/// mongod's do in the window functions that call it.
fn value_arith(op: &str, a: &Bson, b: &Bson) -> R<Bson> {
    let mut args = Document::new();
    args.insert(
        op,
        vec![
            Bson::Document(bson::doc! {"$literal": a.clone()}),
            Bson::Document(bson::doc! {"$literal": b.clone()}),
        ],
    );
    // Every window function runs per document; nothing here is folded.
    expressions::evaluate(&Document::new(), &Bson::Document(args), &Vars::new())
        .map_err(|f| f.with_folded(false))
}

fn is_nan_value(v: &Bson) -> bool {
    crate::query::is_nan_bson(v)
}

/// mongod's `WindowFunctionIntegral` (`window_function_integral.cpp`,
/// r8.2.1), transcribed: a removable sum of trapezoids between consecutive
/// `[x, y]` points, divided by the unit's milliseconds at the end.
struct Integral {
    values: std::collections::VecDeque<Bson>,
    sum: RemovableSum,
    nan: i64,
    unit_ms: Option<i64>,
}

impl Integral {
    fn new(spec: &Document) -> R<Self> {
        let unit_ms = match spec.get("unit") {
            None => None,
            Some(Bson::String(u)) => Some(window_unit_ms(u).ok_or(Fallback::Defer)?),
            Some(_) => return Err(Fallback::Defer),
        };
        Ok(Integral {
            values: std::collections::VecDeque::new(),
            sum: RemovableSum::new(),
            nan: 0,
            unit_ms,
        })
    }

    fn point(v: &Bson) -> (&Bson, &Bson) {
        match v {
            Bson::Array(a) if a.len() == 2 => (&a[0], &a[1]),
            _ => (&Bson::Null, &Bson::Null),
        }
    }

    fn check(&self, v: &Bson) -> R<()> {
        let (x, y) = Self::point(v);
        if !(is_numeric(y) && (is_numeric(x) || matches!(x, Bson::DateTime(_)))) {
            return Err(Fallback::mongo(
                5423900,
                "The input value of $integral window function must be a vector of 2 value, the \
                 first value must be numeric or date type and the second must be numeric.",
            ));
        }
        match self.unit_ms {
            Some(_) if !matches!(x, Bson::DateTime(_)) => Err(Fallback::mongo(
                5423901,
                "$integral with 'unit' expects the sortBy field to be a Date",
            )),
            None if !is_numeric(x) => Err(Fallback::mongo(
                5423902,
                "$integral (with no 'unit') expects the sortBy field to be numeric",
            )),
            _ => Ok(()),
        }
    }

    /// `integralOfTwoPointsByTrapezoidalRule`.
    fn trapezoid(pre: &Bson, new: &Bson) -> R<Bson> {
        let (px, py) = Self::point(pre);
        let (nx, ny) = Self::point(new);
        if [px, py, nx, ny].into_iter().any(is_nan_value) {
            return Ok(Bson::Int32(0));
        }
        let both_dates = matches!(px, Bson::DateTime(_)) && matches!(nx, Bson::DateTime(_));
        if !(both_dates || (is_numeric(px) && is_numeric(nx))) {
            return Ok(Bson::Int32(0));
        }
        let delta = value_arith("$subtract", nx, px)?;
        let sum_y = value_arith("$add", ny, py)?;
        let area = value_arith("$multiply", &sum_y, &delta)?;
        value_arith("$divide", &area, &Bson::Double(2.0))
    }

    fn add(&mut self, v: &Bson) -> R<()> {
        self.check(v)?;
        let (x, y) = Self::point(v);
        if is_nan_value(x) || is_nan_value(y) {
            self.nan += 1;
        }
        if let Some(back) = self.values.back() {
            let piece = Self::trapezoid(back, v)?;
            self.sum.update(&piece, 1)?;
        }
        self.values.push_back(v.clone());
        Ok(())
    }

    fn remove(&mut self, v: &Bson) -> R<()> {
        self.check(v)?;
        let (x, y) = Self::point(v);
        if is_nan_value(x) || is_nan_value(y) {
            self.nan -= 1;
        }
        self.values.pop_front();
        if let Some(front) = self.values.front() {
            let piece = Self::trapezoid(v, front)?;
            self.sum.update(&piece, -1)?;
        }
        Ok(())
    }

    fn value(&mut self) -> R<Bson> {
        if self.values.is_empty() {
            return Ok(Bson::Null);
        }
        if self.nan > 0 {
            return Ok(Bson::Double(f64::NAN));
        }
        let total = self.sum.value()?;
        match self.unit_ms {
            Some(ms) => value_arith("$divide", &total, &Bson::Int64(ms)),
            None => Ok(total),
        }
    }
}

/// `$derivative` (`window_function_exec_derivative.cpp`, r8.2.1): rise over
/// run between the window's two ends, in mongod's value arithmetic, so a
/// date run is in milliseconds and the unit scales the quotient afterwards.
/// A zero run is null.
fn derivative_value(
    spec: &Document,
    low: i64,
    high: i64,
    slots: &[usize],
    docs: Docs,
    sort_field: &str,
    vars: &Vars,
) -> R<Bson> {
    if high < low {
        return Ok(Bson::Null);
    }
    let unit_ms = match spec.get("unit") {
        None => None,
        Some(Bson::String(u)) => Some(window_unit_ms(u).ok_or(Fallback::Defer)?),
        Some(_) => return Err(Fallback::Defer),
    };
    let input = spec.get("input").ok_or(Fallback::Defer)?;
    let (left, right) = (
        &*docs.at(slots[low as usize])?,
        &*docs.at(slots[high as usize])?,
    );
    let (left_time, right_time) = (
        field_value(left, sort_field),
        field_value(right, sort_field),
    );
    let dates = matches!(left_time, Bson::DateTime(_)) && matches!(right_time, Bson::DateTime(_));
    if unit_ms.is_some() && !dates {
        return Err(Fallback::mongo(
            5624900,
            "$derivative with 'unit' expects the sortBy field to be a Date",
        ));
    }
    if unit_ms.is_none() {
        if matches!(left_time, Bson::DateTime(_)) || matches!(right_time, Bson::DateTime(_)) {
            return Err(Fallback::mongo(
                5624901,
                "$derivative where the sortBy is a Date requires an 'unit'",
            ));
        }
        if !(is_numeric(&left_time) && is_numeric(&right_time)) {
            return Err(Fallback::mongo(
                5624902,
                "$derivative (with no 'unit') expects the sortBy field to be numeric",
            ));
        }
    }
    let run = value_arith("$subtract", &right_time, &left_time)?;
    let rise = value_arith(
        "$subtract",
        &expressions::evaluate(right, input, vars)?,
        &expressions::evaluate(left, input, vars)?,
    )?;
    if matches!(rise, Bson::Null | Bson::Undefined) {
        return Err(Fallback::mongo(
            5624903,
            "$derivative input must not be null or missing",
        ));
    }
    let result = match value_arith("$divide", &rise, &run) {
        Ok(v) => v,
        // A zero run is no error: a `[-1, 0]` window at a partition's start.
        Err(f) if f.as_mongo().is_some_and(|(code, _)| code == 2) => return Ok(Bson::Null),
        Err(f) => return Err(f),
    };
    match unit_ms {
        Some(ms) => value_arith("$multiply", &result, &Bson::Int64(ms)),
        None => Ok(result),
    }
}

/// `convertNonFiniteInputValue`: the one value a pair holding NaN or an
/// infinity adds to the co-moment sum. `None` for a finite pair.
fn non_finite_pair(x: &Bson, y: &Bson) -> Option<Bson> {
    let (mut pos, mut neg, mut nan, mut decimal) = (0, 0, 0, false);
    for v in [x, y] {
        match v {
            Bson::Double(d) if d.is_nan() => nan += 1,
            Bson::Double(d) if *d == f64::INFINITY => pos += 1,
            Bson::Double(d) if *d == f64::NEG_INFINITY => neg += 1,
            Bson::Decimal128(_) => {
                decimal = true;
                match decimal::from_bson(v) {
                    Some(decimal::Dec::Nan) => nan += 1,
                    Some(decimal::Dec::Inf(sign)) if sign < 0 => neg += 1,
                    Some(decimal::Dec::Inf(_)) => pos += 1,
                    _ => {}
                }
            }
            _ => {}
        }
    }
    if nan + pos + neg == 0 {
        return None;
    }
    let special = if nan > 0 || pos * neg > 0 {
        decimal::Dec::Nan
    } else if pos > 0 {
        decimal::Dec::Inf(1)
    } else {
        decimal::Dec::Inf(-1)
    };
    Some(if decimal {
        decimal::to_bson(&special).unwrap_or(Bson::Double(f64::NAN))
    } else {
        Bson::Double(match special {
            decimal::Dec::Inf(1) => f64::INFINITY,
            decimal::Dec::Inf(_) => f64::NEG_INFINITY,
            _ => f64::NAN,
        })
    })
}

fn is_numeric(v: &Bson) -> bool {
    matches!(
        v,
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
    )
}

/// mongod's `RemovableSum` (`window_function_sum.{h,cpp}`, 8.2): an
/// `AccumulatorSum` that a removed value is added to negated, with NaN and
/// the infinities counted apart, and the answer narrowed back to the types
/// still in the window (the sum's own type only ever widens).
struct RemovableSum {
    sum: group::Num,
    pos_inf: i64,
    neg_inf: i64,
    nan: i64,
    doubles: i64,
    decimals: i64,
}

impl RemovableSum {
    fn new() -> Self {
        RemovableSum {
            sum: group::Num::zero(),
            pos_inf: 0,
            neg_inf: 0,
            nan: 0,
            doubles: 0,
            decimals: 0,
        }
    }

    fn process(&mut self, v: &Bson) -> R<()> {
        self.sum = std::mem::replace(&mut self.sum, group::Num::zero()).add(v)?;
        Ok(())
    }

    fn update(&mut self, v: &Bson, q: i64) -> R<()> {
        match v {
            Bson::Int32(i) => {
                if *i == i32::MIN && q == -1 {
                    self.process(&Bson::Int32(i32::MAX))?;
                    self.process(&Bson::Int32(1))
                } else {
                    self.process(&Bson::Int32(i * q as i32))
                }
            }
            Bson::Int64(i) => {
                if *i == i64::MIN && q == -1 {
                    self.process(&Bson::Int64(i64::MAX))?;
                    self.process(&Bson::Int32(1))
                } else {
                    self.process(&Bson::Int64(i * q))
                }
            }
            Bson::Double(d) => {
                self.doubles += q;
                if d.is_nan() {
                    self.nan += q;
                } else if *d == f64::INFINITY {
                    self.pos_inf += q;
                } else if *d == f64::NEG_INFINITY {
                    self.neg_inf += q;
                } else {
                    self.process(&Bson::Double(d * q as f64))?;
                }
                Ok(())
            }
            Bson::Decimal128(_) => {
                self.decimals += q;
                match decimal::from_bson(v).ok_or(Fallback::Defer)? {
                    decimal::Dec::Nan => self.nan += q,
                    decimal::Dec::Inf(sign) if sign > 0 => self.pos_inf += q,
                    decimal::Dec::Inf(_) => self.neg_inf += q,
                    d => {
                        let d = if q == -1 { decimal::neg(&d) } else { d };
                        self.process(&decimal::to_bson(&d).ok_or(Fallback::Defer)?)?;
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn value(&self) -> R<Bson> {
        let special = |dec: &str, dbl: f64| -> R<Bson> {
            Ok(if self.decimals > 0 {
                decimal::to_bson(&decimal::parse(dec).ok_or(Fallback::Defer)?)
                    .ok_or(Fallback::Defer)?
            } else {
                Bson::Double(dbl)
            })
        };
        if self.nan > 0 || (self.pos_inf > 0 && self.neg_inf > 0) {
            return special("NaN", f64::NAN);
        }
        if self.pos_inf > 0 {
            return special("Infinity", f64::INFINITY);
        }
        if self.neg_inf > 0 {
            return special("-Infinity", f64::NEG_INFINITY);
        }
        let int_or_long = |v: i64| i32::try_from(v).map_or(Bson::Int64(v), Bson::Int32);
        Ok(match self.sum.clone().into_bson()? {
            Bson::Decimal128(d) if self.decimals == 0 => {
                let x = decimal::from_bson(&Bson::Decimal128(d)).ok_or(Fallback::Defer)?;
                let as_double = || -> R<Bson> {
                    Ok(Bson::Double(
                        d.to_string().parse::<f64>().map_err(|_| Fallback::Defer)?,
                    ))
                };
                if self.doubles > 0 {
                    as_double()?
                } else if let Some(v) = integral_i64(&x) {
                    int_or_long(v)
                } else {
                    as_double()?
                }
            }
            Bson::Double(d) if self.doubles == 0 && d >= i64::MIN as f64 && d < i64::MAX as f64 => {
                int_or_long(d.round() as i64)
            }
            Bson::Int64(v) => int_or_long(v),
            other => other,
        })
    }
}

/// `Decimal128::toLong` without a signalling flag: an integral decimal in
/// `i64`'s range, `i64::MIN` included.
fn integral_i64(d: &decimal::Dec) -> Option<i64> {
    let decimal::Dec::Fin { sign, coeff, exp } = d else {
        return None;
    };
    if !decimal::is_integral(d) {
        return None;
    }
    let mut acc: i128 = 0;
    let digits = coeff.len() as i64 + i64::from(*exp);
    if digits > 20 {
        return coeff.iter().all(|&c| c == 0).then_some(0);
    }
    for (i, &c) in coeff.iter().enumerate() {
        // Digits a negative exponent drops are zeros (the value is integral).
        if (i as i64) < coeff.len() as i64 + i64::from((*exp).min(0)) {
            acc = acc * 10 + i128::from(c);
        }
    }
    for _ in 0..(*exp).max(0) {
        acc *= 10;
    }
    i64::try_from(acc * i128::from(*sign)).ok()
}

/// mongod's `WindowFunctionStdDev` (`window_function_stddev.h`, 8.2): a
/// running sum and `m2`, both compensated sums, updated by Welford's step
/// in the count-scaled form. On arm64 mongod's `count * x - sum` is a fused
/// multiply-add, and so is this one.
struct RemovableStdDev {
    sum: group::Num,
    m2: DoubleDoubleSum,
    count: i64,
    nonfinite: i64,
    samp: bool,
}

impl RemovableStdDev {
    fn new(samp: bool) -> Self {
        RemovableStdDev {
            sum: group::Num::zero(),
            m2: DoubleDoubleSum::default(),
            count: 0,
            nonfinite: 0,
            samp,
        }
    }

    fn update(&mut self, v: &Bson, q: i64) -> R<()> {
        let x = match v {
            Bson::Int32(i) => f64::from(*i),
            Bson::Int64(i) => *i as f64,
            Bson::Double(d) => *d,
            // `coerceToDouble`: the nearest double.
            Bson::Decimal128(d) => d.to_string().parse::<f64>().map_err(|_| Fallback::Defer)?,
            _ => return Ok(()),
        };
        if !x.is_finite() {
            self.nonfinite += q;
            return Ok(());
        }
        if self.count == 0 {
            self.count = 1;
            self.sum = std::mem::replace(&mut self.sum, group::Num::zero()).add(v)?;
            return Ok(());
        }
        if self.count + q == 0 {
            // mongod's `reset()`, which also forgets the non-finite values
            // still in the window: their later removals take the count
            // below zero, and the window answers a number again.
            self.sum = group::Num::zero();
            self.m2 = DoubleDoubleSum::default();
            self.count = 0;
            self.nonfinite = 0;
            return Ok(());
        }
        let sum = match self.sum.clone().into_bson()? {
            Bson::Int32(i) => f64::from(i),
            Bson::Int64(i) => i as f64,
            Bson::Double(d) => d,
            Bson::Decimal128(d) => d.to_string().parse::<f64>().map_err(|_| Fallback::Defer)?,
            _ => return Err(Fallback::Defer),
        };
        // Two roundings, as mongod's Linux x86-64 build computes it -- the
        // exemplar (Joe, 2026-10-21). Its macOS arm64 build fuses this into
        // one rounding (an FMA), and the last digit differs (RM-231).
        #[allow(clippy::suboptimal_flops)]
        let delta = self.count as f64 * x - sum;
        self.count += q;
        let qf = q as f64;
        self.sum =
            std::mem::replace(&mut self.sum, group::Num::zero()).add(&Bson::Double(x * qf))?;
        self.m2
            .add_double(delta * delta * qf / (self.count * (self.count - q)) as f64);
        Ok(())
    }

    fn value(&mut self) -> Bson {
        // A window holding a NaN or an infinity has no deviation.
        if self.nonfinite > 0 {
            return Bson::Null;
        }
        let adjusted = if self.samp {
            self.count - 1
        } else {
            self.count
        };
        if adjusted <= 0 {
            return Bson::Null;
        }
        let m2 = self.m2.get_double();
        if m2 < 0.0 || (!self.samp && self.count == 1) {
            // mongod resets a negative `m2` (rounding) and answers int 0.
            self.m2 = DoubleDoubleSum::default();
            return Bson::Int32(0);
        }
        Bson::Double((m2 / adjusted as f64).sqrt())
    }
}

fn window_bounds(slot: usize, n: usize, window: Option<&Document>) -> R<(i64, i64)> {
    let last = n as i64 - 1;
    let bounds = match window.and_then(|w| w.get("documents")) {
        None => return Ok((0, last)),
        Some(Bson::Array(b)) if b.len() == 2 => b,
        Some(_) => return Err(Fallback::Defer),
    };
    let resolve = |b: &Bson, is_lower: bool| -> R<i64> {
        match b {
            Bson::String(s) if s == "unbounded" => Ok(if is_lower { 0 } else { last }),
            Bson::String(s) if s == "current" => Ok(slot as i64),
            Bson::Int32(i) => Ok(slot as i64 + *i as i64),
            Bson::Int64(i) => Ok(slot as i64 + *i),
            _ => Err(Fallback::Defer), // bool / non-int / other string → Python raises
        }
    };
    let low = resolve(&bounds[0], true)?.max(0);
    let high = resolve(&bounds[1], false)?.min(last);
    Ok((low, high))
}

/// `$shift` — the `output` expression evaluated on the row `by` positions away in
/// the sorted partition, or `default` (a constant, evaluated on the current row)
/// / `null` when that position is out of the partition, or when `output`
/// evaluates to MISSING there: mongod 8.2.11 answers the default for a shifted
/// row whose `$x` is absent, and keeps an explicit `null` (RM-226).
fn shift_value(spec: &Document, pos: usize, slots: &[usize], docs: Docs, vars: &Vars) -> R<Bson> {
    let by = match spec.get("by") {
        Some(Bson::Int32(n)) => *n as i64,
        Some(Bson::Int64(n)) => *n,
        _ => return Err(Fallback::Defer),
    };
    let output = spec.get("output").ok_or(Fallback::Defer)?;
    let idx = pos as i64 + by;
    if idx >= 0 && (idx as usize) < slots.len() {
        if let expressions::Field::Value(v) =
            expressions::evaluate_field(&*docs.at(slots[idx as usize])?, output, vars)?
        {
            return Ok(v);
        }
    }
    match spec.get("default") {
        Some(default) => expressions::evaluate(&*docs.at(slots[pos])?, default, vars),
        None => Ok(Bson::Null),
    }
}

/// `$expMovingAvg` smoothing factor: `2/(N+1)` from a positive-int `N`, or a
/// given `alpha` in (0, 1). Exactly one must be present, else `Err(Fallback::Defer)` (defer).
fn ema_alpha(spec: &Document) -> R<f64> {
    let has_n = spec.contains_key("N");
    let has_alpha = spec.contains_key("alpha");
    if has_n == has_alpha {
        return Err(Fallback::Defer);
    }
    if has_n {
        let n = match spec.get("N") {
            Some(Bson::Int32(n)) if *n >= 1 => *n as f64,
            Some(Bson::Int64(n)) if *n >= 1 => *n as f64,
            _ => return Err(Fallback::Defer),
        };
        Ok(2.0 / (n + 1.0))
    } else {
        match spec.get("alpha") {
            Some(Bson::Double(a)) if *a > 0.0 && *a < 1.0 => Ok(*a),
            _ => Err(Fallback::Defer), // int alpha can't be in (0,1); non-number defers
        }
    }
}

/// Per-slot exponential moving average over the sorted partition:
/// `ema[0] = input[0]`; `ema[i] = input[i]*alpha + ema[i-1]*(1-alpha)`.
///
/// Measured on mongod 8.2.11 and 8.2.1, 2026-11-06 (RM-225). Two things that
/// are not obvious from the output:
///
/// - An input no number reads -- null, missing, a string, a bool, an array --
///   is SKIPPED: the average does not move and the row answers the average as
///   it stands, which is null before the first numeric input. Not an error,
///   not a zero.
/// - The average is carried in **Decimal128 throughout**, and printed as a
///   double until a Decimal128 input appears; from that row on the decimal is
///   what comes out, carrying the scale the decimal arithmetic accumulated.
///   That is the only model that reproduces mongod's scales: `N: 3` over a
///   7.0 average and a Decimal128 2.5 answers `4.75` (the average entered as
///   `7.0`, exponent -1), while `alpha: 0.5` over the same data answers 30
///   decimals (an `alpha` double converts at 15 significant digits, so the
///   average has carried exponent -15 since the first row and the multiply
///   takes it to -30). A double INPUT converts at 15 significant digits too,
///   which is why `[Decimal128("1"), 4.0]` under `N: 3` answers
///   `2.500000000000000`.
///
/// The double output path is unchanged IEEE arithmetic, so the common case
/// stays bit-for-bit with the oracle; the decimal accumulator runs beside it.
fn ema_values(slots: &[usize], docs: Docs, spec: &Document, vars: &Vars) -> R<Vec<Bson>> {
    ema_alpha(spec)?; // validates exactly-one-of N/alpha and their ranges
    let alpha_dec = ema_alpha_decimal(spec)?;
    let one_minus_dec = decimal::add(
        &decimal::parse("1").ok_or(Fallback::Defer)?,
        &decimal::neg(&alpha_dec),
    )
    .ok_or(Fallback::Defer)?;
    let input = spec.get("input").ok_or(Fallback::Defer)?;
    let mut out = Vec::with_capacity(slots.len());
    let mut prev: Option<f64> = None;
    let mut prev_dec: Option<decimal::Dec> = None;
    let mut decimal_out = false;
    for &i in slots {
        let v = expressions::evaluate(&*docs.at(i)?, input, vars)?;
        // `as_number` does not read a Decimal128, so ask about the type first.
        let decimal_in = matches!(v, Bson::Decimal128(_));
        let numeric = decimal_in || as_number(&v).is_some();
        if !numeric {
            // The row answers the average unchanged -- null if there is not
            // one yet.
            out.push(match (&prev, &prev_dec, decimal_out) {
                (_, Some(d), true) => decimal::to_bson(d).ok_or(Fallback::Defer)?,
                (Some(p), _, false) => Bson::Double(*p),
                _ => Bson::Null,
            });
            continue;
        }
        decimal_out |= decimal_in;
        // The decimal accumulator, which every row advances.
        let xd = decimal::from_bson(&v).ok_or(Fallback::Defer)?;
        prev_dec = Some(match &prev_dec {
            None => xd,
            Some(p) => decimal::add(
                &decimal::mul(&xd, &alpha_dec).ok_or(Fallback::Defer)?,
                &decimal::mul(p, &one_minus_dec).ok_or(Fallback::Defer)?,
            )
            .ok_or(Fallback::Defer)?,
        });
        let avg = prev_dec.as_ref().expect("just set");
        if decimal_out {
            out.push(decimal::to_bson(avg).ok_or(Fallback::Defer)?);
        } else {
            // mongod's double answer is the DECIMAL average converted, not a
            // double computation: `{N: 2}` over `[10, 0.1]` answers `3.4`,
            // where the same steps in IEEE doubles answer
            // `3.400000000000001` (14 of 1,170 swept shapes differed that way
            // before this; 0 after -- 2026-11-06).
            let d = decimal::to_string(avg)
                .parse::<f64>()
                .map_err(|_| Fallback::Defer)?;
            prev = Some(d);
            out.push(Bson::Double(d));
        }
    }
    Ok(out)
}

/// The smoothing factor as mongod builds it for the decimal accumulator: `N`
/// divides in Decimal128 (so `2/(N+1)` is exact when it terminates and 34
/// digits when it does not), while an `alpha` double converts at 15
/// significant digits. The two give different result scales, which is why the
/// double [`ema_alpha`] cannot stand in here (measured 2026-11-06).
fn ema_alpha_decimal(spec: &Document) -> R<decimal::Dec> {
    if let Some(n) = spec.get("N") {
        let n = match n {
            Bson::Int32(n) if *n >= 1 => i64::from(*n),
            Bson::Int64(n) if *n >= 1 => *n,
            _ => return Err(Fallback::Defer),
        };
        let two = decimal::parse("2").ok_or(Fallback::Defer)?;
        let denom = decimal::parse(&(n + 1).to_string()).ok_or(Fallback::Defer)?;
        decimal::div(&two, &denom).ok_or(Fallback::Defer)
    } else {
        match spec.get("alpha") {
            Some(a @ Bson::Double(_)) => decimal::from_bson(a).ok_or(Fallback::Defer),
            _ => Err(Fallback::Defer),
        }
    }
}

/// Per-slot output vector for the prefix/gap-fill window operators, mirroring
/// `_compute_window_vector`. `$expMovingAvg` needs `arg` as a `{input, N|alpha}`
/// doc; `$locf` / `$linearFill` take `arg` as the input expression directly.
fn window_vector(
    op: &str,
    slots: &[usize],
    docs: Docs,
    arg: &Bson,
    sort_field: Option<&str>,
    vars: &Vars,
) -> R<Vec<Bson>> {
    match op {
        "$expMovingAvg" => ema_values(slots, docs, arg.as_document().ok_or(Fallback::Defer)?, vars),
        "$locf" => locf_values(slots, docs, arg, vars),
        "$linearFill" => {
            linear_fill_values(slots, docs, arg, sort_field.ok_or(Fallback::Defer)?, vars)
        }
        _ => Err(Fallback::Defer),
    }
}

/// `$locf` — last observation of `expr` carried forward over the sorted
/// partition; leading nulls (before the first non-null) stay null.
fn locf_values(slots: &[usize], docs: Docs, expr: &Bson, vars: &Vars) -> R<Vec<Bson>> {
    let mut out = Vec::with_capacity(slots.len());
    let mut last: Option<Bson> = None;
    for &i in slots {
        let v = expressions::evaluate(&*docs.at(i)?, expr, vars)?;
        if matches!(v, Bson::Null) {
            out.push(last.clone().unwrap_or(Bson::Null));
        } else {
            last = Some(v.clone());
            out.push(v);
        }
    }
    Ok(out)
}

/// `$linearFill` (`window_function_exec_linear_fill.cpp`, r8.2.1): each
/// null between two known points is `y1 + (x - x1) * ((y2 - y1) / (x2 - x1))`
/// in mongod's value arithmetic, so a date sortBy interpolates by its
/// millisecond differences. Leading and trailing nulls stay null.
fn linear_fill_values(
    slots: &[usize],
    docs: Docs,
    expr: &Bson,
    sort_field: &str,
    vars: &Vars,
) -> R<Vec<Bson>> {
    let mut ys: Vec<Bson> = Vec::with_capacity(slots.len());
    let mut xs: Vec<Bson> = Vec::with_capacity(slots.len());
    let mut last: Option<Bson> = None;
    let datelike = |v: &Bson| {
        matches!(
            v,
            Bson::DateTime(_) | Bson::Timestamp(_) | Bson::ObjectId(_)
        )
    };
    for &i in slots {
        let y = expressions::evaluate(&*docs.at(i)?, expr, vars)?;
        if !(is_numeric(&y) || matches!(y, Bson::Null | Bson::Undefined)) {
            return Err(Fallback::mongo(
                14,
                format!(
                    "Value to be filled must be numeric or nullish, but found {}",
                    crate::query::bson_type_name(&y)
                ),
            ));
        }
        let x = field_value(&*docs.at(i)?, sort_field);
        if !(is_numeric(&x) || datelike(&x)) {
            return Err(Fallback::mongo(
                14,
                format!(
                    "Value of the sortBy field must be numeric or a date, but found {}",
                    crate::query::bson_type_name(&x)
                ),
            ));
        }
        if let Some(prev) = &last {
            if order::cmp(prev, &x) == Ordering::Equal {
                return Err(Fallback::mongo(
                    6050106,
                    "There can be no repeated values in the sort field in the same partition",
                ));
            }
            if !((datelike(prev) && datelike(&x)) || (is_numeric(prev) && is_numeric(&x))) {
                return Err(Fallback::mongo(
                    14,
                    format!(
                        "Conflicting sort value types, previously received type {}, but found {}",
                        crate::query::bson_type_name(prev),
                        crate::query::bson_type_name(&x)
                    ),
                ));
            }
        }
        last = Some(x.clone());
        xs.push(x);
        ys.push(y);
    }
    let known: Vec<usize> = (0..ys.len())
        .filter(|&i| !matches!(ys[i], Bson::Null | Bson::Undefined))
        .collect();
    let mut out = ys.clone();
    for w in known.windows(2) {
        let (a, b) = (w[0], w[1]);
        for i in (a + 1)..b {
            let slope = value_arith(
                "$divide",
                &value_arith("$subtract", &ys[b], &ys[a])?,
                &value_arith("$subtract", &xs[b], &xs[a])?,
            )?;
            let offset = value_arith(
                "$multiply",
                &value_arith("$subtract", &xs[i], &xs[a])?,
                &slope,
            )?;
            out[i] = value_arith("$add", &ys[a], &offset)?;
        }
    }
    // A null that no known point bounds stays null, a missing one included.
    for v in out.iter_mut() {
        if matches!(v, Bson::Undefined) {
            *v = Bson::Null;
        }
    }
    Ok(out)
}

/// A numeric BSON value as `f64` (int / long / double, never bool / Decimal128 —
/// matching the pure `_is_number`). `None` otherwise.
fn as_number(v: &Bson) -> Option<f64> {
    match v {
        Bson::Int32(n) => Some(*n as f64),
        Bson::Int64(n) => Some(*n as f64),
        Bson::Double(d) => Some(*d),
        _ => None,
    }
}

/// Fixed-duration `unit` → milliseconds, for `range` windows with a time `unit`.
/// Variable-length `month` / `quarter` / `year` (and any unknown unit) → `None`,
/// which makes the range window defer to Python. Mirrors `_WINDOW_UNIT_MS`.
fn window_unit_ms(unit: &str) -> Option<i64> {
    match unit {
        "week" => Some(604_800_000),
        "day" => Some(86_400_000),
        "hour" => Some(3_600_000),
        "minute" => Some(60_000),
        "second" => Some(1_000),
        "millisecond" => Some(1),
        _ => None,
    }
}

/// The per-slot sortBy values for a range window: `Some` only for a single
/// **ascending** sort field whose values are all numeric (the shape range
/// windows support); anything else → `None`, which makes a range window defer.
fn range_values(slots: &[usize], docs: Docs, sort_by: Option<&Document>) -> R<Option<Vec<f64>>> {
    sort_axis(slots, docs, sort_by, &as_number)
}

/// Each of a partition's single ascending sort values as `read` takes it, or
/// `None` where the sort is another or a value is none of its.
fn sort_axis(
    slots: &[usize],
    docs: Docs,
    sort_by: Option<&Document>,
    read: &dyn Fn(&Bson) -> Option<f64>,
) -> R<Option<Vec<f64>>> {
    let Some((field, Bson::Int32(1) | Bson::Int64(1))) = sort_by
        .filter(|sb| sb.len() == 1)
        .and_then(|sb| sb.iter().next())
    else {
        return Ok(None);
    };
    let mut out = Vec::with_capacity(slots.len());
    for &i in slots {
        let Some(x) = read(&field_value(&*docs.at(i)?, field)) else {
            return Ok(None);
        };
        out.push(x);
    }
    Ok(Some(out))
}

/// The per-slot epoch-millis of a single **ascending** `DateTime` sortBy field —
/// the x-axis a time-`unit` range window offsets against. `None` unless the sort
/// is a single ascending field whose values are *all* dates. Mirrors the Python
/// `range_date_ms` branch; kept separate from `range_values` (raw dates) so the
/// non-range window ops keep deferring on a non-numeric sortBy.
fn range_dates(slots: &[usize], docs: Docs, sort_by: Option<&Document>) -> R<Option<Vec<f64>>> {
    let millis = |v: &Bson| match v {
        Bson::DateTime(dt) => Some(dt.timestamp_millis() as f64),
        _ => None,
    };
    Ok(sort_axis(slots, docs, sort_by, &millis)?.filter(|dates| !dates.is_empty()))
}

/// Inclusive `(low, high)` value-window indices: rows whose (ascending) sortBy
/// value falls in `[cur + lo, cur + hi]`. Bounds: `"unbounded"` → open,
/// numeric offset → `cur + b * unit_ms`, and `"current"` → the document
/// answered itself, not its sort value: mongod's `getEndpointsRangeBased`
/// takes `"current"` as offset 0 from the current document, so a document
/// tied with it on the sort key lies outside a `["unbounded", "current"]`
/// window when it sorts after it (mongod 8.2.11, RM-508). A fixed-duration
/// time `unit` scales the offset and pins the x-axis to the date sortBy's epoch
/// millis (`range_dates`). mongod's rule holds both ways: `unit` requires a date
/// sortBy, a date sortBy requires `unit`. A variable-length `unit`
/// (month/quarter/year) moves the document's own date by that many calendar
/// units, as `$dateAdd` does, the day clamped to the month's last (measured
/// 8.2.11, 2026-12-20: these were refused). A missing single-ascending sort
/// or a non-numeric bound → defer.
fn range_window_bounds(
    slot: usize,
    n: usize,
    window: &Document,
    range_vals: Option<Axis>,
    range_dates: Option<Axis>,
) -> R<(i64, i64)> {
    let mut calendar: Option<&str> = None;
    let (unit_ms, axis): (f64, Axis) = match window.get("unit") {
        Some(Bson::String(u)) if matches!(u.as_str(), "month" | "quarter" | "year") => {
            calendar = Some(u.as_str());
            (1.0, range_dates.ok_or(Fallback::Defer)?)
        }
        Some(Bson::String(u)) => {
            // `unit` requires a date sortBy.
            (
                window_unit_ms(u).ok_or(Fallback::Defer)? as f64,
                range_dates.ok_or(Fallback::Defer)?,
            )
        }
        Some(_) => return Err(Fallback::Defer), // non-string unit → defer
        None => {
            // A date sortBy requires a `unit`.
            if range_dates.is_some() {
                return Err(Fallback::Defer);
            }
            (1.0, range_vals.ok_or(Fallback::Defer)?)
        }
    };
    let bounds = match window.get("range") {
        Some(Bson::Array(b)) if b.len() == 2 => b,
        _ => return Err(Fallback::Defer),
    };
    let vals = axis.values;
    let cur = vals[slot];
    let is_current = |b: &Bson| matches!(b, Bson::String(s) if s == "current");
    let edge = |b: &Bson| -> R<Option<f64>> {
        match b {
            // `"current"` is a position, set below, not a value.
            Bson::String(s) if s == "unbounded" || s == "current" => Ok(None),
            _ => match (calendar, as_number(b)) {
                (Some(unit), Some(x)) => {
                    crate::expressions::shift_date(cur as i64, unit, x as i128)
                        .map(|at| Some(at as f64))
                        .ok_or(Fallback::Defer)
                }
                (None, Some(x)) => Ok(Some(cur + x * unit_ms)),
                (_, None) => Err(Fallback::Defer),
            },
        }
    };
    let lo = edge(&bounds[0])?;
    let hi = edge(&bounds[1])?;
    let (mut low, mut high) = (0i64, n as i64 - 1);
    if axis.rising {
        if let Some(l) = lo {
            low = vals.partition_point(|v| *v < l) as i64;
        }
        if let Some(h) = hi.filter(|h| !h.is_nan()) {
            high = vals.partition_point(|v| *v <= h) as i64 - 1;
        }
    } else {
        while (low as usize) < n && lo.is_some_and(|l| vals[low as usize] < l) {
            low += 1;
        }
        while high >= 0 && hi.is_some_and(|h| vals[high as usize] > h) {
            high -= 1;
        }
    }
    if is_current(&bounds[0]) {
        low = slot as i64;
    }
    if is_current(&bounds[1]) {
        high = slot as i64;
    }
    Ok((low, high))
}

// ------------------------------------------------------------- WindowBounds --

/// A `BSONElement` of an array as mongod's message prints it.
fn bounds_text(v: &Bson) -> String {
    match v {
        Bson::String(s) => format!("\"{s}\""),
        Bson::Int32(i) => i.to_string(),
        Bson::Int64(i) => i.to_string(),
        Bson::Double(d) => d.to_string(),
        Bson::Array(a) if a.is_empty() => "[]".to_string(),
        Bson::Array(a) => format!(
            "[ {} ]",
            a.iter().map(bounds_text).collect::<Vec<_>>().join(", ")
        ),
        other => other.to_string(),
    }
}

/// `Value::integral()` of a window bound: a number with no fraction that
/// fits a long.
fn integral_bound(v: &Bson) -> Option<i64> {
    match v {
        Bson::Int32(i) => Some(i64::from(*i)),
        Bson::Int64(i) => Some(*i),
        Bson::Double(d) if d.fract() == 0.0 && d.abs() < 9.2e18 => Some(*d as i64),
        Bson::Decimal128(_) => as_number(v)
            .filter(|d| d.fract() == 0.0 && d.abs() < 9.2e18)
            .map(|d| d as i64),
        _ => None,
    }
}

/// Whether mongod has a window function of this name.
fn is_window_function(op: &str) -> bool {
    RANK_FUNCS.contains(&op)
        || PREFIX_OPS.contains(&op)
        || COVARIANCE_OPS.contains(&op)
        || matches!(op, "$shift" | "$derivative" | "$integral" | MIN_MAX_SCALER)
        || (group::is_accumulator(op) && !matches!(op, "$mergeObjects" | "$accumulator"))
}

/// What mongod refuses of the fields one output is written with. Each
/// function's own parser reads them, in the order they stand, and words the
/// refusal its own way (measured 8.2.11, 2026-12-28).
fn output_field_refusal(name: &str, spec: &Bson) -> Option<(i32, String)> {
    let refuse = |message: String| Some((9, message));
    let Bson::Document(fs) = spec else {
        return refuse(format!("The field '{name}' must be an object"));
    };
    let Some(op) = fs.keys().find(|k| k.starts_with('$')) else {
        let first = fs.keys().next().map(|k| format!(", {k}"));
        return refuse(format!(
            "Expected a $-prefixed window function{}",
            first.unwrap_or_default()
        ));
    };
    let op = op.as_str();
    if !is_window_function(op) {
        return refuse(format!("Unrecognized window function, {op}"));
    }
    if RANK_FUNCS.contains(&op) {
        return (fs.len() != 1).then(|| {
            (
                5371601,
                "Rank style window functions take no other arguments".to_string(),
            )
        });
    }
    if op == "$expMovingAvg" {
        return (fs.len() != 1)
            .then(|| {
                refuse(format!(
                    "{op} must have exactly one argument that is an object"
                ))
            })
            .flatten();
    }
    let gap_fill = matches!(op, "$locf" | "$linearFill");
    let own_words = matches!(
        op,
        "$derivative"
            | "$integral"
            | "$firstN"
            | "$lastN"
            | "$minN"
            | "$maxN"
            | "$top"
            | "$topN"
            | "$bottom"
            | "$bottomN"
            | "$median"
            | "$percentile"
    );
    for (key, value) in fs {
        match (key.as_str(), value) {
            (key, _) if key == op => {}
            ("window", _) if op == "$shift" => {
                return refuse("$shift does not accept a 'window' field".into())
            }
            ("window", _) if gap_fill => {}
            ("window", Bson::Document(w)) => {
                if w.keys()
                    .any(|k| !matches!(k.as_str(), "documents" | "range" | "unit"))
                {
                    return refuse(
                        "'window' field can only contain 'documents' as the only argument or \
                         'range' with an optional 'unit' field"
                            .into(),
                    );
                }
            }
            // `$minMaxScaler`'s parser refuses the rest itself.
            _ if op == MIN_MAX_SCALER => {}
            ("window", _) => return refuse("'window' field must be an object".into()),
            (other, _) if own_words => {
                return refuse(format!("{op} got unexpected argument: {other}"))
            }
            (other, _) if is_window_function(other) => {
                let many = if op == "$shift" { "multiple" } else { "two" };
                return refuse(format!(
                    "Cannot specify {many} functions in window function spec"
                ));
            }
            (other, _) => {
                return refuse(format!(
                    "Window function found an unknown argument: {other}"
                ))
            }
        }
    }
    (gap_fill && fs.contains_key("window"))
        .then(|| (9, format!("'window' field is not allowed in {op}")))
}

/// mongod's `WindowBounds::parse` (`window_bounds.cpp`, r8.2.11): the
/// refusals it makes of a `window`, and the window with each numeric bound
/// evaluated to the constant it is -- an integer for a `documents` bound,
/// as `coerceToInt` leaves it -- so the rest of the stage reads plain
/// numbers. The refusals about the sort (a range window needs one ascending
/// field) are the stage's, made once the whole spec is read.
fn parse_window_bounds(w: &Document, sort_by: Option<&Document>, vars: &Vars) -> R<Document> {
    let refuse = |message: String| Fallback::mongo(9, message).bare();
    let (documents, range, unit) = (w.get("documents"), w.get("range"), w.get("unit"));
    if documents.is_some() && range.is_some() {
        return Err(refuse(
            "Window bounds can specify either 'documents' or 'unit', not both.".into(),
        ));
    }
    if range.is_none() && unit.is_some() {
        return Err(refuse(
            "Window bounds can only specify 'unit' with range-based bounds.".into(),
        ));
    }
    let Some((kind, bounds)) = documents
        .map(|d| ("documents", d))
        .or(range.map(|r| ("range", r)))
    else {
        if !w.is_empty() {
            return Err(refuse(
                "'window' field can only contain 'documents' as the only argument or 'range' \
                 with an optional 'unit' field"
                    .into(),
            ));
        }
        return Ok(w.clone());
    };
    let pair = match bounds {
        Bson::Array(a) if a.len() == 2 => (&a[0], &a[1]),
        other => {
            return Err(refuse(format!(
                "Window bounds must be a 2-element array: {kind}: {}",
                bounds_text(other)
            )))
        }
    };
    // One bound: `"unbounded"` / `"current"` as written, or a constant that
    // `number` accepts.
    let bound = |b: &Bson, number: &dyn Fn(Bson) -> R<Bson>| -> R<Bson> {
        match b {
            Bson::String(s) if s == "unbounded" || s == "current" => Ok(b.clone()),
            Bson::String(_) => Err(refuse(
                "Window bounds must be 'unbounded', 'current', or a number.".into(),
            )),
            other => {
                if !crate::aggregate::is_constant_expression(other, &[]) {
                    return Err(refuse(
                        "Window bounds expression must be a constant.".into(),
                    ));
                }
                number(expressions::evaluate(&Document::new(), other, vars)?)
            }
        }
    };
    let (lower, upper);
    let mut out = Document::new();
    if kind == "documents" {
        if w.len() != 1 {
            return Err(refuse(
                "'window' field that specifies documents cannot have other fields".into(),
            ));
        }
        let int = |v: Bson| -> R<Bson> {
            match integral_bound(&v) {
                Some(i) => Ok(Bson::Int32(
                    i.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
                )),
                None => Err(refuse(
                    "Numeric document-based bounds must be an integer".into(),
                )),
            }
        };
        lower = bound(pair.0, &int)?;
        upper = bound(pair.1, &int)?;
    } else if let Some(unit) = unit {
        if w.len() != 2 {
            return Err(refuse(
                "'window' field that specifies unit cannot have other fields besides 'range'"
                    .into(),
            ));
        }
        let Bson::String(name) = unit else {
            return Err(refuse("'unit' must be a string".into()));
        };
        // `parseTimeUnit`, before the bounds are read (measured 8.2.11).
        if window_unit_ms(name).is_none() && !matches!(name.as_str(), "month" | "quarter" | "year")
        {
            return Err(refuse(format!("unknown time unit value: {name}")));
        }
        let whole = |v: Bson| -> R<Bson> {
            if integral_bound(&v).is_some() {
                Ok(v)
            } else {
                Err(refuse(
                    "With 'unit', range-based bounds must be an integer".into(),
                ))
            }
        };
        lower = bound(pair.0, &whole)?;
        upper = bound(pair.1, &whole)?;
    } else {
        if w.len() != 1 {
            return Err(refuse(
                "'window' field that specifies range cannot have other fields besides 'unit'"
                    .into(),
            ));
        }
        let number = |v: Bson| -> R<Bson> {
            if is_numeric(&v) {
                Ok(v)
            } else {
                Err(refuse(
                    "Range-based bounds expression must be a number".into(),
                ))
            }
        };
        lower = bound(pair.0, &number)?;
        upper = bound(pair.1, &number)?;
    }
    // The bounds run forward: `"current"` is 0, and two numbers are in order.
    let zero = |b: &Bson| match b {
        Bson::String(s) if s == "current" => Some(Bson::Int32(0)),
        Bson::String(_) => None,
        n => Some(n.clone()),
    };
    if let (Some(l), Some(u)) = (zero(&lower), zero(&upper)) {
        if order::cmp(&l, &u) == Ordering::Greater {
            return Err(Fallback::mongo(
                5339900,
                format!(
                    "Lower bound must not exceed upper bound: [{}, {}]",
                    bounds_text(&l),
                    bounds_text(&u)
                ),
            )
            .bare());
        }
    }
    if kind == "documents" {
        let unbounded = |b: &Bson| matches!(b, Bson::String(s) if s == "unbounded");
        if !(unbounded(&lower) && unbounded(&upper)) && sort_by.is_none() {
            return Err(Fallback::mongo(5339901, "Document-based bounds require a sortBy").bare());
        }
    }
    out.insert(kind, vec![lower, upper]);
    if let Some(unit) = unit {
        out.insert("unit", unit.clone());
    }
    Ok(out)
}

// ----------------------------------------------------------- $minMaxScaler --

/// The window function `$minMaxScaler` (mongod 8.2).
const MIN_MAX_SCALER: &str = "$minMaxScaler";

/// `sizeof(min_max_scaler::MinAndMax)` (`window_function_min_max_scaler_util.h`,
/// r8.2.11): two `Value`s and a `bool`, padded to the `Value`'s 8-byte
/// alignment -- nothing from the standard library, so every build's. A
/// removable `$minMaxScaler` (`WindowFunctionMinMaxScaler`) is a
/// `WindowFunctionMinMaxCommon`, the base `$min` and `$max` are, with one
/// more of them (the output domain), and a left-unbounded one
/// (`WindowFunctionExecMinMaxScaler[Range]NonRemovable`) holds two, the
/// domain's and the window's: `getMemUsage()` is `sizeof(MinAndMax) * 2`
/// whatever the window.
const MIN_AND_MAX: usize = 2 * crate::memlimit::VALUE + 8;

/// The refusals `$minMaxScaler`'s parser makes from the spec alone, and the
/// parts of it: the function's own document, its `window`, and its output
/// domain `(sMin, sMax)` (`ExpressionMinMaxScaler::parse`,
/// `window_function_expression.cpp`, r8.2.11).
///
/// `MinMaxScalerSpec` is a strict IDL struct, parsed field by field in
/// document order: a type mismatch or an unknown field is raised as it is
/// met, a missing required field once the document is done (a `null` is no
/// value for either). Then the window's bounds, which must include the
/// current document, then the arguments.
fn min_max_scaler_spec<'a>(
    fs: &'a Document,
    parsed: Option<&'a R<Document>>,
    vars: &Vars,
) -> R<(&'a Bson, Option<&'a Document>, (Bson, Bson))> {
    let refuse = |code: i32, message: String| Err(Fallback::mongo(code, message).bare());
    let mut function: Option<&'a Document> = None;
    let mut window: Option<&'a Document> = None;
    for (key, value) in fs {
        match (key.as_str(), value) {
            (MIN_MAX_SCALER | "window", Bson::Null) => {}
            (MIN_MAX_SCALER, Bson::Document(d)) => {
                min_max_scaler_idl(d)?;
                function = Some(d);
            }
            ("window", Bson::Document(_)) => {
                window = match parsed {
                    Some(Ok(w)) => Some(w),
                    Some(Err(refusal)) => return Err(refusal.clone()),
                    None => return Err(Fallback::Defer),
                }
            }
            (MIN_MAX_SCALER | "window", other) => {
                return refuse(
                    14,
                    format!(
                        "BSON field 'root.{key}' is the wrong type '{}', expected type 'object'",
                        crate::query::bson_type_name(other)
                    ),
                )
            }
            _ => {
                return refuse(
                    40415,
                    format!("BSON field 'root.{key}' is an unknown field."),
                )
            }
        }
    }
    let Some(function) = function else {
        return refuse(
            40414,
            "BSON field 'root.$minMaxScaler' is missing but a required field".to_string(),
        );
    };
    if let Some(w) = window {
        min_max_scaler_bounds(w)?;
    }
    let domain = min_max_scaler_domain(function, vars)?;
    let arg = fs.get(MIN_MAX_SCALER).ok_or(Fallback::Defer)?;
    Ok((arg, window, domain))
}

/// `MinMaxScalerFunctionSpec`: `input` (any, required), `min` and `max`
/// (any, optional), nothing else.
fn min_max_scaler_idl(d: &Document) -> R<()> {
    let refuse = |code: i32, message: String| Err(Fallback::mongo(code, message).bare());
    for key in d.keys() {
        if !["input", "min", "max"].contains(&key.as_str()) {
            return refuse(
                40415,
                format!("BSON field 'root.{MIN_MAX_SCALER}.{key}' is an unknown field."),
            );
        }
    }
    if !d.contains_key("input") {
        return refuse(
            40414,
            format!("BSON field 'root.{MIN_MAX_SCALER}.input' is missing but a required field"),
        );
    }
    Ok(())
}

/// A window's bounds must leave the current document in it: a lower bound
/// of 0 or less and an upper one of 0 or more, where a bound is a number
/// (`"current"` and `"unbounded"` always do). The message prints the bound
/// as `std::to_string(double)` does, six decimals.
fn min_max_scaler_bounds(w: &Document) -> R<()> {
    let numeric = |b: &Bson, documents: bool| -> Option<f64> {
        match b {
            Bson::Int32(i) => Some(f64::from(*i)),
            Bson::Int64(i) => Some(*i as f64),
            // A `documents` bound is an integer; a whole double is taken as one.
            Bson::Double(d) if !documents || d.fract() == 0.0 => Some(*d),
            Bson::Decimal128(_) if !documents => as_number(b),
            _ => None,
        }
    };
    for kind in ["documents", "range"] {
        let Some(Bson::Array(bounds)) = w.get(kind) else {
            continue;
        };
        if bounds.len() != 2 {
            continue;
        }
        let documents = kind == "documents";
        if let Some(lower) = numeric(&bounds[0], documents).filter(|l| *l > 0.0) {
            return Err(Fallback::mongo(
                9,
                format!(
                    "Lower specified bound cannot be greater than 0 (the current doc), as \
                     $minMaxScaler must ensure that the current document being processed is \
                     always within the configured window. Lower specified bound = {lower:.6}"
                ),
            )
            .bare());
        }
        if let Some(upper) = numeric(&bounds[1], documents).filter(|u| *u < 0.0) {
            return Err(Fallback::mongo(
                9,
                format!(
                    "Upper specified bound cannot be less than 0 (the current doc), as \
                     $minMaxScaler must ensure that the current document being processed is \
                     always within the configured window. Upper specified bound = {upper:.6}"
                ),
            )
            .bare());
        }
    }
    Ok(())
}

/// `min` and `max`: both or neither, each a constant expression that is a
/// number, `max` the greater. The default domain is `[0, 1]` (ints).
fn min_max_scaler_domain(function: &Document, vars: &Vars) -> R<(Bson, Bson)> {
    let refuse = |message: String| Err(Fallback::mongo(9, message).bare());
    let (min, max) = (function.get("min"), function.get("max"));
    if min.is_some() != max.is_some() {
        return refuse(
            "Only one of 'min' and 'max' were specified as an argument to $minMaxScaler. \
             Neither or both must be specified"
                .to_string(),
        );
    }
    let (Some(min), Some(max)) = (min, max) else {
        return Ok((Bson::Int32(0), Bson::Int32(1)));
    };
    let constant = |name: &str, expr: &Bson| -> R<Bson> {
        if !crate::aggregate::is_constant_expression(expr, &[]) {
            return Err(Fallback::mongo(
                9,
                format!("'{name}' argument to $minMaxScaler must be a constant"),
            )
            .bare());
        }
        let value = expressions::evaluate(&Document::new(), expr, vars)?;
        if !is_numeric(&value) {
            return Err(Fallback::mongo(
                9,
                format!("'{name}' argument to $minMaxScaler must be a numeric type"),
            )
            .bare());
        }
        Ok(value)
    };
    let (min, max) = (constant("min", min)?, constant("max", max)?);
    if order::cmp(&min, &max) != Ordering::Less {
        return refuse(
            "the 'max' must be strictly greater than 'min', as arguments to $minMaxScaler"
                .to_string(),
        );
    }
    Ok((min, max))
}

/// A value the way `Value::nullish()` sees it: null, `undefined` or missing.
fn nullish(v: &Option<Bson>) -> bool {
    matches!(v, None | Some(Bson::Null) | Some(Bson::Undefined))
}

fn scaler_type_name(v: &Option<Bson>) -> &'static str {
    v.as_ref().map_or("missing", crate::query::bson_type_name)
}

/// One `$minMaxScaler` output's state along one partition: the inputs
/// evaluated so far, and the window's minimum and maximum as mongod keeps
/// them.
///
/// A window with no lower end (`WindowFunctionExecMinMaxScaler[Range]
/// NonRemovable`) tracks the least and greatest it has seen
/// (`MinAndMax::update`: a later equal value replaces neither, so the first
/// of equal values is the one whose type the arithmetic sees) and refuses a
/// value that is not a number as it enters (10487001 by documents, 10487004
/// by range). One that drops documents (`WindowFunctionMinMaxScaler`, a
/// `std::multiset` of every value that is not nullish) takes its least and
/// greatest off the ends of that set -- of equal values the oldest is the
/// least and the newest the greatest -- and refuses the current document's
/// value if it is not a number (10487000), a window holding one that is not
/// as the `MinAndMax` is made (9522903). The window's ends only move
/// forward, so a monotonic queue of each stands for the set.
#[derive(Default)]
struct ScalerState {
    /// The values read and still to be asked for, from the document at
    /// `from` on: one behind both the window and the current document is
    /// let go of, so what is held follows the window, not the partition.
    values: std::collections::VecDeque<Option<Bson>>,
    from: usize,
    /// How many values the window has taken in.
    entered: usize,
    /// Left unbounded: the least and greatest so far.
    seen: Option<(Bson, Bson)>,
    /// Dropping: the indices of the candidates for least and greatest, and
    /// of the values in the window that are not numbers.
    least: std::collections::VecDeque<usize>,
    greatest: std::collections::VecDeque<usize>,
    foreign: std::collections::VecDeque<usize>,
}

impl ScalerState {
    /// The output for the document at `pos`, its window `low..=high` of
    /// `slots`.
    #[allow(clippy::too_many_arguments)]
    fn answer(
        &mut self,
        c: &OutField,
        pos: usize,
        (low, high): (i64, i64),
        slots: &[usize],
        docs: Docs,
        range: bool,
        vars: &Vars,
    ) -> R<Bson> {
        let domain = c.scaler.as_ref().ok_or(Fallback::Defer)?;
        let input = c
            .arg
            .as_document()
            .and_then(|d| d.get("input"))
            .ok_or(Fallback::Defer)?;
        let (Ok(low), Ok(high)) = (usize::try_from(low), usize::try_from(high)) else {
            return Err(Fallback::Defer);
        };
        if high < low || high >= slots.len() {
            return Err(Fallback::Defer);
        }
        let removes = window_removes(c.window);
        while self.from + self.values.len() <= high {
            let doc = &docs.at(slots[self.from + self.values.len()])?;
            self.values
                .push_back(expressions::evaluate_field(doc, input, vars)?.into_value());
        }
        let from = self.from;
        while self.entered <= high {
            let i = self.entered;
            self.entered += 1;
            let v = &self.values[i - from];
            if !removes {
                let Some(n) = v.as_ref().filter(|v| is_numeric(v)) else {
                    return Err(Fallback::mongo(
                        if range { 10487004 } else { 10487001 },
                        format!(
                            "'input' argument to $minMaxScaler must evaluate to a numeric type, \
                             got: {}",
                            scaler_type_name(v)
                        ),
                    )
                    .exec());
                };
                self.seen = Some(match self.seen.take() {
                    None => (n.clone(), n.clone()),
                    Some((least, greatest)) => (
                        if order::cmp(&least, n) == Ordering::Greater {
                            n.clone()
                        } else {
                            least
                        },
                        if order::cmp(&greatest, n) == Ordering::Less {
                            n.clone()
                        } else {
                            greatest
                        },
                    ),
                });
                continue;
            }
            if nullish(v) {
                continue;
            }
            let Some(n) = v.as_ref().filter(|v| is_numeric(v)) else {
                self.foreign.push_back(i);
                continue;
            };
            while self.least.back().is_some_and(|&b| {
                self.values[b - from]
                    .as_ref()
                    .is_some_and(|b| order::cmp(b, n) == Ordering::Greater)
            }) {
                self.least.pop_back();
            }
            self.least.push_back(i);
            while self.greatest.back().is_some_and(|&b| {
                self.values[b - from]
                    .as_ref()
                    .is_some_and(|b| order::cmp(b, n) != Ordering::Greater)
            }) {
                self.greatest.pop_back();
            }
            self.greatest.push_back(i);
        }
        let current = self.values[pos - from].clone();
        let Some(current) = current.as_ref().filter(|v| is_numeric(v)) else {
            return Err(Fallback::mongo(
                if removes { 10487000 } else { 10487003 },
                format!(
                    "'input' argument to $minMaxScaler must evaluate to a numeric type, got: {}",
                    scaler_type_name(&current)
                ),
            )
            .exec());
        };
        let (least, greatest) = if removes {
            for queue in [&mut self.least, &mut self.greatest, &mut self.foreign] {
                while queue.front().is_some_and(|&i| i < low) {
                    queue.pop_front();
                }
            }
            if !self.foreign.is_empty() {
                return Err(Fallback::mongo(
                    9522903,
                    "min_max_scaler::MinAndMax must be provided with numeric Value types upon \
                     construction",
                )
                .exec());
            }
            let at = |queue: &std::collections::VecDeque<usize>| {
                queue
                    .front()
                    .and_then(|&i| self.values[i - from].clone())
                    .ok_or(Fallback::Defer)
            };
            (at(&self.least)?, at(&self.greatest)?)
        } else {
            self.seen.clone().ok_or(Fallback::Defer)?
        };
        // The next answer's window starts no earlier than this one's.
        let needed = if removes { low.min(pos + 1) } else { pos + 1 };
        while self.from < needed && self.values.pop_front().is_some() {
            self.from += 1;
        }
        // The current document is always in its window, so it lies between
        // the window's ends; when they are equal there is no range to scale
        // into, and the answer is the domain's least (`computeResult`).
        if order::cmp(&least, &greatest) == Ordering::Equal {
            return Ok(domain.0.clone());
        }
        let unscaled = value_arith(
            "$divide",
            &value_arith("$subtract", current, &least)?,
            &value_arith("$subtract", &greatest, &least)?,
        )?;
        let span = value_arith("$subtract", &domain.1, &domain.0)?;
        value_arith(
            "$add",
            &value_arith("$multiply", &unscaled, &span)?,
            &domain.0,
        )
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    use crate::memlimit::{self, Budgets};
    use bson::{bson, doc};

    fn docs() -> Vec<Document> {
        (0..100i32)
            .map(|i| doc! {"_id": i, "k": i % 7, "n": i * 2, "s": "x".repeat(300 + i as usize)})
            .collect()
    }

    /// `$setWindowFields` over `docs()` under `budget`, with `allowDiskUse:
    /// false` and a `{_id: 1, t: 1}` projection after it.
    fn run(spec: &Bson, budget: usize) -> R<()> {
        let _b = memlimit::with_budgets(Budgets {
            window_fields: budget,
            ..Default::default()
        });
        let _d = memlimit::allow_disk_use(false);
        let downstream = ["_id", "t"].map(String::from).into_iter().collect();
        set_window_fields_each(
            spec,
            docs(),
            &Vars::new(),
            Some(&downstream),
            None,
            None,
            &mut |_| Ok(()),
        )
    }

    /// The least budget `spec` runs under, and the refusal one byte below.
    fn least(spec: Bson) -> (usize, String) {
        let (mut lo, mut hi) = (1, 400_000);
        while hi - lo > 1 {
            let mid = (lo + hi) / 2;
            if run(&spec, mid).is_ok() {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        let refusal = run(&spec, lo).expect_err("refused below the least budget");
        (hi, format!("{refusal:?}"))
    }

    fn window(output: Bson, partitioned: bool) -> Bson {
        let mut spec = doc! {"sortBy": {"n": 1}, "output": {"t": output}};
        if partitioned {
            spec.insert("partitionBy", "$k");
        }
        Bson::Document(spec)
    }

    /// What mongod 8.2.11's partition iterator has read once it answers
    /// each output (2026-11-10, RM-326): one ahead of a rank or running
    /// total, the window's upper end, and a partition's total its whole
    /// partition and the next one's first document.
    #[test]
    fn a_window_reads_what_its_iterator_asks_for() {
        let docs: Vec<Document> = (0..7)
            .map(|i| doc! {"_id": i, "k": i / 3, "n": i})
            .collect();
        let reads = |output: Bson, partitioned: bool| {
            let mut reads = Vec::new();
            set_window_fields_each(
                &window(output, partitioned),
                docs.clone(),
                &Vars::new(),
                None,
                None,
                Some(&mut reads),
                &mut |_| Ok(()),
            )
            .unwrap();
            reads
        };
        assert_eq!(reads(bson!({"$rank": {}}), false), [2, 3, 4, 5, 6, 7, 8]);
        let ahead = bson!({"$sum": "$n", "window": {"documents": [-1, 2]}});
        assert_eq!(reads(ahead, false), [3, 4, 5, 6, 7, 8, 8]);
        assert_eq!(reads(bson!({"$sum": "$n"}), false), [8; 7]);
        assert_eq!(reads(bson!({"$sum": "$n"}), true), [4, 4, 4, 7, 7, 7, 8]);
        assert_eq!(reads(bson!({"$rank": {}}), true), [2, 3, 4, 5, 6, 7, 8]);
    }

    /// `$_internalSetWindowFields` takes its input as it comes: a partition
    /// is a run of one key (mongod 8.2.1, 2026-11-08, RM-328).
    #[test]
    fn the_internal_stage_partitions_runs_of_a_key() {
        let docs: Vec<Document> = [1, 2, 1, 2, 2, 1]
            .iter()
            .enumerate()
            .map(|(i, k)| doc! {"_id": i as i32, "k": *k, "n": i as i32})
            .collect();
        let spec = Bson::Document(doc! {
            "partitionBy": "$k",
            "sortBy": {"n": -1},
            "output": {"t": {"$sum": "$n"}},
        });
        let mut out = Vec::new();
        internal_set_window_fields_each(&spec, docs, &Vars::new(), None, None, None, &mut |d| {
            out.push(d);
            Ok(())
        })
        .unwrap();
        let totals: Vec<(i32, i32)> = out
            .iter()
            .map(|d| (d.get_i32("_id").unwrap(), d.get_i32("t").unwrap()))
            .collect();
        assert_eq!(totals, [(0, 0), (1, 1), (2, 2), (3, 7), (4, 7), (5, 5)]);
    }

    /// `$_internalSetWindowFields` ranks by the sort key each document
    /// came with, not by its `sortBy`, and with none every document ties
    /// (mongod 8.2.1 and 8.2.11, 2026-11-10, RM-410). The key goes back on
    /// each document for the stages after.
    #[test]
    fn the_internal_stage_ranks_by_the_sort_key_it_was_given() {
        let ranks = |keys: &[Option<Bson>]| {
            let docs: Vec<Document> = [3, 1, 2, 2, 5]
                .iter()
                .zip(keys)
                .enumerate()
                .map(|(i, (n, key))| {
                    let mut d = doc! {"_id": i as i32, "n": *n};
                    if let Some(key) = key {
                        d.insert(SORT_KEY_FIELD, key.clone());
                    }
                    d
                })
                .collect();
            let spec = Bson::Document(doc! {
                "sortBy": {"n": 1},
                "output": {"r": {"$rank": {}}, "d": {"$denseRank": {}}},
            });
            let mut out = Vec::new();
            internal_set_window_fields_each(
                &spec,
                docs,
                &Vars::new(),
                None,
                None,
                None,
                &mut |d| {
                    out.push(d);
                    Ok(())
                },
            )
            .unwrap();
            out
        };
        let none = ranks(&[None, None, None, None, None]);
        let got: Vec<(i32, i32)> = none
            .iter()
            .map(|d| (d.get_i32("r").unwrap(), d.get_i32("d").unwrap()))
            .collect();
        assert_eq!(got, [(1, 1); 5]);
        assert!(none.iter().all(|d| !d.contains_key(SORT_KEY_FIELD)));

        // A `$sort` on another field: ties follow its key, and an empty
        // array's (`undefined`) is not a null's.
        let keys = [
            bson!([0]),
            bson!([0]),
            Bson::Array(vec![Bson::Undefined]),
            bson!([null]),
            bson!([null]),
        ];
        let sorted = ranks(&keys.clone().map(Some));
        let got: Vec<(i32, i32)> = sorted
            .iter()
            .map(|d| (d.get_i32("r").unwrap(), d.get_i32("d").unwrap()))
            .collect();
        assert_eq!(got, [(1, 1), (1, 1), (3, 2), (4, 3), (4, 3)]);
        let back: Vec<&Bson> = sorted
            .iter()
            .map(|d| d.get(SORT_KEY_FIELD).unwrap())
            .collect();
        assert_eq!(back, keys.iter().collect::<Vec<_>>());
    }

    /// A document with no sort key at all is refused as the rank reaches
    /// it, `$documentNumber` too, after the documents before it are out
    /// (mongod 8.2.11, 2026-11-13, RM-522); a stage that numbers nothing
    /// passes it on.
    #[test]
    fn a_rank_refuses_a_document_with_no_sort_key() {
        let run = |output: Document| {
            let docs = vec![
                doc! {"_id": 0},
                doc! {"_id": 1, NO_SORT_KEY_FIELD: true},
                doc! {"_id": 2},
            ];
            let spec = Bson::Document(doc! { "sortBy": {"_id": 1}, "output": output });
            let mut out = Vec::new();
            let r = internal_set_window_fields_each(
                &spec,
                docs,
                &Vars::new(),
                None,
                None,
                None,
                &mut |d| {
                    out.push(d);
                    Ok(())
                },
            );
            (r, out)
        };
        for f in ["$rank", "$denseRank", "$documentNumber"] {
            let (r, out) = run(doc! { "r": { f: {} } });
            match r {
                Err(Fallback::Mongo { code, message, .. }) => {
                    assert_eq!(code, 9973200);
                    assert_eq!(
                        message,
                        "Attempt to get sort key which has not been populated"
                    );
                }
                other => panic!("{f}: {other:?}"),
            }
            assert_eq!(out.len(), 1, "{f}");
        }
        let (r, out) = run(doc! { "s": { "$sum": 1 } });
        assert!(r.is_ok());
        assert_eq!(out.len(), 3);
    }

    /// mongod's iterator replaces its token by assigning a new one over the
    /// old, so it counts both for a moment (RM-510). Reading the next
    /// partition's first document counts this partition's key and that
    /// document with its key; starting that partition counts the document
    /// in the cache and in the old token, and the key twice. A `[0, 0]`
    /// `$first` keeps the document leaving its window, so with two
    /// documents a partition the read peaks at three documents and two
    /// keys, and with one the start at two of each (mongod 8.2.11:
    /// 428 and 296 for documents of 132 bytes, 2026-11-13).
    #[test]
    fn replacing_the_partition_token_counts_both() {
        let total = |per: i32| {
            let docs: Vec<Document> = (0..2 * per)
                .map(|i| doc! {"_id": i, "k": i / per, "n": i})
                .collect();
            let size = memlimit::document_size(&docs[0]);
            assert!(docs.iter().all(|d| memlimit::document_size(d) == size));
            let spec = window(
                bson!({"$first": "$n", "window": {"documents": [0, 0]}}),
                true,
            );
            let (_, report) = memlimit::captured(|| {
                set_window_fields_each(&spec, docs, &Vars::new(), None, None, None, &mut |_| Ok(()))
            });
            (report.windows[0].max_total_memory, size)
        };
        let (two, size) = total(2);
        assert_eq!(two, (3 * size + 2 * memlimit::VALUE) as i64);
        let (one, size) = total(1);
        assert_eq!(one, (2 * size + 2 * memlimit::VALUE) as i64);
    }

    /// A `$setWindowFields` passes the sort key each document came with
    /// on to the stages after, in its own output order, and holds it off
    /// the document while it runs, so `$$ROOT` does not show it (mongod
    /// 8.2.11, 2026-11-13, RM-520).
    #[test]
    fn a_window_carries_the_sort_key_it_was_given() {
        let docs: Vec<Document> = [3, 1, 2]
            .iter()
            .enumerate()
            .map(|(i, n)| doc! {"_id": i as i32, "n": *n, SORT_KEY_FIELD: [i as i32 * 10]})
            .collect();
        let spec = Bson::Document(doc! {
            "sortBy": {"n": 1},
            "output": {"all": {"$push": "$$ROOT"}},
        });
        let mut out = Vec::new();
        set_window_fields_each(&spec, docs, &Vars::new(), None, None, None, &mut |d| {
            out.push(d);
            Ok(())
        })
        .unwrap();
        let keys: Vec<(i32, &Bson)> = out
            .iter()
            .map(|d| (d.get_i32("_id").unwrap(), d.get(SORT_KEY_FIELD).unwrap()))
            .collect();
        assert_eq!(
            keys,
            [(1, &bson!([10])), (2, &bson!([20])), (0, &bson!([0]))]
        );
        let roots = out[0].get_array("all").unwrap();
        assert!(roots
            .iter()
            .all(|r| !r.as_document().unwrap().contains_key(SORT_KEY_FIELD)));
    }

    /// What `explain` lists for the stage: each function's most and the
    /// stage's, with the moment the cache passes its budget before it
    /// spills (mongod 8.2.1, 2026-11-08, RM-328).
    #[test]
    fn a_window_reports_its_memory_at_its_peak() {
        let spec = window(bson!({"$first": "$n"}), false);
        let (_, report) = memlimit::captured(|| {
            set_window_fields_each(&spec, docs(), &Vars::new(), None, None, None, &mut |_| {
                Ok(())
            })
        });
        let total: usize = docs().iter().map(memlimit::document_size).sum();
        let stats = &report.windows[0];
        assert_eq!(stats.max_function_memory, [("t".to_string(), 0)]);
        assert_eq!(stats.max_total_memory, total as i64);
        assert_eq!(stats.spills, 0);
        let (_, report) = memlimit::captured(|| {
            let _b = memlimit::with_budgets(Budgets {
                window_fields: 10_000,
                ..Default::default()
            });
            set_window_fields_each(&spec, docs(), &Vars::new(), None, None, None, &mut |_| {
                Ok(())
            })
        });
        let stats = &report.windows[0];
        assert!(stats.spills > 0);
        assert!(stats.max_total_memory > 10_000, "{stats:?}");
    }

    /// With a spill engine handed in, the cache spills to one of its tables
    /// -- every document once, keyed by record id from 1 -- reports the
    /// table's size as the stage's `spilledDataStorageSize`, and drops the
    /// table at the end (RM-325).
    #[test]
    fn a_window_spills_to_the_spill_engine_handed_in() {
        use crate::spill_table::{SpillTable, SpillTables};
        use std::sync::{Arc, Mutex};
        #[derive(Default)]
        struct Seen {
            ids: Vec<i64>,
            tables: usize,
            truncated: usize,
            dropped: usize,
        }
        struct Engine(Arc<Mutex<Seen>>);
        struct Table(Arc<Mutex<Seen>>);
        impl SpillTables for Engine {
            fn create(&self) -> Result<Box<dyn SpillTable>, String> {
                self.0.lock().unwrap().tables += 1;
                Ok(Box::new(Table(self.0.clone())))
            }
            fn unwritten(&self) -> Result<u64, String> {
                Ok(0)
            }
        }
        impl SpillTable for Table {
            fn insert(&mut self, records: &[(i64, Vec<u8>)]) -> Result<(), String> {
                let mut seen = self.0.lock().unwrap();
                seen.ids.extend(records.iter().map(|(id, _)| *id));
                Ok(())
            }
            fn read(&self, _: i64, _: usize) -> Result<Vec<Vec<u8>>, String> {
                Err("a window never reads its spill back".to_string())
            }
            fn storage_size(&self) -> Result<i64, String> {
                Ok(4096)
            }
            fn truncate(&mut self) -> Result<(), String> {
                self.0.lock().unwrap().truncated += 1;
                Ok(())
            }
            fn drop_table(self: Box<Self>) -> Result<(), String> {
                self.0.lock().unwrap().dropped += 1;
                Ok(())
            }
        }
        let seen = Arc::new(Mutex::new(Seen::default()));
        let spec = window(bson!({"$first": "$n"}), false);
        let (_, report) = memlimit::captured(|| {
            let _b = memlimit::with_budgets(Budgets {
                window_fields: 10_000,
                ..Default::default()
            });
            let _t = crate::spill_table::with_tables(Some(Arc::new(Engine(seen.clone()))));
            set_window_fields_each(&spec, docs(), &Vars::new(), None, None, None, &mut |_| {
                Ok(())
            })
        });
        let stats = &report.windows[0];
        let seen = seen.lock().unwrap();
        assert!(stats.spills > 0);
        assert_eq!((seen.tables, seen.dropped), (1, 1));
        assert_eq!(seen.ids, (1..=seen.ids.len() as i64).collect::<Vec<_>>());
        assert_eq!(stats.spilled_records, seen.ids.len() as i64);
        assert_eq!(stats.spilled_data_storage_size, 4096);
    }

    /// Linux mongod 8.2.12 (x86-64 and arm64), 2026-11-08 (RM-327).
    #[test]
    fn a_rank_caches_whole_documents_with_their_sort_key() {
        let (least, refusal) = least(window(bson!({"$rank": {}}), false));
        // Two documents, each with its metadata (255 bytes; 247 on Windows).
        let want = 1109 + 2 * memlimit::SORT_KEY_METADATA;
        assert_eq!(least, want);
        let used = format!("Current memory: {want} bytes");
        assert!(
            refusal.contains("5643011") && refusal.contains(&used),
            "{refusal}"
        );
    }

    #[test]
    fn a_partitioned_window_counts_the_next_partitions_first_document() {
        let (least, refusal) = least(window(bson!({"$sum": "$n"}), true));
        // The function's own size: Linux's 176 bytes (2304), macOS arm64's
        // 184 (2312, RM-403).
        let sum = crate::memlimit::LAYOUT.sum;
        assert_eq!(least, 2128 + sum);
        // What is left once the cache goes: the function, the partition
        // key's 16 and the next partition's first document's 132.
        let used = format!("used {} bytes", sum + 16 + 132);
        assert!(
            refusal.contains("5414201") && refusal.contains(&used),
            "{refusal}"
        );
    }

    /// Linux mongod 8.2.12: 1222 and 12885; macOS arm64 8.2.1, whose
    /// removable `$sum` is 8 bytes larger and `$push` 32 smaller: 1230 and
    /// 12853 (RM-403).
    #[test]
    fn windows_with_no_lower_end_hold_what_they_have_still_to_read() {
        // RM-404 (macOS 8.2.1, Linux 8.2.12): each document cached is
        // `{_id, n}` with mongod's `Document` overhead; `n` runs two apart.
        let fields = ["_id", "n"].map(String::from).into_iter().collect();
        let doc = memlimit::fields_size(&docs()[0], &fields);
        let layout = memlimit::LAYOUT;
        let sum = |w: Bson| least(window(bson!({"$sum": "$n", "window": w}), false)).0;
        // `range`: from the right end found answering the one before, to
        // the document past this one's.
        assert_eq!(
            sum(bson!({"range": ["unbounded", 4]})),
            4 * doc + layout.sum
        );
        assert_eq!(
            sum(bson!({"range": ["unbounded", 0]})),
            3 * doc + layout.sum
        );
        assert_eq!(
            sum(bson!({"range": ["unbounded", -9]})),
            7 * doc + layout.sum
        );
        assert_eq!(
            sum(bson!({"range": ["unbounded", "current"]})),
            2 * doc + layout.sum
        );
        // `documents`: from its upper end.
        assert_eq!(
            sum(bson!({"documents": ["unbounded", -4]})),
            5 * doc + layout.sum
        );
        // A function that counts itself, besides the document answered.
        let ema = bson!({"$expMovingAvg": {"input": "$n", "N": 2}});
        assert_eq!(least(window(ema, false)).0, doc + EXP_MOVING_AVG);
        assert_eq!(least(window(bson!({"$locf": "$n"}), false)).0, doc + LOCF);
        // `$min` / `$max`: each int in the queue and in the multiset.
        let max = bson!({"$max": "$n", "window": {"documents": [-3, 3]}});
        assert_eq!(
            least(window(max, false)).0,
            4 * doc + layout.removable_min_max + 7 * 2 * memlimit::VALUE
        );
    }

    #[test]
    fn removable_windows_keep_their_budgets() {
        let layout = crate::memlimit::LAYOUT;
        let sum = bson!({"$sum": "$n", "window": {"documents": [-5, 5]}});
        assert_eq!(least(window(sum, false)).0, 926 + layout.removable);
        let push = bson!({"$push": "$s", "window": {"documents": [-5, 5]}});
        assert_eq!(least(window(push, false)).0, 12725 + layout.removable_push);
    }

    /// RM-509 (macOS mongod 8.2.11, `maxFunctionMemoryUsageBytes`): a
    /// removable `$integral` holds its size and each point in its window
    /// twice (its own deque and the executor's queue), one more while its
    /// window slides; a covariance only the queue's. With no lower end the
    /// accumulator holds every point `$integral` was given, the covariance
    /// its size alone, and either nothing while its window is still empty.
    /// RM-619 (macOS mongod 8.2.11, `maxFunctionMemoryUsageBytes`): a
    /// growing `$sum`, `$push` or `$avg` whose window has held no document
    /// counts 0, not the accumulator's size or a value it was never given.
    #[test]
    fn an_empty_growing_window_counts_no_function() {
        for (n, upper) in [(1, -1), (2, -2)] {
            for op in ["$sum", "$push", "$avg"] {
                let docs: Vec<Document> = (0..n).map(|i| doc! {"_id": i, "n": i * 2}).collect();
                let mut output = Document::new();
                output.insert(op, "$n");
                output.insert("window", doc! {"documents": ["unbounded", upper]});
                let (_, report) = memlimit::captured(|| {
                    set_window_fields_each(
                        &window(Bson::Document(output), false),
                        docs,
                        &Vars::new(),
                        None,
                        None,
                        None,
                        &mut |_| Ok(()),
                    )
                });
                assert_eq!(report.windows[0].max_function_memory[0].1, 0, "{n} {op}");
            }
        }
    }

    #[test]
    fn integral_and_covariance_count_what_they_hold() {
        let layout = crate::memlimit::LAYOUT;
        let held = |output: Bson, n: i32| {
            let docs: Vec<Document> = (0..n).map(|i| doc! {"_id": i, "n": i * 2}).collect();
            let (_, report) = memlimit::captured(|| {
                set_window_fields_each(
                    &window(output, false),
                    docs,
                    &Vars::new(),
                    None,
                    None,
                    None,
                    &mut |_| Ok(()),
                )
            });
            report.windows[0].max_function_memory[0].1 as usize
        };
        // `[sortBy value, input]` and `[x, y]` of ints: 88 bytes each.
        let point = memlimit::classic_size(&bson!([0, 0]));
        assert_eq!(point, 88);
        let integral = |w: Bson| bson!({"$integral": {"input": "$n"}, "window": w});
        let covariance = |w: Bson| bson!({"$covariancePop": ["$n", "$n"], "window": w});
        let removing = bson!({"documents": [-3, 3]});
        assert_eq!(
            held(integral(removing.clone()), 40),
            layout.removable_integral + 8 * 2 * point
        );
        assert_eq!(
            held(covariance(removing), 40),
            REMOVABLE_COVARIANCE + 8 * point
        );
        // A window that is always empty still holds the function.
        let ahead = bson!({"documents": [1, 3]});
        assert_eq!(held(integral(ahead), 1), layout.removable_integral);
        let growing = bson!({"range": ["unbounded", 4]});
        assert_eq!(
            held(integral(growing.clone()), 40),
            layout.integral + 40 * point
        );
        assert_eq!(held(covariance(growing), 40), COVARIANCE);
        let behind = bson!({"documents": ["unbounded", -1]});
        assert_eq!(
            held(integral(behind.clone()), 40),
            layout.integral + 39 * point
        );
        assert_eq!(held(integral(behind.clone()), 1), 0);
        assert_eq!(held(covariance(behind), 1), 0);
    }

    /// 8.2.1 and 8.2.12, 2026-11-08 (RM-405).
    #[test]
    fn a_rank_function_needs_one_sort_field() {
        for spec in [
            bson!({"output": {"t": {"$documentNumber": {}}}}),
            bson!({"sortBy": {"k": 1, "n": 1}, "output": {"t": {"$rank": {}}}}),
        ] {
            let err = format!("{:?}", run(&spec, memlimit::MAX_BYTES).unwrap_err());
            assert!(err.contains("5371602"), "{err}");
        }
    }
}

#[cfg(test)]
mod range_current_tests {
    use super::*;
    use bson::{bson, doc};

    /// `{_id: i, t: $push, s: $sum, m: $min, c: $count}` of `_id` over a
    /// `range` window with `bounds`, sorted by `n` of 1, 1, 2, 2, 2, 3.
    fn windows(bounds: Bson) -> Vec<(Vec<i32>, i32, i32, i32)> {
        let docs: Vec<Document> = [1, 1, 2, 2, 2, 3]
            .iter()
            .enumerate()
            .map(|(i, n)| doc! {"_id": i as i32, "n": *n})
            .collect();
        let w = bson!({"range": bounds});
        let spec = bson!({"sortBy": {"n": 1}, "output": {
            "t": {"$push": "$_id", "window": w.clone()},
            "s": {"$sum": "$_id", "window": w.clone()},
            "m": {"$min": "$_id", "window": w.clone()},
            "c": {"$count": {}, "window": w},
        }});
        let mut out = Vec::new();
        set_window_fields_each(&spec, docs, &Vars::new(), None, None, None, &mut |d| {
            let t = d.get_array("t").unwrap();
            let t = t.iter().map(|v| v.as_i32().unwrap()).collect();
            out.push((
                t,
                d.get_i32("s").unwrap(),
                d.get_i32("m").unwrap(),
                d.get_i32("c").unwrap(),
            ));
            Ok(())
        })
        .unwrap();
        out
    }

    /// A `range` window's `"current"` is the document answered, not its
    /// sort value: a document tied with it is outside the window on the
    /// side `"current"` closes (mongod 8.2.11, 2026-11-13, RM-508).
    #[test]
    fn a_range_windows_current_is_the_document() {
        let pushes = |b: Bson| windows(b).into_iter().map(|w| w.0).collect::<Vec<_>>();
        assert_eq!(
            pushes(bson!(["unbounded", "current"])),
            [
                vec![0],
                vec![0, 1],
                vec![0, 1, 2],
                vec![0, 1, 2, 3],
                vec![0, 1, 2, 3, 4],
                vec![0, 1, 2, 3, 4, 5]
            ]
        );
        assert_eq!(
            pushes(bson!(["current", "unbounded"])),
            [
                vec![0, 1, 2, 3, 4, 5],
                vec![1, 2, 3, 4, 5],
                vec![2, 3, 4, 5],
                vec![3, 4, 5],
                vec![4, 5],
                vec![5]
            ]
        );
        assert_eq!(
            pushes(bson!(["current", "current"])),
            [vec![0], vec![1], vec![2], vec![3], vec![4], vec![5]]
        );
        assert_eq!(
            pushes(bson!([0, "current"])),
            [
                vec![0],
                vec![0, 1],
                vec![2],
                vec![2, 3],
                vec![2, 3, 4],
                vec![5]
            ]
        );
        assert_eq!(
            pushes(bson!(["current", 0])),
            [
                vec![0, 1],
                vec![1],
                vec![2, 3, 4],
                vec![3, 4],
                vec![4],
                vec![5]
            ]
        );
        // The removable accumulators move with the same window.
        assert_eq!(
            windows(bson!([-1, "current"])),
            [
                (vec![0], 0, 0, 1),
                (vec![0, 1], 1, 0, 2),
                (vec![0, 1, 2], 3, 0, 3),
                (vec![0, 1, 2, 3], 6, 0, 4),
                (vec![0, 1, 2, 3, 4], 10, 0, 5),
                (vec![2, 3, 4, 5], 14, 2, 4),
            ]
        );
        assert_eq!(
            windows(bson!(["current", 1])),
            [
                (vec![0, 1, 2, 3, 4], 10, 0, 5),
                (vec![1, 2, 3, 4], 10, 1, 4),
                (vec![2, 3, 4, 5], 14, 2, 4),
                (vec![3, 4, 5], 12, 3, 3),
                (vec![4, 5], 9, 4, 2),
                (vec![5], 5, 5, 1),
            ]
        );
    }
}

#[cfg(test)]
mod min_max_scaler_tests {
    use super::*;
    use crate::memlimit;
    use bson::{bson, doc};

    fn scale(values: &[Bson], function: Document) -> R<Vec<Bson>> {
        let docs: Vec<Document> = values
            .iter()
            .enumerate()
            .map(|(i, v)| doc! {"_id": i as i32, "n": i as i32, "y": v.clone()})
            .collect();
        let spec = bson!({"sortBy": {"n": 1}, "output": {"t": function}});
        set_window_fields_stage(&spec, docs, &Vars::new()).map(|out| {
            out.iter()
                .map(|d| d.get("t").cloned().unwrap_or(Bson::Null))
                .collect()
        })
    }

    fn scaler(extra: Document) -> Document {
        let mut d = doc! {"$minMaxScaler": {"input": "$y"}};
        d.extend(extra);
        d
    }

    fn refused(values: &[Bson], function: Document) -> (i32, String) {
        match scale(values, function) {
            Err(Fallback::Mongo { code, message, .. }) => (code, message),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    fn ints(v: &[i32]) -> Vec<Bson> {
        v.iter().map(|i| Bson::Int32(*i)).collect()
    }

    #[test]
    fn it_scales_a_window_by_its_least_and_greatest() {
        // Left unbounded and whole: ints scale to doubles; a window of one
        // value is the domain's least, with its type.
        let whole = scale(&ints(&[1, 2, 3]), scaler(doc! {})).unwrap();
        assert_eq!(
            whole,
            [Bson::Double(0.0), Bson::Double(0.5), Bson::Double(1.0)]
        );
        let growing = scale(
            &ints(&[1, 2, 3]),
            scaler(doc! {"window": {"documents": ["unbounded", "current"]}}),
        )
        .unwrap();
        assert_eq!(
            growing,
            [Bson::Int32(0), Bson::Double(1.0), Bson::Double(1.0)]
        );
        let removable = scale(
            &ints(&[1, 2, 4, 8]),
            scaler(doc! {"window": {"documents": [-1, 1]}}),
        )
        .unwrap();
        assert_eq!(
            removable,
            [
                Bson::Double(0.0),
                Bson::Double(1.0 / 3.0),
                Bson::Double(2.0 / 6.0),
                Bson::Double(1.0)
            ]
        );
        let domain = scale(
            &ints(&[1, 2, 3]),
            doc! {"$minMaxScaler": {"input": "$y", "min": {"$add": [1, 1]}, "max": 10}},
        )
        .unwrap();
        assert_eq!(
            domain,
            [Bson::Double(2.0), Bson::Double(6.0), Bson::Double(10.0)]
        );
        let one = scale(
            &ints(&[5]),
            doc! {"$minMaxScaler": {"input": "$y", "min": 3, "max": 7}},
        )
        .unwrap();
        assert_eq!(one, [Bson::Int32(3)]);
    }

    #[test]
    fn it_refuses_what_mongods_parser_refuses() {
        let spec = |f: Document| refused(&ints(&[1]), f);
        let unknown = spec(doc! {"$minMaxScaler": {"input": "$y", "hello": 1}});
        assert_eq!(
            unknown,
            (
                40415,
                "BSON field 'root.$minMaxScaler.hello' is an unknown field.".into()
            )
        );
        assert_eq!(spec(doc! {"$minMaxScaler": {}}).0, 40414);
        assert_eq!(spec(doc! {"$minMaxScaler": 5}).0, 14);
        assert_eq!(
            spec(doc! {"$minMaxScaler": {"input": "$y"}, "$sum": "$y"}).0,
            40415
        );
        for (min, max, message) in [
            (
                bson!("a"),
                bson!(10),
                "'min' argument to $minMaxScaler must be a numeric type",
            ),
            (
                bson!({"$add": [1, "$y"]}),
                bson!(10),
                "'min' argument to $minMaxScaler must be a constant",
            ),
            (
                bson!(10),
                bson!(10),
                "the 'max' must be strictly greater than 'min', as arguments to $minMaxScaler",
            ),
        ] {
            let got = spec(doc! {"$minMaxScaler": {"input": "$y", "min": min, "max": max}});
            assert_eq!((got.0, got.1.as_str()), (9, message));
        }
        let lower = spec(scaler(doc! {"window": {"documents": [1, "unbounded"]}}));
        assert!(
            lower.1.ends_with("Lower specified bound = 1.000000"),
            "{lower:?}"
        );
        let upper = spec(scaler(doc! {"window": {"range": [-1.5, -0.5]}}));
        assert!(
            upper.1.ends_with("Upper specified bound = -0.500000"),
            "{upper:?}"
        );
    }

    #[test]
    fn it_refuses_a_value_that_is_not_a_number() {
        let strings = [Bson::Int32(1), Bson::String("a".into())];
        let by = |w: Bson| scaler(doc! {"window": w.as_document().unwrap().clone()});
        // Left unbounded: as the value enters its window.
        assert_eq!(refused(&strings, scaler(doc! {})).0, 10487001);
        let range = by(bson!({"range": ["unbounded", "current"]}));
        assert_eq!(refused(&strings, range).0, 10487004);
        // Removable: the current document's, or a neighbour that is neither
        // a number nor nullish, as the least and greatest are made.
        let neighbour = by(bson!({"documents": [0, 1]}));
        assert_eq!(refused(&strings, neighbour.clone()).0, 9522903);
        assert_eq!(
            refused(&[Bson::Int32(1), Bson::Null], neighbour).0,
            10487000
        );
        let nullish = [Bson::Int32(1), Bson::Null, Bson::Int32(3)];
        let ok = by(bson!({"documents": [0, 0]}));
        assert_eq!(refused(&nullish, ok).0, 10487000);
    }

    /// `maxFunctionMemoryUsageBytes` (macOS 8.2.11; Linux 8.2.12 compared by
    /// `tests/mongod_live/test_min_max_scaler.py`): `sizeof(MinAndMax) * 2`
    /// with no lower end, and `$max`'s function with one more `MinAndMax`
    /// plus 32 for each value held in a window that drops documents, one
    /// more while it slides.
    #[test]
    fn it_counts_what_mongods_executors_hold() {
        let layout = memlimit::LAYOUT;
        let held = |window: Document, n: i32| {
            let docs: Vec<Document> = (0..n).map(|i| doc! {"_id": i, "n": i}).collect();
            let output = bson!({"$minMaxScaler": {"input": "$n"}, "window": window});
            let spec = bson!({"sortBy": {"n": 1}, "output": {"t": output}});
            let (_, report) = memlimit::captured(|| {
                set_window_fields_each(&spec, docs, &Vars::new(), None, None, None, &mut |_| Ok(()))
            });
            report.windows[0].max_function_memory[0].1
        };
        for n in [1, 5, 25] {
            assert_eq!(held(doc! {"documents": ["unbounded", "current"]}, n), 80);
            assert_eq!(held(doc! {"range": ["unbounded", 4]}, n), 80);
        }
        let base = (layout.removable_min_max + 40) as i64;
        assert_eq!(held(doc! {"documents": [-1, 1]}, 1), base + 32);
        assert_eq!(held(doc! {"documents": [-1, 1]}, 25), base + 4 * 32);
        assert_eq!(held(doc! {"documents": [-5, 5]}, 25), base + 12 * 32);
    }
}
