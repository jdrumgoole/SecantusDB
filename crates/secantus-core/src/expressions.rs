//! Aggregation expression evaluator — Rust port of `secantus.expressions`,
//! the fourth (and largest) leaf engine. Same graceful-fallback design: a
//! coherent high-value core of operators is reproduced byte/value-for-byte, and
//! anything else makes the whole evaluation return `Fallback` so the shim runs
//! pure Python. Because expressions are recursive, an unsupported operator
//! anywhere in the tree bubbles up and defers the entire `evaluate` call.
//!
//! Also used by the query matcher for `$expr` (Rust->Rust, no re-encode).
//!
//! Handled: field paths, `$$var`/`$$ROOT`/`$$CURRENT`, `$literal`; comparison
//! (`$eq`/`$ne`/`$gt`/`$gte`/`$lt`/`$lte`); logic (`$and`/`$or`/`$not`); control
//! flow (`$cond`/`$ifNull`/`$switch`); arithmetic (`$add`/`$subtract`/
//! `$multiply`/`$divide`/`$mod`); array ops (`$size`/`$arrayElemAt`/`$first`/
//! `$last`/`$concatArrays`/`$reverseArray`/`$in`/`$slice`/`$indexOfArray`);
//! string ops (`$concat`/`$toLower`/`$toUpper`/`$strLenCP`/`$strLenBytes`/
//! `$split`/`$substrCP`/`$substrBytes`/`$indexOfCP`/`$indexOfBytes`/`$trim`/
//! `$ltrim`/`$rtrim` — ASCII case only, explicit-chars trim only); object ops
//! (`$mergeObjects`/`$objectToArray`/`$getField`/`$setField`); `$zip`; the
//! scope-introducing `$let`/`$map`/`$filter`/`$reduce`; UTC date component
//! extractors (`$year`/`$month`/`$dayOfMonth`/`$hour`/`$minute`/`$second`/
//! `$millisecond`/`$dayOfWeek`/`$dayOfYear`/`$week`/`$isoWeek`/`$isoDayOfWeek`/
//! `$isoWeekYear`) + `$dateToParts` (with `iso8601`); date arithmetic
//! (`$dateAdd`/`$dateSubtract`/
//! `$dateDiff`/`$dateTrunc` — UTC, dependency-free calendar math); a safe subset
//! of conversions (`$toInt`/`$toDouble`/`$toBool`/`$toString` for numbers/bools/
//! strings); exactly-deterministic math (`$abs`/`$floor`/`$ceil`/`$sqrt`); and
//! `$range`/`$strLenBytes`/`$arrayToObject`.
//!
//! The remaining operators are *principled* defers — they can't be reproduced
//! without a fidelity risk: regex (`$regexMatch`/…) needs Python's `re`;
//! `$dateToString` handles a numeric-directive `strftime` subset (named IANA
//! zones from mongod's own zone data, `crate::tzdb`); `$dateFromString` / `$toDate` parse through the
//! timelib port in `crate::timelib`, with and without a `format`;
//! `$convert`/`$toDecimal` + float-`str()` / string-parse / Decimal128
//! conversions; `$round`/`$pow`/`$trunc` (rounding mode); `$sortArray`
//! depends on Python's `sorted()` ordering/stability; and non-ASCII case /
//! default-whitespace trim. All defer to the authoritative pure-Python
//! evaluator. `$rand` is non-deterministic, so it's evaluated here directly (a
//! fresh double in [0, 1)) rather than deferred — the two engines agree on the
//! value's shape, not its bits.

use std::cmp::Ordering;

use crate::vars::Vars;
use bson::{Bson, Document};

use crate::numeric::{self, as_float_like, as_int_like, int_result, int_to_bson, is_int64};
use crate::paths;
use crate::regexutil;

pub use crate::fallback::Fallback;

type R = Result<Bson, Fallback>;

/// A sub-expression's answer, as `$ifNull` reads it: null, `undefined` and
/// MISSING all have no value for it to return.
trait Answer {
    fn has_no_value(&self) -> bool;
}

impl Answer for Bson {
    fn has_no_value(&self) -> bool {
        matches!(self, Bson::Null | Bson::Undefined)
    }
}

impl Answer for Field {
    fn has_no_value(&self) -> bool {
        match self {
            Field::Missing => true,
            Field::Value(v) => v.has_no_value(),
        }
    }
}

mod sbe_ops;

struct Ctx<'a> {
    doc: &'a Document,
    vars: &'a Vars,
    /// The variables in `vars` that are bound per document: `$map`'s and
    /// `$filter`'s `as`, `$reduce`'s `this` and `value`, and a `$let`
    /// variable that is not constant. mongod folds the rest while optimizing,
    /// so they decide which wrapper an error carries (RM-293).
    per_doc: &'a [String],
}

impl Ctx<'_> {
    /// The names `aggregate::is_constant_expression` may treat as constant.
    fn constant_vars(&self) -> Vec<String> {
        self.vars
            .keys()
            .filter(|k| !self.per_doc.contains(k))
            .cloned()
            .collect()
    }
}

/// Evaluate an aggregation expression against `doc` with the given user vars.
pub fn evaluate(doc: &Document, expr: &Bson, vars: &Vars) -> R {
    eval(
        expr,
        &Ctx {
            doc,
            vars,
            per_doc: &[],
        },
    )
}

/// [`evaluate`] in *field-value* position — an absent field path yields the
/// missing marker (`Bson::Undefined`) so `$project` / `$addFields` omit the key
/// instead of writing null. Mirrors `expressions.py::evaluate_or_missing`.
pub fn evaluate_or_missing(doc: &Document, expr: &Bson, vars: &Vars) -> R {
    eval_field_value(
        expr,
        &Ctx {
            doc,
            vars,
            per_doc: &[],
        },
    )
}

/// What a field-value expression came to: nothing at all, or a value. The
/// value can be a real `Bson::Undefined` -- a stored `undefined` the expression
/// read, which is not MISSING (RM-635).
#[derive(Debug, Clone, PartialEq)]
pub enum Field {
    Missing,
    Value(Bson),
}

impl Field {
    /// The answer in operand position, where MISSING and a stored `undefined`
    /// are alike no value: `Bson::Undefined`.
    pub fn operand(self) -> Bson {
        match self {
            Field::Missing => Bson::Undefined,
            Field::Value(v) => v,
        }
    }

    /// The value it holds, `None` for MISSING.
    pub fn as_value(&self) -> Option<&Bson> {
        match self {
            Field::Missing => None,
            Field::Value(v) => Some(v),
        }
    }

    /// The value, `None` for MISSING.
    pub fn into_value(self) -> Option<Bson> {
        match self {
            Field::Missing => None,
            Field::Value(v) => Some(v),
        }
    }
}

/// [`evaluate_or_missing`], telling a real `undefined` value apart from MISSING:
/// `$addFields` and `$project` write the one and omit the other.
pub fn evaluate_field(doc: &Document, expr: &Bson, vars: &Vars) -> Result<Field, Fallback> {
    eval_field(
        expr,
        &Ctx {
            doc,
            vars,
            per_doc: &[],
        },
    )
}

/// MongoDB truthiness (`secantus.expressions._bool` / `query._truthy`): null is
/// false, numbers are nonzero, everything else (incl. strings/arrays/docs/
/// Decimal128) is true.
pub fn truthy(v: &Bson) -> bool {
    match v {
        Bson::Null => false,
        Bson::Boolean(b) => *b,
        Bson::Int32(n) => *n != 0,
        Bson::Int64(n) => *n != 0,
        Bson::Double(d) => *d != 0.0, // NaN -> true (Python bool(nan))
        // The MISSING marker is falsy, like null: `{$or: "$nosuch"}` is false
        // on mongod, and this fell through to the catch-all and answered true.
        Bson::Undefined => false,
        Bson::Decimal128(d) => d
            .to_string()
            .parse::<f64>()
            .map(|f| f != 0.0)
            .unwrap_or(true),
        _ => true,
    }
}

/// Operators mongod rejects with 16020 when the argument count is wrong, and
/// the count it wants. DERIVED by asking mongod 8.2.11 each operator with 0-4
/// arguments and reading the arity out of its own message, not from docs.
/// Mirrors `expressions._FIXED_ARITY`.
const FIXED_ARITY: &[(&str, usize)] = &[
    ("$_internalFindAllValuesAtPath", 1),
    ("$abs", 1),
    ("$acos", 1),
    ("$acosh", 1),
    ("$allElementsTrue", 1),
    ("$anyElementTrue", 1),
    ("$arrayElemAt", 2),
    ("$arrayToObject", 1),
    ("$asin", 1),
    ("$asinh", 1),
    ("$atan", 1),
    ("$atan2", 2),
    ("$atanh", 1),
    ("$binarySize", 1),
    ("$bitNot", 1),
    ("$bsonSize", 1),
    ("$ceil", 1),
    ("$cmp", 2),
    ("$cond", 3),
    ("$cos", 1),
    ("$cosh", 1),
    ("$degreesToRadians", 1),
    ("$divide", 2),
    ("$eq", 2),
    ("$exp", 1),
    ("$first", 1),
    ("$floor", 1),
    ("$gt", 2),
    ("$gte", 2),
    ("$in", 2),
    ("$isArray", 1),
    ("$isNumber", 1),
    ("$last", 1),
    ("$ln", 1),
    ("$log", 2),
    ("$log10", 1),
    ("$lt", 2),
    ("$lte", 2),
    ("$mod", 2),
    ("$ne", 2),
    ("$not", 1),
    ("$objectToArray", 1),
    ("$pow", 2),
    ("$radiansToDegrees", 1),
    ("$reverseArray", 1),
    ("$setDifference", 2),
    ("$setIsSubset", 2),
    ("$sin", 1),
    ("$sinh", 1),
    ("$size", 1),
    ("$split", 2),
    ("$sqrt", 1),
    ("$strLenBytes", 1),
    ("$strLenCP", 1),
    ("$strcasecmp", 2),
    ("$substr", 3),
    ("$substrBytes", 3),
    ("$substrCP", 3),
    ("$subtract", 2),
    ("$tan", 1),
    ("$tanh", 1),
    ("$toLower", 1),
    ("$toUpper", 1),
    ("$tsIncrement", 1),
    ("$tsSecond", 1),
    ("$type", 1),
];

/// The fixed argument count mongod requires for `op`, if it has one.
pub fn fixed_arity(op: &str) -> Option<usize> {
    FIXED_ARITY
        .iter()
        .find(|(name, _)| *name == op)
        .map(|(_, n)| *n)
}

/// A dotted path in an EXPRESSION, as mongod's `ExpressionFieldPath` reads
/// it -- not as a query reads one. Over a document it steps into the field;
/// over an ARRAY it applies the rest of the path to each DOCUMENT element
/// (scalars and nested arrays are skipped, and so is an element where the
/// rest is missing) and the answer is the array of those, empty or not; a
/// numeric component is a field name, never an index. So over
/// `a: [{b: 1}, {b: 2}, 5]`, `"$a.b"` is `[1, 2]` and `"$a.zz"` is `[]`, and
/// `"$arr.0"` over `[1, 2]` is `[]` (measured 8.2.11, 2026-10-22). `None` is
/// missing. The query layer's `paths::get_path` indexes arrays and never
/// maps over them, which made every `"$a.b"` through an array missing.
pub(crate) fn expr_path(doc: &Document, path: &str) -> Option<Bson> {
    let parts: Vec<&str> = path.split('.').collect();
    expr_path_from(doc, &parts)
}

fn expr_path_from(doc: &Document, parts: &[&str]) -> Option<Bson> {
    expr_path_in(doc.get(parts[0])?, &parts[1..])
}

/// The rest of an expression path, from a value already reached.
fn expr_path_in(value: &Bson, rest: &[&str]) -> Option<Bson> {
    if rest.is_empty() {
        return Some(value.clone());
    }
    match value {
        Bson::Document(d) => expr_path_from(d, rest),
        Bson::Array(a) => Some(Bson::Array(
            a.iter()
                .filter_map(|e| match e {
                    Bson::Document(d) => expr_path_from(d, rest),
                    _ => None,
                })
                .collect(),
        )),
        _ => None,
    }
}

/// A string that is not UTF-8 in expression position (RM-222): a field
/// path when it starts with `$` -- the path's bytes name the field, whose
/// key is held escaped -- and otherwise the constant it is. `None` for any
/// other value. `missing` is what an absent path gives.
fn eval_invalid_utf8(expr: &Bson, ctx: &Ctx, missing: Bson) -> Option<Bson> {
    let b = crate::bsondoc::as_invalid_utf8(expr)?;
    Some(match b {
        [b'$', rest @ ..] if rest.first() != Some(&b'$') => {
            expr_path(ctx.doc, &crate::bsondoc::escape_key(rest)).unwrap_or(missing)
        }
        _ => expr.clone(),
    })
}

fn eval(expr: &Bson, ctx: &Ctx) -> R {
    if let Some(v) = eval_invalid_utf8(expr, ctx, Bson::Null) {
        return Ok(v);
    }
    match expr {
        Bson::String(s) => {
            if let Some(var) = s.strip_prefix("$$") {
                resolve_var(var, ctx)
            } else if let Some(path) = s.strip_prefix('$') {
                Ok(expr_path(ctx.doc, path).unwrap_or(Bson::Null))
            } else {
                Ok(Bson::String(s.clone()))
            }
        }
        Bson::Array(a) => {
            let mut out = Vec::with_capacity(a.len());
            for e in a {
                out.push(eval(e, ctx)?);
            }
            Ok(Bson::Array(out))
        }
        Bson::Document(d) => {
            if d.len() == 1 {
                let (key, val) = d.iter().next().unwrap();
                if key.starts_with('$') {
                    // Stamp the constant-folding verdict at the operator that
                    // raised, not at the stage. mongod folds a wholly constant
                    // expression at optimization time and reports it under a
                    // different wrapper, and the verdict follows the offending
                    // SUB-expression: `{$log: ["$n", 1]}` has a constant base
                    // and is still an executor error (probed 8.2.11). Only the
                    // innermost frame decides -- an outer one finds it already
                    // set and leaves it.
                    return apply_op(key, val, ctx).map_err(|f| stamp_folded(f, expr, ctx));
                }
            }
            // A document *literal*. Each member is in field-value position, so
            // a member whose value is an absent field path is dropped rather
            // than written as null: mongod answers `{z: {}}` for
            // `{$project: {z: {w: "$nope"}}}`, not `{z: {w: null}}`.
            let mut out = Document::new();
            for (k, v) in d {
                // A member that is a real `undefined` is written; MISSING is not.
                if let Field::Value(value) = eval_field(v, ctx)? {
                    out.insert(k.clone(), value);
                }
            }
            Ok(Bson::Document(out))
        }
        other => Ok(other.clone()),
    }
}

/// Evaluate in *field-value* position, where an absent path is the missing
/// marker (`Bson::Undefined`) rather than null.
///
/// Differs from [`eval`] only for a bare field-path string: as an operator
/// argument a missing path is null, and arithmetic over null is null
/// (`{$add: ["$nope", 1]}` is `null`, probed 6.0.16), but as the
/// value of a projected/added field it is *missing* and the key is omitted.
/// Keeping the two distinct is why this isn't folded into `eval`.
/// Mirrors `expressions.py::_eval_field_value`.
/// Stamp the constant-folding verdict on an error that has not decided one.
///
/// mongod folds a wholly constant expression at optimization time and reports
/// it under a different wrapper, and the verdict follows the offending
/// SUB-expression: `{$log: ["$n", 1]}` has a constant base and is still an
/// executor error (probed 8.2.11). Only the innermost frame decides -- an outer
/// one finds it already set and leaves it.
fn stamp_folded(fault: Fallback, arg: &Bson, ctx: &Ctx) -> Fallback {
    match fault {
        Fallback::Mongo {
            code,
            message,
            folded: None,
            exec,
            bare,
        } => Fallback::Mongo {
            code,
            message,
            folded: Some(crate::aggregate::is_constant_expression(
                arg,
                &ctx.constant_vars(),
            )),
            exec,
            bare,
        },
        other => other,
    }
}

fn eval_field_value(expr: &Bson, ctx: &Ctx) -> R {
    eval_field(expr, ctx).map(Field::operand)
}

/// Evaluate in *field-value* position, telling MISSING from every value: an
/// absent path, `$$REMOVE` and an operator's MISSING are [`Field::Missing`], a
/// stored `undefined` is the value `Bson::Undefined` (RM-635). mongod's own
/// engine keeps the two apart the same way, an EOO `Value` in the classic
/// engine and `Nothing` in SBE (RM-763).
fn eval_field(expr: &Bson, ctx: &Ctx) -> Result<Field, Fallback> {
    if let Some(b) = crate::bsondoc::as_invalid_utf8(expr) {
        return Ok(match b {
            [b'$', rest @ ..] if rest.first() != Some(&b'$') => {
                match expr_path(ctx.doc, &crate::bsondoc::escape_key(rest)) {
                    Some(v) => Field::Value(v),
                    None => Field::Missing,
                }
            }
            _ => Field::Value(expr.clone()),
        });
    }
    if let Bson::String(s) = expr {
        if !s.starts_with("$$") {
            if let Some(path) = s.strip_prefix('$') {
                return Ok(match expr_path(ctx.doc, path) {
                    Some(v) => Field::Value(v),
                    None => Field::Missing,
                });
            }
        }
        // A variable holds its own result as it was bound: a value, a stored
        // `undefined` among them, or MISSING.
        if let Some(name) = s.strip_prefix("$$") {
            if !name.contains('.') {
                if let Some(f) = ctx.vars.get(name) {
                    return Ok(f.clone());
                }
            }
        }
        // `$$REMOVE` IS the missing value -- probed 9-for-9 against mongod
        // 8.2.11, in every position, against the equivalent absent field path.
        // So it follows the same two-position rule as one: the missing marker
        // here, `null` in `eval`. This whole variable used to defer to Python,
        // which on a server with no Python is a generic BadValue.
        if s == "$$REMOVE" {
            return Ok(Field::Missing);
        }
        // A path into a variable that leads nowhere is missing too:
        // `{$set: {m: "$$new.a"}}` REMOVES `m` when `new` has no `a`
        // (measured 8.2.11, 2026-10-13). It wrote a null.
        if let Some((base, rest)) = s.strip_prefix("$$").and_then(|v| v.split_once('.')) {
            let root = match ctx.vars.get(base) {
                Some(Field::Value(v)) => Some(v.clone()),
                // Bound to MISSING: a path into nothing.
                Some(Field::Missing) => return Ok(Field::Missing),
                None if base == "ROOT" || base == "CURRENT" => {
                    Some(Bson::Document(ctx.doc.clone()))
                }
                None => None,
            };
            match root {
                Some(Bson::Document(d)) => match expr_path(&d, rest) {
                    None => return Ok(Field::Missing),
                    Some(v @ Bson::Undefined) => return Ok(Field::Value(v)),
                    Some(_) => {}
                },
                Some(Bson::Array(_)) | None => {}
                // A scalar has no fields.
                Some(_) => return Ok(Field::Missing),
            }
        }
    }
    // The operators that RETURN one of their sub-expressions propagate its
    // missing-ness; the ones that COMPUTE a value collapse it to null.
    // `{$addFields: {z: {$cond: [true, "$nosuch", 1]}}}` omits `z` on mongod --
    // probed 8.2.11, where both engines wrote a null. `$getField` already had
    // its own handling. The position is lost once evaluation drops into the
    // generic operator path, which is why this dispatches here.
    if let Bson::Document(d) = expr {
        if d.len() == 1 {
            if let Some((op, arg)) = d.iter().next() {
                // These four bypass `apply_op`, so they bypassed its
                // required-field validation with it: `{$cond: {}}` reached
                // `op_cond`, found no `if`, and deferred -- a generic
                // "not supported" reply for an expression mongod rejects with a
                // specific code. Validate here too, on the same table.
                if matches!(op.as_str(), "$cond" | "$switch" | "$let" | "$ifNull") {
                    check_required_fields(op, arg).map_err(|f| stamp_folded(f, arg, ctx))?;
                }
                match op.as_str() {
                    "$cond" => return op_cond(arg, ctx, eval_field),
                    "$switch" => return op_switch(arg, ctx, eval_field),
                    "$let" => return op_let(arg, ctx, eval_field),
                    "$ifNull" => return op_if_null(arg, ctx, eval_field),
                    // These can answer MISSING, which is not an element that is
                    // a stored `undefined`: out of range, a field the input
                    // lacks, a `$meta` there is no value for.
                    // A literal is the value it holds, `undefined` among them.
                    "$literal" | "$const" => return Ok(Field::Value(arg.clone())),
                    "$expr" => return eval_field(arg, ctx),
                    "$arrayElemAt" | "$first" | "$last" | "$getField" | "$meta" => {
                        return apply_op_field(op, arg, ctx).map_err(|f| stamp_folded(f, expr, ctx))
                    }
                    _ => {}
                }
            }
        }
    }
    // Every other operator COMPUTES its answer, and one that has none (`$convert`
    // with an `onError` that is MISSING, a date operator over a MISSING
    // operand) answers `Bson::Undefined` in `eval`: that is MISSING, as `Nothing`
    // is in SBE. A real `undefined` reaches here only through the routes above.
    Ok(match eval(expr, ctx)? {
        Bson::Undefined => Field::Missing,
        v => Field::Value(v),
    })
}

/// Whether there is memory to make an array of `len` values, asked before it
/// is made: one expression can double what it holds at every step.
fn room_for_values(len: usize) -> Result<(), Fallback> {
    Ok(crate::deadline::check_memory_for(
        len.saturating_mul(std::mem::size_of::<Bson>()),
    )?)
}

/// [`room_for_values`], for a copy of `v`.
fn room_to_copy(v: &Bson) -> Result<(), Fallback> {
    match v {
        Bson::Array(a) => room_for_values(a.len()),
        Bson::String(s) => Ok(crate::deadline::check_memory_for(s.len())?),
        _ => Ok(()),
    }
}

fn resolve_var(name: &str, ctx: &Ctx) -> R {
    let (base, rest) = match name.split_once('.') {
        Some((b, r)) => (b, Some(r)),
        None => (name, None),
    };
    let value = if let Some(f) = ctx.vars.get(base) {
        // Bound to MISSING: no value, as an absent path is none (null for a
        // path into it, as for any other missing input).
        if let Field::Value(v) = f {
            room_to_copy(v)?;
        }
        f.clone().operand()
    } else if base == "ROOT" || base == "CURRENT" {
        // The metadata this server keeps as hidden `__secantus_meta_*` fields
        // (a sort key, a geoNear distance) is metadata on mongod, which
        // `$$ROOT` never shows (RM-620, measured 8.2.11). One that is put
        // into another document takes it along.
        if ctx.doc.contains_key(crate::aggregate::HELD) {
            return Ok(match rest {
                None => Bson::Document(ctx.doc.clone()),
                Some(path) => expr_path(ctx.doc, path).unwrap_or(Bson::Null),
            });
        }
        Bson::Document(
            ctx.doc
                .iter()
                .filter(|(k, _)| !k.starts_with("__secantus_meta_"))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        )
    } else if base == "REMOVE" {
        // Value position: an absent field path is `null` here, and `$$REMOVE`
        // is exactly an absent field path. `eval_field_value` returns the
        // missing marker for the field-value position, which is what makes
        // `$project` / `$addFields` omit the key.
        Bson::Null
    } else {
        // `$$KEEP` / `$$PRUNE` / `$$DESCEND` deliberately fall through here.
        // They are NOT globally-defined variables: mongod binds them only while
        // evaluating a `$redact` expression and answers `Use of undefined
        // variable: KEEP` (17276) anywhere else -- probed on 8.2.11. This used
        // to hand back the string `"$$KEEP"` for any of them, which leaked an
        // internal marker into user output and made a STORED string equal to
        // `"$$KEEP"` indistinguishable from the sentinel, so `$redact: "$field"`
        // over caller-controlled content kept a document mongod refuses to.
        // `aggregate::redact_stage` binds them for its own evaluation.
        // Undefined vars (Python raises) -> Python.
        return Err(Fallback::Defer);
    };
    match rest {
        None => Ok(value),
        Some(path) => {
            let parts: Vec<&str> = path.split('.').collect();
            Ok(expr_path_in(&value, &parts).unwrap_or(Bson::Null))
        }
    }
}

/// `_eval_args`: a list evaluates each element; a scalar becomes a 1-element list.
fn eval_args(arg: &Bson, ctx: &Ctx) -> Result<Vec<Bson>, Fallback> {
    match arg {
        Bson::Array(a) => a.iter().map(|e| eval(e, ctx)).collect(),
        other => Ok(vec![eval(other, ctx)?]),
    }
}

fn is_null(b: &Bson) -> bool {
    matches!(b, Bson::Null)
}

/// Validate every operator document inside a stage spec, the way mongod does at
/// PARSE time -- before any document is read.
///
/// Where this runs decides the message the client sees. mongod wraps a parse
/// error from a projection-style stage as
/// `Invalid $addFields :: caused by :: <message>` (also `$project` / `$set`),
/// and leaves the same error BARE inside `$group`, `$match`'s `$expr` and
/// `$redact` -- measured 8.2.11, 2026-09-07. So the caller supplies the wrapper
/// and only the projection-style stages pass one.
pub fn validate_expression_args(expr: &Bson) -> Result<(), Fallback> {
    match expr {
        Bson::Document(d) => {
            for (key, val) in d {
                if key.starts_with('$') {
                    check_required_fields(key, val)?;
                    // Arguments holding field PATHS, not expression objects:
                    // a sort spec, or `$elemMatch`'s query in a projection.
                    if !matches!(
                        key.as_str(),
                        "$literal"
                            | "$const"
                            | "$sortArray"
                            | "$elemMatch"
                            | "$top"
                            | "$bottom"
                            | "$topN"
                            | "$bottomN"
                    ) {
                        object_literal_keys_parse(val)?;
                    }
                }
                validate_expression_args(val)?;
            }
            Ok(())
        }
        Bson::Array(a) => {
            for e in a {
                validate_expression_args(e)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// An object literal inside an operator's argument is an expression object,
/// whose keys are field NAMES: one with a `.` is mongod's 16412. A key
/// starting with `$` makes the object an operator instead, walked on its own
/// turn. The caller leaves out the operators whose arguments hold field
/// paths. Measured 8.2.11, 2026-10-20 -- these were accepted.
fn object_literal_keys_parse(arg: &Bson) -> Result<(), Fallback> {
    match arg {
        Bson::Array(items) => items.iter().try_for_each(object_literal_keys_parse),
        Bson::Document(d) if d.keys().any(|k| k.starts_with('$')) => Ok(()),
        Bson::Document(d) => {
            if let Some(dotted) = d.keys().find(|k| k.contains('.')) {
                return Err(Fallback::mongo(
                    16412,
                    format!(
                        "Consider using $getField or $setField for a field path with '.' or '$'. \
                         :: caused by :: FieldPath field names may not contain '.', given \
                         '{dotted}'."
                    ),
                )
                .bare());
            }
            d.values().try_for_each(object_literal_keys_parse)
        }
        _ => Ok(()),
    }
}

/// The keys each operator ACCEPTS -- required ones plus optional ones.
///
/// Used only as a GATE, never to produce an error. mongod reports an UNKNOWN
/// argument in preference to a missing required one: `{$trim: {k: 1}}` is
/// `50694 $trim found an unknown argument: k`, not the missing-`input` error,
/// and so is `{$trim: {input: "a", k: 1}}` (measured 8.2.11, 2026-09-07). The
/// per-operator implementations already emit those unknown-argument errors
/// correctly, so the required-field check simply stands aside whenever a key is
/// not recognised and lets them run.
///
/// Being CONSERVATIVE here is safe in one direction only: omitting a legitimate
/// optional key merely skips the required-field check for documents that use
/// it, which is the old behaviour. Listing a key mongod would reject is what
/// would be wrong, so the corpus sweep is the check on this table.
const ALLOWED_FIELDS: &[(&str, &[&str])] = &[
    ("$trim", &["input", "chars"]),
    ("$ltrim", &["input", "chars"]),
    ("$rtrim", &["input", "chars"]),
    ("$regexFind", &["input", "regex", "options"]),
    ("$regexFindAll", &["input", "regex", "options"]),
    ("$regexMatch", &["input", "regex", "options"]),
    ("$reduce", &["input", "initialValue", "in"]),
    ("$filter", &["input", "cond", "as", "limit"]),
    ("$map", &["input", "as", "in"]),
    ("$replaceAll", &["input", "find", "replacement"]),
    ("$replaceOne", &["input", "find", "replacement"]),
    ("$setField", &["field", "input", "value"]),
    ("$unsetField", &["field", "input"]),
    ("$sortArray", &["input", "sortBy"]),
    ("$dateToString", &["date", "format", "timezone", "onNull"]),
    ("$cond", &["if", "then", "else"]),
    ("$let", &["vars", "in"]),
    ("$switch", &["branches", "default"]),
    ("$zip", &["inputs", "useLongestLength", "defaults"]),
    ("$dateAdd", &["startDate", "unit", "amount", "timezone"]),
    (
        "$dateSubtract",
        &["startDate", "unit", "amount", "timezone"],
    ),
    (
        "$dateFromString",
        &["dateString", "format", "timezone", "onError", "onNull"],
    ),
    ("$dateToParts", &["date", "timezone", "iso8601"]),
    (
        "$dateTrunc",
        &["date", "unit", "binSize", "timezone", "startOfWeek"],
    ),
    (
        "$dateDiff",
        &["startDate", "endDate", "unit", "timezone", "startOfWeek"],
    ),
    ("$getField", &["field", "input"]),
    (
        "$convert",
        &["input", "to", "onError", "onNull", "format", "byteOrder"],
    ),
];

/// Whether every key in `d` is one `op` recognises. `false` means some other
/// check owns the error, so the required-field check must stand aside.
fn all_fields_recognised(op: &str, d: &Document) -> bool {
    match ALLOWED_FIELDS.iter().find(|(name, _)| *name == op) {
        Some((_, allowed)) => d.keys().all(|k| allowed.contains(&k.as_str())),
        None => true,
    }
}

/// mongod's missing-required-argument errors for the document-form operators.
///
/// Measured against mongod 8.2.11 on 2026-09-07 by starting from a VALID
/// argument document and dropping one field at a time (57 cases). Every code
/// and every wording here is a measurement -- they are emphatically not
/// derivable from a pattern, which is the whole reason this is a table:
/// `$filter` says "Missing 'input' parameter to $filter" (28648) while
/// `$reduce` says "$reduce requires 'input' to be specified" (40077), and
/// `$replaceAll`'s three fields descend 51749 / 51748 / 51747 as you read them
/// left to right.
///
/// MISSING is not NULL here, and the distinction is load-bearing:
/// `{$trim: {input: null}}` is LEGAL and yields null, and
/// `{$regexMatch: {input: null, regex: "a"}}` is legal and yields false. Only an
/// ABSENT key is an error, so this checks key presence and never the value.
/// Reading a missing field as null is exactly what made 25 of those 57 cases
/// answer a wrong VALUE instead of erroring.
type RequiredField = (&'static str, i32, &'static str);
const REQUIRED_FIELDS: &[(&str, &[RequiredField])] = &[
    // Measured 8.2.11, 2026-10-22.
    (
        "$convert",
        &[
            ("input", 9, "Missing 'input' parameter to $convert"),
            ("to", 9, "Missing 'to' parameter to $convert"),
        ],
    ),
    (
        "$trim",
        &[("input", 50695, "$trim requires an 'input' field")],
    ),
    (
        "$ltrim",
        &[("input", 50695, "$ltrim requires an 'input' field")],
    ),
    (
        "$rtrim",
        &[("input", 50695, "$rtrim requires an 'input' field")],
    ),
    (
        "$regexFind",
        &[
            ("input", 31022, "$regexFind requires 'input' parameter"),
            ("regex", 31023, "$regexFind requires 'regex' parameter"),
        ],
    ),
    (
        "$regexFindAll",
        &[
            ("input", 31022, "$regexFindAll requires 'input' parameter"),
            ("regex", 31023, "$regexFindAll requires 'regex' parameter"),
        ],
    ),
    (
        "$regexMatch",
        &[
            ("input", 31022, "$regexMatch requires 'input' parameter"),
            ("regex", 31023, "$regexMatch requires 'regex' parameter"),
        ],
    ),
    (
        "$reduce",
        &[
            ("input", 40077, "$reduce requires 'input' to be specified"),
            (
                "initialValue",
                40078,
                "$reduce requires 'initialValue' to be specified",
            ),
            ("in", 40079, "$reduce requires 'in' to be specified"),
        ],
    ),
    (
        "$filter",
        &[
            ("input", 28648, "Missing 'input' parameter to $filter"),
            ("cond", 28650, "Missing 'cond' parameter to $filter"),
        ],
    ),
    (
        "$map",
        &[
            ("input", 16880, "Missing 'input' parameter to $map"),
            ("in", 16882, "Missing 'in' parameter to $map"),
        ],
    ),
    (
        "$replaceAll",
        &[
            (
                "input",
                51749,
                "$replaceAll requires 'input' to be specified",
            ),
            ("find", 51748, "$replaceAll requires 'find' to be specified"),
            (
                "replacement",
                51747,
                "$replaceAll requires 'replacement' to be specified",
            ),
        ],
    ),
    (
        "$replaceOne",
        &[
            (
                "input",
                51749,
                "$replaceOne requires 'input' to be specified",
            ),
            ("find", 51748, "$replaceOne requires 'find' to be specified"),
            (
                "replacement",
                51747,
                "$replaceOne requires 'replacement' to be specified",
            ),
        ],
    ),
    (
        "$setField",
        &[
            (
                "field",
                4161102,
                "$setField requires 'field' to be specified",
            ),
            (
                "input",
                4161109,
                "$setField requires 'input' to be specified",
            ),
            (
                "value",
                4161103,
                "$setField requires 'value' to be specified",
            ),
        ],
    ),
    (
        "$unsetField",
        &[
            (
                "field",
                4161102,
                "$unsetField requires 'field' to be specified",
            ),
            (
                "input",
                4161109,
                "$unsetField requires 'input' to be specified",
            ),
        ],
    ),
    (
        "$sortArray",
        &[
            (
                "input",
                2942502,
                "$sortArray requires 'input' to be specified",
            ),
            (
                "sortBy",
                2942503,
                "$sortArray requires 'sortBy' to be specified",
            ),
        ],
    ),
    (
        "$dateToString",
        &[("date", 18628, "Missing 'date' parameter to $dateToString")],
    ),
    // These four answered a NULL where mongod raises -- `{$dateTrunc: {}}` was
    // `null`, not an error -- which is the wrong-value class, not the
    // wrong-message one. Note the codes share no pattern with each other or
    // with `$dateToString` above: 40542 / 40522 / 5439009 / 5166303, and
    // `$dateTrunc` numbers its two fields 5439009 then 5439010 while
    // `$dateDiff` runs 5166303 / 5166304 / 5166305. All measured 8.2.11,
    // 2026-09-08.
    (
        "$dateFromString",
        &[(
            "dateString",
            40542,
            "Missing 'dateString' parameter to $dateFromString",
        )],
    ),
    (
        "$dateToParts",
        &[("date", 40522, "Missing 'date' parameter to $dateToParts")],
    ),
    (
        "$dateTrunc",
        &[
            ("date", 5439009, "Missing 'date' parameter to $dateTrunc"),
            ("unit", 5439010, "Missing 'unit' parameter to $dateTrunc"),
        ],
    ),
    (
        "$dateDiff",
        &[
            (
                "startDate",
                5166303,
                "Missing 'startDate' parameter to $dateDiff",
            ),
            (
                "endDate",
                5166304,
                "Missing 'endDate' parameter to $dateDiff",
            ),
            ("unit", 5166305, "Missing 'unit' parameter to $dateDiff"),
        ],
    ),
    // `field` is checked BEFORE `input`, which is the reverse of the order the
    // operator reads them in: `{$getField: {}}` is 3041702 (field), not 3041703
    // (input). `$setField` above agrees -- field, then input.
    (
        "$getField",
        &[
            (
                "field",
                3041702,
                "$getField requires 'field' to be specified",
            ),
            (
                "input",
                3041703,
                "$getField requires 'input' to be specified",
            ),
        ],
    ),
    (
        "$cond",
        &[
            ("if", 17080, "Missing 'if' parameter to $cond"),
            ("then", 17081, "Missing 'then' parameter to $cond"),
            ("else", 17082, "Missing 'else' parameter to $cond"),
        ],
    ),
    (
        "$let",
        &[
            ("vars", 16876, "Missing 'vars' parameter to $let"),
            ("in", 16877, "Missing 'in' parameter to $let"),
        ],
    ),
];

/// `$dateAdd` / `$dateSubtract` name all three fields in ONE message whichever
/// is missing, so they cannot use the per-field table above.
const DATE_ARITH_FIELDS: &[&str] = &["startDate", "unit", "amount"];

/// Operators whose required field must also be a NON-EMPTY array -- mongod
/// gives the same code for "absent" and "present but empty".
const REQUIRED_NON_EMPTY: &[(&str, &str, i32, &str)] = &[
    (
        "$switch",
        "branches",
        40068,
        "$switch requires at least one branch",
    ),
    (
        "$zip",
        "inputs",
        34465,
        "$zip requires at least one input array",
    ),
];

/// Reject an operator argument document that omits a required field, with
/// mongod's own code and message. `Ok(())` when nothing is missing -- including
/// for every operator not named in the tables, which are unaffected.
pub fn check_required_fields(op: &str, arg: &Bson) -> Result<(), Fallback> {
    if FCV_BEFORE_82.with(std::cell::Cell::get) && ADDED_IN_82.contains(&op) {
        return Err(Fallback::mongo(
            224,
            format!(
                "{op} is not allowed in the current feature compatibility version. See \
                 https://docs.mongodb.com/master/release-notes/8.0-compatibility/\
                 #feature-compatibility for more information."
            ),
        )
        .bare());
    }
    match op {
        "$sigmoid" => return sigmoid_parse(arg),
        "$switch" => return switch_parse(arg),
        "$sortArray" => return sort_array_parse(arg),
        "$_internalFindAllValuesAtPath" => return find_all_values_path(arg).map(|_| ()),
        "$similarityCosine" | "$similarityDotProduct" | "$similarityEuclidean" => {
            return similarity_parse(op, arg).map(|_| ())
        }
        _ => {}
    }
    let Bson::Document(d) = arg else {
        return Ok(()); // array / scalar forms are a different parse
    };
    // An unrecognised key outranks a missing required one on mongod, and the
    // operator implementations already report it, so stand aside.
    if !all_fields_recognised(op, d) {
        return Ok(());
    }
    if let Some((_, fields)) = REQUIRED_FIELDS.iter().find(|(name, _)| *name == op) {
        for (field, code, message) in *fields {
            if !d.contains_key(*field) {
                return Err(Fallback::mongo(*code, *message).bare());
            }
        }
    }
    if matches!(op, "$setField" | "$unsetField") {
        set_field_name_parse(d)?;
    }
    match op {
        "$let" => {
            if let Some(Bson::Document(vars)) = d.get("vars") {
                for name in vars.keys() {
                    if name != "CURRENT" {
                        user_var_name_parse(name)?;
                    }
                }
            }
        }
        "$map" | "$filter" => {
            match d.get("as") {
                Some(Bson::String(name)) => user_var_name_parse(name)?,
                // mongod reads a non-string `as` as the empty name (measured
                // 8.2.11 for `$filter`, 2026-10-22).
                Some(_) if op == "$filter" => {
                    return Err(Fallback::mongo(9, "empty variable names are not allowed").bare())
                }
                _ => {}
            }
        }
        "$zip" => {
            // `inputs` is a LIST of expressions, each its own array, and not an
            // expression that makes a list. Measured 8.2.11, 2026-10-20.
            if let Some(inputs) = d.get("inputs").filter(|v| !matches!(v, Bson::Array(_))) {
                return Err(Fallback::mongo(
                    34461,
                    format!(
                        "inputs must be an array of expressions, found {}",
                        type_name(inputs)
                    ),
                )
                .bare());
            }
            // Measured 8.2.11, 2026-10-22.
            if let Some(defaults) = d.get("defaults").filter(|v| !matches!(v, Bson::Array(_))) {
                return Err(Fallback::mongo(
                    34462,
                    format!(
                        "defaults must be an array of expressions, found {}",
                        type_name(defaults)
                    ),
                )
                .bare());
            }
            // mongod names "object" whatever the value is (measured 8.2.11).
            let longest = d.get("useLongestLength");
            if longest.is_some_and(|v| !matches!(v, Bson::Boolean(_))) {
                return Err(Fallback::mongo(
                    34463,
                    "useLongestLength must be a bool, found object",
                )
                .bare());
            }
            // An empty `defaults` is no defaults (measured 8.2.11).
            if let Some(Bson::Array(defaults)) = d
                .get("defaults")
                .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
            {
                if longest != Some(&Bson::Boolean(true)) {
                    return Err(Fallback::mongo(
                        34466,
                        "cannot specify defaults unless useLongestLength is true",
                    )
                    .bare());
                }
                if Some(defaults.len()) != d.get("inputs").and_then(Bson::as_array).map(Vec::len) {
                    return Err(Fallback::mongo(
                        34467,
                        "defaults and inputs must have the same length",
                    )
                    .bare());
                }
            }
        }
        _ => {}
    }
    if let Some((_, field, code, message)) =
        REQUIRED_NON_EMPTY.iter().find(|(name, ..)| *name == op)
    {
        let empty = match d.get(*field) {
            None => true,
            Some(Bson::Array(a)) => a.is_empty(),
            Some(_) => false,
        };
        if empty {
            return Err(Fallback::mongo(*code, *message).bare());
        }
    }
    if matches!(op, "$dateAdd" | "$dateSubtract")
        && DATE_ARITH_FIELDS.iter().any(|f| !d.contains_key(*f))
    {
        return Err(Fallback::mongo(
            5166402,
            format!("{op} requires startDate, unit, and amount to be present"),
        )
        .bare());
    }
    Ok(())
}

fn apply_op(op: &str, arg: &Bson, ctx: &Ctx) -> R {
    apply_op_field(op, arg, ctx).map(Field::operand)
}

/// [`apply_op`] telling MISSING from a value: the operators that can answer
/// MISSING (an element out of range, a field the input lacks) do so as
/// [`Field::Missing`], which an element that is a stored `undefined` is not.
fn apply_op_field(op: &str, arg: &Bson, ctx: &Ctx) -> Result<Field, Fallback> {
    // mongod's expression parser treats `{$op: [x]}` as ONE argument for the
    // single-argument operators, unwrapping the list. Passing the list through
    // produced silent WRONG VALUES rather than errors: `{$size: [[1, 2]]}`
    // counted the outer array (1, not 2), `{$toUpper: ["a"]}` returned
    // `["a"]`, and `{$first: ["$arr"]}` returned the whole array.
    let unwrapped;
    let arg = match arg {
        Bson::Array(a) if a.len() == 1 && fixed_arity(op) == Some(1) => {
            unwrapped = a[0].clone();
            &unwrapped
        }
        other => other,
    };
    // mongod validates the argument document's required fields BEFORE
    // evaluating anything, so a missing field is an error even when the rest of
    // the expression would not have run.
    check_required_fields(op, arg)?;
    // In mongod's slot-based engine an operator answers by SBE's rules,
    // except where the optimizer already folded it to a constant, which the
    // classic code does before either engine runs (RM-280).
    if crate::sbe::active()
        && !crate::aggregate::is_constant_expression(
            &Bson::Document(bson::doc! { op: arg.clone() }),
            &ctx.constant_vars(),
        )
    {
        if let Some(answer) = sbe_ops::apply(op, arg, ctx) {
            return answer.map(Field::Value);
        }
    }
    match op {
        "$arrayElemAt" => op_array_elem_at_field(arg, ctx),
        "$first" => op_first_last_field(arg, ctx, true),
        "$last" => op_first_last_field(arg, ctx, false),
        "$getField" => op_get_field_field(arg, ctx),
        "$meta" => op_meta_field(arg),
        _ => apply_classic(op, arg, ctx).map(Field::Value),
    }
}

/// An operator by the classic engine's rules, its argument already unwrapped.
fn apply_classic(op: &str, arg: &Bson, ctx: &Ctx) -> R {
    match op {
        // `$const` is the name mongod itself gives a literal, and takes one.
        "$literal" | "$const" => Ok(arg.clone()),
        // The expression it holds (measured 8.2.11, 2026-12-29).
        "$expr" => eval(arg, ctx),
        // $eq/$ne use Python `==` (total: null==null is true, different types
        // are unequal); the ordering ops use Python `<`/`>` (incomparable —
        // incl. null-vs-null — raises TypeError, caught as false).
        "$eq" => eq_op(arg, ctx, false),
        "$ne" => eq_op(arg, ctx, true),
        "$gt" => ord_op(arg, ctx, |o| o == Ordering::Greater),
        "$gte" => ord_op(arg, ctx, |o| o != Ordering::Less),
        "$lt" => ord_op(arg, ctx, |o| o == Ordering::Less),
        "$lte" => ord_op(arg, ctx, |o| o != Ordering::Greater),
        "$and" => logic(arg, ctx, true),
        "$or" => logic(arg, ctx, false),
        "$not" => {
            let inner = match arg {
                Bson::Array(a) if !a.is_empty() => &a[0],
                other => other,
            };
            Ok(Bson::Boolean(!truthy(&eval(inner, ctx)?)))
        }
        "$cond" => op_cond(arg, ctx, eval),
        "$ifNull" => op_if_null(arg, ctx, eval),
        "$switch" => op_switch(arg, ctx, eval),
        "$add" => arith_nary(arg, ctx, false),
        "$multiply" => arith_nary(arg, ctx, true),
        "$subtract" => op_subtract(arg, ctx),
        "$divide" => op_divide(arg, ctx),
        "$mod" => op_mod(arg, ctx),
        "$size" => op_size(arg, ctx),
        "$arrayElemAt" => op_array_elem_at_field(arg, ctx).map(Field::operand),
        "$first" => op_first_last_field(arg, ctx, true).map(Field::operand),
        "$last" => op_first_last_field(arg, ctx, false).map(Field::operand),
        "$firstN" => op_first_last_n(arg, ctx, true),
        "$lastN" => op_first_last_n(arg, ctx, false),
        "$maxN" => op_max_min_n(arg, ctx, true),
        "$minN" => op_max_min_n(arg, ctx, false),
        "$concatArrays" => op_concat_arrays(arg, ctx),
        "$reverseArray" => op_reverse_array(arg, ctx),
        "$sortArray" => op_sort_array(arg, ctx),
        "$in" => op_in(arg, ctx),
        "$slice" => op_slice(arg, ctx),
        "$indexOfArray" => op_index_of_array(arg, ctx),
        // $sum/$avg/$max/$min as expression operators (MongoDB 5.0+)
        "$sum" => op_expr_sum(arg, ctx),
        "$stdDevPop" => op_expr_std_dev(arg, ctx, true),
        "$stdDevSamp" => op_expr_std_dev(arg, ctx, false),
        "$avg" => op_expr_avg(arg, ctx),
        "$max" => op_expr_max(arg, ctx),
        "$min" => op_expr_min(arg, ctx),
        // strings
        "$concat" => op_concat(arg, ctx),
        "$toLower" => op_to_case(arg, ctx, false),
        "$toUpper" => op_to_case(arg, ctx, true),
        "$strLenCP" => op_str_len_cp(arg, ctx),
        "$split" => op_split(arg, ctx),
        "$substrCP" => op_substr_cp(arg, ctx),
        // mongod: $substr is a deprecated alias of $substrBytes (byte-based).
        "$substrBytes" | "$substr" => op_substr_bytes(arg, ctx),
        "$indexOfCP" => op_index_of(arg, ctx, false),
        "$indexOfBytes" => op_index_of(arg, ctx, true),
        "$trim" => op_trim(arg, ctx, TrimSide::Both),
        "$ltrim" => op_trim(arg, ctx, TrimSide::Left),
        "$rtrim" => op_trim(arg, ctx, TrimSide::Right),
        // objects
        "$mergeObjects" => op_merge_objects(arg, ctx),
        "$median" => op_percentile_expr(arg, ctx, true),
        "$percentile" => op_percentile_expr(arg, ctx, false),
        "$objectToArray" => op_object_to_array(arg, ctx),
        "$getField" => op_get_field_field(arg, ctx).map(Field::operand),
        "$setField" => op_set_field(arg, ctx),
        "$unsetField" => op_unset_field(arg, ctx),
        "$zip" => op_zip(arg, ctx),
        // scope-introducing
        "$let" => op_let(arg, ctx, eval),
        "$map" => op_map(arg, ctx),
        "$filter" => op_filter(arg, ctx),
        "$reduce" => op_reduce(arg, ctx),
        // set operators (BSON-order sort/equality; unsortable elements defer)
        "$setUnion" => op_set_union(arg, ctx),
        "$setIntersection" => op_set_intersection(arg, ctx),
        "$setDifference" => op_set_difference(arg, ctx),
        "$setEquals" => op_set_equals(arg, ctx),
        "$setIsSubset" => op_set_is_subset(arg, ctx),
        "$allElementsTrue" => op_elements_true(arg, ctx, true),
        "$anyElementTrue" => op_elements_true(arg, ctx, false),
        "$cmp" => op_cmp(arg, ctx),
        "$binarySize" => op_binary_size(arg, ctx),
        "$bsonSize" => op_bson_size(arg, ctx),
        "$degreesToRadians" => op_deg_rad(arg, ctx, true),
        "$radiansToDegrees" => op_deg_rad(arg, ctx, false),
        // date component extractors — bare date expr or `{date, timezone}` object
        // form (fixed-offset + named zones from `crate::tzdb`; instant→local)
        "$year" => date_part(arg, ctx, DatePart::Year),
        "$month" => date_part(arg, ctx, DatePart::Month),
        "$dayOfMonth" => date_part(arg, ctx, DatePart::Day),
        "$hour" => date_part(arg, ctx, DatePart::Hour),
        "$minute" => date_part(arg, ctx, DatePart::Minute),
        "$second" => date_part(arg, ctx, DatePart::Second),
        "$millisecond" => date_part(arg, ctx, DatePart::Millisecond),
        "$dayOfWeek" => date_part(arg, ctx, DatePart::DayOfWeek),
        "$dayOfYear" => date_part(arg, ctx, DatePart::DayOfYear),
        "$week" => date_part(arg, ctx, DatePart::Week),
        "$isoWeek" => date_part(arg, ctx, DatePart::IsoWeek),
        "$isoDayOfWeek" => date_part(arg, ctx, DatePart::IsoDayOfWeek),
        "$isoWeekYear" => date_part(arg, ctx, DatePart::IsoWeekYear),
        // date arithmetic (UTC; no timezone arg form)
        "$dateAdd" => op_date_add(arg, ctx, 1),
        "$dateSubtract" => op_date_add(arg, ctx, -1),
        "$dateDiff" => op_date_diff(arg, ctx),
        "$dateTrunc" => op_date_trunc(arg, ctx),
        // type conversions -- every shorthand IS `$convert` with that target,
        // routed through the one implementation. See `op_to_shorthand`.
        "$toInt" => op_to_shorthand(arg, ctx, 16),
        "$toLong" => op_to_shorthand(arg, ctx, 18),
        "$toDouble" => op_to_shorthand(arg, ctx, 1),
        "$toDecimal" => op_to_shorthand(arg, ctx, 19),
        "$toDate" => op_to_shorthand(arg, ctx, 9),
        "$toObjectId" => op_to_shorthand(arg, ctx, 7),
        "$toUUID" => op_to_uuid(arg, ctx),
        "$convert" => op_convert(arg, ctx),
        "$toBool" => op_to_shorthand(arg, ctx, 8),
        "$toString" => op_to_shorthand(arg, ctx, 2),
        "$regexMatch" => op_regex_match(arg, ctx),
        "$regexFind" => op_regex_find(arg, ctx),
        "$regexFindAll" => op_regex_find_all(arg, ctx),
        // math: the transcendentals $exp/$ln/$log/$log10 are computed natively
        // (Rust f64 and CPython share the platform libm, so the anticipated
        // last-ULP divergence doesn't materialise); $sqrt is IEEE exactly-rounded.
        "$abs" => op_abs(arg, ctx),
        "$floor" => op_floor_ceil(arg, ctx, false),
        "$ceil" => op_floor_ceil(arg, ctx, true),
        "$sqrt" => op_sqrt(arg, ctx),
        "$exp" => op_exp(arg, ctx),
        "$sigmoid" => eval(&sigmoid_form(arg), ctx),
        "$similarityCosine" | "$similarityDotProduct" | "$similarityEuclidean" => {
            op_similarity(op, arg, ctx)
        }
        "$ln" => op_ln(arg, ctx),
        "$log" => op_log(arg, ctx),
        "$log10" => op_log10(arg, ctx),
        "$pow" => op_pow(arg, ctx),
        "$round" => op_round(arg, ctx),
        "$trunc" => op_trunc(arg, ctx),
        // trig (int/long/double -> Double via libm, matching Python `math`
        // bit-for-bit on-platform like $exp/$ln; bool / Decimal128 / domain
        // violations defer to the Python oracle)
        "$sin" => op_trig(arg, ctx, Trig::Sin),
        "$cos" => op_trig(arg, ctx, Trig::Cos),
        "$tan" => op_trig(arg, ctx, Trig::Tan),
        "$asin" => op_trig(arg, ctx, Trig::Asin),
        "$acos" => op_trig(arg, ctx, Trig::Acos),
        "$atan" => op_trig(arg, ctx, Trig::Atan),
        "$atan2" => op_atan2(arg, ctx),
        "$sinh" => op_trig(arg, ctx, Trig::Sinh),
        "$cosh" => op_trig(arg, ctx, Trig::Cosh),
        "$tanh" => op_trig(arg, ctx, Trig::Tanh),
        "$asinh" => op_trig(arg, ctx, Trig::Asinh),
        "$acosh" => op_trig(arg, ctx, Trig::Acosh),
        "$atanh" => op_trig(arg, ctx, Trig::Atanh),
        // bitwise (int / long operands; a bool / double / other defers to Python,
        // whose exact type-error message is the oracle)
        "$bitAnd" => op_bit_fold(arg, ctx, BitOp::And),
        "$bitOr" => op_bit_fold(arg, ctx, BitOp::Or),
        "$bitXor" => op_bit_fold(arg, ctx, BitOp::Xor),
        "$bitNot" => op_bit_not(arg, ctx),
        "$dateFromString" => op_date_from_string(arg, ctx),
        "$dateToString" => op_date_to_string(arg, ctx),
        // misc structural / deterministic
        "$dateToParts" => op_date_to_parts(arg, ctx),
        "$dateFromParts" => op_date_from_parts(arg, ctx),
        "$tsSecond" => op_ts_field(arg, ctx, true),
        "$tsIncrement" => op_ts_field(arg, ctx, false),
        "$type" => op_type(arg, ctx),
        "$isNumber" => op_is_number(arg, ctx),
        "$isArray" => op_is_array(arg, ctx),
        "$toHashedIndexKey" => op_to_hashed_index_key(arg, ctx),
        "$_internalFindAllValuesAtPath" => op_find_all_values_at_path(arg, ctx),
        "$strcasecmp" => op_strcasecmp(arg, ctx),
        "$replaceOne" => op_replace(arg, ctx, false),
        "$replaceAll" => op_replace(arg, ctx, true),
        "$range" => op_range(arg, ctx),
        "$strLenBytes" => op_str_len_bytes(arg, ctx),
        "$arrayToObject" => op_array_to_object(arg, ctx),
        // non-deterministic: a fresh uniform double in [0, 1) (mirrors
        // `expressions._op_rand` / `random.random()`; not byte-pinned to it).
        "$rand" => op_rand(arg),
        "$meta" => op_meta_field(arg).map(Field::operand),
        _ => Err(Fallback::Defer),
    }
}

/// Aggregation-expression operators this engine recognises — the `$`-prefixed
/// keys `apply_op` dispatches on, plus the special-cased `$literal`. A recognised
/// operator that can't be reproduced exactly returns `Fallback` (deferred), which
/// is *not* an "unknown operator"; only a `$`-key absent from this set is. Used
/// only by [`first_unknown_expr_operator`] to shape mongod's context-specific
/// unknown-expression error, so it must stay in step with `apply_op`'s arms
/// (guarded by a test).
pub const KNOWN_EXPR_OPS: &[&str] = &[
    // Added in 8.2 (refused under FCV 8.0 by the command layer).
    "$sigmoid",
    "$similarityCosine",
    "$similarityDotProduct",
    "$similarityEuclidean",
    "$literal",
    "$const",
    "$expr",
    "$eq",
    "$ne",
    "$gt",
    "$gte",
    "$lt",
    "$lte",
    "$and",
    "$or",
    "$not",
    "$cond",
    "$ifNull",
    "$switch",
    "$add",
    "$multiply",
    "$subtract",
    "$divide",
    "$mod",
    "$size",
    "$arrayElemAt",
    "$first",
    "$last",
    "$firstN",
    "$lastN",
    "$maxN",
    "$minN",
    "$concatArrays",
    "$reverseArray",
    "$sortArray",
    "$in",
    "$slice",
    "$indexOfArray",
    "$sum",
    "$avg",
    "$max",
    "$min",
    "$concat",
    "$toLower",
    "$toUpper",
    "$strLenCP",
    "$split",
    "$substrCP",
    "$substr",
    "$substrBytes",
    "$indexOfCP",
    "$indexOfBytes",
    "$trim",
    "$ltrim",
    "$rtrim",
    "$median",
    "$mergeObjects",
    "$percentile",
    "$objectToArray",
    "$getField",
    "$setField",
    "$unsetField",
    "$zip",
    "$let",
    "$map",
    "$filter",
    "$reduce",
    "$setUnion",
    "$setIntersection",
    "$setDifference",
    "$setEquals",
    "$setIsSubset",
    "$allElementsTrue",
    "$anyElementTrue",
    "$cmp",
    "$binarySize",
    "$bsonSize",
    "$degreesToRadians",
    "$radiansToDegrees",
    "$year",
    "$month",
    "$dayOfMonth",
    "$hour",
    "$minute",
    "$second",
    "$millisecond",
    "$dayOfWeek",
    "$dayOfYear",
    "$week",
    "$isoWeek",
    "$isoDayOfWeek",
    "$isoWeekYear",
    "$dateAdd",
    "$dateSubtract",
    "$dateDiff",
    "$dateTrunc",
    "$toInt",
    "$toLong",
    "$toDouble",
    "$toDecimal",
    "$toDate",
    "$toObjectId",
    "$toUUID",
    "$convert",
    "$toBool",
    "$toString",
    "$regexMatch",
    "$regexFind",
    "$regexFindAll",
    "$abs",
    "$floor",
    "$ceil",
    "$sqrt",
    "$exp",
    "$ln",
    "$log",
    "$log10",
    "$pow",
    "$round",
    "$trunc",
    // `apply_op` has dispatched these since the expression forms landed, but
    // they were never added here -- so `validate_unknown_exprs` rejected them
    // as unknown before the evaluator ever ran, and `{$stdDevSamp: [1, 2]}`
    // answered `168 Unrecognized expression` where mongod 8.2.11 answers
    // 0.7071067811865476. The Python server had them all along.
    "$stdDevPop",
    "$stdDevSamp",
    "$sin",
    "$cos",
    "$tan",
    "$asin",
    "$acos",
    "$atan",
    "$atan2",
    "$sinh",
    "$cosh",
    "$tanh",
    "$asinh",
    "$acosh",
    "$atanh",
    "$bitAnd",
    "$bitOr",
    "$bitXor",
    "$bitNot",
    "$dateFromString",
    "$dateToString",
    "$dateToParts",
    "$dateFromParts",
    "$tsSecond",
    "$tsIncrement",
    "$type",
    "$isNumber",
    "$isArray",
    "$toHashedIndexKey",
    "$_internalFindAllValuesAtPath",
    "$strcasecmp",
    "$replaceOne",
    "$replaceAll",
    "$range",
    "$strLenBytes",
    "$arrayToObject",
    "$rand",
    "$meta",
];

/// An unknown `$`-operator at the TOP LEVEL of `expr`, without recursing.
///
/// The position matters because mongod answers two different codes for the
/// same `$project` (probed 8.2.11, 2026-09-17):
///
/// ```text
/// {$project: {n: {$nosuch: 1}}}               31325 ... Unknown expression $nosuch
/// {$project: {n: {$add: [{$nosuch: 1}, 1]}}}    168 ... Unrecognized expression '$nosuch'
/// ```
///
/// The top-level value of a `$project` field is parsed by the PROJECTION
/// parser, which owns 31325; anything deeper belongs to the generic expression
/// parser and its 168. [`first_unknown_expr_operator`] recurses and so cannot
/// tell those apart -- using it for the 31325 check labelled the nested case
/// 31325 as well, which is what this exists to stop.
pub fn top_level_unknown_expr_operator(expr: &Bson) -> Option<String> {
    let d = expr.as_document()?;
    if d.len() != 1 {
        return None;
    }
    let (key, _) = d.iter().next()?;
    // A DBRef name (`$id`) is a field, not an operator.
    if !key.starts_with('$')
        || KNOWN_EXPR_OPS.contains(&key.as_str())
        || crate::expr_parse::field_name_problem(key).is_none()
    {
        return None;
    }
    Some(key.clone())
}

/// The first `$`-prefixed expression operator in `expr` (recursing through
/// arrays and nested single-key operator documents) that this engine does not
/// recognise, e.g. `$notreal` for `{$notreal: [1, 2]}`. mongod rejects an
/// unrecognised expression operator with a context-specific "unknown
/// expression" error (`168 InvalidPipelineOperator` in a query `$expr`;
/// `Location31325` inside `$project`), so the command layer uses this to shape
/// that error rather than the generic `Fallback` → `BadValue`. A recognised
/// operator that merely defers to Python is *not* reported here. `None` when
/// every operator in the tree is recognised.
pub fn first_unknown_expr_operator(expr: &Bson) -> Option<String> {
    match expr {
        Bson::Array(a) => {
            for e in a {
                if let Some(op) = first_unknown_expr_operator(e) {
                    return Some(op);
                }
            }
            None
        }
        Bson::Document(d) => {
            if d.len() == 1 {
                let (key, val) = d.iter().next().unwrap();
                if key.starts_with('$') {
                    // A literal is a value, whatever its fields are named.
                    if key == "$literal" || key == "$const" {
                        return None;
                    }
                    if !KNOWN_EXPR_OPS.contains(&key.as_str()) {
                        return Some(key.clone());
                    }
                    return first_unknown_expr_operator(val);
                }
            }
            for v in d.values() {
                if let Some(op) = first_unknown_expr_operator(v) {
                    return Some(op);
                }
            }
            None
        }
        _ => None,
    }
}

thread_local! {
    static IN_QUERY_FILTER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While alive, expressions are evaluated inside a query filter's `$expr`.
pub(crate) struct QueryFilterScope(bool);

impl Drop for QueryFilterScope {
    fn drop(&mut self) {
        IN_QUERY_FILTER.with(|f| f.set(self.0));
    }
}

/// Mark the expressions evaluated until the guard drops as a query filter's.
pub(crate) fn enter_query_filter() -> QueryFilterScope {
    QueryFilterScope(IN_QUERY_FILTER.with(|f| f.replace(true)))
}

fn in_query_filter() -> bool {
    IN_QUERY_FILTER.with(std::cell::Cell::get)
}

thread_local! {
    static NO_METADATA: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `body` with every `{$meta: ..}` a read of nothing, as it is in the
/// pipeline of an update: mongod refuses none there, whatever its query
/// (measured 8.2.11, 2026-12-29).
pub fn with_metadata_missing<T>(body: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            NO_METADATA.with(|f| f.set(self.0));
        }
    }
    let _restore = Restore(NO_METADATA.with(|f| f.replace(true)));
    body()
}

/// Whether a metadata read that has none to read answers missing.
fn metadata_reads_missing() -> bool {
    in_query_filter() || NO_METADATA.with(std::cell::Cell::get)
}

/// `$meta`: a document's metadata. This engine keeps none with a document,
/// so a keyword mongod knows evaluates to MISSING -- which is mongod's
/// answer wherever the metadata is not available (measured 8.2.11:
/// `{$addFields: {r: {$meta: "recordId"}}}` adds nothing, a `$group` keyed
/// on it groups under null). The command layer supplies the record id and
/// the index key where mongod has them, before the pipeline runs. A bad
/// argument is refused at parse time (17307 / 17308).
///
/// The text score and the `$geoNear` distance and point are refused, as
/// mongod refuses them without a `$text` query or a `$geoNear` stage
/// (40218). After a `$geoNear` the command layer rewrites them into reads
/// of fields the stage writes, and `sortKey` after a `$sort` likewise
/// (`agg_meta::rewrite_sort_metadata`); with no `$sort` in reach `sortKey`
/// becomes `[]` in `$addFields` and `$group` there, is missing in a query
/// filter's `$expr`, and is refused here otherwise.
fn op_meta_field(arg: &Bson) -> Result<Field, Fallback> {
    let unavailable = |what: &str| {
        Err(Fallback::mongo(
            40218,
            format!("query requires {what} metadata, but it is not available"),
        )
        .bare())
    };
    match arg {
        Bson::String(s) => match s.as_str() {
            // A `find`'s filter reads none, the score of its own `$text`
            // included (measured 8.2.11, 2026-12-29); a pipeline whose
            // `$match` asks for one was refused as it parsed.
            "textScore" | "geoNearDistance" | "geoNearPoint" | "score" | "scoreDetails"
                if metadata_reads_missing() =>
            {
                Ok(Field::Missing)
            }
            "textScore" => unavailable("text score"),
            "geoNearDistance" => unavailable("$geoNear distance"),
            "geoNearPoint" => unavailable("$geoNear point"),
            // Set by `$score`, `$rankFusion` and `$scoreFusion`, after which
            // the command layer reads it from a field instead (`hybrid`).
            "score" => unavailable("score"),
            "scoreDetails" => unavailable("scoreDetails"),
            // A query filter never sees a sort key: in a `find` filter's or
            // a `$match`'s `$expr` it is missing (mongod 8.2.11,
            // 2026-10-22; RM-252). Elsewhere the command layer rewrites it.
            "sortKey" if metadata_reads_missing() => Ok(Field::Missing),
            "sortKey" => Err(Fallback::Defer),
            known if crate::projection::META_KEYWORDS.contains(&known) => Ok(Field::Missing),
            _ => Err(Fallback::Defer),
        },
        _ => Err(Fallback::Defer),
    }
}

/// `$rand`: a uniform random double in [0, 1). The argument must be an empty
/// document (anything else is a parse error in mongod). Mirrors
/// `expressions._op_rand` — non-deterministic, so the two engines agree on the
/// *shape* (a double in range), not the exact value.
fn op_rand(arg: &Bson) -> R {
    match arg {
        // An empty ARRAY is the no-argument call too: `apply_op` hands `$rand`
        // its raw spec, and `{$rand: []}` answers a draw on mongod where this
        // reported the operator unsupported. The malformed forms are refused
        // at parse time (`argtypes::expression_shape_problem`).
        Bson::Document(d) if d.is_empty() => Ok(Bson::Double(rand::random::<f64>())),
        Bson::Array(a) if a.is_empty() => Ok(Bson::Double(rand::random::<f64>())),
        _ => Err(Fallback::Defer),
    }
}

#[derive(Clone, Copy)]
enum BitOp {
    And,
    Or,
    Xor,
}

impl BitOp {
    /// The operator name mongod puts in its wrong-operand message.
    fn name(self) -> &'static str {
        match self {
            BitOp::And => "$bitAnd",
            BitOp::Or => "$bitOr",
            BitOp::Xor => "$bitXor",
        }
    }
}

/// A `$bit*` operand as `(value, is_long)` — int (32) or long (64) only. Bool /
/// double / anything else returns `None` so the caller defers to Python (whose
/// exact "only supports int and long operands" error is the oracle). Values are
/// held in `i64`; an `Int32` sign-extends, and the caller narrows back with
/// `as i32` when no long operand was seen.
fn bit_operand(v: &Bson) -> Option<(i64, bool)> {
    match v {
        Bson::Int32(n) => Some((*n as i64, false)),
        Bson::Int64(n) => Some((*n, true)),
        _ => None, // bool / double / string / ... -> Python raises
    }
}

/// Wrap a bitwise result: `Int64` when any operand was long, else `Int32`
/// (the low 32 bits — correct two's-complement for int operands, matching the
/// pure `_bit_result`).
fn bit_result(value: i64, is_long: bool) -> Bson {
    if is_long {
        Bson::Int64(value)
    } else {
        Bson::Int32(value as i32)
    }
}

/// `$bitAnd` / `$bitOr` / `$bitXor`: fold int/long operands. A null operand makes
/// the result null; the result is long iff any operand was long; an empty list is
/// the operator's identity (all-ones for and, 0 for or/xor). Mirrors the pure
/// `_op_bit_fold`.
fn op_bit_fold(arg: &Bson, ctx: &Ctx, op: BitOp) -> R {
    let vals = eval_args(arg, ctx)?;
    if vals.iter().any(is_null) {
        return Ok(Bson::Null);
    }
    let mut acc: i64 = match op {
        BitOp::And => -1,
        BitOp::Or | BitOp::Xor => 0,
    };
    let mut is_long = false;
    for v in &vals {
        let (n, lng) = bit_operand(v).ok_or_else(|| {
            // One sentence for every bad operand -- mongod names no type here,
            // unlike its other guards (probed 8.2.11).
            Fallback::mongo(
                14,
                format!("{} only supports int and long operands.", op.name()),
            )
        })?;
        is_long |= lng;
        acc = match op {
            BitOp::And => acc & n,
            BitOp::Or => acc | n,
            BitOp::Xor => acc ^ n,
        };
    }
    Ok(bit_result(acc, is_long))
}

/// `$bitNot`: bitwise complement of a single int/long operand (null → null).
fn op_bit_not(arg: &Bson, ctx: &Ctx) -> R {
    let v = eval(arg, ctx)?;
    if is_null(&v) {
        return Ok(Bson::Null);
    }
    let (n, is_long) = bit_operand(&v).ok_or_else(|| {
        // `$bitNot` splits where the FOLD operators do not: a non-numeric
        // operand is 28765 ("only supports numeric types, not string") and a
        // numeric one it cannot use -- a double or decimal -- is 14, which
        // names the type and ends in a period. `$bitAnd` / `$bitOr` /
        // `$bitXor` answer 14 with one sentence for every bad operand.
        // Probed 8.2.11 (2026-09-02).
        if crate::numeric::classify(&v).is_some() {
            wrong_type(
                14,
                "$bitNot only supports int and long, not: {}.",
                arg,
                &v,
                ctx,
            )
        } else {
            wrong_type(
                28765,
                "$bitNot only supports numeric types, not {}",
                arg,
                &v,
                ctx,
            )
        }
    })?;
    Ok(bit_result(!n, is_long))
}

// --- comparison ---------------------------------------------------------

/// Comparison operands, evaluated in FIELD-VALUE position so a missing path
/// stays `Bson::Undefined` instead of collapsing to null.
///
/// The comparison operators are the one place in the expression language where
/// the difference is observable: `$eq: ["$absent", null]` is **false** on
/// mongod while `$eq: ["$explicitNull", null]` is true, and a missing field
/// ranks below every real value including MinKey (probed 6.0.16:
/// `$cmp: ["$absent", MinKey]` is -1). Everywhere else an operator argument
/// resolving to a missing path is simply null, which is why this is not
/// `eval_field_value` for every operator.
/// Mirrors `expressions.py::_cmp_operand`.
fn cmp_operands(arg: &Bson, ctx: &Ctx) -> Result<Option<(Bson, Bson)>, Fallback> {
    if let Bson::Array(items) = arg {
        if items.len() == 2 {
            return Ok(Some((
                eval_field_value(&items[0], ctx)?,
                eval_field_value(&items[1], ctx)?,
            )));
        }
    }
    Ok(None)
}

fn is_missing(v: &Bson) -> bool {
    matches!(v, Bson::Undefined)
}

fn eq_op(arg: &Bson, ctx: &Ctx, negate: bool) -> R {
    let (a, b) = match cmp_operands(arg, ctx)? {
        Some(pair) => pair,
        None => return Err(Fallback::Defer), // Python unpacks exactly 2 -> ValueError otherwise
    };
    // A missing field equals only another missing field.
    let e = if is_missing(&a) || is_missing(&b) {
        is_missing(&a) && is_missing(&b)
    } else {
        py_eq(&a, &b)?
    };
    Ok(Bson::Boolean(if negate { !e } else { e }))
}

fn ord_op(arg: &Bson, ctx: &Ctx, pred: fn(Ordering) -> bool) -> R {
    let (a, b) = match cmp_operands(arg, ctx)? {
        Some(pair) => pair,
        None => return Err(Fallback::Defer),
    };
    if is_missing(&a) || is_missing(&b) {
        let ord = if is_missing(&a) && is_missing(&b) {
            Ordering::Equal
        } else if is_missing(&a) {
            Ordering::Less
        } else {
            Ordering::Greater
        };
        return Ok(Bson::Boolean(pred(ord)));
    }
    // mongod's BSON order, the same `op_cmp` uses -- NOT Python's operators.
    // This used to read `None => false` under the comment "Python `<`/`>` on
    // incomparable operands raises -> False", so every CROSS-TYPE comparison
    // answered false: `{$gt: ["abc", 1]}` is true on mongod, a string sorting
    // after a number, and `{$lt: [null, 1]}` likewise. Justifying behaviour by
    // the other engine rather than by the reference server, again.
    // `is_comparable`, NOT `is_sortable`: the narrow predicate guards the sort
    // engines, and gating a single comparison on it made every Binary /
    // Timestamp / Regex / Code / MinKey / MaxKey / NaN operand a BadValue.
    if !crate::order::is_comparable(&a) || !crate::order::is_comparable(&b) {
        return Err(Fallback::Defer);
    }
    Ok(Bson::Boolean(pred(crate::order::cmp(&a, &b))))
}

/// Python ordering (`<`/`>`): `None` when the operands aren't orderable
/// (different types, null, regex — Python raises `TypeError`, caught as false).
/// `Err(Fallback::Defer)` for Decimal128 / arrays / docs / exotic (deferred).
pub fn py_order(a: &Bson, b: &Bson) -> Result<Option<Ordering>, Fallback> {
    if matches!(a, Bson::Decimal128(_) | Bson::Array(_) | Bson::Document(_))
        || matches!(b, Bson::Decimal128(_) | Bson::Array(_) | Bson::Document(_))
        || is_exotic(a)
        || is_exotic(b)
    {
        return Err(Fallback::Defer);
    }
    if let Some(r) = numeric::fast_cmp_numberish(a, b) {
        return Ok(r);
    }
    if numeric::is_numberish(a) != numeric::is_numberish(b) {
        return Ok(None); // numberish vs non-numberish -> TypeError -> False
    }
    Ok(match (a, b) {
        (Bson::String(x), Bson::String(y)) => Some(x.cmp(y)),
        (Bson::DateTime(x), Bson::DateTime(y)) => {
            Some(x.timestamp_millis().cmp(&y.timestamp_millis()))
        }
        (Bson::Timestamp(x), Bson::Timestamp(y)) => {
            Some((x.time, x.increment).cmp(&(y.time, y.increment)))
        }
        (Bson::ObjectId(x), Bson::ObjectId(y)) => Some(x.bytes().cmp(&y.bytes())),
        // Length, then subtype, then bytes, as mongod orders BinData (RM-232).
        (Bson::Binary(x), Bson::Binary(y)) => Some(crate::order::bindata_cmp(x, y)),
        // null-vs-null, regex, and different types are not orderable in Python.
        _ => None,
    })
}

fn is_exotic(b: &Bson) -> bool {
    matches!(
        b,
        Bson::JavaScriptCode(_)
            | Bson::JavaScriptCodeWithScope(_)
            | Bson::Symbol(_)
            | Bson::DbPointer(_)
            | Bson::Undefined
    )
}

// --- logic / control flow ----------------------------------------------

fn logic(arg: &Bson, ctx: &Ctx, all: bool) -> R {
    // A single non-array operand is a one-element list to mongod:
    // `{$and: "$s"}` and `{$or: ""}` are both valid and both true. This
    // deferred them.
    let single;
    let items: &Vec<Bson> = match arg {
        Bson::Array(items) => items,
        other => {
            single = vec![other.clone()];
            &single
        }
    };
    for item in items {
        let t = truthy(&eval(item, ctx)?);
        if all && !t {
            return Ok(Bson::Boolean(false));
        }
        if !all && t {
            return Ok(Bson::Boolean(true));
        }
    }
    Ok(Bson::Boolean(all))
}

fn op_cond<T>(
    arg: &Bson,
    ctx: &Ctx,
    ret: fn(&Bson, &Ctx) -> Result<T, Fallback>,
) -> Result<T, Fallback> {
    match arg {
        Bson::Document(d) => {
            let (cond, then, els) = (d.get("if"), d.get("then"), d.get("else"));
            let (Some(cond), Some(then), Some(els)) = (cond, then, els) else {
                return Err(Fallback::Defer);
            };
            if truthy(&eval(cond, ctx)?) {
                ret(then, ctx)
            } else {
                ret(els, ctx)
            }
        }
        Bson::Array(a) if a.len() == 3 => {
            if truthy(&eval(&a[0], ctx)?) {
                ret(&a[1], ctx)
            } else {
                ret(&a[2], ctx)
            }
        }
        _ => Err(Fallback::Defer),
    }
}

fn op_if_null<T: Answer>(
    arg: &Bson,
    ctx: &Ctx,
    ret: fn(&Bson, &Ctx) -> Result<T, Fallback>,
) -> Result<T, Fallback> {
    let Bson::Array(items) = arg else {
        return Err(Fallback::Defer);
    };
    if items.len() < 2 {
        return Err(Fallback::Defer);
    }
    let (fallback, checks) = items.split_last().unwrap();
    for check in checks {
        let v = ret(check, ctx)?;
        // A MISSING check is skipped exactly like a null one: `$ifNull` looks
        // for the first argument that HAS a value.
        if !v.has_no_value() {
            return Ok(v);
        }
    }
    ret(fallback, ctx)
}

/// `$switch`'s parse, as mongod 8.2.11 checks it (RM-242): the argument is an
/// object (40060) whose keys are `branches` and `default` (40067); `branches`
/// is an array (40061) of objects (40062) whose keys are `case` and `then`
/// (40063), each present (40064 / 40065); and there is at least one (40068).
/// mongod reads the fields in order, so the first bad one names the error.
fn switch_parse(arg: &Bson) -> Result<(), Fallback> {
    let refuse = |code: i32, message: String| Err(Fallback::mongo(code, message).bare());
    let Bson::Document(d) = arg else {
        return refuse(
            40060,
            format!(
                "$switch requires an object as an argument, found: {}",
                type_name(arg)
            ),
        );
    };
    let mut branch_count = 0;
    for (key, value) in d {
        match key.as_str() {
            "branches" => {
                let Bson::Array(branches) = value else {
                    return refuse(
                        40061,
                        format!(
                            "$switch expected an array for 'branches', found: {}",
                            type_name(value)
                        ),
                    );
                };
                for branch in branches {
                    let Bson::Document(b) = branch else {
                        return refuse(
                            40062,
                            format!(
                                "$switch expected each branch to be an object, found: {}",
                                type_name(branch)
                            ),
                        );
                    };
                    if let Some(k) = b.keys().find(|k| !matches!(k.as_str(), "case" | "then")) {
                        return refuse(
                            40063,
                            format!("$switch found an unknown argument to a branch: {k}"),
                        );
                    }
                    if !b.contains_key("case") {
                        return refuse(
                            40064,
                            "$switch requires each branch have a 'case' expression".into(),
                        );
                    }
                    if !b.contains_key("then") {
                        return refuse(
                            40065,
                            "$switch requires each branch have a 'then' expression.".into(),
                        );
                    }
                }
                branch_count += branches.len();
            }
            "default" => {}
            other => return refuse(40067, format!("$switch found an unknown argument: {other}")),
        }
    }
    if branch_count == 0 {
        return refuse(40068, "$switch requires at least one branch".into());
    }
    Ok(())
}

fn op_switch<T>(
    arg: &Bson,
    ctx: &Ctx,
    ret: fn(&Bson, &Ctx) -> Result<T, Fallback>,
) -> Result<T, Fallback> {
    // `switch_parse` has checked the shape; a malformed `$switch` never gets here.
    let (Bson::Document(d), Some(Bson::Array(branches))) =
        (arg, arg.as_document().and_then(|d| d.get("branches")))
    else {
        return Err(Fallback::Defer);
    };
    let mut constant = true;
    for branch in branches {
        let Some((Some(case), Some(then))) =
            branch.as_document().map(|b| (b.get("case"), b.get("then")))
        else {
            return Err(Fallback::Defer);
        };
        if truthy(&eval(case, ctx)?) {
            return ret(then, ctx);
        }
        constant &= crate::aggregate::is_constant_expression(case, &ctx.constant_vars());
    }
    if let Some(def) = d.get("default") {
        return ret(def, ctx);
    }
    // No branch matched and there is no default. mongod drops every constant
    // false case while it optimizes, and refuses a `$switch` left with none
    // (40069) before reading a document; one with a case that reads the
    // document fails per document (40066). Each used to defer, which outside
    // `$project` answered 2 "not supported".
    if constant {
        Err(Fallback::mongo(
            40069,
            "Cannot execute a switch statement where all the cases evaluate to false without a default",
        )
        .with_folded(true))
    } else {
        Err(Fallback::mongo(
            no_branch_code(),
            "$switch could not find a matching branch for an input, and no default was specified.",
        )
        .with_folded(false))
    }
}

/// The code of a `$switch` with no matching branch and no default, which a
/// `$bucket` with neither is too: SBE fails its own way (RM-280; a `$bucket`
/// measured 8.2.11, 2026-12-29).
pub(crate) fn no_branch_code() -> i32 {
    if crate::sbe::active() {
        7158303
    } else {
        40066
    }
}

// --- arithmetic ---------------------------------------------------------

/// A number added to or taken from a date, in whole milliseconds, as mongod
/// 8.2.11 takes it: a double rounded half away from zero (`llround`), a
/// decimal half to even, and NaN, an infinity or anything past a long is
/// 15 "date overflow" (measured 2026-10-20).
fn date_millis(v: &Bson) -> Result<i64, Fallback> {
    let overflow = || Fallback::mongo(15, "date overflow");
    match v {
        Bson::Int32(i) => Ok(i64::from(*i)),
        Bson::Int64(i) => Ok(*i),
        Bson::Double(d) => {
            let r = d.round();
            if !r.is_finite() || r < i64::MIN as f64 || r >= i64::MAX as f64 {
                return Err(overflow());
            }
            Ok(r as i64)
        }
        Bson::Decimal128(_) => {
            let d = crate::decimal::from_bson(v).ok_or_else(overflow)?;
            let whole = crate::decimal::quantize_integral(&d, crate::decimal::RoundMode::HalfEven)
                .ok_or_else(overflow)?;
            crate::decimal::trunc_to_i64(&whole).ok_or_else(overflow)
        }
        _ => Err(Fallback::Defer),
    }
}

/// `$add` with a date among its operands: the date moved by every other
/// operand, each rounded to milliseconds on its own (measured 8.2.11:
/// `date + 1.5 + 1.5` is four milliseconds on), and only one date.
fn add_to_date(vals: &[Bson]) -> R {
    let mut date: Option<i64> = None;
    let mut moved: i64 = 0;
    for v in vals {
        if let Bson::DateTime(d) = v {
            if date.is_some() {
                return Err(Fallback::mongo(
                    16612,
                    "only one date allowed in an $add expression",
                ));
            }
            date = Some(d.timestamp_millis());
        } else {
            moved = moved
                .checked_add(date_millis(v)?)
                .ok_or_else(|| Fallback::mongo(15, "date overflow"))?;
        }
    }
    let ms = date
        .unwrap_or(0)
        .checked_add(moved)
        .ok_or_else(|| Fallback::mongo(15, "date overflow"))?;
    Ok(Bson::DateTime(bson::DateTime::from_millis(ms)))
}

fn arith_nary(arg: &Bson, ctx: &Ctx, mul: bool) -> R {
    let vals = eval_args(arg, ctx)?;
    // `$add` of nothing is the int 0 it folds from (measured 8.2.11).
    if !mul && vals.is_empty() {
        return Ok(Bson::Int32(0));
    }
    // `Value::nullish()`: null, MISSING and a stored `undefined` alike answer
    // null (RM-761).
    if vals
        .iter()
        .any(|v| matches!(v, Bson::Null | Bson::Undefined))
    {
        return Ok(Bson::Null);
    }
    // BSON arithmetic rejects bool, and every other non-numeric type. mongod
    // names the FIRST offender for these two; `$add` additionally accepts a
    // date. Decimal128 is numeric and passes here -- it defers further down for
    // its own reason, and reporting a type error for it would be wrong.
    let op = if mul { "$multiply" } else { "$add" };
    // `$add` accepts a date among its operands; `$multiply` does not. Same
    // predicate `arith_type_error` uses, spelled the same way round.
    let dates_ok = !mul;
    let allowed = |v: &Bson| is_arith_numeric(v) || (dates_ok && matches!(v, Bson::DateTime(_)));
    if let Some(bad) = vals.iter().find(|v| !allowed(v)) {
        // `arith_type_error` takes a pair; a numeric stand-in in the first slot
        // makes it report `bad` as the offender under the n-ary wording.
        if let Some(fault) = arith_type_error(op, &Bson::Int32(0), bad) {
            return Err(fault);
        }
    }
    if !mul && vals.iter().any(|v| matches!(v, Bson::DateTime(_))) {
        return add_to_date(&vals);
    }
    if !mul && vals.len() == 1 && as_float_like(&vals[0]).is_none() {
        // A single non-numeric operand (a date) is not something `fold_arith`
        // handles -> defer, as before.
        //
        // A single NUMERIC operand deliberately falls THROUGH to the fold now.
        // This used to return the operand unchanged, justified by "Python
        // returns a single NUMERIC value unchanged" -- a comment citing the
        // other engine rather than the server, and both engines were wrong
        // together, which is why the parity suite was happy. mongod folds into
        // a ZERO accumulator, and `+0 + -0` is `+0`, so `{$add: [-0.0]}` is
        // `0.0` and the shortcut handed back `-0.0`. `$multiply` folds from ONE
        // and so KEEPS the sign; the asymmetry is real (probed 8.2.11,
        // 2026-09-03). `fold_arith` starts at 0 / 1 already and preserves the
        // numeric width, so the fold is the whole fix.
        return Err(Fallback::Defer);
    }
    fold_arith(&vals, mul)
}

fn fold_arith(vals: &[Bson], mul: bool) -> R {
    // All operands must be numberish (int/int64/double/bool); else defer (Python
    // would do string/list concat or raise on Decimal128/date).
    if vals.iter().all(|v| as_int_like(v).is_some()) {
        let mut acc: i128 = if mul { 1 } else { 0 };
        for v in vals {
            let n = as_int_like(v).unwrap();
            acc = if mul {
                acc.checked_mul(n).ok_or(Fallback::Defer)?
            } else {
                acc.checked_add(n).ok_or(Fallback::Defer)?
            };
        }
        return Ok(int_result(acc, vals.iter().any(is_int64)));
    }
    if vals.iter().all(|v| as_float_like(v).is_some()) {
        let mut acc: f64 = if mul { 1.0 } else { 0.0 };
        for v in vals {
            let f = as_float_like(v).unwrap();
            acc = if mul { acc * f } else { acc + f };
        }
        return Ok(Bson::Double(acc));
    }
    // A Decimal128 among the operands makes the whole fold decimal, at
    // decimal128 precision throughout. `decimal::add` / `mul` are the same
    // primitives `$sum` / `$avg` already accumulate with -- they were simply
    // never wired into the expression path, so `{$add: [Decimal128("2.5"), 1]}`
    // deferred while `{$sum: ...}` over the same values did not.
    if vals.iter().any(|v| matches!(v, Bson::Decimal128(_))) {
        let mut acc = decimal_fold_seed(mul)?;
        for v in vals {
            let d = decimal_operand(v)?;
            acc = if mul {
                crate::decimal::mul(&acc, &d)
            } else {
                crate::decimal::add(&acc, &d)
            }
            .ok_or(Fallback::Defer)?;
        }
        return crate::decimal::to_bson(&acc).ok_or(Fallback::Defer);
    }
    Err(Fallback::Defer)
}

/// The identity element for a decimal fold: `0` for `$add`, `1` for
/// `$multiply`.
fn decimal_fold_seed(mul: bool) -> Result<crate::decimal::Dec, Fallback> {
    crate::decimal::parse(if mul { "1" } else { "0" }).ok_or(Fallback::Defer)
}

/// One arithmetic operand as a `Dec`.
///
/// `from_bson`, NOT `from_bson_accumulator`: mongod has TWO double->decimal
/// conversions and they differ in the QUANTUM. Arithmetic takes the double at
/// 15 significant digits, so `{$add: [Decimal128("2.5"), 2.0]}` is
/// `4.50000000000000` -- the double's precision enters the result. The
/// accumulator conversion strips to the short form and would answer `4.5`
/// (probed 8.2.11, 2026-09-03; the first version of this used the accumulator
/// one because `$sum` does, which is the wrong reason to pick a conversion).
fn decimal_operand(v: &Bson) -> Result<crate::decimal::Dec, Fallback> {
    crate::decimal::from_bson(v).ok_or(Fallback::Defer)
}

/// Whether a value is one of mongod's numeric types for arithmetic.
///
/// Decimal128 IS numeric -- mongod computes with it, and this engine defers for
/// a different reason -- so it must not be reported as a type error. A bool is
/// NOT numeric here, whatever Rust or Python think.
fn is_arith_numeric(v: &Bson) -> bool {
    matches!(
        v,
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
    )
}

/// mongod's refusal of a wrongly-typed arithmetic operand.
///
/// SIX shapes across six operators, none interchangeable -- probed 8.2.11
/// (2026-09-03). `$add` and `$multiply` name the FIRST offender; `$divide` and
/// `$mod` name BOTH operand types in order; `$subtract` inverts them into
/// "can't $subtract X from Y" and capitalises `Date` alone; `$atan2` carries a
/// different CODE per position. Null is checked by the callers first: a null
/// operand answers null on all six rather than reaching this.
fn arith_type_error(op: &str, a: &Bson, b: &Bson) -> Option<Fallback> {
    let dates_ok = matches!(op, "$add" | "$subtract");
    let ok = |v: &Bson| is_arith_numeric(v) || (dates_ok && matches!(v, Bson::DateTime(_)));
    if ok(a) && ok(b) {
        return None;
    }
    let name = crate::query::bson_type_name;
    // `$subtract` capitalises a date on the LEFT of "from" and not on the
    // right: `can't $subtract string from Date` but `can't $subtract date from
    // int`. Positional, not per-type -- capitalising both was caught by
    // `test_arithmetic_date_semantics`, which had the second-operand case.
    // Probed 8.2.11 (2026-09-03).
    let sub_lhs = |v: &Bson| {
        if matches!(v, Bson::DateTime(_)) {
            "Date"
        } else {
            name(v)
        }
    };
    let first_bad = if ok(a) { b } else { a };
    Some(match op {
        "$add" => Fallback::mongo(
            14,
            format!(
                "$add only supports numeric or date types, not {}",
                name(first_bad)
            ),
        ),
        "$multiply" => Fallback::mongo(
            14,
            format!(
                "$multiply only supports numeric types, not {}",
                name(first_bad)
            ),
        ),
        "$divide" => Fallback::mongo(
            14,
            format!(
                "$divide only supports numeric types, not {} and {}",
                name(a),
                name(b)
            ),
        ),
        "$mod" => Fallback::mongo(
            16611,
            format!(
                "$mod only supports numeric types, not {} and {}",
                name(a),
                name(b)
            ),
        ),
        "$subtract" => Fallback::mongo(
            14,
            format!("can't $subtract {} from {}", name(b), sub_lhs(a)),
        ),
        _ => Fallback::mongo(
            if ok(a) { 51045 } else { 51044 },
            format!(
                "$atan2 only supports numeric types, not {}",
                name(first_bad)
            ),
        ),
    })
}

fn op_subtract(arg: &Bson, ctx: &Ctx) -> R {
    let vals = eval_args(arg, ctx)?;
    if vals.len() != 2 {
        return Err(Fallback::Defer);
    }
    if is_null(&vals[0]) || is_null(&vals[1]) {
        return Ok(Bson::Null);
    }
    if let Some(fault) = arith_type_error("$subtract", &vals[0], &vals[1]) {
        return Err(fault);
    }
    if let (Some(a), Some(b)) = (as_int_like(&vals[0]), as_int_like(&vals[1])) {
        return Ok(int_result(
            a.checked_sub(b).ok_or(Fallback::Defer)?,
            is_int64(&vals[0]) || is_int64(&vals[1]),
        ));
    }
    if let (Some(a), Some(b)) = (as_float_like(&vals[0]), as_float_like(&vals[1])) {
        return Ok(Bson::Double(a - b));
    }
    // A date: another date gives the milliseconds between them as a long;
    // a number moves it (rounded as `$add` rounds); a number minus a date
    // is refused (measured 8.2.11).
    match (&vals[0], &vals[1]) {
        (Bson::DateTime(a), Bson::DateTime(b)) => {
            return Ok(Bson::Int64(
                a.timestamp_millis().wrapping_sub(b.timestamp_millis()),
            ))
        }
        (Bson::DateTime(a), other) => {
            let ms = a
                .timestamp_millis()
                .checked_sub(date_millis(other)?)
                .ok_or_else(|| Fallback::mongo(15, "date overflow"))?;
            return Ok(Bson::DateTime(bson::DateTime::from_millis(ms)));
        }
        (other, Bson::DateTime(_)) => {
            return Err(Fallback::mongo(
                14,
                format!(
                    "can't $subtract date from {}",
                    crate::query::bson_type_name(other)
                ),
            ))
        }
        _ => {}
    }
    // `a - b` is `a + (-b)`, which is mongod's own identity and needs no
    // separate subtraction routine.
    if vals.iter().any(|v| matches!(v, Bson::Decimal128(_))) {
        let a = decimal_operand(&vals[0])?;
        let b = crate::decimal::neg(&decimal_operand(&vals[1])?);
        let sum = crate::decimal::add(&a, &b).ok_or(Fallback::Defer)?;
        return crate::decimal::to_bson(&sum).ok_or(Fallback::Defer);
    }
    Err(Fallback::Defer)
}

fn op_divide(arg: &Bson, ctx: &Ctx) -> R {
    let vals = eval_args(arg, ctx)?;
    if vals.len() != 2 {
        return Err(Fallback::Defer);
    }
    if is_null(&vals[0]) || is_null(&vals[1]) {
        return Ok(Bson::Null);
    }
    if let Some(fault) = arith_type_error("$divide", &vals[0], &vals[1]) {
        return Err(fault);
    }
    // A DECIMAL operand promotes the whole division, whatever the other side
    // is: `$divide: [Decimal128("2.5"), 2]` is `Decimal128("1.25")`. The
    // quotient carries the decimal spec's IDEAL EXPONENT, which is why
    // `100 / 10` is `10` and `2.50 / 1.0` is `2.5` -- an `f64` route loses both
    // the quantum and, past 15 digits, the value.
    if matches!(vals[0], Bson::Decimal128(_)) || matches!(vals[1], Bson::Decimal128(_)) {
        let x = crate::decimal::from_bson(&vals[0]).ok_or(Fallback::Defer)?;
        let y = crate::decimal::from_bson(&vals[1]).ok_or(Fallback::Defer)?;
        let q = crate::decimal::div(&x, &y)
            .ok_or_else(|| Fallback::mongo(2, "can't $divide by zero"))?;
        return crate::decimal::to_bson(&q).ok_or(Fallback::Defer);
    }
    let (Some(a), Some(b)) = (as_float_like(&vals[0]), as_float_like(&vals[1])) else {
        return Err(Fallback::Defer);
    };
    if b == 0.0 {
        // mongod's own text and code, measured 8.2.11 (2026-09-08). This used to
        // DEFER, justified by a comment citing what "Python raises" -- and a
        // defer has no Python behind it on this server, so dividing by zero
        // answered "the Rust server does not support this operator", blaming
        // `$divide` for a bad operand.
        return Err(Fallback::mongo(2, "can't $divide by zero"));
    }
    Ok(Bson::Double(a / b)) // Python `/` is always float division
}

fn op_mod(arg: &Bson, ctx: &Ctx) -> R {
    let vals = eval_args(arg, ctx)?;
    if vals.len() != 2 {
        return Err(Fallback::Defer);
    }
    if is_null(&vals[0]) || is_null(&vals[1]) {
        return Ok(Bson::Null);
    }
    if let Some(fault) = arith_type_error("$mod", &vals[0], &vals[1]) {
        return Err(fault);
    }
    // mongod truncates toward zero (C's fmod), so the remainder takes the
    // *dividend's* sign: `$mod: [-5, 2]` is -1, not the 1 a flooring `%`
    // gives. Rust's `%` is already truncating for both ints and floats, which
    // is why this needs no sign fixup. Probed 8.2.11.
    // A DECIMAL operand promotes the whole operation -- and changes the
    // by-zero CODE: 16610 for int / double operands, but 5733415 the moment a
    // decimal is on either side, whatever the other one is. Measured 8.2.11
    // across eight type pairings, 2026-09-08.
    if matches!(vals[0], Bson::Decimal128(_)) || matches!(vals[1], Bson::Decimal128(_)) {
        let x = crate::decimal::from_bson(&vals[0]).ok_or(Fallback::Defer)?;
        let y = crate::decimal::from_bson(&vals[1]).ok_or(Fallback::Defer)?;
        let r = crate::decimal::rem(&x, &y)
            .ok_or_else(|| Fallback::mongo(5733415, "can't $mod by zero"))?;
        return crate::decimal::to_bson(&r).ok_or(Fallback::Defer);
    }
    if let (Some(a), Some(b)) = (as_int_like(&vals[0]), as_int_like(&vals[1])) {
        if b == 0 {
            // mongod's own text and code, measured 8.2.11. Same defer-cited-by-
            // the-other-engine shape as `$divide` above.
            return Err(Fallback::mongo(16610, "can't $mod by zero"));
        }
        return Ok(int_result(a % b, is_int64(&vals[0]) || is_int64(&vals[1])));
    }
    if let (Some(a), Some(b)) = (as_float_like(&vals[0]), as_float_like(&vals[1])) {
        if b == 0.0 {
            // mongod's own text and code, measured 8.2.11. Same defer-cited-by-
            // the-other-engine shape as `$divide` above.
            return Err(Fallback::mongo(16610, "can't $mod by zero"));
        }
        return Ok(Bson::Double(a % b));
    }
    Err(Fallback::Defer)
}

// --- array ops ----------------------------------------------------------

fn op_size(arg: &Bson, ctx: &Ctx) -> R {
    let v = eval(arg, ctx)?;
    if let Bson::Array(a) = &v {
        return Ok(Bson::Int32(a.len() as i32));
    }
    // Null is NOT exempt here: `{$size: null}` is this error, where the
    // neighbouring array operators answer null (probed 8.2.11).
    Err(wrong_type(
        17124,
        "The argument to $size must be an array, but was of type: {}",
        arg,
        &v,
        ctx,
    ))
}

fn op_array_elem_at_field(arg: &Bson, ctx: &Ctx) -> Result<Field, Fallback> {
    let Bson::Array(pair) = arg else {
        return Err(Fallback::Defer);
    };
    if pair.len() != 2 {
        return Err(Fallback::Defer);
    }
    let arr = eval(&pair[0], ctx)?;
    let idx = eval(&pair[1], ctx)?;
    // A null or missing operand is null before either is checked, and the
    // array is checked before the index: `{$arrayElemAt: [null, "x"]}` is
    // null and `[5, "x"]` is 28689 (measured 8.2.11, 2026-10-22).
    if is_null(&arr) || is_null(&idx) {
        return Ok(Field::Value(Bson::Null));
    }
    let a = match &arr {
        Bson::Array(a) => a,
        other => {
            return Err(wrong_type(
                28689,
                "$arrayElemAt's first argument must be an array, but is {}",
                &pair[0],
                other,
                ctx,
            ))
        }
    };
    // `coerce_index` is shared with `$slice` / `$substr`, whose rules were
    // measured separately, so `$arrayElemAt`'s two extra rules live here:
    // a DECIMAL index is accepted (`NumberDecimal("1")` is element 1), and
    // "representable as a 32-bit integer" is enforced, so a WHOLE number outside
    // int32 is 28691 rather than an out-of-range index. Both measured on 8.2.11
    // (2026-09-08); `1e40` used to come back as a missing field.
    let not_32bit_decimal = |v: &Bson| {
        let rendered = match v {
            Bson::Decimal128(d) => d
                .to_string()
                .parse::<f64>()
                .map(format_double_g)
                .unwrap_or_else(|_| d.to_string()),
            other => format_double_g(as_float_like(other).unwrap_or(f64::NAN)),
        };
        Fallback::mongo(
            28691,
            format!(
                "$arrayElemAt's second argument must be representable as a \
                 32-bit integer: {rendered}"
            ),
        )
    };
    let not_32bit = |v: &Bson| {
        Fallback::mongo(
            28691,
            format!(
                "$arrayElemAt's second argument must be representable as a \
                 32-bit integer: {}",
                format_double_g(as_float_like(v).unwrap_or(f64::NAN))
            ),
        )
    };
    // `as_float_like` does not cover `Decimal128`, so it answered NaN and every
    // decimal took the error path. Rendering to text and parsing is how the rest
    // of this module reads a decimal as a float.
    let decimal_as_f64 = |d: &bson::Decimal128| d.to_string().parse::<f64>().ok();
    let decimal_index = match &idx {
        Bson::Decimal128(d) => match decimal_as_f64(d) {
            Some(f)
                if f.is_finite()
                    && f.fract() == 0.0
                    && (i32::MIN as f64..=i32::MAX as f64).contains(&f) =>
            {
                Some(f as i64)
            }
            _ => return Err(not_32bit_decimal(&idx)),
        },
        _ => None,
    };
    let i = match decimal_index
        .map(IdxCoerce::Int)
        .unwrap_or_else(|| coerce_index(&idx))
    {
        IdxCoerce::Int(i) if !(i32::MIN as i64..=i32::MAX as i64).contains(&i) => {
            return Err(not_32bit(&idx));
        }
        IdxCoerce::Int(i) => i as i128,
        IdxCoerce::Fractional => {
            return Err(Fallback::mongo(
                28691,
                format!(
                    "$arrayElemAt's second argument must be representable as a \
                     32-bit integer: {}",
                    format_double_g(as_float_like(&idx).unwrap_or(f64::NAN))
                ),
            ));
        }
        IdxCoerce::NotNumber => {
            // NULL and a MISSING field really are null here, but every other
            // non-numeric is mongod's 28690, naming the type -- measured across
            // 13 BSON types on 8.2.11 (2026-09-08). This arm used to answer
            // `null` for all of them, so `{$arrayElemAt: [[1, 2], "x"]}` was a
            // silent WRONG VALUE rather than an error. `bool` had its own check
            // above, which is why only that one type behaved.
            if matches!(idx, Bson::Null | Bson::Undefined) {
                return Ok(Field::Value(Bson::Null));
            }
            return Err(Fallback::mongo(
                28690,
                format!(
                    "$arrayElemAt's second argument must be a numeric value, but is {}",
                    crate::query::bson_type_name(&idx)
                ),
            ));
        }
    };
    let len = a.len() as i128;
    let resolved = if i < 0 { i + len } else { i };
    if (0..len).contains(&resolved) {
        Ok(Field::Value(a[resolved as usize].clone()))
    } else {
        // Out of range evaluates to MISSING, not null, so `$project` omits the
        // field. `Bson::Undefined` is this engine's missing marker and the
        // project stage already skips it. Probed against mongod 6.0.16 on
        // `[1, 2]`: index 9 and index -9 both give `{_id: 1}` with no field,
        // while a missing/null input array really is null. Mirrors
        // `expressions.py::_array_elem_at`.
        Ok(Field::Missing)
    }
}

fn op_first_last_field(arg: &Bson, ctx: &Ctx, first: bool) -> Result<Field, Fallback> {
    match eval(arg, ctx)? {
        Bson::Null => Ok(Field::Value(Bson::Null)),
        Bson::Array(a) => Ok(Field::Value(if a.is_empty() {
            Bson::Null
        } else if first {
            a[0].clone()
        } else {
            a[a.len() - 1].clone()
        })),
        other => Err(wrong_type(
            28689,
            &format!(
                "${}'s argument must be an array, but is {{}}",
                if first { "first" } else { "last" }
            ),
            arg,
            &other,
            ctx,
        )),
    }
}

/// Render a value the way mongod does in the "found <v>" tail of an `n` type
/// error: strings quoted, other scalars stringified. Mirrors
/// `expressions.py::_nelem_render`.
fn nelem_render(v: &Bson) -> String {
    match v {
        Bson::String(s) => format!("\"{s}\""),
        other => py_num_str(other),
    }
}

/// Shared `{n, input}` validation for `$firstN` / `$lastN` / `$maxN` / `$minN`.
/// Returns `(n, array)` for a valid spec, else the mongod error itself. Accepts
/// an integral double `n` (mongod does). A null / missing / non-array `input` is
/// an **error**, not null.
///
/// mongod splits the same sentence across two codes by how `n` is wrong -- a
/// non-integral NUMBER is Location5787903 and a non-number is Location5787902 --
/// which is why the double arm has to fall through to a check rather than a
/// catch-all. Mirrors the pure `_nelem_n_and_input` / `nelem_parse_n`.
fn nelem_n_and_input(arg: &Bson, ctx: &Ctx) -> Result<(usize, Vec<Bson>), Fallback> {
    let Bson::Document(d) = arg else {
        return Err(Fallback::Defer);
    };
    let Some(n_expr) = d.get("n") else {
        return Err(Fallback::mongo(5787906, "Missing value for 'n'"));
    };
    let n_val = eval(n_expr, ctx)?;
    let n = match &n_val {
        Bson::Boolean(_) => {
            return Err(Fallback::mongo(
                5787902,
                format!(
                    "Value for 'n' must be of integral type, but found {}",
                    nelem_render(&n_val)
                ),
            ));
        }
        Bson::Int32(x) => *x as i64,
        Bson::Int64(x) => *x,
        // A double mongod cannot hold in a long -- NaN, an infinity, past
        // 2^63 -- fails converting before the integral check (31109).
        Bson::Double(x) if !x.is_finite() || x.abs() >= 9.223_372_036_854_776e18 => {
            return Err(Fallback::mongo(
                31109,
                format!(
                    "Can't coerce out of range value {} to long",
                    format_double_g(*x)
                ),
            ));
        }
        Bson::Double(x) if x.fract() == 0.0 => *x as i64,
        // A Decimal128 must hold an int64 exactly; anything else, NaN and
        // 1E+40 included, is 5787903 (measured 8.2.11, 2026-10-22).
        Bson::Decimal128(_) => match crate::decimal::decimal_to_i64_exact(&n_val) {
            Some(n) => n,
            None => {
                return Err(Fallback::mongo(
                    5787903,
                    format!(
                        "Value for 'n' must be of integral type, but found {}",
                        nelem_render(&n_val)
                    ),
                ))
            }
        },
        Bson::Double(_) => {
            return Err(Fallback::mongo(
                5787903,
                format!(
                    "Value for 'n' must be of integral type, but found {}",
                    nelem_render(&n_val)
                ),
            ));
        }
        other => {
            return Err(Fallback::mongo(
                5787902,
                format!(
                    "Value for 'n' must be of integral type, but found {}",
                    nelem_render(other)
                ),
            ));
        }
    };
    if n <= 0 {
        return Err(Fallback::mongo(
            5787908,
            format!("'n' must be greater than 0, found {n}"),
        ));
    }
    let Some(input_expr) = d.get("input") else {
        return Err(Fallback::mongo(5787907, "Missing value for 'input'"));
    };
    let arr = match eval(input_expr, ctx)? {
        Bson::Array(a) => a,
        // mongod does NOT treat a null input as null here -- it raises.
        _ => return Err(Fallback::mongo(5788200, "Input must be an array")),
    };
    Ok((n as usize, arr))
}

/// `$firstN` / `$lastN` (expression form): the first / last `n` elements of an
/// array (whole array when it has fewer than `n`). See `nelem_n_and_input` for the
/// mongod-faithful `{n, input}` validation. Mirrors the pure `_first_last_n`.
fn op_first_last_n(arg: &Bson, ctx: &Ctx, first: bool) -> R {
    let (n, arr) = nelem_n_and_input(arg, ctx)?;
    let kind = if first {
        crate::group::NElemKind::First
    } else {
        crate::group::NElemKind::Last
    };
    crate::group::n_of_array(kind, n, arr).map(Bson::Array)
}

/// `$maxN` / `$minN` (expression form): the `n` largest / smallest elements of an
/// array by BSON order — null *elements* ignored, `$maxN` descending, `$minN`
/// ascending. `{n, input}` validation matches mongod (`nelem_n_and_input` — a null
/// / non-array input raises, unlike the elements). A non-null element outside the
/// sortable subset (bool / Decimal128 / NaN / …) defers to Python, whose `_SortKey`
/// handles the wider set — the same `order::cmp` / `is_sortable` contract
/// `$sortArray` relies on. Mirrors the pure `_max_min_n`.
fn op_max_min_n(arg: &Bson, ctx: &Ctx, largest: bool) -> R {
    let (n, arr) = nelem_n_and_input(arg, ctx)?;
    // mongod keeps the n best in an ordered multiset: a value goes in AFTER
    // the values equal to it, and once the set is full a value displaces the
    // worst only when strictly better. `$minN` reads the set forwards and
    // `$maxN` backwards, so among equal values `$maxN` lists the LATER one
    // first. Equal is not identical -- `1` and `1.0`, or `"b"` and `"B"`
    // under a collation -- so the order shows (measured 8.2.11, 2026-10-10:
    // `$maxN` of `[1, 2.0, long 2, 0, decimal 2, 2]`, n 3, is decimal, long,
    // double).
    let kind = if largest {
        crate::group::NElemKind::Max
    } else {
        crate::group::NElemKind::Min
    };
    crate::group::n_of_array(kind, n, arr).map(Bson::Array)
}

fn op_concat_arrays(arg: &Bson, ctx: &Ctx) -> R {
    // An operand that is no list of them is the only one: `{$concatArrays:
    // "$a"}` is `a` (measured 8.2.11, 2027-01-01).
    let parts = match arg {
        Bson::Array(parts) => parts.as_slice(),
        one => std::slice::from_ref(one),
    };
    let mut out: Vec<Bson> = Vec::new();
    for p in parts {
        match eval(p, ctx)? {
            Bson::Array(a) => {
                room_for_values(out.len() + a.len())?;
                out.extend(a)
            }
            Bson::Null => return Ok(Bson::Null), // null operand -> null result
            other => {
                return Err(wrong_type(
                    28664,
                    "$concatArrays only supports arrays, not {}",
                    p,
                    &other,
                    ctx,
                ))
            }
        }
    }
    Ok(Bson::Array(out))
}

fn op_reverse_array(arg: &Bson, ctx: &Ctx) -> R {
    match eval(arg, ctx)? {
        Bson::Null => Ok(Bson::Null),
        Bson::Array(mut a) => {
            a.reverse();
            Ok(Bson::Array(a))
        }
        other => Err(wrong_type(
            34435,
            "The argument to $reverseArray must be an array, but was of type: {}",
            arg,
            &other,
            ctx,
        )),
    }
}

fn op_in(arg: &Bson, ctx: &Ctx) -> R {
    let Bson::Array(pair) = arg else {
        return Err(Fallback::Defer);
    };
    if pair.len() != 2 {
        return Err(Fallback::Defer);
    }
    // Missing is not null here: `{$in: ["$nope", [null]]}` is false on mongod
    // (measured 8.2.11, 2026-10-22), where reading the needle with `eval`
    // made it null and found it.
    let needle = eval_field_value(&pair[0], ctx)?;
    let hay_v = eval(&pair[1], ctx)?;
    let Bson::Array(hay) = &hay_v else {
        // Null is NOT exempt here -- `{$in: [1, null]}` is this error, where
        // the neighbouring array operators answer null (probed 8.2.11).
        return Err(wrong_type(
            40081,
            "$in requires an array as a second argument, found: {}",
            &pair[1],
            &hay_v,
            ctx,
        ));
    };
    if matches!(needle, Bson::Undefined) {
        return Ok(Bson::Boolean(false));
    }
    for elem in hay {
        if py_eq(&needle, elem)? {
            return Ok(Bson::Boolean(true));
        }
    }
    Ok(Bson::Boolean(false))
}

// --- more array ops -----------------------------------------------------

/// Python slice index normalisation: negatives count from the end, clamped to
/// `[0, len]`.
fn norm_index(i: i64, len: i64) -> i64 {
    if i < 0 {
        (len + i).max(0)
    } else {
        i.min(len)
    }
}

/// Outcome of coercing a numeric aggregation index argument to `i64`, the way
/// mongod does: an int (or a whole-number double) is the index; a double with a
/// fractional part is rejected (Python raises the op's per-arg code, so the Rust
/// core defers); anything else is a non-number the caller handles (null / -1).
/// `bool` is handled by the caller's own guard before this is reached.
enum IdxCoerce {
    Int(i64),
    Fractional,
    NotNumber,
}

fn coerce_index(b: &Bson) -> IdxCoerce {
    match b {
        Bson::Int32(n) => IdxCoerce::Int(*n as i64),
        Bson::Int64(n) => IdxCoerce::Int(*n),
        Bson::Double(d) => {
            if d.is_finite() && d.fract() == 0.0 {
                IdxCoerce::Int(*d as i64)
            } else {
                IdxCoerce::Fractional
            }
        }
        // A whole DECIMAL is an index like any other number -- mongod answers
        // `$slice: [[1, 2, 3], NumberDecimal("1")]` with `[1]`, where this
        // returned null (measured 8.2.11, 2026-09-30). Magnitude only matters
        // to the 32-bit checks, which an `f64` decides exactly at that scale.
        Bson::Decimal128(d) => match d.to_string().parse::<f64>() {
            Ok(f) if f.is_finite() && f.fract() == 0.0 => IdxCoerce::Int(f as i64),
            _ => IdxCoerce::Fractional,
        },
        _ => IdxCoerce::NotNumber,
    }
}

/// Whether an index fits mongod's 32-bit argument checks.
fn fits_i32(n: i64) -> bool {
    (i32::MIN as i64..=i32::MAX as i64).contains(&n)
}

/// A numeric argument rendered the way mongod renders it after converting it
/// to a DOUBLE (`3e+09`, `-2.14748e+09`), which is how `$slice` reports every
/// numeric type, a decimal included.
fn num_as_double_g(v: &Bson) -> String {
    let f = match v {
        Bson::Decimal128(d) => d.to_string().parse::<f64>().unwrap_or(f64::NAN),
        other => as_float_like(other).unwrap_or(f64::NAN),
    };
    format_double_g(f)
}

/// mongod names the POSITION argument "Second" in both the two-arg and the
/// three-arg form, so the same text covers both.
const SLICE_SECOND_BOOL: &str =
    "Second argument to $slice must be a numeric value, but is of type: bool";

const SLICE_SECOND_TYPE: (i32, &str) = (
    28725,
    "Second argument to $slice must be a numeric value, but is of type: ",
);
const SLICE_THIRD_TYPE: (i32, &str) = (
    28727,
    "Third argument to $slice must be numeric, but is of type: ",
);

/// A `$slice` position or count that is not a number: null (or missing) makes
/// the result null, any other type is refused by name. Measured 8.2.11,
/// 2026-10-20 -- a string answered null.
fn slice_not_numeric(v: &Bson, (code, message): (i32, &str)) -> R {
    match v {
        Bson::Null | Bson::Undefined => Ok(Bson::Null),
        other => Err(Fallback::mongo(
            code,
            format!("{message}{}", type_name(other)),
        )),
    }
}

fn slice_second_not_32bit(v: &Bson) -> Fallback {
    Fallback::mongo(
        28726,
        format!(
            "Second argument to $slice can't be represented as a 32-bit integer: {}",
            num_as_double_g(v)
        ),
    )
}

fn slice_third_not_32bit(v: &Bson) -> Fallback {
    Fallback::mongo(
        28728,
        format!(
            "Third argument to $slice can't be represented as a 32-bit integer: {}",
            num_as_double_g(v)
        ),
    )
}

fn op_slice(arg: &Bson, ctx: &Ctx) -> R {
    let Bson::Array(a) = arg else {
        return Err(Fallback::Defer);
    };
    if a.len() != 2 && a.len() != 3 {
        return Err(Fallback::Defer);
    }
    // mongod reads the first two arguments, and a nullish one is null, before
    // it checks either's type; a third is read after (measured 8.2.11,
    // 2026-10-24: `["$a", "$n", true]` is null, `["$x", 1, "$n"]` 28724).
    let first = eval(&a[0], ctx)?;
    let second = eval(&a[1], ctx)?;
    if matches!(first, Bson::Null | Bson::Undefined)
        || matches!(second, Bson::Null | Bson::Undefined)
    {
        return Ok(Bson::Null);
    }
    let arr = match first {
        Bson::Array(v) => v,
        other => {
            return Err(wrong_type(
                28724,
                "First argument to $slice must be an array, but is of type: {}",
                &a[0],
                &other,
                ctx,
            ))
        }
    };
    let len = arr.len() as i64;
    let (start, stop) = if a.len() == 2 {
        let n_v = second;
        if matches!(n_v, Bson::Boolean(_)) {
            return Err(Fallback::mongo(28725, SLICE_SECOND_BOOL));
        }
        let n = match coerce_index(&n_v) {
            IdxCoerce::Int(n) if fits_i32(n) => n,
            IdxCoerce::Int(_) | IdxCoerce::Fractional => return Err(slice_second_not_32bit(&n_v)),
            IdxCoerce::NotNumber => return slice_not_numeric(&n_v, SLICE_SECOND_TYPE),
        };
        if n >= 0 {
            (0, n)
        } else {
            (n, len)
        }
    } else {
        let pos_v = second;
        if matches!(pos_v, Bson::Boolean(_)) {
            return Err(Fallback::mongo(28725, SLICE_SECOND_BOOL));
        }
        let pos = match coerce_index(&pos_v) {
            IdxCoerce::Int(p) if fits_i32(p) => p,
            IdxCoerce::Int(_) | IdxCoerce::Fractional => {
                return Err(slice_second_not_32bit(&pos_v))
            }
            IdxCoerce::NotNumber => return slice_not_numeric(&pos_v, SLICE_SECOND_TYPE),
        };
        let n_v = eval(&a[2], ctx)?;
        if matches!(n_v, Bson::Null | Bson::Undefined) {
            return Ok(Bson::Null);
        }
        if matches!(n_v, Bson::Boolean(_)) {
            return Err(Fallback::mongo(
                28727,
                "Third argument to $slice must be numeric, but is of type: bool",
            ));
        }
        let n = match coerce_index(&n_v) {
            IdxCoerce::Int(n) if fits_i32(n) => n,
            IdxCoerce::Int(_) | IdxCoerce::Fractional => return Err(slice_third_not_32bit(&n_v)),
            IdxCoerce::NotNumber => return slice_not_numeric(&n_v, SLICE_THIRD_TYPE),
        };
        // The COUNT must be positive: `[..., 0, 0]` and `[..., 0, -1]` are
        // refused, where this answered `[]` and `[1, 2]`.
        if n <= 0 {
            return Err(Fallback::mongo(
                28729,
                format!(
                    "Third argument to $slice must be positive: {}",
                    num_as_double_g(&n_v)
                ),
            ));
        }
        // The count runs from the NORMALISED start: `[[1, 2, 3], -1, 1]` is
        // `[3]`. Adding it to the raw -1 gave an end of 0 and answered `[]`.
        let s = norm_index(pos, len);
        (s, s.saturating_add(n))
    };
    let (s, e) = (norm_index(start, len), norm_index(stop, len));
    Ok(Bson::Array(if s >= e {
        Vec::new()
    } else {
        arr[s as usize..e as usize].to_vec()
    }))
}

/// The values an expression-form `$sum`/`$avg`/`$max`/`$min` reduces over: an
/// array argument contributes its elements, a null/absent argument contributes
/// nothing, and any other value is a single element. Mirrors
/// `_expr_acc_values`.
fn expr_acc_values(arg: &Bson, ctx: &Ctx) -> Result<Vec<Bson>, Fallback> {
    // A ONE-ELEMENT array argument is the single argument, unwrapped before
    // anything else -- mongod's generic rule for a single-argument operator,
    // which these reach in expression position. So `{$sum: [[1, 2]]}` sums the
    // INNER array and answers 3, while `{$sum: [[1], [2]]}` has two operands,
    // both arrays, both ignored, and answers 0.
    //
    // Without the unwrap `{$sum: [[1]]}` answered 0 where mongod answers 1, and
    // `{$max: [[1]]}` answered `[1]` where mongod answers 1 -- five wrong
    // VALUES across $sum / $avg / $min / $max / $stdDevPop. Probed 8.2.11
    // (2026-09-03) across thirteen nestings; a nested array is a shape the
    // probe corpus did not contain until that day.
    let arg = match arg {
        Bson::Array(a) if a.len() == 1 => &a[0],
        other => other,
    };
    match eval(arg, ctx)? {
        Bson::Array(a) => Ok(a),
        Bson::Null => Ok(Vec::new()),
        other => Ok(vec![other]),
    }
}

/// `$stdDevPop` / `$stdDevSamp` in EXPRESSION position.
///
/// The ACCUMULATOR forms shipped long ago; the expression forms -- over an array
/// argument in `$project` / `$addFields` -- did not, so all 28 shapes of each
/// answered "operator not supported by the Rust server" where mongod computes.
/// On the standalone server that is an error, not a fallback.
///
/// Shares `group::std_dev` with the accumulators so the two forms cannot answer
/// different numbers, and drops non-numeric members exactly as they do: mongod
/// counts int / long / double / decimal and silently SKIPS bool, null, string,
/// array and document (probed 8.2.11 -- `{$stdDevPop: [1, 2, 3]}` is
/// 0.816496580927726 and `$stdDevSamp` is 1.0).
fn op_expr_std_dev(arg: &Bson, ctx: &Ctx, pop: bool) -> R {
    let values: Vec<f64> = expr_acc_values(arg, ctx)?
        .iter()
        .filter_map(|v| match v {
            // A bool is NOT a number here, as everywhere else in this engine.
            Bson::Boolean(_) => None,
            Bson::Int32(n) => Some(f64::from(*n)),
            Bson::Int64(n) => Some(*n as f64),
            Bson::Double(d) => Some(*d),
            Bson::Decimal128(_) => crate::decimal::from_bson(v)
                .and_then(|d| crate::decimal::to_string(&d).parse::<f64>().ok()),
            _ => None,
        })
        .collect();
    Ok(crate::group::std_dev(&values, pop).map_or(Bson::Null, Bson::Double))
}

fn op_expr_sum(arg: &Bson, ctx: &Ctx) -> R {
    // Reuses the group-accumulator `Num` width logic (int32 < int64 < double <
    // decimal); non-numeric elements are ignored.
    let mut running = crate::group::Num::zero();
    for v in expr_acc_values(arg, ctx)? {
        match v {
            Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_) => {
                running = running.add(&v).map_err(|_| Fallback::Defer)?;
            }
            _ => {} // bool / string / null / doc / array -> ignored
        }
    }
    running.into_bson().map_err(|_| Fallback::Defer)
}

fn op_expr_avg(arg: &Bson, ctx: &Ctx) -> R {
    let mut total = crate::group::Num::zero();
    let mut count: i64 = 0;
    for v in expr_acc_values(arg, ctx)? {
        match v {
            Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_) => {
                total = total.add(&v).map_err(|_| Fallback::Defer)?;
                count += 1;
            }
            _ => {}
        }
    }
    if count == 0 {
        return Ok(Bson::Null);
    }
    // `AccumulatorAvg::getValue`: the double total over the count, or the
    // decimal one when a decimal was seen.
    total.average(count)
}

fn op_expr_extreme(arg: &Bson, ctx: &Ctx, want_max: bool) -> R {
    let mut best: Option<Bson> = None;
    for v in expr_acc_values(arg, ctx)? {
        if matches!(v, Bson::Null) {
            continue; // null never updates
        }
        match &best {
            None => best = Some(v),
            Some(cur) => {
                let replace = if want_max {
                    crate::order::bson_lt(cur, &v)
                } else {
                    crate::order::bson_lt(&v, cur)
                };
                match replace {
                    Some(true) => best = Some(v),
                    Some(false) => {}
                    None => return Err(Fallback::Defer), // unorderable -> Python
                }
            }
        }
    }
    Ok(best.unwrap_or(Bson::Null))
}

fn op_expr_max(arg: &Bson, ctx: &Ctx) -> R {
    op_expr_extreme(arg, ctx, true)
}

fn op_expr_min(arg: &Bson, ctx: &Ctx) -> R {
    op_expr_extreme(arg, ctx, false)
}

/// How mongod renders a value inside a "found a value of type: X, with value: Y"
/// message: a bool as `true` / `false`, a string in double quotes, everything
/// else through its ordinary stream form. Mirrors
/// `expressions.py::_mongo_val_repr`.
fn mongo_val_repr(v: &Bson) -> String {
    // A string that is not UTF-8 prints escaped (`bsondoc::escape_key`); a
    // reply's error message carries those bytes back out, as mongod quotes
    // them (RM-222).
    if let Some(b) = crate::bsondoc::as_invalid_utf8(v) {
        return format!("\"{}\"", crate::bsondoc::message_escape(b));
    }
    match v {
        Bson::Boolean(b) => (if *b { "true" } else { "false" }).to_string(),
        Bson::String(s) => format!("\"{s}\""),
        Bson::Double(d) => format_double_g(*d),
        Bson::Int32(n) => n.to_string(),
        Bson::Int64(n) => n.to_string(),
        Bson::Null => "null".to_string(),
        other => format!("{other}"),
    }
}

/// `$indexOfArray` was given its own error codes at some point after the string
/// forms got theirs, and mongod still carries both pairs (probed 8.2.11,
/// 2026-09-01) with the same two message texts. Mirrors
/// `expressions.py::_INDEX_OF_CODES`.
fn index_of_codes(op: &str) -> (i32, i32) {
    if op == "$indexOfArray" {
        (9711600, 9711601)
    } else {
        (40096, 40097)
    }
}

/// Validate a `$indexOf*` start / end index. mongod accepts an int or a whole
/// double; a fractional double / bool / non-numeric is the operator's "integral"
/// code (note the message's verbatim MISSING space after the operator name --
/// that is mongod's own quirk, not a typo here), and a negative index is its
/// "nonnegative" code. Mirrors `expressions.py::_index_of_pos`.
fn index_of_pos(op: &str, which: &str, v: &Bson) -> Result<i64, Fallback> {
    let (integral_code, nonneg_code) = index_of_codes(op);
    // A whole decimal is accepted like a whole double, and every numeric type
    // must fit int32 -- `3e9` used to be taken as a start past the end and
    // answer -1 (measured 8.2.11, 2026-09-30).
    let whole = match v {
        Bson::Int32(n) => Some(*n as i64),
        Bson::Int64(n) => Some(*n),
        Bson::Double(d) if d.is_finite() && d.fract() == 0.0 => Some(*d as i64),
        Bson::Decimal128(_) => match coerce_index(v) {
            IdxCoerce::Int(n) => Some(n),
            _ => None,
        },
        _ => None,
    };
    let n = match whole {
        Some(n) if fits_i32(n) => n,
        _ => {
            return Err(Fallback::mongo(
                integral_code,
                format!(
                    "{op}requires an integral {which} index, found a value of type: {}, \
                     with value: {}",
                    crate::query::bson_type_name(v),
                    mongo_val_repr(v)
                ),
            ));
        }
    };
    if n < 0 {
        return Err(Fallback::mongo(
            nonneg_code,
            format!("{op} requires a nonnegative {which} index, found: {n}"),
        ));
    }
    Ok(n)
}

fn op_index_of_array(arg: &Bson, ctx: &Ctx) -> R {
    let Bson::Array(a) = arg else {
        return Err(Fallback::Defer);
    };
    if !(2..=4).contains(&a.len()) {
        return Err(Fallback::Defer);
    }
    let arr_v = eval(&a[0], ctx)?;
    if is_null(&arr_v) {
        return Ok(Bson::Null);
    }
    let Bson::Array(arr) = &arr_v else {
        return Err(wrong_type(
            40090,
            "$indexOfArray requires an array as a first argument, found: {}",
            &a[0],
            &arr_v,
            ctx,
        ));
    };
    let arr = arr.clone();
    let needle = eval(&a[1], ctx)?;
    let len = arr.len() as i64;
    // Shares the string forms' validator. The hand-rolled version this
    // replaces got it wrong the same three ways the Python one did: a
    // non-numeric index silently answered -1 where mongod refuses, a NEGATIVE
    // index was clamped by `start.max(0)` so `{$indexOfArray: [[1,2,3], 3, -1]}`
    // answered 2, and the two error codes were the string operators' rather
    // than this operator's own.
    let start = if a.len() >= 3 {
        index_of_pos("$indexOfArray", "starting", &eval(&a[2], ctx)?)?
    } else {
        0
    };
    let end = if a.len() >= 4 {
        index_of_pos("$indexOfArray", "ending", &eval(&a[3], ctx)?)?
    } else {
        len
    };
    let mut i = start;
    let hi = end.min(len);
    while i < hi {
        if py_eq(&arr[i as usize], &needle)? {
            return Ok(Bson::Int32(i as i32));
        }
        i += 1;
    }
    Ok(Bson::Int32(-1))
}

// --- strings ------------------------------------------------------------

/// mongod holds no string of 16 MB or more: making one is an error, whether
/// or not it would have been returned.
/// Its slot-based engine has no such limit (`$group` by the length of one).
pub(crate) fn fits_a_string(size: usize) -> Result<(), Fallback> {
    const LIMIT: usize = 1 << 24;
    if size < LIMIT || crate::sbe::active() {
        return Ok(());
    }
    Err(Fallback::mongo(
        10334,
        format!("RCString too large. Requires size={size} < limit={LIMIT}"),
    ))
}

fn op_concat(arg: &Bson, ctx: &Ctx) -> R {
    // Bytes, so a string that is not UTF-8 joins as it is (RM-222).
    let mut out: Vec<u8> = Vec::new();
    for p in eval_args(arg, ctx)? {
        match p {
            // A null / missing operand short-circuits to a null result (mongod),
            // left-to-right.
            Bson::Null => return Ok(Bson::Null),
            Bson::String(s) => {
                crate::deadline::check_memory_for(out.len() + s.len())?;
                out.extend_from_slice(s.as_bytes())
            }
            other if invalid_utf8(&other).is_some() => {
                out.extend_from_slice(invalid_utf8(&other).unwrap_or_default())
            }
            other => {
                return Err(wrong_type(
                    16702,
                    "$concat only supports strings, not {}",
                    arg,
                    &other,
                    ctx,
                ))
            }
        }
    }
    fits_a_string(out.len())?;
    Ok(bytes_string(out))
}

/// Render a double the way mongod streams one into a message, and into the
/// string `$toLower` / `$toUpper` coerce it to: C++'s `ostream <<` at its
/// default precision of six significant digits, i.e. `printf("%g")`. So
/// 1099511627776.0 prints as `1.09951e+12` and 4.0 as `4`. NOT the round-trip
/// form `$toString` uses (`format_double_roundtrip`). Probed 8.2.11; mirrors
/// `expressions._fmt_double`.
pub fn format_double_g(d: f64) -> String {
    if d.is_nan() {
        return "nan".to_string();
    }
    if d.is_infinite() {
        return if d > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    // Take the exponent from the *rounded* value, as C does: 9.99999e5 rounds
    // to 1e+06 at six digits and must then print in the exponent form.
    let sci = format!("{:.5e}", d);
    let (mantissa, exp_text) = sci.split_once('e').expect("{:e} always emits an exponent");
    let exp: i32 = exp_text
        .parse()
        .expect("{:e} always emits an integer exponent");
    if !(-4..6).contains(&exp) {
        let mantissa = if mantissa.contains('.') {
            mantissa.trim_end_matches('0').trim_end_matches('.')
        } else {
            mantissa
        };
        format!(
            "{}e{}{:02}",
            mantissa,
            if exp < 0 { '-' } else { '+' },
            exp.abs()
        )
    } else {
        let text = format!("{:.*}", (5 - exp).max(0) as usize, d);
        if text.contains('.') {
            text.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            text
        }
    }
}

/// Render a double the way `$toString` does: the shortest round-trip form,
/// with a whole double's trailing `.0` dropped (`4.0` -> `4`) and the
/// exponent form used outside 1e-4..1e16, matching Python's `repr`. Probed
/// 8.2.11; mirrors `expressions.convert_to_string`.
pub fn format_double_roundtrip(d: f64) -> String {
    if d.is_nan() {
        return "NaN".to_string();
    }
    if d.is_infinite() {
        return if d > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    let sci = format!("{:e}", d);
    let (mantissa, exp_text) = sci.split_once('e').expect("{:e} always emits an exponent");
    let exp: i32 = exp_text
        .parse()
        .expect("{:e} always emits an integer exponent");
    if !(-4..16).contains(&exp) {
        format!(
            "{}e{}{:02}",
            mantissa,
            if exp < 0 { '-' } else { '+' },
            exp.abs()
        )
    } else {
        // Rust's `Display` for f64 is the shortest round-trip form in fixed
        // notation and already omits a whole value's `.0`.
        format!("{d}")
    }
}

/// mongod's `Value::coerceToString` -- what `$toLower` / `$toUpper` run their
/// operand through before case-folding it.
///
/// NOT `$toString`'s conversion: the two accept *different types* and render
/// numbers *differently*. coerceToString takes a javascript value but rejects
/// a bool and an ObjectId (Location16007); `$toString` does the reverse. A
/// double here goes through `%g`, where `$toString` round-trips it. Null and
/// missing both become the empty string here, and null there. Probed 8.2.11;
/// mirrors `expressions.coerce_to_string`.
///
/// Defers on every type mongod rejects (the error needs a code this engine
/// can't name).
/// Whether [`coerce_to_string`] has a rendering for this type.
///
/// Deliberately NOT the `$convert`-to-string set: `$toLower` of a bool is
/// `16007 can't convert from BSON type bool to String`, while `$toString` of
/// the same bool is `"true"` (probed 8.2.11, 2026-09-02). The arms here mirror
/// `coerce_to_string`'s.
/// The bytes of a string that is not UTF-8 (RM-222).
fn invalid_utf8(v: &Bson) -> Option<&[u8]> {
    crate::bsondoc::as_invalid_utf8(v)
}

/// The bytes of a string of either form.
fn str_bytes(v: &Bson) -> Option<&[u8]> {
    crate::bsondoc::str_bytes(v)
}

/// The string of these bytes, of whichever form they need.
fn bytes_string(b: Vec<u8>) -> Bson {
    crate::bsondoc::string_from_bytes(b)
}

/// [`coerce_to_string`] as bytes, a string that is not UTF-8 included.
fn coerce_to_bytes(v: &Bson) -> Result<Vec<u8>, Fallback> {
    match invalid_utf8(v) {
        Some(b) => Ok(b.to_vec()),
        None => coerce_to_string(v).map(String::into_bytes),
    }
}

fn is_case_convertible(v: &Bson) -> bool {
    invalid_utf8(v).is_some()
        || matches!(
            v,
            Bson::Null
                | Bson::Undefined
                | Bson::String(_)
                | Bson::Int32(_)
                | Bson::Int64(_)
                | Bson::Double(_)
                | Bson::Decimal128(_)
                | Bson::DateTime(_)
                | Bson::JavaScriptCode(_)
                | Bson::Timestamp(_)
        )
}

fn coerce_to_string(v: &Bson) -> Result<String, Fallback> {
    Ok(match v {
        Bson::Null | Bson::Undefined => String::new(),
        Bson::String(s) => s.clone(),
        Bson::Int32(n) => n.to_string(),
        Bson::Int64(n) => n.to_string(),
        Bson::Double(d) => format_double_g(*d),
        Bson::Decimal128(d) => d.to_string(),
        Bson::DateTime(dt) => render_date(dt.timestamp_millis(), "%Y-%m-%dT%H:%M:%S.%LZ")?,
        Bson::JavaScriptCode(c) => c.clone(),
        // A Timestamp goes through a legacy asctime-like path, in the server
        // process's LOCAL time -- not UTC, and not the `$dateToString` format
        // language. Measured against 8.2.11 (2026-09-10) by running mongod
        // under three zones:
        //
        //     TZ                 $toLower: Timestamp(1700000000, 3)
        //     Europe/Dublin      nov 14 22:13:20:3
        //     UTC                nov 14 22:13:20:3
        //     America/New_York   nov 14 17:13:20:3
        //
        // The first two agree only because Ireland is on UTC in November; a
        // one-shape probe would have concluded "not TZ-dependent" and been
        // wrong. New York moves by 5h in November and 4h in July, so mongod is
        // resolving a real tz database at the instant, DST and all -- a fixed
        // offset cannot reproduce it. `%e` space-pads the day, the increment is
        // appended after a colon UNPADDED, and the caller ASCII-cases the lot.
        Bson::Timestamp(ts) => {
            let secs = i64::from(ts.time);
            format!("{}:{}", render_local_asctime(secs)?, ts.increment)
        }
        _ => return Err(Fallback::Defer),
    })
}

/// `%b %e %H:%M:%S` in the server process's LOCAL time -- the legacy
/// asctime-like path mongod puts a `Timestamp` through (see `coerce_to_string`).
///
/// Split per platform because "the process's local timezone" is resolved by a
/// DIFFERENT mechanism on each, and mongod uses whichever one the platform
/// provides:
///
/// * Unix -- `chrono::Local`, which honours `TZ` and falls back to the system
///   zone. Matches mongod, measured 2026-09-10.
/// * Windows -- the MSVC CRT (`_tzset` + `_localtime64_s`). `chrono::Local`
///   resolves the zone through `GetDynamicTimeZoneInformation` there and
///   **ignores `TZ` entirely**, which is a real divergence and not a test
///   artifact: measured against a real mongod 8.2.11 on Windows 11
///   (2026-09-18), a server run with `TZ=UTC` renders
///   `Timestamp(1720000000, 0)` as `jul  3 09:46:40`, while `chrono::Local` on
///   a `Europe/London` host answered `jul  3 10:46:40` -- BST, an hour out. The
///   three winter cases in the corpus agree either way, so a probe that skipped
///   the July one would have concluded "no divergence" and been wrong.
///
/// Calling the CRT is exact BY CONSTRUCTION rather than an emulation of its
/// `tzn[+|-]hh[:mm[:ss]][dzn]` grammar -- it is the same function mongod and
/// CPython's `time.localtime` reach (which is why the pure-Python evaluator was
/// already right on Windows). That grammar is not the IANA one and the gap is
/// observable: the same probe found `TZ=America/New_York` makes
/// mongod-on-Windows answer `jul  3 10:46:40`, i.e. the name parses as a zone
/// with offset ZERO plus a trailing daylight name, so US DST rules apply and it
/// lands on UTC+1 -- not New York's UTC-4. Emulating that was the alternative
/// and it is exactly the kind of thing to get subtly wrong.
#[cfg(not(windows))]
fn render_local_asctime(secs: i64) -> Result<String, Fallback> {
    use chrono::TimeZone;

    let local = chrono::Local
        .timestamp_opt(secs, 0)
        .single()
        .ok_or(Fallback::Defer)?;
    Ok(local.format("%b %e %H:%M:%S").to_string())
}

#[cfg(windows)]
fn render_local_asctime(secs: i64) -> Result<String, Fallback> {
    use std::sync::Once;

    // `_tzset` parses `TZ` into the CRT's global zone state. The UCRT does this
    // lazily on first use anyway, so this is belt-and-braces -- but it names the
    // dependency, and `Once` keeps it off the per-call path and away from any
    // cross-thread race on that global state.
    static TZSET: Once = Once::new();
    // SAFETY: `_tzset` takes no arguments and only mutates CRT-internal zone
    // state; `Once` guarantees the single call.
    TZSET.call_once(|| unsafe { libc::tzset() });

    // `time_t` is 64-bit on the targets we ship, but narrowing is checked rather
    // than assumed: `ts.time` is a u32, whose top half does not fit a 32-bit
    // `time_t`.
    let t = libc::time_t::try_from(secs).map_err(|_| Fallback::Defer)?;
    // SAFETY: `libc::tm` is nine `c_int`s -- plain old data, for which an
    // all-zero bit pattern is a valid (and in-range) value.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `_localtime64_s` reads one `__time64_t` and writes one `struct tm`
    // through the out-pointer; both are live, correctly typed locals. Out-of-range
    // inputs return a non-zero errno instead of writing, which is the branch below.
    if unsafe { libc::localtime_s(&mut tm, &t) } != 0 {
        return Err(Fallback::Defer);
    }

    // The English abbreviations, NOT the CRT's `strftime("%b")`: that one is
    // locale-dependent and mongod's rendering is not. `%e` is the space-padded
    // day, and H:M:S are zero-padded.
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mon = usize::try_from(tm.tm_mon)
        .ok()
        .and_then(|m| MONTHS.get(m))
        .ok_or(Fallback::Defer)?;
    Ok(format!(
        "{} {:2} {:02}:{:02}:{:02}",
        mon, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec
    ))
}

/// `$toUpper` / `$toLower`. The case mapping is **ASCII ONLY**, which is what
/// mongod does -- probed against 8.2.11 (2026-09-01): `'Ünïcodé'` upper-cases to
/// `'ÜNïCODé'` and `'straße'` to `'STRAßE'`, every non-ASCII character left
/// alone. This used to defer on any non-ASCII input "because Unicode case
/// mapping may differ from Python", which had it backwards -- Python's
/// `.upper()` was the side that diverged from the server, and the deferral made
/// the standalone Rust server error on a perfectly ordinary operator. Rust's
/// `to_ascii_uppercase` leaves non-ASCII untouched, so it IS mongod's mapping.
fn op_to_case(arg: &Bson, ctx: &Ctx, upper: bool) -> R {
    let v = eval(arg, ctx)?;
    if !is_case_convertible(&v) {
        return Err(wrong_type(
            16007,
            "can't convert from BSON type {} to String",
            arg,
            &v,
            ctx,
        ));
    }
    let mut text = coerce_to_bytes(&v)?;
    if upper {
        text.make_ascii_uppercase()
    } else {
        text.make_ascii_lowercase()
    }
    Ok(bytes_string(text))
}

fn op_str_len_cp(arg: &Bson, ctx: &Ctx) -> R {
    let v = eval(arg, ctx)?;
    if let Bson::String(s) = &v {
        return Ok(Bson::Int32(s.chars().count() as i32));
    }
    // mongod counts every byte that is not a continuation byte (RM-222).
    if let Some(b) = invalid_utf8(&v) {
        return Ok(Bson::Int32(crate::rawstr::len_cp(b) as i32));
    }
    Err(wrong_type(
        34471,
        "$strLenCP requires a string argument, found: {}",
        arg,
        &v,
        ctx,
    ))
}

fn op_split(arg: &Bson, ctx: &Ctx) -> R {
    let Bson::Array(a) = arg else {
        return Err(Fallback::Defer);
    };
    if a.len() != 2 {
        return Err(Fallback::Defer);
    }
    let s = eval(&a[0], ctx)?;
    let sep = eval(&a[1], ctx)?;
    if is_null(&s) || is_null(&sep) {
        return Ok(Bson::Null);
    }
    // Either side not UTF-8 (RM-222): split the bytes, as mongod does.
    if let (Some(x), Some(y)) = (str_bytes(&s), str_bytes(&sep)) {
        if invalid_utf8(&s).is_some() || invalid_utf8(&sep).is_some() {
            if y.is_empty() {
                return Err(Fallback::mongo(
                    40087,
                    "$split requires a non-empty separator",
                ));
            }
            return Ok(Bson::Array(
                crate::rawstr::split(x, y)
                    .into_iter()
                    .map(bytes_string)
                    .collect(),
            ));
        }
    }
    let Bson::String(s) = &s else {
        return Err(wrong_type(
            40085,
            "$split requires an expression that evaluates to a string as a first \
             argument, found: {}",
            &a[0],
            &s,
            ctx,
        ));
    };
    let Bson::String(sep) = &sep else {
        return Err(wrong_type(
            10503900,
            "$split requires an expression that evaluates to a string as a second \
             argument, found: {}",
            &a[1],
            &sep,
            ctx,
        ));
    };
    if sep.is_empty() {
        return Err(Fallback::mongo(
            40087,
            "$split requires a non-empty separator",
        ));
    }
    Ok(Bson::Array(
        s.split(sep.as_str())
            .map(|p| Bson::String(p.to_string()))
            .collect(),
    ))
}

fn op_substr_cp(arg: &Bson, ctx: &Ctx) -> R {
    let Bson::Array(a) = arg else {
        return Err(Fallback::Defer);
    };
    if a.len() != 3 {
        return Err(Fallback::Defer);
    }
    let s = eval(&a[0], ctx)?;
    if is_null(&s) {
        return Ok(Bson::String(String::new())); // null input -> ""
    }
    // The first operand is COERCED, not required to be a string: mongod answers
    // `{$substr: [123, 1, 2]}` with "23". This required a string and deferred,
    // reporting the operator unsupported (probed 8.2.11, 2026-09-03). The
    // rejected types are `$toLower`'s, with its 16007.
    if !is_case_convertible(&s) {
        return Err(Fallback::mongo(
            16007,
            format!(
                "can't convert from BSON type {} to String",
                crate::query::bson_type_name(&s)
            ),
        ));
    }
    let raw = invalid_utf8(&s).map(<[u8]>::to_vec);
    let s = match raw {
        Some(_) => String::new(),
        None => coerce_to_string(&s)?,
    };
    let start_v = eval(&a[1], ctx)?;
    let length_v = eval(&a[2], ctx)?;
    // These five refusals used to defer so Python would raise them, which is
    // right on the Python server and reaches a client of the standalone Rust
    // server as "$substrCP is not supported". mongod's texts, verbatim
    // (probed 8.2.11, 2026-09-01) -- note the mixed punctuation between the
    // two "nonnegative" messages: 34455 ends "nonnegative integer." with a
    // leading "the", 34454 does not. Both are mongod's.
    if matches!(start_v, Bson::Boolean(_)) {
        return Err(Fallback::mongo(
            34450,
            "$substrCP: starting index must be a numeric type (is BSON type bool)",
        ));
    }
    if matches!(length_v, Bson::Boolean(_)) {
        return Err(Fallback::mongo(
            34452,
            "$substrCP: length must be a numeric type (is BSON type bool)",
        ));
    }
    // Out of int32 is the same refusal as a fraction (`3e9` answered `"abc"`).
    // A long is rendered as an integer here, unlike `$slice` (measured 8.2.11,
    // 2026-09-30: `length ... value: 3000000000`).
    let substr_repr = |v: &Bson| match v {
        Bson::Int32(_) | Bson::Int64(_) => mongo_val_repr(v),
        // A decimal keeps its own spelling here (`3E+9`).
        Bson::Decimal128(d) => d.to_string(),
        other => num_as_double_g(other),
    };
    let start = match coerce_index(&start_v) {
        IdxCoerce::Int(n) if fits_i32(n) => n,
        IdxCoerce::Int(_) | IdxCoerce::Fractional => {
            return Err(Fallback::mongo(
                34451,
                format!(
                    "$substrCP: starting index cannot be represented as a 32-bit \
                     integral value: {}",
                    substr_repr(&start_v)
                ),
            ));
        }
        IdxCoerce::NotNumber => {
            return Err(wrong_type(
                34450,
                "$substrCP: starting index must be a numeric type (is BSON type {})",
                &a[1],
                &start_v,
                ctx,
            ))
        }
    };
    let length = match coerce_index(&length_v) {
        IdxCoerce::Int(n) if fits_i32(n) => n,
        IdxCoerce::Int(_) | IdxCoerce::Fractional => {
            return Err(Fallback::mongo(
                34453,
                format!(
                    "$substrCP: length cannot be represented as a 32-bit integral \
                     value: {}",
                    substr_repr(&length_v)
                ),
            ));
        }
        IdxCoerce::NotNumber => {
            return Err(wrong_type(
                34452,
                "$substrCP: length must be a numeric type (is BSON type {})",
                &a[2],
                &length_v,
                ctx,
            ))
        }
    };
    if start < 0 {
        return Err(Fallback::mongo(
            34455,
            "$substrCP: the starting index must be nonnegative integer.",
        ));
    }
    if length < 0 {
        return Err(Fallback::mongo(
            34454,
            "$substrCP: length must be a nonnegative integer.",
        ));
    }
    // A string that is not UTF-8: mongod's own walk over its bytes, and its
    // refusals (RM-222).
    if let Some(raw) = raw {
        return crate::rawstr::substr_cp(&raw, start as usize, length as usize)
            .map(|b| bytes_string(b.to_vec()))
            .map_err(|(code, msg)| Fallback::mongo(code, msg));
    }
    let chars: Vec<char> = s.chars().collect();
    let clen = chars.len() as i64;
    let stop = if length < 0 {
        clen
    } else {
        start.saturating_add(length)
    };
    let (s_i, e_i) = (norm_index(start, clen), norm_index(stop, clen));
    let out: String = if s_i >= e_i {
        String::new()
    } else {
        chars[s_i as usize..e_i as usize].iter().collect()
    };
    Ok(Bson::String(out))
}

// --- objects ------------------------------------------------------------

/// Expression-form `$median` / `$percentile` over an array input — mongod's
/// discrete percentile (`sorted[max(0, ceil(p*n) - 1)]` as a double), sharing
/// the value filter and rank math with the group accumulators. An invalid
/// spec defers to Python, which raises mongod's exact error.
fn op_percentile_expr(arg: &Bson, ctx: &Ctx, is_median: bool) -> R {
    // Shared with the `$group` accumulator form: same spec, same eight codes.
    let op = if is_median { "$median" } else { "$percentile" };
    let (input, ps) = crate::group::percentile_spec(arg, op)?;
    let raw = eval(input, ctx)?;
    let items: Vec<&Bson> = match &raw {
        Bson::Array(a) => a.iter().collect(),
        other => vec![other],
    };
    let mut values: Vec<f64> = items
        .into_iter()
        .filter_map(crate::group::percentile_f64)
        .collect();
    values.sort_by(|a, b| a.partial_cmp(b).expect("NaN excluded at collect"));
    Ok(if is_median {
        crate::group::percentile_rank(&values, 0.5)
    } else {
        Bson::Array(
            ps.unwrap_or_default()
                .iter()
                .map(|p| crate::group::percentile_rank(&values, *p))
                .collect(),
        )
    })
}

fn op_merge_objects(arg: &Bson, ctx: &Ctx) -> R {
    let items: Vec<&Bson> = match arg {
        Bson::Array(a) => a.iter().collect(),
        other => vec![other],
    };
    let mut result = Document::new();
    for item in items {
        // An evaluated value that is itself an ARRAY is the operand list, one
        // level down: `{$mergeObjects: "$docs"}` over `[{a: 1}, {b: 2}]` merges
        // both, and over `[3, 1, 2]` reports "input 3" rather than naming the
        // whole array. Only the literal-array form was being split, so a field
        // path resolving to an array was treated as a single operand (probed
        // 8.2.11, 2026-09-03, across five shapes).
        let evaluated = eval(item, ctx)?;
        let operands: Vec<Bson> = match evaluated {
            Bson::Array(a) => a,
            other => vec![other],
        };
        for operand in operands {
            match operand {
                Bson::Null => {}
                // (A string that is not UTF-8 is not an object; RM-222.)
                Bson::Document(d) if crate::bsondoc::carrier_bytes(&d).is_none() => {
                    for (k, v) in d {
                        result.insert(k, v);
                    }
                }
                // mongod names the offending VALUE, not just its type, in the
                // COMPACT vocabulary -- a bare ObjectId hex, an ISO date, a
                // double-quoted string. `render_value_compact` is the same renderer
                // `$replaceRoot`'s "Input document:" uses; the shell form
                // (`ObjectId('...')`, `new Date(...)`) belongs to a different family
                // of messages. Probed 8.2.11 (2026-09-03).
                //
                // An ARRAY argument is the operand LIST, so `{$mergeObjects:
                // [3, 1, 2]}` reports "input 3" -- the first element -- which is
                // what iterating `items` already gives.
                other => {
                    return Err(Fallback::mongo(
                        40400,
                        format!(
                            "$mergeObjects requires object inputs, but input {} is of type {}",
                            crate::aggregate::render_value_compact(&other),
                            crate::query::bson_type_name(&other)
                        ),
                    ))
                }
            }
        }
    }
    Ok(Bson::Document(result))
}

/// mongod's refusal of a `$getField` whose `field` is not a string.
///
/// The executor prefix comes from `aggregate::is_constant_expression`, which
/// lists `$getField` as never-folded -- it reads `$$CURRENT`, so even a wholly
/// literal `input` fails per document. Keeping that rule in the one place both
/// engines consult beats stamping it here.
fn get_field_type_error(type_name: &str) -> Fallback {
    Fallback::mongo(
        3041704,
        format!("$getField requires 'field' to evaluate to type String, but got {type_name}"),
    )
    // Stamped here as well as listed in `aggregate::is_constant_expression`:
    // that list is consulted with the whole expression (which is what the
    // Python engine folds), while the generic verdict in `eval` sees only the
    // ARGUMENT -- and `{$getField: 0}`'s argument is a constant `0`. Without
    // this the message came back under the optimizer's prefix.
    .with_folded(false)
}

fn op_get_field_field(arg: &Bson, ctx: &Ctx) -> Result<Field, Fallback> {
    // `field` is an EXPRESSION that must evaluate to a string; `input` defaults
    // to $$CURRENT (the doc).
    let (field, input) = match arg {
        // A single `$`-key document is a nested EXPRESSION, not the
        // `{field, input}` options form: `{$getField: {$literal: "$odd"}}` is
        // how a literally-dollared field name is written, and reading it as the
        // options form answered "unknown argument: $literal" (probed 8.2.11,
        // 2026-09-02). The same operator-vs-options rule the date extractors
        // use, and it must be tested BEFORE the expression arm below.
        Bson::Document(d)
            if !(d.len() == 1 && d.keys().next().is_some_and(|k| k.starts_with('$'))) =>
        {
            let Some(fe) = d.get("field") else {
                return Err(Fallback::Defer); // Python raises when field is absent
            };
            // The object form REQUIRES `input`; it does not default to the
            // current document the way the bare form does. Probed 8.2.11
            // (2026-09-02): `{$getField: {field: "a"}}` is 3041703, where this
            // read the field off `$$CURRENT` and answered.
            if !d.contains_key("input") {
                return Err(Fallback::mongo(
                    3041703,
                    "$getField requires 'input' to be specified",
                ));
            }
            let field_v = eval(fe, ctx)?;
            // A name that is not UTF-8 reads the field of those bytes, whose
            // key is held escaped (RM-222).
            let field = match (&field_v, invalid_utf8(&field_v)) {
                (Bson::String(field), _) => field.clone(),
                (_, Some(b)) => crate::bsondoc::escape_key(b),
                _ => return Err(get_field_type_error(operand_type_name(fe, &field_v, ctx))),
            };
            // Evaluate `input` missing-aware: an input field-path that resolves
            // to a *missing* field makes the whole `$getField` "missing" (mongod
            // 6.0: input missing -> missing, input null -> null). We represent the
            // "missing" value as `Bson::Undefined` — the internal marker a
            // `$project`/`$addFields` computed field omits from the output rather
            // than emitting as null (see `add_fields_one`/`project_one`).
            let input = match d.get("input") {
                Some(Bson::String(s)) if s.starts_with('$') && !s.starts_with("$$") => {
                    match expr_path(ctx.doc, &s[1..]) {
                        Some(v) => v,
                        None => return Ok(Field::Missing), // input missing -> missing
                    }
                }
                // Any other input that evaluates to missing -- `$$REMOVE` --
                // is missing too (measured 8.2.11, 2026-10-22).
                Some(e) => match eval_field(e, ctx)? {
                    Field::Missing => return Ok(Field::Missing),
                    Field::Value(v) => v,
                },
                None => Bson::Document(ctx.doc.clone()),
            };
            (field, input)
        }
        // The bare form is an EXPRESSION. A plain string evaluates to itself,
        // so `{$getField: "s"}` still reads field `s` -- but `{$getField: "$n"}`
        // resolves the path and then refuses the int. Taking it literally looked
        // for a field NAMED `$n` and answered MISSING where mongod errors.
        Bson::String(_) | Bson::Document(_) => {
            let field_v = eval(arg, ctx)?;
            let Bson::String(field) = &field_v else {
                // `operand_type_name`, not the bare type: mongod says `missing`
                // for `{$getField: "$nosuch"}` and `null` for
                // `{$getField: null}`, which `eval` collapses together.
                return Err(get_field_type_error(operand_type_name(arg, &field_v, ctx)));
            };
            (field.clone(), Bson::Document(ctx.doc.clone()))
        }
        // Every other value is the bare form too, and none of them is a
        // string. This reached the catch-all and deferred, i.e. told the client
        // `$getField` was unsupported.
        other => return Err(get_field_type_error(crate::query::bson_type_name(other))),
    };
    match input {
        // A field absent from the input document resolves to the "missing" value
        // (`Bson::Undefined`) — which a `$project`/`$addFields` computed field
        // omits rather than emitting as null. A field present with an explicit
        // null returns null.
        Bson::Document(doc) if crate::bsondoc::carrier_bytes(&doc).is_none() => {
            match doc.get(&field) {
                Some(v) => Ok(Field::Value(v.clone())),
                None => Ok(Field::Missing),
            }
        }
        // A null input is null; any other non-document is MISSING, as an
        // absent field is. Measured 8.2.11, 2026-10-20 -- this answered null.
        Bson::Null => Ok(Field::Value(Bson::Null)),
        _ => Ok(Field::Missing),
    }
}

/// mongod's rule for a variable a user binds (`validateNameForUserWrite`): a
/// lower-case ASCII letter or any non-ASCII character first, then letters,
/// digits, `_` or non-ASCII. `$let` may also rebind `CURRENT`. Measured
/// 8.2.11, 2026-10-20 -- these bound anything.
pub fn user_var_name_parse(name: &str) -> Result<(), Fallback> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err(Fallback::mongo(9, "empty variable names are not allowed").bare());
    };
    if !(first.is_ascii_lowercase() || !first.is_ascii()) {
        return Err(Fallback::mongo(
            9,
            format!("'{name}' starts with an invalid character for a user variable name"),
        )
        .bare());
    }
    if let Some(bad) = chars.find(|c| c.is_ascii() && !(c.is_ascii_alphanumeric() || *c == '_')) {
        return Err(Fallback::mongo(
            9,
            format!("'{name}' contains an invalid character for a variable name: '{bad}'"),
        )
        .bare());
    }
    Ok(())
}

/// `$setField` / `$unsetField`'s `field` must be a CONSTANT string, checked
/// at parse time and always worded as `$setField` (`$unsetField` is parsed as
/// a `$setField` with `$$REMOVE`). A literal or `{$literal: ...}` is a
/// constant; any other expression, even one that folds to a string, is
/// 4161106. Measured 8.2.11, 2026-10-20.
fn set_field_name_parse(d: &Document) -> Result<(), Fallback> {
    let Some(field) = d.get("field") else {
        return Ok(());
    };
    // A name that is not UTF-8 is a constant string (RM-222).
    if invalid_utf8(field).is_some() {
        return Ok(());
    }
    // A NUL in a name is refused, from a string or a `$literal` (measured
    // 8.2.12, 2026-12-29). It was let through to the key, where a NUL and two
    // hex digits read as the escape of a name that is not UTF-8 and wrote
    // other bytes.
    let no_nul = |name: &str| {
        if !name.contains('\0') {
            return Ok(());
        }
        Err(Fallback::mongo(
            9534700,
            "$setField: 'field' cannot contain an embedded null byte",
        )
        .bare())
    };
    let constant = match field {
        Bson::String(s) if s.contains('\0') => return no_nul(s),
        // A field path or a system variable is refused, rendered as mongod
        // serializes it: `$a.b` is `$CURRENT.a.b`, `$$ROOT.a` is `$ROOT.a`.
        // A user variable is resolved first, as on mongod (an unbound one is
        // 17276), so it is left to that. Measured 8.2.11, 2026-10-22.
        Bson::String(s) if s.starts_with('$') => {
            let shown = match s.strip_prefix("$$") {
                Some(var) if var.starts_with(|c: char| c.is_ascii_uppercase()) => format!("${var}"),
                Some(_) => return Ok(()),
                None => format!("$CURRENT.{}", &s[1..]),
            };
            return Err(Fallback::mongo(
                4161108,
                format!(
                    "'{shown}' is a field path reference which is not allowed in this context. \
                     Did you mean {{$literal: '{shown}'}}?"
                ),
            )
            .bare());
        }
        Bson::Document(inner)
            if inner.len() == 1
                && (inner.contains_key("$literal") || inner.contains_key("$const")) =>
        {
            let value = inner.values().next().cloned().unwrap_or(Bson::Null);
            if invalid_utf8(&value).is_some() {
                return Ok(());
            }
            value
        }
        Bson::Document(_) | Bson::Array(_) => {
            return Err(Fallback::mongo(
                4161106,
                "$setField requires 'field' to evaluate to a constant, but got a non-constant \
                 argument",
            )
            .bare())
        }
        other => other.clone(),
    };
    match constant {
        Bson::String(name) => no_nul(&name),
        other => Err(Fallback::mongo(
            4161107,
            format!(
                "$setField requires 'field' to evaluate to type String, but got {}",
                type_name(&other)
            ),
        )
        .bare()),
    }
}

/// `$unsetField`: `$setField` with `value: "$$REMOVE"`, input checks and all
/// (the non-object error names `$setField`). Measured 8.2.11, 2026-10-20.
fn op_unset_field(arg: &Bson, ctx: &Ctx) -> R {
    let Bson::Document(d) = arg else {
        return Err(Fallback::Defer);
    };
    let (Some(fe), Some(ie)) = (d.get("field"), d.get("input")) else {
        return Err(Fallback::Defer);
    };
    let Bson::String(field) = eval(fe, ctx)? else {
        return Err(Fallback::Defer);
    };
    match eval(ie, ctx)? {
        Bson::Null | Bson::Undefined => Ok(Bson::Null),
        Bson::Document(mut doc) if crate::bsondoc::carrier_bytes(&doc).is_none() => {
            doc.remove(&field);
            Ok(Bson::Document(doc))
        }
        _ => Err(set_field_input_error()),
    }
}

fn set_field_input_error() -> Fallback {
    // mongod never folds `$setField`, so even a literal input fails per
    // document (measured 8.2.11, 2026-10-20).
    Fallback::mongo(
        4161105,
        "$setField requires 'input' to evaluate to type Object",
    )
    .with_folded(false)
}

fn op_set_field(arg: &Bson, ctx: &Ctx) -> R {
    let Bson::Document(d) = arg else {
        return Err(Fallback::Defer);
    };
    let (Some(fe), Some(ie), Some(ve)) = (d.get("field"), d.get("input"), d.get("value")) else {
        return Err(Fallback::Defer); // field/input/value all required
    };
    // A name that is not UTF-8 sets the field of those bytes, its key held
    // escaped (RM-222).
    let field = match eval(fe, ctx)? {
        Bson::String(field) => field,
        v => match invalid_utf8(&v) {
            Some(b) => crate::bsondoc::escape_key(b),
            None => return Err(Fallback::Defer),
        },
    };
    let input = eval(ie, ctx)?;
    if matches!(input, Bson::Null | Bson::Undefined) {
        return Ok(Bson::Null);
    }
    let Some(mut doc) = input
        .as_document()
        .filter(|d| crate::bsondoc::carrier_bytes(d).is_none())
        .cloned()
    else {
        return Err(set_field_input_error());
    };
    // FIELD-VALUE position: mongod REMOVES the field for `$$REMOVE` and for an
    // absent path (`value: "$nosuch"` -- probed 8.2.11), while an explicit null
    // writes a null. This used to use `eval`, where `$$REMOVE` deferred to
    // Python and an absent path wrote a null.
    // A real `undefined` is a value and is written (RM-635).
    match eval_field(ve, ctx)? {
        Field::Missing => {
            doc.remove(&field);
        }
        Field::Value(value) => {
            doc.insert(field, value);
        }
    }
    Ok(Bson::Document(doc))
}

fn op_zip(arg: &Bson, ctx: &Ctx) -> R {
    let Bson::Document(d) = arg else {
        return Err(Fallback::Defer);
    };
    let Some(inputs_expr) = d.get("inputs") else {
        return Err(Fallback::Defer);
    };
    let Bson::Array(input_exprs) = inputs_expr else {
        return Err(Fallback::Defer);
    };
    // Each input is evaluated on its own: a null or missing one makes the
    // whole result null, and anything else that is not an array is refused,
    // rendered. Measured 8.2.11, 2026-10-20.
    let mut inputs: Vec<Vec<Bson>> = Vec::with_capacity(input_exprs.len());
    for e in input_exprs {
        match eval_field_value(e, ctx)? {
            Bson::Array(v) => inputs.push(v),
            Bson::Null | Bson::Undefined => return Ok(Bson::Null),
            other => {
                return Err(Fallback::mongo(
                    34468,
                    format!(
                        "$zip found a non-array expression in input: {}",
                        crate::aggregate::render_value_compact(&other)
                    ),
                )
                .with_folded(false))
            }
        }
    }
    let arrs: Vec<&Vec<Bson>> = inputs.iter().collect();
    let n_inputs = arrs.len();
    // `check_required_fields` has checked the options: `useLongestLength` is
    // a literal bool, and `defaults` an array as long as `inputs`, each
    // element an expression evaluated here; a missing one leaves its slot out
    // of the row (measured 8.2.11, 2026-10-22).
    let use_longest = d.get("useLongestLength") == Some(&Bson::Boolean(true));
    let defaults: Vec<Bson> = match d.get("defaults") {
        Some(Bson::Array(dl)) => dl
            .iter()
            .map(|e| eval_field_value(e, ctx))
            .collect::<Result<_, _>>()?,
        _ => vec![Bson::Null; n_inputs],
    };
    let mut out: Vec<Bson> = Vec::new();
    if use_longest {
        let n = arrs.iter().map(|a| a.len()).max().unwrap_or(0);
        for i in 0..n {
            let row: Vec<Bson> = arrs
                .iter()
                .enumerate()
                .filter_map(|(j, a)| match a.get(i) {
                    Some(v) => Some(v.clone()),
                    None => match defaults.get(j) {
                        Some(Bson::Undefined) => None,
                        Some(v) => Some(v.clone()),
                        None => Some(Bson::Null),
                    },
                })
                .collect();
            out.push(Bson::Array(row));
        }
    } else {
        let n = arrs.iter().map(|a| a.len()).min().unwrap_or(0);
        for i in 0..n {
            out.push(Bson::Array(arrs.iter().map(|a| a[i].clone()).collect()));
        }
    }
    Ok(Bson::Array(out))
}

fn op_object_to_array(arg: &Bson, ctx: &Ctx) -> R {
    match eval(arg, ctx)? {
        Bson::Null => Ok(Bson::Null),
        Bson::Document(d) if crate::bsondoc::carrier_bytes(&d).is_none() => {
            let arr = d
                .into_iter()
                .map(|(k, v)| {
                    let mut e = Document::new();
                    // A name that is not UTF-8 is a string of its bytes.
                    e.insert("k".to_string(), crate::bsondoc::key_string(k));
                    e.insert("v".to_string(), v);
                    Bson::Document(e)
                })
                .collect();
            Ok(Bson::Array(arr))
        }
        other => Err(wrong_type(
            40390,
            "$objectToArray requires a document input, found: {}",
            arg,
            &other,
            ctx,
        )),
    }
}

// --- scope-introducing ops ($let / $map / $filter / $reduce) ------------

/// Evaluate `expr` with extra `(name, value)` variable bindings layered on top
/// of `ctx`'s scope (mirrors `_Ctx.with_var`). The document (so `$$ROOT` and
/// bare `$field` paths) is unchanged — only the var scope grows.
fn eval_with_vars(expr: &Bson, ctx: &Ctx, extra: &[(&str, Bson)]) -> R {
    let mut vars = ctx.vars.clone();
    let mut per_doc = ctx.per_doc.to_vec();
    for (name, value) in extra {
        vars.insert(name.to_string(), Field::Value(value.clone()));
        per_doc.push((*name).to_string());
    }
    eval(
        expr,
        &Ctx {
            doc: ctx.doc,
            vars: &vars,
            per_doc: &per_doc,
        },
    )
}

/// The `as` variable name for `$map`/`$filter` (default `"this"`); a non-string
/// `as` defers.
fn as_var_name(spec: Option<&Bson>) -> Result<String, Fallback> {
    match spec {
        None => Ok("this".to_string()),
        Some(Bson::String(s)) => Ok(s.clone()),
        Some(_) => Err(Fallback::Defer),
    }
}

fn op_let<T>(
    arg: &Bson,
    ctx: &Ctx,
    ret: fn(&Bson, &Ctx) -> Result<T, Fallback>,
) -> Result<T, Fallback> {
    let Bson::Document(d) = arg else {
        return Err(Fallback::Defer);
    };
    let (Some(Bson::Document(bindings)), Some(in_expr)) = (d.get("vars"), d.get("in")) else {
        return Err(Fallback::Defer); // Python requires {vars, in} with vars a document
    };
    // Each binding is evaluated against the *original* scope (bindings don't see
    // each other), then all are layered for the `in` expression.
    let mut vars = ctx.vars.clone();
    let constant = ctx.constant_vars();
    let mut per_doc = ctx.per_doc.to_vec();
    for (name, vexpr) in bindings {
        // FIELD-VALUE position, so a var bound from an absent field stays
        // missing rather than collapsing to null: mongod's `$eq: ["$$v", null]`
        // is false when `$$v` came from a field the document does not have.
        let value = eval_field(vexpr, ctx)?;
        // Nested `$let`s wrap one another's values.
        if let Field::Value(value) = &value {
            crate::depth::check_built(value)?;
        }
        vars.insert(name.clone(), value);
        // A constant definition is inlined by mongod's optimizer; any other
        // is bound per document, and hides an outer constant of that name.
        let folded = crate::aggregate::is_constant_expression(vexpr, &constant);
        per_doc.retain(|n| n != name);
        if !folded {
            per_doc.push(name.clone());
        }
    }
    ret(
        in_expr,
        &Ctx {
            doc: ctx.doc,
            vars: &vars,
            per_doc: &per_doc,
        },
    )
}

fn op_map(arg: &Bson, ctx: &Ctx) -> R {
    let Bson::Document(d) = arg else {
        return Err(Fallback::Defer);
    };
    let arr = match eval_opt(d.get("input"), ctx)? {
        Bson::Array(a) => a,
        Bson::Null => return Ok(Bson::Null),
        Bson::Undefined => return Ok(Bson::Null),
        other => {
            return Err(Fallback::mongo(
                16883,
                format!("input to $map must be an array not {}", type_name(&other)),
            )
            .with_folded(false))
        }
    };
    let var = as_var_name(d.get("as"))?;
    let null = Bson::Null;
    let in_expr = d.get("in").unwrap_or(&null);
    let mut out = Vec::with_capacity(arr.len());
    for (i, elem) in arr.into_iter().enumerate() {
        out.push(eval_with_vars(in_expr, ctx, &[(&var, elem)])?);
        crate::deadline::check_expression(i + 1)?;
        crate::deadline::check_memory()?;
    }
    Ok(Bson::Array(out))
}

fn op_filter(arg: &Bson, ctx: &Ctx) -> R {
    let Bson::Document(d) = arg else {
        return Err(Fallback::Defer);
    };
    let arr = match eval_opt(d.get("input"), ctx)? {
        Bson::Array(a) => a,
        Bson::Null => return Ok(Bson::Null),
        Bson::Undefined => return Ok(Bson::Null),
        other => {
            return Err(Fallback::mongo(
                28651,
                format!(
                    "input to $filter must be an array not {}",
                    type_name(&other)
                ),
            )
            .with_folded(false))
        }
    };
    let var = as_var_name(d.get("as"))?;
    let null = Bson::Null;
    let cond = d.get("cond").unwrap_or(&null);
    // mongod returns an empty input before it looks at `limit` at all.
    if arr.is_empty() {
        return Ok(Bson::Array(arr));
    }
    let limit = match d.get("limit") {
        Some(e) => filter_limit(&eval(e, ctx)?)?,
        None => None,
    };
    let mut out: Vec<Bson> = Vec::new();
    for (i, elem) in arr.into_iter().enumerate() {
        let keep = truthy(&eval_with_vars(cond, ctx, &[(&var, elem.clone())])?);
        crate::deadline::check_expression(i + 1)?;
        crate::deadline::check_memory()?;
        if keep {
            out.push(elem);
            if let Some(lim) = limit {
                if out.len() as i128 >= lim {
                    break;
                }
            }
        }
    }
    Ok(Bson::Array(out))
}

/// `$filter`'s evaluated `limit`, as mongod 8.2.11 reads it (2026-10-22):
/// null or missing is no limit; any number holding an int32 exactly is the
/// limit (`2.0` and `Decimal128("2")` count) and must be positive (327392,
/// `-0.0` included); anything else -- a bool, a string, NaN, a fraction, a
/// long past int32 -- is 327391. Both are runtime errors, never folded.
fn filter_limit(v: &Bson) -> Result<Option<i128>, Fallback> {
    if is_null(v) {
        return Ok(None);
    }
    let n = match v {
        Bson::Int32(n) => Some(*n as i64),
        Bson::Int64(n) => Some(*n),
        Bson::Double(x) if x.fract() == 0.0 => Some(*x as i64),
        Bson::Decimal128(_) => crate::decimal::decimal_to_i64_exact(v),
        _ => None,
    };
    let render = crate::aggregate::render_value_compact(v);
    match n.and_then(|n| i32::try_from(n).ok()) {
        Some(n) if n > 0 => Ok(Some(n as i128)),
        Some(_) => Err(Fallback::mongo(
            327392,
            format!("$filter: limit must be greater than 0: {render}"),
        )
        .with_folded(false)),
        None => Err(Fallback::mongo(
            327391,
            format!("$filter: limit must be represented as a 32-bit integral value: {render}"),
        )
        .with_folded(false)),
    }
}

fn op_reduce(arg: &Bson, ctx: &Ctx) -> R {
    let Bson::Document(d) = arg else {
        return Err(Fallback::Defer);
    };
    let arr = match eval_opt(d.get("input"), ctx)? {
        Bson::Array(a) => a,
        Bson::Null => return Ok(Bson::Null),
        _ => return Err(Fallback::Defer), // non-array input -> Python raises 40080
    };
    let mut acc = eval_opt(d.get("initialValue"), ctx)?;
    let null = Bson::Null;
    let in_expr = d.get("in").unwrap_or(&null);
    for (i, elem) in arr.into_iter().enumerate() {
        acc = eval_with_vars(in_expr, ctx, &[("value", acc), ("this", elem)])?;
        // mongod looks at every sixteenth element, the first included
        // (measured 8.2.11, 2026-12-28, over 56 shapes).
        if i % 16 == 0 && crate::depth::value_exceeds(&acc, 2 * crate::depth::MAX_BSON) {
            return Err(Fallback::mongo(
                15,
                "$reduce accumulated value exceeded max allowable BSON depth",
            )
            .with_folded(false));
        }
        crate::deadline::check_expression(i + 1)?;
        crate::deadline::check_memory()?;
    }
    Ok(acc)
}

// --- set operators ------------------------------------------------------

/// Evaluate a set operator's array arguments, requiring every one to be an array
/// and every element to be in the sortable subset (else defer — Python's
/// `_SortKey` / `_bson_lt` handles the wider set, matching `$sortArray`/`$maxN`).
/// How one set operator reports an operand that is not an array.
///
/// Five operators, three wordings -- probed 8.2.11 (2026-09-02). The
/// two-operand pair carries a DIFFERENT CODE per position, which is why this
/// is a shape rather than one code plus a message.
enum SetOperandStyle {
    /// `All operands of $op must be arrays. {i}-th argument is of type: {T}`,
    /// 1-based. mongod really does write "1-th".
    Indexed(i32),
    /// `All operands of $op must be arrays. One argument is of type: {T}` --
    /// no index at all.
    Anonymous(i32),
    /// `both operands of $op must be arrays. First|Second argument is of
    /// type: {T}`, lower-case "both", one code per position.
    Positional(i32, i32),
}

/// `(style, null_is_null)` for a set operator.
///
/// The null rule is NOT uniform: `$setUnion` / `$setIntersection` /
/// `$setDifference` answer null for a null operand, while `$setEquals` and
/// `$setIsSubset` refuse it by type. Operands are scanned LEFT TO RIGHT, so
/// `{$setUnion: [null, 1]}` is null and `{$setUnion: [1, null]}` raises on the
/// int -- the order decides which rule fires first. Probed 8.2.11 (2026-09-02);
/// before this every one of these deferred, so a null operand to `$setUnion`
/// was an error on the standalone server where mongod answers null.
fn set_operand_rules(op: &str) -> (SetOperandStyle, bool) {
    match op {
        "$setEquals" => (SetOperandStyle::Indexed(17044), false),
        "$setUnion" => (SetOperandStyle::Anonymous(17043), true),
        "$setIntersection" => (SetOperandStyle::Anonymous(17047), true),
        "$setDifference" => (SetOperandStyle::Positional(17048, 17049), true),
        "$setIsSubset" => (SetOperandStyle::Positional(17046, 17042), false),
        _ => (SetOperandStyle::Anonymous(17043), true),
    }
}

/// The operand arrays of a set operator, or `None` when a null operand makes
/// the whole expression null.
fn set_arrays(
    arg: &Bson,
    ctx: &Ctx,
    n: Option<usize>,
    op: &str,
) -> Result<Option<Vec<Vec<Bson>>>, Fallback> {
    set_optimize_check(op, arg, ctx)?;
    // A missing operand stays missing, for the error to name it so.
    let vals: Vec<Bson> = match arg {
        Bson::Array(items) => items
            .iter()
            .map(|e| eval_field_value(e, ctx))
            .collect::<Result<_, _>>()?,
        other => vec![eval_field_value(other, ctx)?],
    };
    if n.is_some_and(|k| vals.len() != k) {
        return Err(Fallback::Defer);
    }
    let (style, null_is_null) = set_operand_rules(op);
    let mut out = Vec::with_capacity(vals.len());
    for (i, v) in vals.iter().enumerate() {
        if null_is_null && matches!(v, Bson::Null | Bson::Undefined) {
            return Ok(None);
        }
        let Bson::Array(a) = v else {
            let ty = if matches!(v, Bson::Undefined) {
                "missing"
            } else {
                crate::query::bson_type_name(v)
            };
            let (code, message) = match style {
                SetOperandStyle::Indexed(code) => (
                    code,
                    format!(
                        "All operands of {op} must be arrays. {}-th argument is of type: {ty}",
                        i + 1
                    ),
                ),
                SetOperandStyle::Anonymous(code) => (
                    code,
                    format!("All operands of {op} must be arrays. One argument is of type: {ty}"),
                ),
                SetOperandStyle::Positional(first, second) => (
                    if i == 0 { first } else { second },
                    format!(
                        "both operands of {op} must be arrays. {} argument is of type: {ty}",
                        if i == 0 { "First" } else { "Second" }
                    ),
                ),
            };
            return Err(Fallback::mongo(code, message));
        };
        if !a.iter().all(crate::order::is_sortable) {
            return Err(Fallback::Defer);
        }
        out.push(a.clone());
    }
    Ok(Some(out))
}

/// The operands mongod's optimizer checks before either engine runs: every
/// constant operand of `$setEquals` (5887502) and the constant second
/// operand of `$setIsSubset` (17311, unless the whole expression is
/// constant) must be an array, null included
/// (measured 8.2.11, 2026-10-23). A field operand fails per document, as
/// 17044 / 17046 / 17042.
fn set_optimize_check(op: &str, arg: &Bson, ctx: &Ctx) -> Result<(), Fallback> {
    let Bson::Array(items) = arg else {
        return Ok(());
    };
    let bound: Vec<String> = ctx.constant_vars();
    // A wholly constant `$setIsSubset` is folded instead, and fails with the
    // run-time codes under the optimizer's wrapper.
    if op == "$setIsSubset" && crate::aggregate::is_constant_expression(arg, &bound) {
        return Ok(());
    }
    for (i, e) in items.iter().enumerate() {
        let checked = match op {
            "$setEquals" => true,
            "$setIsSubset" => i == 1,
            _ => false,
        };
        if !checked || !crate::aggregate::is_constant_expression(e, &bound) {
            continue;
        }
        let v = eval(e, ctx)?;
        if matches!(v, Bson::Array(_)) {
            continue;
        }
        let ty = crate::query::bson_type_name(&v);
        let (code, message) = if op == "$setEquals" {
            (
                5887502,
                format!(
                    "All operands of $setEquals must be arrays. {}-th argument is of type: {ty}",
                    i + 1
                ),
            )
        } else {
            (
                17311,
                format!(
                    "both operands of $setIsSubset must be arrays. Second argument is of type: {ty}"
                ),
            )
        };
        return Err(Fallback::mongo(code, message).with_folded(true));
    }
    Ok(())
}

fn set_eq(a: &Bson, b: &Bson) -> bool {
    crate::order::cmp(a, b) == Ordering::Equal
}

fn set_dedup_sorted(mut items: Vec<Bson>) -> Bson {
    items.sort_by(crate::order::cmp);
    items.dedup_by(|a, b| crate::order::cmp(a, b) == Ordering::Equal);
    Bson::Array(items)
}

fn op_set_union(arg: &Bson, ctx: &Ctx) -> R {
    let Some(arrays) = set_arrays(arg, ctx, None, "$setUnion")? else {
        return Ok(Bson::Null);
    };
    Ok(set_dedup_sorted(arrays.into_iter().flatten().collect()))
}

fn op_set_intersection(arg: &Bson, ctx: &Ctx) -> R {
    let Some(arrays) = set_arrays(arg, ctx, None, "$setIntersection")? else {
        return Ok(Bson::Null);
    };
    let Some(first) = arrays.first() else {
        return Ok(Bson::Array(Vec::new()));
    };
    let result: Vec<Bson> = first
        .iter()
        .filter(|x| arrays[1..].iter().all(|o| o.iter().any(|y| set_eq(x, y))))
        .cloned()
        .collect();
    Ok(set_dedup_sorted(result))
}

fn op_set_difference(arg: &Bson, ctx: &Ctx) -> R {
    let Some(arrays) = set_arrays(arg, ctx, Some(2), "$setDifference")? else {
        return Ok(Bson::Null);
    };
    let (a, b) = (&arrays[0], &arrays[1]);
    let mut out: Vec<Bson> = Vec::new();
    for x in a {
        if !b.iter().any(|y| set_eq(x, y)) && !out.iter().any(|y| set_eq(x, y)) {
            out.push(x.clone());
        }
    }
    Ok(Bson::Array(out))
}

fn op_set_equals(arg: &Bson, ctx: &Ctx) -> R {
    let Some(arrays) = set_arrays(arg, ctx, None, "$setEquals")? else {
        return Ok(Bson::Null);
    };
    // ARITY FIRST -- and this is not only a message. `arrays.first()` handled
    // the empty case, but the `&arrays[1..]` below then PANICKED the server
    // thread on a zero-length slice: `{$setEquals: []}` from any client was
    // "range start index 1 out of range for slice of length 0". mongod answers
    // 17045 (probed 8.2.11), which is also the shape that makes the slice safe.
    if arrays.len() < 2 {
        return Err(Fallback::mongo(
            17045,
            format!(
                "$setEquals needs at least two arguments had: {}",
                arrays.len()
            ),
        ));
    }
    // Element by element through `order::cmp`, which is what reads the
    // active collation; `!=` on the arrays compared the strings' bytes.
    let members = |v: &[Bson]| match set_dedup_sorted(v.to_vec()) {
        Bson::Array(a) => a,
        _ => Vec::new(),
    };
    let base = members(&arrays[0]);
    for other in &arrays[1..] {
        let other = members(other);
        if other.len() != base.len() || !other.iter().zip(&base).all(|(a, b)| set_eq(a, b)) {
            return Ok(Bson::Boolean(false));
        }
    }
    Ok(Bson::Boolean(true))
}

fn op_set_is_subset(arg: &Bson, ctx: &Ctx) -> R {
    let Some(arrays) = set_arrays(arg, ctx, Some(2), "$setIsSubset")? else {
        return Ok(Bson::Null);
    };
    let (a, b) = (&arrays[0], &arrays[1]);
    Ok(Bson::Boolean(
        a.iter().all(|x| b.iter().any(|y| set_eq(x, y))),
    ))
}

fn op_elements_true(arg: &Bson, ctx: &Ctx, all: bool) -> R {
    // `eval` on the single operand, not `eval_args(..)[0]`: `apply_op` already
    // unwraps the one-element list form, so the operand arrives directly and
    // `eval_args` would iterate the ARRAY's own elements instead.
    let v = eval(arg, ctx)?;
    let Bson::Array(a) = &v else {
        // Null is NOT exempt: `{$allElementsTrue: null}` is this error.
        return Err(wrong_type(
            if all { 17040 } else { 17041 },
            // NOT symmetric: mongod spells one `$allElementsTrue` and the
            // other `$anyElementTrue`, singular. Deriving both from one stem
            // invented `$anyElementsTrue`, which no server says.
            if all {
                "$allElementsTrue's argument must be an array, but is {}"
            } else {
                "$anyElementTrue's argument must be an array, but is {}"
            },
            arg,
            &v,
            ctx,
        ));
    };
    Ok(Bson::Boolean(if all {
        a.iter().all(truthy)
    } else {
        a.iter().any(truthy)
    }))
}

/// `$cmp`: three-way BSON-order comparison of two values → -1 / 0 / 1. Operands
/// outside the sortable subset defer (Python's `_bson_lt` handles them).
fn op_cmp(arg: &Bson, ctx: &Ctx) -> R {
    // Field-value position, so a missing operand ranks below everything --
    // `$cmp: ["$absent", null]` is -1 and `$cmp: ["$absent", "$alsoAbsent"]`
    // is 0 (probed 6.0.16).
    if let Some((a, b)) = cmp_operands(arg, ctx)? {
        if is_missing(&a) || is_missing(&b) {
            return Ok(Bson::Int32(if is_missing(&a) && is_missing(&b) {
                0
            } else if is_missing(&a) {
                -1
            } else {
                1
            }));
        }
    }
    let vals = eval_args(arg, ctx)?;
    if vals.len() != 2 || !vals.iter().all(crate::order::is_comparable) {
        return Err(Fallback::Defer);
    }
    Ok(Bson::Int32(match crate::order::cmp(&vals[0], &vals[1]) {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }))
}

/// `$binarySize`: byte length of a string (UTF-8) or binary. Null → null.
fn op_binary_size(arg: &Bson, ctx: &Ctx) -> R {
    match eval(arg, ctx)? {
        Bson::Null => Ok(Bson::Null),
        Bson::String(s) => Ok(Bson::Int32(s.len() as i32)),
        other if invalid_utf8(&other).is_some() => Ok(Bson::Int32(
            invalid_utf8(&other).map_or(0, <[u8]>::len) as i32,
        )),
        Bson::Binary(b) => Ok(Bson::Int32(b.bytes.len() as i32)),
        other => Err(wrong_type(
            51276,
            "$binarySize requires a string or BinData argument, found: {}",
            arg,
            &other,
            ctx,
        )),
    }
}

/// `$bsonSize`: the BSON-encoded byte size of a document. Null → null.
fn op_bson_size(arg: &Bson, ctx: &Ctx) -> R {
    match eval(arg, ctx)? {
        Bson::Null => Ok(Bson::Null),
        Bson::Document(d) if crate::bsondoc::carrier_bytes(&d).is_none() => {
            if crate::depth::exceeds(&d, crate::depth::MAX_BSON) {
                return Err(crate::depth::not_bson());
            }
            let mut buf = Vec::new();
            crate::bsondoc::write(&d, &mut buf).map_err(|_| Fallback::Defer)?;
            Ok(Bson::Int32(buf.len() as i32))
        }
        other => Err(wrong_type(
            31393,
            "$bsonSize requires a document input, found: {}",
            arg,
            &other,
            ctx,
        )),
    }
}

/// `$degreesToRadians` (`to_rad`) / `$radiansToDegrees`. Non-numeric / bool
/// defers (Python raises). Decimal128 defers to the pure oracle.
fn op_deg_rad(arg: &Bson, ctx: &Ctx, to_rad: bool) -> R {
    let value = eval(arg, ctx)?;
    // A NaN / +-Infinity decimal keeps its TYPE through the conversion and
    // needs no decimal math: mongod answers `Decimal128("-Infinity")` for
    // `$degreesToRadians(Decimal128("-Infinity"))`. A finite decimal defers.
    if let Some(f) = decimal_special_f64(&value) {
        return Ok(decimal_special_bson(f));
    }
    // A decimal ZERO needs no special case: the multiply below gives it the
    // right quantum for free, because the quantum TRACKS THE ARGUMENT'S.
    // `0` degrees is `0E-35` but `-0.00` degrees is `-0E-37` -- the argument's
    // own exponent of -2 carried into the product -- so the fixed `0E-35` /
    // `0E-32` table this used to consult was right only for an argument whose
    // exponent happened to be 0. Measured 8.2.11, 2026-09-07.
    //
    // A finite decimal is ONE correctly-rounded decimal128 multiply by
    // mongod's own 34-digit constant -- not a wider computation and not an
    // `f64` one. Verified against 8.2.11 (2026-09-07) at both extremes and on
    // values that separate the two associations: `1E-6176` degrees is `0E-6176`
    // and `1E-6176` radians is `5.7E-6175`, both SUBNORMAL results that only a
    // decimal multiply reaches. Routing this through `f64` answered `Infinity`
    // for every input past `1E+309` and `0E-35` for every input below `1E-324`.
    if matches!(value, Bson::Decimal128(_)) {
        const RAD_PER_DEG: &str = "0.01745329251994329576923690768488613";
        const DEG_PER_RAD: &str = "57.29577951308232087679815481410517";
        let x = crate::decimal::from_bson(&value).ok_or(Fallback::Defer)?;
        let k = crate::decimal::parse(if to_rad { RAD_PER_DEG } else { DEG_PER_RAD })
            .ok_or(Fallback::Defer)?;
        let r = crate::decimal::mul(&x, &k).ok_or(Fallback::Defer)?;
        return crate::decimal::to_bson(&r).ok_or(Fallback::Defer);
    }
    let x = match value {
        Bson::Null => return Ok(Bson::Null),
        Bson::Int32(n) => n as f64,
        Bson::Int64(n) => n as f64,
        Bson::Double(d) => d,
        _ => return Err(Fallback::Defer),
    };
    // `x * (pi/180)`, not `x * pi / 180`: mongod multiplies by a single
    // precomputed constant, and the two associations differ in the last bit
    // (1.5 degrees -> 0.026179938779914945, not ...94). Probed 8.2.11.
    const RADIANS_PER_DEGREE: f64 = std::f64::consts::PI / 180.0;
    const DEGREES_PER_RADIAN: f64 = 180.0 / std::f64::consts::PI;
    Ok(Bson::Double(if to_rad {
        x * RADIANS_PER_DEGREE
    } else {
        x * DEGREES_PER_RADIAN
    }))
}

#[derive(Clone, Copy)]
enum Trig {
    Sin,
    Cos,
    Tan,
    Asin,
    Acos,
    Atan,
    Sinh,
    Cosh,
    Tanh,
    Asinh,
    Acosh,
    Atanh,
}

impl Trig {
    /// The operator name mongod puts in its domain-error message.
    fn name(self) -> &'static str {
        match self {
            Trig::Sin => "$sin",
            Trig::Cos => "$cos",
            Trig::Tan => "$tan",
            Trig::Asin => "$asin",
            Trig::Acos => "$acos",
            Trig::Atan => "$atan",
            Trig::Sinh => "$sinh",
            Trig::Cosh => "$cosh",
            Trig::Tanh => "$tanh",
            Trig::Asinh => "$asinh",
            Trig::Acosh => "$acosh",
            Trig::Atanh => "$atanh",
        }
    }
}

/// Unary trig. int/long/double -> Double; null -> null; bool / Decimal128 /
/// non-numeric -> Python (which raises `Location28765`). Domain / finiteness
/// violations also defer (Python raises `Location50989`). Mirrors the
/// `_make_trig` factory in `expressions.py`.
/// How mongod renders the operand in a `$sin`-family domain error.
///
/// Per TYPE, not one form: a `Decimal128` prints its OWN representation, so
/// `Decimal128("2.50")` stays `2.50` and `Decimal128("2.500000000")` keeps
/// every zero, while an int / long / double goes through C's `%g`
/// (`1099511627776` prints as `1.09951e+12`). Probed 8.2.11 (2026-09-03).
/// pi/2 at decimal128 precision -- `$atan` of an infinity is exactly this, and
/// mongod answers all 34 digits.
const HALF_PI_TEXT: &str = "1.570796326794896619231321691639751";

/// A `Decimal128` BSON value from its decimal text.
fn decimal_from_text(text: &str) -> R {
    Ok(Bson::Decimal128(text.parse().map_err(|_| Fallback::Defer)?))
}

fn trig_operand_repr(value: &Bson, x: f64) -> String {
    match value {
        Bson::Decimal128(d) => d.to_string(),
        _ => format_double_g(x),
    }
}

fn op_trig(arg: &Bson, ctx: &Ctx, kind: Trig) -> R {
    use Trig::*;
    let value = eval(arg, ctx)?;
    // `$asinh` of a DECIMAL is computed in decimal, and must not reach the
    // `f64` classification below -- that SATURATES, so a finite
    // `Decimal128("1E+6144")` reads as an infinity and would be answered with
    // the operator's limit instead of `14147.77595853597662791595672970219`.
    // The other operators here still take the f64 route and still defer on a
    // finite decimal; only this one has a series behind it.
    // The DECIMAL series operators. These must not reach the `f64`
    // classification below -- it SATURATES, so a finite `Decimal128("1E+6144")`
    // reads as an infinity and would be answered with the operator's limit
    // instead of its value.
    //
    // Every one of these used to defer, which on the standalone server is an
    // ERROR: a client got "a construct the Rust server does not support" where
    // mongod returns a number, the least faithful outcome available. The
    // `sin` / `cos` / `tan` reduce modulo 2*pi against an embedded constant
    // that runs out past about 1e1100; beyond that the series returns `None`
    // and this still defers, which is a bounded gap rather than a wrong answer.
    if matches!(value, Bson::Decimal128(_)) {
        let series: Option<fn(&crate::decimal::Dec) -> Option<crate::decimal::Dec>> = match kind {
            Asinh => Some(crate::decimal::asinh),
            Sinh => Some(crate::decimal::sinh),
            Cosh => Some(crate::decimal::cosh),
            Tanh => Some(crate::decimal::tanh),
            Acosh => Some(crate::decimal::acosh),
            Atanh => Some(crate::decimal::atanh),
            Atan => Some(crate::decimal::atan),
            Asin => Some(crate::decimal::asin),
            Acos => Some(crate::decimal::acos),
            Sin => Some(crate::decimal::sin),
            Cos => Some(crate::decimal::cos),
            Tan => Some(crate::decimal::tan),
        };
        if let Some(f) = series {
            let d = crate::decimal::parse(&value.to_string()).ok_or(Fallback::Defer)?;
            // `None` from the series is an OUT-OF-DOMAIN operand, which mongod
            // reports as 50989 -- the same error the f64 range test below
            // produces. Falling through lets that one message serve both.
            if let Some(r) = f(&d) {
                return crate::decimal::to_bson(&r).ok_or(Fallback::Defer);
            }
        }
    }
    let x = match &value {
        Bson::Null => return Ok(Bson::Null),
        Bson::Int32(n) => *n as f64,
        Bson::Int64(n) => *n as f64,
        Bson::Double(d) => *d,
        // A decimal is carried as its f64 value for the DOMAIN test only. Out
        // of range it produces mongod's error below; in range mongod answers a
        // Decimal128 computed at 34 digits, which this engine does not do, so
        // that still defers. Getting the error right does not require the
        // arithmetic.
        Bson::Decimal128(_) => match decimal_as_f64(&value) {
            Some(d) => d,
            None => return Err(Fallback::Defer),
        },
        _ => return Err(Fallback::Defer), // bool / non-numeric -> the 28765 guard
    };
    // NaN is NOT a domain error -- `{$tan: NaN}` answers NaN on mongod, for all
    // three of sin / cos / tan. Only the infinities are refused, which is why
    // this cannot be `!x.is_finite()` (probed 8.2.11, 2026-09-03; that spelling
    // rejected NaN, where mongod passes it straight through).
    // NaN answers NaN for EVERY trig operator, in both numeric types -- never a
    // domain error, even for the range-limited ones where `!(-1..=1)` is
    // trivially true of it. Probed 8.2.11 (2026-09-03) across nine operators.
    let range = if x.is_nan() {
        None
    } else {
        match kind {
            Sin | Cos | Tan if x.is_infinite() => Some("(-inf,inf)"),
            Asin | Acos | Atanh if !(-1.0..=1.0).contains(&x) => Some("[-1,1]"),
            Acosh if x < 1.0 => Some("[1,inf]"),
            _ => None, // atan / sinh / cosh / tanh / asinh accept finite + inf
        }
    };
    if let Some(range) = range {
        return Err(Fallback::mongo(
            50989,
            format!(
                "cannot apply {} to {}, value must be in {range}",
                kind.name(),
                trig_operand_repr(&value, x)
            ),
        ));
    }
    // A NON-FINITE decimal takes the operator's limit, which is a table rather
    // than a series -- so it can be answered exactly even though this engine
    // has no decimal transcendentals. NaN answers NaN everywhere; the
    // infinities that are out of domain never reach here, the check above
    // having rejected them. Probed 8.2.11 (2026-09-03).
    if matches!(value, Bson::Decimal128(_)) {
        if x.is_nan() {
            return decimal_from_text("NaN");
        }
        if x.is_infinite() {
            let positive = x > 0.0;
            let limit = match kind {
                Atan if positive => Some(HALF_PI_TEXT),
                Atan => Some("-1.570796326794896619231321691639751"),
                Sinh | Asinh if positive => Some("Infinity"),
                Sinh | Asinh => Some("-Infinity"),
                Cosh | Acosh => Some("Infinity"),
                Tanh if positive => Some("1"),
                Tanh => Some("-1"),
                _ => None,
            };
            if let Some(text) = limit {
                return decimal_from_text(text);
            }
        }
        // A decimal ZERO answers a CONSTANT -- no 34-digit arithmetic needed,
        // which is what separates it from every other finite decimal here. The
        // per-operator QUANTUM is load-bearing and unguessable (`$tan` gives
        // `0E-40`, `$asinh` gives `0E-6176`, `$cos` gives 1 to 34 places), and
        // so is the sign rule: the ODD functions carry `-0` through, the EVEN
        // ones drop it. Every cell measured against 8.2.11, 2026-09-07.
        if x == 0.0 {
            let negative = decimal_is_negative_zero(&value);
            let text = match (kind, negative) {
                (Sin, false) | (Atan, false) | (Tanh, false) => "0",
                (Sin, true) | (Atan, true) | (Tanh, true) => "-0",
                (Tan, false) | (Asin, false) | (Sinh, false) => "0E-40",
                (Tan, true) | (Asin, true) | (Sinh, true) => "-0E-40",
                (Asinh, false) | (Atanh, false) => "0E-6176",
                (Asinh, true) | (Atanh, true) => "-0E-6176",
                // Even functions: the sign of the zero does not survive.
                (Cos, _) | (Cosh, _) => "1.000000000000000000000000000000000",
                (Acos, _) => HALF_PI_TEXT,
                // `$acosh` of zero is a domain error, handled by the range
                // check above; it never reaches here.
                (Acosh, _) => return Err(Fallback::Defer),
            };
            return decimal_from_text(text);
        }
        return Err(Fallback::Defer);
    }
    if matches!(kind, Atanh) {
        // atanh(±1) = ±inf (Python special-cases to dodge a math domain error).
        if x.abs() == 1.0 {
            return Ok(Bson::Double(if x > 0.0 {
                f64::INFINITY
            } else {
                f64::NEG_INFINITY
            }));
        }
        // libm (and CPython `math.atanh` / mongod) compute atanh with exact odd
        // symmetry; Rust's `f64::atanh` is off by 1 ULP for some negative inputs,
        // so force the symmetry to keep the three servers bit-for-bit.
        return Ok(Bson::Double(if x < 0.0 {
            -((-x).atanh())
        } else {
            x.atanh()
        }));
    }
    Ok(Bson::Double(match kind {
        Sin => x.sin(),
        Cos => x.cos(),
        Tan => x.tan(),
        Asin => x.asin(),
        Acos => x.acos(),
        Atan => x.atan(),
        Sinh => x.sinh(),
        Cosh => x.cosh(),
        Tanh => x.tanh(),
        Asinh => x.asinh(),
        Acosh => x.acosh(),
        Atanh => unreachable!("handled above"),
    }))
}

/// `$atan2`: [y, x] -> atan2(y, x). Null if either arg is null; bool /
/// Decimal128 / non-numeric defers (Python raises `Location51044`).
fn op_atan2(arg: &Bson, ctx: &Ctx) -> R {
    let vals = eval_args(arg, ctx)?;
    if vals.len() != 2 {
        return Err(Fallback::Defer);
    }
    if is_null(&vals[0]) || is_null(&vals[1]) {
        return Ok(Bson::Null);
    }
    let extract = |b: &Bson| match b {
        Bson::Int32(n) => Some(*n as f64),
        Bson::Int64(n) => Some(*n as f64),
        Bson::Double(d) => Some(*d),
        _ => None,
    };
    // A non-numeric operand is named, with a DIFFERENT code per position
    // (51044 first, 51045 second).
    if let Some(fault) = arith_type_error("$atan2", &vals[0], &vals[1]) {
        return Err(fault);
    }
    if matches!(vals[0], Bson::Decimal128(_)) || matches!(vals[1], Bson::Decimal128(_)) {
        // One decimal operand is enough: mongod answers a Decimal128 whichever
        // side it is on.
        let (Some(y), Some(x)) = (
            crate::decimal::from_bson(&vals[0]),
            crate::decimal::from_bson(&vals[1]),
        ) else {
            return Err(Fallback::Defer);
        };
        return crate::decimal::atan2(&y, &x)
            .as_ref()
            .and_then(crate::decimal::to_bson)
            .ok_or(Fallback::Defer);
    }
    let (Some(y), Some(x)) = (extract(&vals[0]), extract(&vals[1])) else {
        return Err(Fallback::Defer);
    };
    Ok(Bson::Double(y.atan2(x)))
}

/// Evaluate an optional sub-expression; a missing key behaves like Python's
/// `_eval(None)` (yields null).
fn eval_opt(expr: Option<&Bson>, ctx: &Ctx) -> R {
    match expr {
        Some(e) => eval(e, ctx),
        None => Ok(Bson::Null),
    }
}

// --- date component extractors (UTC) ------------------------------------

#[derive(Clone, Copy)]
enum DatePart {
    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
    Millisecond,
    DayOfWeek,
    DayOfYear,
    Week,
    IsoWeek,
    IsoDayOfWeek,
    IsoWeekYear,
}

/// Civil (year, month, day) from a count of days since 1970-01-01 (Howard
/// Hinnant's algorithm), valid for the full BSON date range.
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    (y + i64::from(m <= 2), m, d)
}

/// Resolve a date-extractor operand (`$year`/`$hour`/…) to epoch millis **already
/// shifted into the requested timezone** (so a component read off it is local
/// wall-clock). `Ok(None)` for a null / missing operand (→ `Bson::Null`); a
/// present non-date operand (a string, a number, …) returns `Err(Fallback::Defer)` so the
/// Python oracle raises mongod's `Location16006` ("can't convert … to Date").
///
/// mongod accepts a bare date expression *or* a `{date, timezone}` object; the
/// object form is a document with a `date` key that isn't itself an operator
/// (`{$op: …}`). A `timezone` shifts the wall clock: fixed-offset (`±HH:MM` / `UTC`
/// / `GMT`) is constant, a *named* zone resolves its offset at the instant from
/// mongod's own zone data (`crate::tzdb`).
/// The instant a date-operator OPERAND names, in epoch milliseconds.
///
/// mongod accepts every BSON type that CARRIES a timestamp -- Date, ObjectId
/// (its 4-byte generation time) and Timestamp (its seconds field). An array
/// VALUE is not one: `{$year: "$a"}` with `a: [date]` is 16006 (RM-533; the
/// one-element array mongod unwraps is the literal operand, which
/// `date_operand_millis` unwraps). Probed 8.2.11 (2026-09-02):
/// `{$year: ObjectId("64b7f9a2…")}` answers 2023, where this used to defer and
/// so ERRORED on the standalone server for input mongod answers. The Python
/// engine took the same fix.
fn timestamp_bearing_millis(v: &Bson) -> Option<i64> {
    match v {
        Bson::DateTime(dt) => Some(dt.timestamp_millis()),
        // The ObjectId's first four bytes are the generation time in SECONDS.
        Bson::ObjectId(oid) => {
            let b = oid.bytes();
            let secs = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as i64;
            Some(secs * 1000)
        }
        Bson::Timestamp(ts) => Some(i64::from(ts.time) * 1000),
        _ => None,
    }
}

fn date_operand_millis(arg: &Bson, ctx: &Ctx) -> Result<Option<i64>, Fallback> {
    // mongod's `DateExpressionAcceptingTimeZone::parse` takes an operand
    // written as an array of one as that one element, parsed as an operand:
    // `{$year: ["$t"]}` is `{$year: "$t"}`, and `[{date: "$t"}]` is an OBJECT
    // expression (16006 "... object to Date"), never the options form. Any
    // other length was refused at parse (40536). Measured 8.2.11 (RM-533).
    if let Bson::Array(a) = arg {
        if let [only] = a.as_slice() {
            return date_value_millis(only, ctx);
        }
    }
    if let Bson::Document(d) = arg {
        let is_operator = d.len() == 1 && d.keys().next().is_some_and(|k| k.starts_with('$'));
        if let (Some(date_expr), false) = (d.get("date"), is_operator) {
            precheck_constant_timezone(d, ctx, None)?;
            let value = eval(date_expr, ctx)?;
            if matches!(value, Bson::Null) {
                return Ok(None); // null / missing -> null
            }
            // Non-date, and not a type carrying a timestamp -> Location16006.
            let Some(millis) = timestamp_bearing_millis(&value) else {
                return Err(date_convert_error(date_expr, &value, ctx));
            };
            let tz = eval_timezone(d.get("timezone"), ctx, None)?;
            if matches!(tz, TzArg::Null) {
                return Ok(None); // a null zone -> null
            }
            let offset_ms = timezone_offset_ms(tz.as_spec(), millis)?;
            return Ok(Some(millis + offset_ms));
        }
    }
    date_value_millis(arg, ctx)
}

/// A date operand that is an expression, not the `{date, timezone}` form.
fn date_value_millis(arg: &Bson, ctx: &Ctx) -> Result<Option<i64>, Fallback> {
    let value = eval(arg, ctx)?;
    if matches!(value, Bson::Null) {
        return Ok(None); // null / missing -> null
    }
    match timestamp_bearing_millis(&value) {
        Some(millis) => Ok(Some(millis)),
        None => Err(date_convert_error(arg, &value, ctx)),
    }
}

/// mongod's `Location16006` for a date operand that carries no timestamp.
///
/// Was `Fallback::Defer`, so on the standalone Rust server every one of the 13
/// date extractors reported that the OPERATOR was unsupported -- 169 shapes in
/// the expression sweep, for what is a bad argument to an operator the server
/// implements. mongod names the BSON type it could not convert; probed 8.2.11
/// (2026-09-02). No `missing` case: an absent path yields null, which returns
/// null and never reaches here.
fn date_convert_error(arg: &Bson, value: &Bson, ctx: &Ctx) -> Fallback {
    wrong_type(
        16006,
        "can't convert from BSON type {} to Date",
        arg,
        value,
        ctx,
    )
}

fn date_part(arg: &Bson, ctx: &Ctx, part: DatePart) -> R {
    let Some(millis) = date_operand_millis(arg, ctx)? else {
        return Ok(Bson::Null); // null / missing operand -> null
    };
    let days = millis.div_euclid(86_400_000);
    let ms_of_day = millis.rem_euclid(86_400_000);
    let value = match part {
        DatePart::Hour => ms_of_day / 3_600_000,
        DatePart::Minute => (ms_of_day / 60_000) % 60,
        DatePart::Second => (ms_of_day / 1000) % 60,
        DatePart::Millisecond => ms_of_day % 1000,
        // mongod $dayOfWeek: Sunday=1 .. Saturday=7 (1970-01-01 was Thursday=5).
        DatePart::DayOfWeek => (days + 4).rem_euclid(7) + 1,
        // ISO weekday: Monday=1 .. Sunday=7 (1970-01-01 was Thursday=4).
        DatePart::IsoDayOfWeek => (days + 3).rem_euclid(7) + 1,
        DatePart::IsoWeek | DatePart::IsoWeekYear => {
            let (y, m, d) = civil_from_days(days);
            let (iso_year, iso_week) = iso_year_week(y, m, d).ok_or(Fallback::Defer)?;
            match part {
                DatePart::IsoWeek => iso_week,
                DatePart::IsoWeekYear => iso_year,
                _ => unreachable!(),
            }
        }
        DatePart::DayOfYear => {
            let (y, m, d) = civil_from_days(days);
            days_from_civil(y, m, d) - days_from_civil(y, 1, 1) + 1
        }
        // US week (mongod $week): weeks start Sunday, 0-53; week 0 is the days
        // before the year's first Sunday. Mirrors strftime `%U`.
        DatePart::Week => {
            let (y, _m, _d) = civil_from_days(days);
            let jan1 = days_from_civil(y, 1, 1);
            let yday0 = days - jan1; // 0-based day of year
                                     // Weekday of Jan 1 with Sunday=0 .. Saturday=6.
            let jan1_wday_sun0 = (jan1 + 4).rem_euclid(7);
            let days_to_first_sunday = (7 - jan1_wday_sun0).rem_euclid(7);
            if yday0 < days_to_first_sunday {
                0
            } else {
                (yday0 - days_to_first_sunday) / 7 + 1
            }
        }
        _ => {
            let (y, m, d) = civil_from_days(days);
            match part {
                DatePart::Year => y,
                DatePart::Month => m,
                DatePart::Day => d,
                _ => unreachable!(),
            }
        }
    };
    Ok(Bson::Int32(value as i32))
}

/// ISO-8601 (year, week) for a civil date, via `chrono`. `None` (→ defer to
/// Python) when the date falls outside chrono's `NaiveDate` range.
fn iso_year_week(y: i64, m: i64, d: i64) -> Option<(i64, i64)> {
    use chrono::{Datelike, NaiveDate};
    let date = NaiveDate::from_ymd_opt(i32::try_from(y).ok()?, m as u32, d as u32)?;
    let iso = date.iso_week();
    Some((iso.year() as i64, iso.week() as i64))
}

// --- date arithmetic ($dateAdd / $dateSubtract / $dateDiff / $dateTrunc) -

/// Inverse of `civil_from_days` (Howard Hinnant): days since 1970-01-01 for a
/// proleptic-Gregorian (year, month, day).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(y) => 29,
        _ => 28,
    }
}

/// Why a date string did not convert.
enum FreeFormError {
    /// mongod's `ConversionFailure` (241) with this message: a parse error,
    /// an incomplete string, or a zone in the string alongside a `timezone`.
    /// `onError` catches these.
    Conversion(String),
    /// Anything else -- an unknown `timezone`, a non-string one.
    Other(Fallback),
}

/// A `timezone` argument as mongod's `TimeZoneDatabase::getTimeZone`
/// classifies it: `"UTC"` and a zero offset are the UTC zone (`isUtcZone`);
/// any other name in the zone database -- `GMT` and `Etc/UTC` included -- is
/// a zone ID; then `±HH`, `±HHMM`, `±HH:MM` are fixed offsets.
enum MongoTz {
    Utc,
    Offset(i64),
    Named(&'static crate::tzdb::Zone),
}

fn mongo_tz(spec: Option<&Bson>) -> Result<MongoTz, FreeFormError> {
    let name = match spec {
        None | Some(Bson::Null) => return Ok(MongoTz::Utc),
        Some(Bson::String(s)) => s.as_str(),
        Some(_) => return Err(FreeFormError::Other(Fallback::Defer)),
    };
    if name == "UTC" {
        return Ok(MongoTz::Utc);
    }
    if let Some(zone) = crate::tzdb::zone(name) {
        return Ok(MongoTz::Named(zone));
    }
    let b = name.as_bytes();
    let sign = match b.first() {
        Some(b'+') => 1,
        Some(b'-') => -1,
        _ => return Err(FreeFormError::Other(tz_error(name, None))),
    };
    let digits = |r: std::ops::Range<usize>| {
        name.get(r)
            .filter(|d| d.bytes().all(|c| c.is_ascii_digit()))
            .and_then(|d| d.parse::<i64>().ok())
    };
    let secs = match b.len() {
        3 => digits(1..3).map(|h| h * 3600),
        5 => digits(1..3)
            .zip(digits(3..5))
            .map(|(h, m)| h * 3600 + m * 60),
        6 if b[3] == b':' => digits(1..3)
            .zip(digits(4..6))
            .map(|(h, m)| h * 3600 + m * 60),
        _ => None,
    };
    match secs {
        Some(0) => Ok(MongoTz::Utc),
        Some(s) => Ok(MongoTz::Offset(sign * s)),
        None => Err(FreeFormError::Other(tz_error(name, None))),
    }
}

/// mongod's `TimeZoneDatabase::fromString` without a format, then
/// `TimeZone::adjustTimeZone`: timelib's free-form parser (`crate::timelib`),
/// the `timezone` argument's rules, and the resolved instant in milliseconds.
fn free_form_date(text: &[u8], tz_spec: Option<&Bson>) -> Result<i64, FreeFormError> {
    // The zone is resolved first, as mongod evaluates `timezone` before it
    // parses: an unknown zone wins over a bad string.
    let tz = mongo_tz(tz_spec)?;
    resolve_date_string(text, None, tz)
}

/// `TimeZoneDatabase::fromString(text, tz, format)` then
/// `TimeZone::adjustTimeZone`: timelib's free-form parser, or its
/// parse-from-format with mongod's specifier map, then the `timezone`
/// argument's rules, as milliseconds. The format is already validated.
fn resolve_date_string(
    text: &[u8],
    format: Option<&str>,
    tz: MongoTz,
) -> Result<i64, FreeFormError> {
    use crate::timelib;
    let mut t = match format {
        None => timelib::mongo_parse_bytes(text),
        Some(f) => timelib::mongo_parse_format(text, f),
    }
    .map_err(|e| match e {
        timelib::Refusal::Message(m) => FreeFormError::Conversion(m),
        timelib::Refusal::TooLong(n) => FreeFormError::Other(Fallback::mongo(
            13548,
            format!("BufBuilder attempted to grow() to {n} bytes, past the 125MB limit."),
        )),
    })?;
    if !matches!(tz, MongoTz::Utc) {
        let refuse = |m: String| Err(FreeFormError::Conversion(m));
        match t.zone_type {
            0 => {}
            timelib::ZONETYPE_OFFSET => {
                return refuse("you cannot pass in a date/time string with GMT offset together with a timezone argument".into())
            }
            timelib::ZONETYPE_ABBR => {
                return refuse(format!(
                    "you cannot pass in a date/time string with time zone information ('{}') together with a timezone argument",
                    t.tz_abbr
                ))
            }
            _ => {
                return refuse("you cannot pass in a date/time string with time zone information and a timezone argument at the same time".into())
            }
        }
    }
    match tz {
        MongoTz::Utc => timelib::update_ts(&mut t),
        MongoTz::Offset(secs) => {
            // timelib_set_timezone_from_offset
            t.zone_type = timelib::ZONETYPE_OFFSET;
            t.z = secs;
            t.dst = 0;
            timelib::update_ts(&mut t);
        }
        MongoTz::Named(zone) => {
            // timelib_set_timezone reads the zone at `t->sse`, still 0 here
            // because update_ts has not run: the DST flag is the zone's at the
            // epoch. Then update_ts resolves the wall clock, and the zone-ID
            // branch of do_adjust_timezone maps it to an instant.
            let dst_at_epoch = zone_offset_info(zone, 0).2;
            t.zone_type = 0;
            timelib::update_ts(&mut t);
            t.sse += timelib_zone_adjustment(zone, t.sse, dst_at_epoch);
        }
    }
    timelib::millis(&t).map_err(|()| {
        FreeFormError::Other(Fallback::mongo(
            159,
            "Overflow casting from a lower-precision duration to a higher-precision duration",
        ))
    })
}

/// `timelib_get_time_zone_offset_info` over mongod's zone data: the UTC
/// offset in effect at `ts` (seconds), the instant that offset took effect
/// (`i64::MIN` before the first transition), and whether it is daylight
/// time. Where timelib finds no type its callers keep their zeroed
/// defaults, which is what `None` maps to here.
fn zone_offset_info(zone: &crate::tzdb::Zone, ts: i64) -> (i64, i64, bool) {
    match zone.offset_info(ts) {
        Some((t, since)) => (t.offset, since, t.is_dst),
        None => (0, 0, false),
    }
}

/// The zone-ID branch of timelib's `do_adjust_timezone`: the seconds to add
/// to a wall clock read as UTC (`sse`) to reach the instant it names. In a DST
/// gap or overlap this picks what mongod picks -- measured, a London `02:30`
/// on the spring-forward day is 01:30Z and `01:30` on the fall-back day is
/// 01:30Z -- which a plain "earliest local match" does not.
fn timelib_zone_adjustment(zone: &crate::tzdb::Zone, sse: i64, dst: bool) -> i64 {
    let (current_offset, _, current_is_dst) = zone_offset_info(zone, sse);
    let (after_offset, after_transition_time, _) = zone_offset_info(zone, sse - current_offset);
    let mut actual_offset = after_offset;
    let mut actual_transition_time = after_transition_time;
    // `tz->have_zone` is always set by timelib_set_timezone.
    if current_offset == after_offset {
        if current_offset >= 0 && dst && !current_is_dst {
            let (earlier_offset, earlier_transition_time, _) =
                zone_offset_info(zone, sse - current_offset - 7200);
            if earlier_offset != after_offset && sse - earlier_offset < after_transition_time {
                actual_offset = earlier_offset;
                actual_transition_time = earlier_transition_time;
            }
        } else if current_offset <= 0 && current_is_dst && !dst {
            let (later_offset, later_transition_time, _) =
                zone_offset_info(zone, sse - current_offset + 7200);
            if later_offset != after_offset && sse - later_offset >= later_transition_time {
                actual_offset = later_offset;
                actual_transition_time = later_transition_time;
            }
        }
    }
    let in_transition = actual_transition_time != i64::MIN
        && (sse - actual_offset) >= actual_transition_time + (current_offset - actual_offset)
        && (sse - actual_offset) < actual_transition_time;
    if current_offset != actual_offset && !in_transition {
        -actual_offset
    } else {
        -current_offset
    }
}

fn op_date_from_string(arg: &Bson, ctx: &Ctx) -> R {
    // ExpressionDateFromString::evaluate, in mongod's order.
    let spec = arg.as_document().ok_or(Fallback::Defer)?;
    precheck_constant_timezone(spec, ctx, None)?;
    let date_string = match spec.get("dateString") {
        Some(e) => eval(e, ctx)?,
        None => Bson::Null,
    };
    // The format is validated eagerly, before a nullish dateString wins.
    let format = match spec.get("format") {
        None => None,
        Some(e) => Some(eval(e, ctx)?),
    };
    if let Some(f) = &format {
        match f {
            Bson::Null | Bson::Undefined => {}
            Bson::String(f) => {
                crate::timelib::validate_format(f).map_err(|(c, m)| Fallback::mongo(c, m))?
            }
            other => {
                return Err(Fallback::mongo(
                    40684,
                    format!(
                    "$dateFromString requires that 'format' be a string, found: {} with value {}",
                    type_name(other),
                    crate::aggregate::render_value_compact(other)
                ),
                ))
            }
        }
    }
    // The zone is resolved next: an unknown one is an error even for a
    // nullish dateString, and onError does not catch it.
    let tz = match eval_timezone(spec.get("timezone"), ctx, None)? {
        TzArg::Absent => Some(MongoTz::Utc),
        TzArg::Null => None,
        TzArg::Zone(t) => Some(mongo_tz(Some(&t)).map_err(|e| match e {
            FreeFormError::Other(f) => f,
            FreeFormError::Conversion(m) => Fallback::mongo(241, m),
        })?),
    };
    if matches!(date_string, Bson::Null | Bson::Undefined) {
        return match spec.get("onNull") {
            Some(e) => eval(e, ctx),
            None => Ok(Bson::Null),
        };
    }
    // Everything from here is a ConversionFailure that onError catches.
    let converted = (|| -> Result<Option<i64>, FreeFormError> {
        // A string that is not UTF-8 is parsed as its bytes, as timelib
        // parses them (RM-222).
        let Some(text) = str_bytes(&date_string) else {
            return Err(FreeFormError::Conversion(format!(
                "$dateFromString requires that 'dateString' be a string, found: {} with value {}",
                type_name(&date_string),
                crate::aggregate::render_value_compact(&date_string)
            )));
        };
        let Some(tz) = tz else { return Ok(None) };
        let fmt = match &format {
            None => None,
            Some(Bson::String(f)) => Some(f.as_str()),
            Some(_) => return Ok(None),
        };
        resolve_date_string(text, fmt, tz).map(Some)
    })();
    match converted {
        // Any i64 of milliseconds is a date to mongod; no year-1..9999 bound.
        Ok(Some(ms)) => Ok(Bson::DateTime(bson::DateTime::from_millis(ms))),
        Ok(None) => Ok(Bson::Null),
        Err(FreeFormError::Conversion(msg)) => match spec.get("onError") {
            Some(e) => eval(e, ctx),
            None => Err(Fallback::mongo(241, msg)),
        },
        Err(FreeFormError::Other(f)) => Err(f),
    }
}

/// `$dateToString` — bounded port of `expressions._op_date_to_string`. Formats a
/// date (UTC) per a strftime-style `format`, defaulting to
/// `"%Y-%m-%dT%H:%M:%S.%LZ"`. A non-datetime `date` (incl. null) → null.
///
/// A `timezone` shifts the wall clock before rendering (naive input is treated as
/// UTC): a fixed offset (`±HHMM` / `±HH:MM` / `UTC` / `GMT`) is constant, and a
/// *named* IANA zone (`America/New_York`, …) resolves its DST-correct offset at the
/// rendered instant from mongod's own zone data (`crate::tzdb`).
///
/// Renders the unambiguous directives — `%Y` (4-digit year), `%m`/`%d`/`%H`/`%M`/
/// `%S` (2-digit), `%L` (3-digit millis), `%j` (3-digit day-of-year), `%w`
/// (mongod Sunday=1..7), `%u` (ISO Monday=1..7), `%%` — and defers (`Fallback`)
/// on an unknown/malformed `timezone`, any other directive (`%z`/`%Z`/`%G`/`%V`/
/// `%U`/locale names — Python `strftime` handles those), a non-4-digit year (glibc
/// `%Y` padding differs), or a non-string `format`.
fn op_date_to_string(arg: &Bson, ctx: &Ctx) -> R {
    let spec = arg.as_document().ok_or(Fallback::Defer)?;
    precheck_constant_timezone(spec, ctx, None)?;
    // `format` is read before the date (measured 8.2.11, 2026-10-22): a null
    // one answers null even beside a date that is not one, one that is not a
    // string is 18533 even beside a null date, and a string's directives are
    // checked first too. The wrapper is the expression's own: "Failed to
    // optimize" when everything is constant.
    let format = spec.get("format").map(|e| eval(e, ctx)).transpose()?;
    match &format {
        Some(Bson::String(f)) => {
            render_date_at(0, f, 0)?;
        }
        Some(v) if is_null(v) => return Ok(Bson::Null),
        Some(other) => {
            return Err(Fallback::mongo(
                18533,
                format!(
                    "$dateToString requires that 'format' be a string, found: {} with value {}",
                    type_name(other),
                    crate::aggregate::render_value_compact(other)
                ),
            ))
        }
        None => {}
    }
    let date_expr = spec.get("date").ok_or(Fallback::Defer)?;
    let date = eval(date_expr, ctx)?;
    // A null or missing date is `onNull`'s answer, a missing `onNull` field
    // included (RM-247).
    if is_null(&date) {
        // A missing `onNull` value leaves the field missing.
        return match spec.get("onNull") {
            Some(on) => eval_field_value(on, ctx),
            None => Ok(Bson::Null),
        };
    }
    // Any type that carries an instant: a Timestamp's seconds and an
    // ObjectId's generation time render too (measured 8.2.11, 2026-10-20).
    let Some(millis) = timestamp_bearing_millis(&date) else {
        return Err(date_convert_error(date_expr, &date, ctx));
    };
    // A `timezone` shifts the wall clock before rendering (naive input is UTC,
    // matching BSON Date semantics); see `timezone_offset_ms` for the fixed-offset
    // vs named-zone resolution.
    let tz = eval_timezone(spec.get("timezone"), ctx, None)?;
    if matches!(tz, TzArg::Null) {
        return Ok(Bson::Null);
    }
    let tz_offset = timezone_offset_ms(tz.as_spec(), millis)?;
    let fmt = match &format {
        // The default format ends in `Z` only for UTC itself -- no zone,
        // `UTC` or a zero offset. `GMT` and every named zone print without
        // it, whatever their offset (probed 8.2.11, 2026-10-16).
        None if matches!(mongo_tz(tz.as_spec()), Ok(MongoTz::Utc)) => "%Y-%m-%dT%H:%M:%S.%LZ",
        None => "%Y-%m-%dT%H:%M:%S.%L",
        Some(Bson::String(s)) => s.as_str(),
        // A null or non-string format returned above.
        Some(_) => return Ok(Bson::Null),
    };
    Ok(Bson::String(render_date_at(
        millis + tz_offset,
        fmt,
        tz_offset,
    )?))
}

/// The month names `%b` / `%B` render. Hard-coded English -- mongod does not
/// consult a locale.
const MONTH_ABBR: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const MONTH_FULL: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// The ISO-8601 week-based year and week number for a civil date. ISO weeks
/// start on Monday and week 1 is the one holding the first Thursday, so the
/// first days of January can belong to the PREVIOUS ISO year (2021-01-03 is
/// 2020-W53) and the last days of December to the next.
fn iso_week(days: i64) -> (i64, i64) {
    // Thursday of this week decides which year the week belongs to.
    let weekday = (days + 3).rem_euclid(7); // Mon=0 .. Sun=6
    let thursday = days - weekday + 3;
    let (year, _, _) = civil_from_days(thursday);
    let jan1 = days_from_civil(year, 1, 1);
    ((year), (thursday - jan1) / 7 + 1)
}

/// `%U`: the week number with weeks starting on SUNDAY, week 1 beginning at the
/// first Sunday of the year (days before it are week 00).
///
/// This is glibc's `(tm_yday + 7 - tm_wday) / 7`, which is what mongod inherits.
/// An earlier version keyed off January 1st's weekday instead and was right for
/// fifteen of sixteen probed dates -- 2012-12-31 (a Monday in a leap year that
/// began on a Sunday) came out 52 where mongod says 53. Off-by-one week, once
/// per several years, on dates nobody tests.
fn sunday_week(days: i64, year: i64) -> i64 {
    let day_of_year = days - days_from_civil(year, 1, 1); // 0-based
    let weekday_sun0 = (days + 4).rem_euclid(7); // Sun=0 .. Sat=6
    (day_of_year + 7 - weekday_sun0) / 7
}

fn render_date(millis: i64, fmt: &str) -> Result<String, Fallback> {
    render_date_at(millis, fmt, 0)
}

/// The error `$dateToString` gives for `fmt` before rendering any date
/// (`TimeZone::validateToStringFormat`).
pub(crate) fn to_string_format_error(fmt: &str) -> Option<Fallback> {
    render_date_at(0, fmt, 0).err()
}

/// `$dateToString`'s format language, which is NOT `strftime`. mongod accepts
/// exactly `%b %d %j %m %u %w %z %B %G %H %L %M %S %U %V %Y %%` and refuses
/// every other directive with Location18536 (probed 8.2.11, 2026-09-01 by
/// walking the whole alphabet). `offset_ms` is the resolved timezone offset,
/// which `%z` renders as `+HHMM` and `%Z` as the offset in MINUTES -- a bare
/// integer, not the zone abbreviation the name suggests.
fn render_date_at(millis: i64, fmt: &str, offset_ms: i64) -> Result<String, Fallback> {
    let days = millis.div_euclid(86_400_000);
    let ms_of_day = millis.rem_euclid(86_400_000);
    let (y, m, d) = civil_from_days(days);
    // A YEAR component mongod renders must lie in 0-9999 (18537): `%Y`, and
    // the ISO week-year `%G`, which for 0000-01-01 is -1. The other directives
    // render any date (measured 8.2.11, 2026-10-22).
    let year_in_range = |year: i64| {
        if (0..=9999).contains(&year) {
            Ok(year)
        } else {
            Err(Fallback::mongo(
                18537,
                format!(
                    "Could not convert date to string: date component was outside the supported \
                     range of 0-9999: {year}"
                ),
            ))
        }
    };
    let hh = ms_of_day / 3_600_000;
    let mi = (ms_of_day / 60_000) % 60;
    let ss = (ms_of_day / 1000) % 60;
    let frac_ms = ms_of_day % 1000;
    let py_weekday = (days + 3).rem_euclid(7); // 1970-01-01 = Thursday(3); Mon=0..Sun=6
    let day_of_year = days - days_from_civil(y, 1, 1) + 1;
    let (iso_y, iso_w) = iso_week(days);
    let off_minutes = offset_ms / 60_000;
    // `%z` takes its sign from the offset in SECONDS, so a local mean time
    // under a minute west of UTC is `-0000` (Accra before 1918 is -0:00:52;
    // measured 8.2.11, 2026-10-22); `%Z` is whole minutes, truncated.
    let (sign, abs_min) = if offset_ms < 0 {
        ('-', -off_minutes)
    } else {
        ('+', off_minutes)
    };
    let mut out = String::with_capacity(fmt.len());
    let mut chars = fmt.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('Y') => out.push_str(&format!("{:04}", year_in_range(y)?)),
            Some('m') => out.push_str(&format!("{m:02}")),
            Some('d') => out.push_str(&format!("{d:02}")),
            Some('H') => out.push_str(&format!("{hh:02}")),
            Some('M') => out.push_str(&format!("{mi:02}")),
            Some('S') => out.push_str(&format!("{ss:02}")),
            Some('L') => out.push_str(&format!("{frac_ms:03}")),
            Some('j') => out.push_str(&format!("{day_of_year:03}")),
            Some('w') => out.push_str(&(((py_weekday + 1) % 7) + 1).to_string()),
            Some('u') => out.push_str(&(py_weekday + 1).to_string()),
            Some('G') => out.push_str(&format!("{:04}", year_in_range(iso_y)?)),
            Some('V') => out.push_str(&format!("{iso_w:02}")),
            Some('U') => out.push_str(&format!("{:02}", sunday_week(days, y))),
            Some('b') => out.push_str(MONTH_ABBR[(m - 1) as usize]),
            Some('B') => out.push_str(MONTH_FULL[(m - 1) as usize]),
            Some('z') => out.push_str(&format!("{sign}{:02}{:02}", abs_min / 60, abs_min % 60)),
            Some('Z') => out.push_str(&off_minutes.to_string()),
            Some('%') => out.push('%'),
            None => {
                return Err(Fallback::mongo(
                    18535,
                    "Unmatched '%' at end of format string",
                ));
            }
            other => {
                return Err(Fallback::mongo(
                    18536,
                    format!(
                        "Invalid format character '%{}' in format string",
                        other.unwrap_or_default()
                    ),
                ));
            }
        }
    }
    Ok(out)
}

/// Resolve a MongoDB `timezone` field to a fixed UTC offset in signed minutes,
/// mirroring the offset branch of the pure `_resolve_timezone`. Handles the UTC
/// aliases (`UTC` / `GMT` / `Etc/UTC` / `Etc/GMT` → 0) and a `±HHMM` / `±HH:MM`
/// offset (four digits after the sign, colon optional). Returns `None` for a
/// named IANA zone (needs a tz database) or a malformed offset — the caller
/// defers those to Python, which resolves the zone or raises.
fn resolve_tz_offset(name: &str) -> Option<i64> {
    match name {
        "UTC" | "GMT" | "Etc/UTC" | "Etc/GMT" => Some(0),
        // One parser for a fixed offset, `$dateFromString`'s: mongod takes
        // `+HH`, `+HHMM` and `+HH:MM` with no range check, so `+05`, `+24:00`
        // and `+05:60` are all zones (probed 8.2.11, 2026-10-16). This used to
        // take only four digits up to 23:59, and refused the rest as unknown.
        _ if name.starts_with(['+', '-']) => {
            match mongo_tz(Some(&Bson::String(name.to_string()))) {
                Ok(MongoTz::Utc) => Some(0),
                Ok(MongoTz::Offset(secs)) => Some(secs / 60),
                _ => None,
            }
        }
        _ => None, // a named zone
    }
}

/// mongod's unrecognised-timezone failure (40485), in the two forms it has.
///
/// `$dateTrunc` and `$dateDiff` name the parameter they were parsing; every
/// other date operator reports the bare message (probed 8.2.11, 2026-09-01).
/// This used to be `Fallback::Defer`, which on the standalone Rust server is an
/// error saying the OPERATOR is unsupported -- for what is really a bad
/// argument to a supported one.
fn tz_error(name: &str, operator: Option<&str>) -> Fallback {
    let base = format!("unrecognized time zone identifier: \"{name}\"");
    // Folded by default: mongod parses a CONSTANT `timezone` while
    // optimizing the pipeline, whether or not the rest of the expression is
    // constant. So `{$hour: {date: "$d", timezone: "Not/AZone"}}` -- which
    // reads the document and therefore does not fold -- still reports under
    // the optimizer's prefix (probed 8.2.11). `eval_timezone` restamps the
    // verdict for a zone computed from the document.
    match operator {
        None => Fallback::mongo(40485, base),
        Some(op) => Fallback::mongo(
            40485,
            format!("{op} parameter 'timezone' value parsing failed :: caused by :: {base}"),
        ),
    }
    .with_folded(true)
}

/// A date operator's `timezone` argument, evaluated.
///
/// The argument is an EXPRESSION, like every other operand: `{timezone:
/// "$tz"}` reads the zone from the document. It used to be read as the
/// literal text, so `"$tz"` was an unknown zone and every such query failed
/// (found 2026-10-16, all ten date operators).
enum TzArg {
    /// No `timezone`: UTC.
    Absent,
    /// It evaluated to null or missing: the operator answers null.
    Null,
    /// A zone mongod recognises, as a `Bson::String`.
    Zone(Bson),
}

impl TzArg {
    fn as_spec(&self) -> Option<&Bson> {
        match self {
            TzArg::Zone(z) => Some(z),
            _ => None,
        }
    }
}

/// Whether `timezone` is a constant expression. mongod parses a constant
/// zone while optimizing the pipeline, so its errors carry the optimizer's
/// wrapper and win over anything the document would raise (probed 8.2.11:
/// `{$hour: {date: "$n", timezone: 5}}` fails for a null `n`, while
/// `{$hour: {date: "$n", timezone: "$tz"}}` answers null).
fn timezone_is_constant(expr: &Bson, ctx: &Ctx) -> bool {
    crate::aggregate::is_constant_expression(expr, &ctx.constant_vars())
}

/// Evaluate and check a `timezone` argument: mongod's `makeTimeZone`. A
/// nullish value is `Null`; a non-string is 40517 and an unknown zone 40485,
/// each under `operator`'s "parameter 'timezone' value parsing failed"
/// prefix for `$dateTrunc` / `$dateDiff` (probed 8.2.11, 2026-10-16).
fn eval_timezone(
    expr: Option<&Bson>,
    ctx: &Ctx,
    operator: Option<&str>,
) -> Result<TzArg, Fallback> {
    let Some(expr) = expr else {
        return Ok(TzArg::Absent);
    };
    let folded = timezone_is_constant(expr, ctx);
    match eval(expr, ctx)? {
        Bson::Null | Bson::Undefined => Ok(TzArg::Null),
        Bson::String(s) => {
            if resolve_tz_offset(&s).is_some() || crate::tzdb::is_zone(&s) {
                Ok(TzArg::Zone(Bson::String(s)))
            } else {
                Err(tz_error(&s, operator).with_folded(folded))
            }
        }
        other => {
            let base = format!(
                "timezone must evaluate to a string, found {}",
                type_name(&other)
            );
            let message = match operator {
                None => base,
                Some(op) => {
                    format!("{op} parameter 'timezone' value parsing failed :: caused by :: {base}")
                }
            };
            Err(Fallback::mongo(40517, message).with_folded(folded))
        }
    }
}

/// Check a CONSTANT `timezone` before the operator reads anything else, as
/// mongod does at parse time; a computed one is left for [`eval_timezone`].
fn precheck_constant_timezone(
    d: &Document,
    ctx: &Ctx,
    operator: Option<&str>,
) -> Result<(), Fallback> {
    match d.get("timezone") {
        Some(e) if timezone_is_constant(e, ctx) => {
            eval_timezone(Some(e), ctx, operator).map(|_| ())
        }
        _ => Ok(()),
    }
}

fn named_tz_offset_ms(name: &str, utc_millis: i64) -> Option<i64> {
    let zone = crate::tzdb::zone(name)?;
    Some(zone_offset_info(zone, utc_millis.div_euclid(1000)).0 * 1000)
}

/// Resolve a `timezone` spec field to a signed wall-clock offset in **milliseconds
/// at the given UTC instant**, for the instant→wall-clock date operators
/// (`$dateToString`, the `{date, timezone}` extractors, `$dateToParts`). Absent /
/// `null` timezone → 0 (UTC), matching Python's `_resolve_timezone(None)`; a
/// fixed-offset (`±HH:MM` / `UTC` / `GMT`) is constant; a named IANA zone resolves
/// its offset at the instant from mongod's own zone data (`crate::tzdb`). The
/// callers pass a zone [`eval_timezone`] has already evaluated and checked.
fn timezone_offset_ms(tz: Option<&Bson>, utc_millis: i64) -> Result<i64, Fallback> {
    match tz {
        None | Some(Bson::Null) => Ok(0),
        Some(Bson::String(s)) => match resolve_tz_offset(s) {
            Some(off_min) => Ok(off_min * 60_000),
            None => named_tz_offset_ms(s, utc_millis).ok_or_else(|| tz_error(s, None)),
        },
        Some(_) => Err(Fallback::Defer), // Python raises "timezone must be a string"
    }
}

/// A shifted instant, or `None` past the int64 milliseconds a date holds.
fn shift_ms(start: i64, amount: i128, unit_ms: i128) -> Option<i64> {
    i64::try_from(start as i128 + amount * unit_ms).ok()
}

/// `start` moved by `months` calendar months, the day clamped to the new
/// month's last. Any year an int64 of milliseconds reaches: mongod's dates are
/// not bounded to 1-9999 (`$dateAdd` of 8000 years answers, measured 8.2.11).
fn add_months(start: i64, months: i128) -> Option<i64> {
    let days = start.div_euclid(86_400_000);
    let ms_of_day = start.rem_euclid(86_400_000);
    let (y, m, d) = civil_from_days(days);
    let total = (m - 1) as i128 + months;
    let new_year = i64::try_from(y as i128 + total.div_euclid(12)).ok()?;
    let new_month = (total.rem_euclid(12) + 1) as i64; // [1, 12]
    let new_day = d.min(days_in_month(new_year, new_month));
    let new_days = days_from_civil(new_year, new_month, new_day);
    i64::try_from(new_days as i128 * 86_400_000 + ms_of_day as i128).ok()
}

/// `start` moved by `amount` of a (validated) `unit`; `None` on overflow.
pub(crate) fn shift_date(start: i64, unit: &str, amount: i128) -> Option<i64> {
    match unit {
        "year" => add_months(start, amount.checked_mul(12)?),
        "quarter" => add_months(start, amount.checked_mul(3)?),
        "month" => add_months(start, amount),
        "week" => shift_ms(start, amount, 604_800_000),
        "day" => shift_ms(start, amount, 86_400_000),
        "hour" => shift_ms(start, amount, 3_600_000),
        "minute" => shift_ms(start, amount, 60_000),
        "second" => shift_ms(start, amount, 1000),
        _ => shift_ms(start, amount, 1),
    }
}

/// The units mongod's date arithmetic takes.
const DATE_UNITS: &[&str] = &[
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

/// A date operator's `unit`, checked as mongod checks it: a string (5439013)
/// naming a unit (9). Measured 8.2.11, 2026-10-22.
fn date_unit_arg(op: &str, v: &Bson) -> Result<String, Fallback> {
    let Bson::String(unit) = v else {
        return Err(Fallback::mongo(
            5439013,
            format!(
                "{op} requires 'unit' to be a string, but got {}",
                type_name(v)
            ),
        ));
    };
    if !DATE_UNITS.contains(&unit.as_str()) {
        return Err(Fallback::mongo(
            9,
            format!(
                "{op} parameter 'unit' value parsing failed :: caused by :: unknown time unit \
                 value: {unit}"
            ),
        ));
    }
    Ok(unit.clone())
}

/// The milliseconds of a value mongod's date arithmetic reads as a date: a
/// date, or the seconds of a Timestamp or an ObjectId (measured 8.2.11).
fn date_like_ms(v: &Bson) -> Option<i64> {
    match v {
        Bson::DateTime(d) => Some(d.timestamp_millis()),
        Bson::Timestamp(ts) => Some(i64::from(ts.time) * 1000),
        Bson::ObjectId(oid) => Some(oid.timestamp().timestamp_millis()),
        _ => None,
    }
}

/// A whole number mongod takes as a date `amount` or `binSize`: an int, a
/// long, or a double or Decimal128 holding an int64 exactly.
fn date_integer(v: &Bson) -> Option<i64> {
    match v {
        Bson::Int32(n) => Some(i64::from(*n)),
        Bson::Int64(n) => Some(*n),
        Bson::Double(d)
            if d.is_finite() && d.fract() == 0.0 && d.abs() < 9.223_372_036_854_776e18 =>
        {
            Some(*d as i64)
        }
        Bson::Decimal128(_) => crate::decimal::decimal_to_i64_exact(v),
        _ => None,
    }
}

/// The largest `amount` of each unit `$dateAdd` / `$dateSubtract` accept,
/// either sign; one more is 5976500. Measured by bisection against mongod
/// 8.2.11 (2026-10-22): they are not a whole number of anything, so they are
/// a table. A millisecond amount has no limit.
const DATE_ADD_LIMITS: &[(&str, i64)] = &[
    ("year", 584_942_417),
    ("quarter", 2_339_769_671),
    ("month", 7_019_309_015),
    ("week", 30_500_568_904),
    ("day", 213_503_982_334),
    ("hour", 5_124_095_576_039),
    ("minute", 307_445_734_562_399),
    ("second", 18_446_744_073_743_999),
];

/// The arguments mongod's optimizer reads from a date operator that reads the
/// document, in its order: `unit` (`$dateAdd`, `$dateSubtract`, `$dateTrunc`,
/// `$dateDiff`), `startOfWeek` (`$dateTrunc`, `$dateDiff`), `timezone`, then
/// `binSize` (`$dateTrunc`). Each is read only when it is constant: a bad one
/// fails under "Failed to optimize pipeline", before any document is read,
/// and a null one makes the whole expression null, so nothing after it is
/// checked (measured 8.2.11, 2026-10-23: `{$dateTrunc: {date: "$t", unit:
/// null, timezone: "Mars"}}` is null, `{..., unit: "bogus", timezone:
/// "Mars"}` the unit's 9). A wholly constant expression is simply evaluated.
///
/// `Ok(true)`: the expression is null whatever the document.
fn optimize_date_args(op: &str, arg: &Bson, d: &Document, ctx: &Ctx) -> Result<bool, Fallback> {
    let bound: Vec<String> = ctx.constant_vars();
    if crate::aggregate::is_constant_expression(arg, &bound) {
        return Ok(false);
    }
    let named = matches!(op, "$dateTrunc" | "$dateDiff").then_some(op);
    let mut params = vec![];
    if matches!(
        op,
        "$dateAdd" | "$dateSubtract" | "$dateTrunc" | "$dateDiff"
    ) {
        params.push("unit");
    }
    if named.is_some() {
        params.push("startOfWeek");
    }
    params.push("timezone");
    if op == "$dateTrunc" {
        params.push("binSize");
    }
    for param in params {
        let Some(e) = d
            .get(param)
            .filter(|e| crate::aggregate::is_constant_expression(e, &bound))
        else {
            continue;
        };
        if param == "timezone" {
            if matches!(eval_timezone(Some(e), ctx, named)?, TzArg::Null) {
                return Ok(true);
            }
            continue;
        }
        let v = eval(e, ctx)?;
        if is_null(&v) {
            return Ok(true);
        }
        match param {
            "unit" => date_unit_arg(op, &v).map(|_| ()),
            "startOfWeek" => parse_start_of_week(op, &v).map(|_| ()),
            _ => trunc_bin_size(&v).map(|_| ()),
        }
        .map_err(|f| f.with_folded(true))?;
    }
    Ok(false)
}

/// The fault mongod's optimizer finds in a date operator's constant
/// arguments before it reads a document ([`optimize_date_args`] and the
/// constant `timezone` of the other date operators), with `vars` the
/// constant variables in scope. `None` for anything else, a wholly constant
/// expression included: that is evaluated, not checked.
pub fn optimize_date_fault(expr: &Bson, vars: &Vars) -> Option<Fallback> {
    let Bson::Document(outer) = expr else {
        return None;
    };
    let (op, Bson::Document(d)) = outer.iter().next()? else {
        return None;
    };
    if outer.len() != 1 || !DATE_OPERATORS.contains(&op.as_str()) {
        return None;
    }
    let empty = Document::new();
    let ctx = Ctx {
        doc: &empty,
        vars,
        per_doc: &[],
    };
    let bound: Vec<String> = vars.keys().cloned().collect();
    if crate::aggregate::is_constant_expression(expr, &bound) {
        return None;
    }
    let checked = if matches!(
        op.as_str(),
        "$dateAdd" | "$dateSubtract" | "$dateTrunc" | "$dateDiff"
    ) {
        optimize_date_args(op, &outer[op.as_str()], d, &ctx).map(|_| ())
    } else if !d.keys().next().is_some_and(|k| k.starts_with('$')) {
        // `{$year: {date, timezone}}`, not `{$year: {$toDate: ...}}`.
        precheck_constant_timezone(d, &ctx, None)
    } else {
        Ok(())
    };
    checked.err().filter(|f| f.as_mongo().is_some())
}

/// The operators that take a `timezone`.
const DATE_OPERATORS: &[&str] = &[
    "$year",
    "$month",
    "$dayOfMonth",
    "$hour",
    "$minute",
    "$second",
    "$millisecond",
    "$dayOfYear",
    "$dayOfWeek",
    "$week",
    "$isoWeekYear",
    "$isoWeek",
    "$isoDayOfWeek",
    "$dateToString",
    "$dateFromString",
    "$dateToParts",
    "$dateFromParts",
    "$dateAdd",
    "$dateSubtract",
    "$dateTrunc",
    "$dateDiff",
];

/// `$dateAdd` (sign +1) / `$dateSubtract` (sign -1), in mongod 8.2.11's order:
/// a null argument (or timezone) answers null; then `unit` (5439013 / 9), the
/// start (5166403: a date, Timestamp or ObjectId), the amount (5166405: a
/// whole number), its limit (5976500) and the result's range (5166406).
fn op_date_add(arg: &Bson, ctx: &Ctx, sign: i128) -> R {
    let Bson::Document(d) = arg else {
        return Err(Fallback::Defer);
    };
    let op = if sign > 0 {
        "$dateAdd"
    } else {
        "$dateSubtract"
    };
    if optimize_date_args(op, arg, d, ctx)? {
        return Ok(Bson::Null);
    }
    let start = eval_opt(d.get("startDate"), ctx)?;
    let unit_v = eval_opt(d.get("unit"), ctx)?;
    let amount_v = eval_opt(d.get("amount"), ctx)?;
    // A CALENDAR unit shifts the LOCAL wall clock: noon Eastern plus one day is
    // noon Eastern, which is 23 real hours across a spring-forward. Sub-day
    // units are absolute, which is why +24 `hour` differs from +1 `day`.
    // `None`: only `$dateTrunc` and `$dateDiff` name the parameter in the
    // failure message; `$dateAdd` / `$dateSubtract` report it bare.
    let tz = eval_timezone(d.get("timezone"), ctx, None)?;
    if is_null(&start) || is_null(&unit_v) || is_null(&amount_v) || matches!(tz, TzArg::Null) {
        return Ok(Bson::Null);
    }
    let unit = date_unit_arg(op, &unit_v)?;
    let Some(millis) = date_like_ms(&start) else {
        return Err(Fallback::mongo(
            5166403,
            format!("{op} requires startDate to be convertible to a date"),
        ));
    };
    let Some(amount) = date_integer(&amount_v) else {
        return Err(Fallback::mongo(
            5166405,
            format!("{op} expects integer amount of time units"),
        ));
    };
    if sign < 0 && amount == i64::MIN {
        // Negating it overflows a long (measured 8.2.11).
        return Err(Fallback::mongo(
            6045000,
            format!("invalid {op} 'amount' parameter value: {amount}"),
        ));
    }
    let amount = sign * amount as i128;
    if let Some((_, limit)) = DATE_ADD_LIMITS.iter().find(|(u, _)| *u == unit) {
        if amount.abs() > *limit as i128 {
            return Err(Fallback::mongo(
                5976500,
                format!("invalid dateAdd 'amount' parameter value: {amount} {unit}"),
            ));
        }
    }
    let overflowed = || Fallback::mongo(5166406, "dateAdd overflowed");
    let tz = tz.as_spec();
    if tz.is_none() || matches!(tz, Some(Bson::Null)) || subday_unit_ms(&unit).is_some() {
        let shifted = shift_date(millis, &unit, amount).ok_or_else(overflowed)?;
        return Ok(Bson::DateTime(bson::DateTime::from_millis(shifted)));
    }
    let local = millis + timezone_offset_ms(tz, millis)?;
    let shifted = shift_date(local, &unit, amount).ok_or_else(overflowed)?;
    // A shifted local time that happens twice keeps the start's daylight
    // saving: a day added to 01:30 EDT on the day before New York's autumn
    // change is 01:30 EDT, the EARLIER instant, where `$dateFromParts` takes
    // the later (measured 8.2.11, 2026-10-22).
    let instant = match tz {
        Some(Bson::String(s)) if resolve_tz_offset(s).is_none() => {
            named_local_to_utc_ms(s, shifted, Some(millis)).ok_or_else(|| tz_error(s, None))?
        }
        _ => tz_instant_from_local_ms(tz, shifted)?,
    };
    Ok(Bson::DateTime(bson::DateTime::from_millis(instant)))
}

fn op_date_diff(arg: &Bson, ctx: &Ctx) -> R {
    let Bson::Document(d) = arg else {
        return Err(Fallback::Defer);
    };
    if optimize_date_args("$dateDiff", arg, d, ctx)? {
        return Ok(Bson::Null);
    }
    // A missing required *parameter* (key absent) is a mongod parse error
    // (Location5166303/4/5) -> Python raises; a present-but-null one yields null.
    for param in ["startDate", "endDate", "unit"] {
        if !d.contains_key(param) {
            return Err(Fallback::Defer);
        }
    }
    // mongod 8.2.11's order: a null argument answers null, then `unit`
    // (5439013 / 9), then each date (5166307: a date, Timestamp or ObjectId).
    let start = eval_opt(d.get("startDate"), ctx)?;
    let end = eval_opt(d.get("endDate"), ctx)?;
    let unit_v = eval_opt(d.get("unit"), ctx)?;
    if is_null(&start) || is_null(&end) || is_null(&unit_v) {
        return Ok(Bson::Null);
    }
    let unit = date_unit_arg("$dateDiff", &unit_v)?;
    let date_of = |v: &Bson, name: &str| {
        date_like_ms(v).ok_or_else(|| {
            Fallback::mongo(
                5166307,
                format!(
                    "$dateDiff requires '{name}' to be a date, but got {}",
                    type_name(v)
                ),
            )
        })
    };
    let (sm, em) = (date_of(&start, "startDate")?, date_of(&end, "endDate")?);
    // mongod counts BOUNDARY CROSSINGS in the timezone, which is the same bin
    // index `$dateTrunc` floors to -- so this is one subtraction, not a second
    // implementation of the calendar. The timezone used to be ignored entirely
    // and the calendar units computed "whole units elapsed": 02:00Z to 23:00Z
    // answered 0 days where New York answers 1.
    let tz = eval_timezone(d.get("timezone"), ctx, Some("$dateDiff"))?;
    if matches!(tz, TzArg::Null) {
        return Ok(Bson::Null);
    }
    let tz = tz.as_spec();
    let start_of_week = match start_of_week_arg("$dateDiff", arg, d, &unit, ctx)? {
        StartOfWeek::Null => return Ok(Bson::Null),
        StartOfWeek::Absent => None,
        StartOfWeek::Day(day) => Some(day),
    };
    let value = date_bin_index(em, &unit, 1, tz, start_of_week.as_deref())?
        - date_bin_index(sm, &unit, 1, tz, start_of_week.as_deref())?;
    Ok(Bson::Int64(value))
}

// --- timezone-aware date binning ($dateTrunc / $dateDiff) ----------------

/// mongod bins every `$dateTrunc` unit from 2000-01-01T00:00:00 IN THE TARGET
/// ZONE. Probed 8.2.11 (2026-09-01).
const TRUNC_REF_YEAR: i64 = 2000;

/// A local wall clock back to the instant it names.
///
/// The counterpart of `timezone_offset_ms`, which only goes instant→wall-clock.
/// See `named_local_to_utc_ms` for the local times a change of offset makes
/// ambiguous or skips.
fn tz_instant_from_local_ms(tz: Option<&Bson>, local_millis: i64) -> Result<i64, Fallback> {
    match tz {
        None | Some(Bson::Null) => Ok(local_millis),
        Some(Bson::String(s)) => {
            if let Some(off_min) = resolve_tz_offset(s) {
                return Ok(local_millis - off_min * 60_000);
            }
            named_local_to_utc_ms(s, local_millis, None).ok_or_else(|| tz_error(s, None))
        }
        Some(_) => Err(Fallback::Defer),
    }
}

/// The instant a local wall clock in zone `name` names: timelib's
/// `do_adjust_timezone` (`timelib_zone_adjustment`), as mongod reaches it.
/// Its answer at a change of offset turns on the time's daylight-saving
/// flag, which is the zone's at the 1970 epoch for a time built from parts
/// or a string -- `timelib_set_timezone` reads it at `sse` 0 -- and the
/// start date's for `$dateAdd`, which `timelib_unixtime2local` set before
/// `timelib_add` (`like`). So a time that happens twice is the standard-time
/// instant from parts and keeps the start's daylight saving in `$dateAdd`,
/// and one that never happens is read with the offset before the change
/// (measured 8.2.11, 2026-10-22, in New York, London, Sydney, Lord Howe and
/// São Paulo).
fn named_local_to_utc_ms(name: &str, local_millis: i64, like: Option<i64>) -> Option<i64> {
    let zone = crate::tzdb::zone(name)?;
    let dst = zone_offset_info(zone, like.map_or(0, |ms| ms.div_euclid(1000))).2;
    let sse = local_millis.div_euclid(1000);
    Some(local_millis + timelib_zone_adjustment(zone, sse, dst) * 1000)
}

/// Day number of the first `start_of_week` weekday on or after 2000-01-01.
/// mongod's default is SUNDAY, which is what makes a week bucket land on one.
fn week_reference_days(start_of_week: Option<&str>) -> Result<i64, Fallback> {
    const NAMES: [&str; 7] = [
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
    ];
    let want = match start_of_week {
        None => 6, // sunday
        Some(name) => {
            let lower = name.to_ascii_lowercase();
            match NAMES.iter().position(|n| *n == lower) {
                Some(i) => i as i64,
                None => return Err(Fallback::Defer), // Location5439015 -> Python
            }
        }
    };
    let reference = days_from_civil(TRUNC_REF_YEAR, 1, 1);
    // 1970-01-01 was a Thursday, so Monday-based weekday is (days + 3) mod 7.
    let weekday = (reference + 3).rem_euclid(7);
    Ok(reference + (want - weekday).rem_euclid(7))
}

fn subday_unit_ms(unit: &str) -> Option<i64> {
    match unit {
        "hour" => Some(3_600_000),
        "minute" => Some(60_000),
        "second" => Some(1000),
        "millisecond" => Some(1),
        _ => None,
    }
}

/// Which `unit` bin an instant falls in, counting from the reference.
///
/// The single source for both `$dateTrunc` (which rebuilds the datetime from
/// this index) and `$dateDiff` (which subtracts two of them) -- mongod's
/// `$dateDiff` counts BOUNDARY CROSSINGS, so it is exactly this subtraction.
///
/// Both operators used to ignore `timezone` outright, bucketing on UTC
/// boundaries: a daily rollup for `America/New_York` bucketed at 00:00Z rather
/// than 04:00Z. Nothing errored.
///
/// Two arithmetics, both mongod's (probed across the 2026-03-08 spring-forward):
/// calendar units land on a LOCAL WALL-CLOCK boundary, so consecutive `day` bins
/// can be 23 or 25 real hours apart; sub-day units bin by REAL ELAPSED TIME from
/// the reference instant, so `binSize: 5` hours stays 5 real hours apart.
fn date_bin_index(
    utc_millis: i64,
    unit: &str,
    bin: i64,
    tz: Option<&Bson>,
    start_of_week: Option<&str>,
) -> Result<i64, Fallback> {
    if let Some(unit_ms) = subday_unit_ms(unit) {
        let reference = trunc_reference_instant_ms(tz)?;
        let step = unit_ms.checked_mul(bin).ok_or(Fallback::Defer)?;
        return Ok((utc_millis - reference).div_euclid(step));
    }
    let local = utc_millis + timezone_offset_ms(tz, utc_millis)?;
    let local_days = local.div_euclid(86_400_000);
    let (y, m, _d) = civil_from_days(local_days);
    Ok(match unit {
        "year" => (y - TRUNC_REF_YEAR).div_euclid(bin),
        "quarter" => ((y - TRUNC_REF_YEAR) * 4 + (m - 1) / 3).div_euclid(bin),
        "month" => ((y - TRUNC_REF_YEAR) * 12 + (m - 1)).div_euclid(bin),
        "week" => (local_days - week_reference_days(start_of_week)?)
            .div_euclid(7)
            .div_euclid(bin),
        "day" => (local_days - days_from_civil(TRUNC_REF_YEAR, 1, 1)).div_euclid(bin),
        _ => return Err(Fallback::Defer),
    })
}

/// 2000-01-01T00:00:00 local, as a UTC instant.
fn trunc_reference_instant_ms(tz: Option<&Bson>) -> Result<i64, Fallback> {
    tz_instant_from_local_ms(tz, days_from_civil(TRUNC_REF_YEAR, 1, 1) * 86_400_000)
}

/// `startOfWeek` for `$dateTrunc` / `$dateDiff`. A day name or its
/// three-letter abbreviation, case-insensitive (`mon`, `MON`, `MonDay`; not
/// `tues` / `thur`); a non-string is 5439015, an unrecognised string 5439016.
/// The abbreviations used to be refused outright.
///
/// It is only READ for the `week` unit (measured 8.2.11, 2026-10-22): a
/// field path is evaluated for `week` alone, and a wholly constant
/// expression is evaluated the same way. In an expression that reads the
/// document, though, a CONSTANT `startOfWeek` is parsed while optimizing --
/// a bad one fails whatever the unit (`optimize_date_args`) and a
/// null one makes the answer null.
enum StartOfWeek {
    Absent,
    Null,
    Day(String),
}

fn start_of_week_arg(
    op: &str,
    arg: &Bson,
    d: &bson::Document,
    unit: &str,
    ctx: &Ctx,
) -> Result<StartOfWeek, Fallback> {
    let Some(e) = d.get("startOfWeek") else {
        return Ok(StartOfWeek::Absent);
    };
    if unit != "week" {
        let bound: Vec<String> = ctx.constant_vars();
        let parsed_while_optimizing = crate::aggregate::is_constant_expression(e, &bound)
            && !crate::aggregate::is_constant_expression(arg, &bound);
        if parsed_while_optimizing && is_null(&eval(e, ctx)?) {
            return Ok(StartOfWeek::Null);
        }
        return Ok(StartOfWeek::Absent);
    }
    parse_start_of_week(op, &eval(e, ctx)?)
}

fn parse_start_of_week(op: &str, v: &Bson) -> Result<StartOfWeek, Fallback> {
    const DAYS: [&str; 7] = [
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
    ];
    match v {
        Bson::Null | Bson::Undefined => Ok(StartOfWeek::Null),
        Bson::String(s) => {
            let lower = s.to_ascii_lowercase();
            DAYS.iter()
                .find(|day| **day == lower || (lower.len() == 3 && day.starts_with(&lower)))
                .map(|day| StartOfWeek::Day((*day).to_string()))
                .ok_or_else(|| {
                    Fallback::mongo(
                        5439016,
                        format!(
                            "{op} parameter 'startOfWeek' value cannot be recognized as a day \
                             of a week: {s}"
                        ),
                    )
                })
        }
        other => Err(Fallback::mongo(
            5439015,
            format!(
                "{op} requires 'startOfWeek' to be a string, but got {}",
                type_name(other)
            ),
        )),
    }
}

/// `$dateTrunc`'s `binSize`: a whole int64 (5439017) above zero (5439018).
fn trunc_bin_size(v: &Bson) -> Result<i64, Fallback> {
    let Some(n) = date_integer(v) else {
        return Err(Fallback::mongo(
            5439017,
            format!(
                "$dateTrunc requires 'binSize' to be a 64-bit integer, but got value '{}' of type {}",
                crate::aggregate::render_value_compact(v),
                type_name(v)
            ),
        ));
    };
    if n <= 0 {
        return Err(Fallback::mongo(
            5439018,
            format!("$dateTrunc requires 'binSize' to be greater than 0, but got value {n}"),
        ));
    }
    Ok(n)
}

/// `$dateTrunc`, in mongod 8.2.11's order: a constant `binSize` is checked
/// while the pipeline is optimized, before anything is read; then a null
/// argument answers null; then `binSize`, `unit` (5439013 / 9), the date
/// (5166307: a date, Timestamp or ObjectId), `startOfWeek`, and the bin's
/// range -- a calendar bin past 10^11 is 5439006, a sub-day bin past an int64
/// of milliseconds 5439002. Measured 2026-10-22.
fn op_date_trunc(arg: &Bson, ctx: &Ctx) -> R {
    let Bson::Document(d) = arg else {
        return Err(Fallback::Defer);
    };
    if optimize_date_args("$dateTrunc", arg, d, ctx)? {
        return Ok(Bson::Null);
    }
    let date = eval_opt(d.get("date"), ctx)?;
    let unit_v = eval_opt(d.get("unit"), ctx)?;
    let bin_v = d.get("binSize").map(|e| eval(e, ctx)).transpose()?;
    let tz = eval_timezone(d.get("timezone"), ctx, Some("$dateTrunc"))?;
    if is_null(&date)
        || is_null(&unit_v)
        || bin_v.as_ref().is_some_and(is_null)
        || matches!(tz, TzArg::Null)
    {
        return Ok(Bson::Null);
    }
    let bin = match &bin_v {
        Some(v) => trunc_bin_size(v)?,
        None => 1,
    };
    let unit = date_unit_arg("$dateTrunc", &unit_v)?;
    let Some(millis) = date_like_ms(&date) else {
        return Err(Fallback::mongo(
            5166307,
            format!(
                "$dateTrunc requires 'date' to be a date, but got {}",
                type_name(&date)
            ),
        ));
    };
    let tz = tz.as_spec();
    let start_of_week = match start_of_week_arg("$dateTrunc", arg, d, &unit, ctx)? {
        StartOfWeek::Null => return Ok(Bson::Null),
        StartOfWeek::Absent => None,
        StartOfWeek::Day(day) => Some(day),
    };
    let overflowed = || Fallback::mongo(5439002, "dateTrunc overflowed");
    match subday_unit_ms(&unit) {
        Some(unit_ms) if unit_ms.checked_mul(bin).is_none() => return Err(overflowed()),
        None if bin > 100_000_000_000 => {
            return Err(Fallback::mongo(
                5439006,
                "dateTrunc unsupported binSize value",
            ))
        }
        _ => {}
    }
    let index = date_bin_index(millis, &unit, bin, tz, start_of_week.as_deref())?;

    let result: i128 = if let Some(unit_ms) = subday_unit_ms(&unit) {
        let reference = trunc_reference_instant_ms(tz)?;
        let step = unit_ms.checked_mul(bin).ok_or_else(overflowed)? as i128;
        reference as i128 + index as i128 * step
    } else {
        // Rebuild the LOCAL wall clock this bin starts at, then ask the zone
        // which instant that names.
        let local_days = match unit.as_str() {
            "year" => days_from_civil(TRUNC_REF_YEAR + index * bin, 1, 1),
            "quarter" => {
                let quarters = index * bin;
                days_from_civil(
                    TRUNC_REF_YEAR + quarters.div_euclid(4),
                    quarters.rem_euclid(4) * 3 + 1,
                    1,
                )
            }
            "month" => {
                let months = index * bin;
                days_from_civil(
                    TRUNC_REF_YEAR + months.div_euclid(12),
                    months.rem_euclid(12) + 1,
                    1,
                )
            }
            "week" => week_reference_days(start_of_week.as_deref())? + index * bin * 7,
            "day" => days_from_civil(TRUNC_REF_YEAR, 1, 1) + index * bin,
            _ => return Err(Fallback::Defer),
        };
        tz_instant_from_local_ms(tz, local_days * 86_400_000)? as i128
    };
    let result = i64::try_from(result).map_err(|_| overflowed())?;
    Ok(Bson::DateTime(bson::DateTime::from_millis(result)))
}

// --- type conversions ---------------------------------------------------

/// `$convert` outcome for one (value, target): a successful conversion, a
/// supported conversion that *failed* (Python would raise → `onError` applies),
/// or a target/source combination this bounded port doesn't implement (defer the
/// whole `$convert` to Python).
enum Conv {
    Ok(Bson),
    /// The conversion is supported and FAILED, with no message of its own --
    /// `onError` covers it, and without `onError` the pure engine states it.
    Failed,
    /// The conversion failed with an error mongod names (a bad numeric string
    /// says WHY: "Did not consume whole string.", "Leading whitespace", ...).
    /// `onError` still covers it; without `onError` the message goes to the
    /// client, which is the difference between the Rust server reporting the
    /// bad input and reporting that it cannot do `$convert`.
    Named(Fallback),
    /// An error `onError` does NOT catch: a date whose year is outside
    /// 0-9999 cannot be rendered as a string at all (18537, measured 8.2.11).
    Fatal(Fallback),
    Unsupported,
}

/// `$convert` (`{input, to, onNull?, onError?}`) — bounded port of
/// `expressions._op_convert`. Numeric / bool / decimal conversions are handled
/// here; string / objectId targets and string/Decimal128 numeric sources defer
/// to Python. `null` input → `onNull` (or null); a failed *supported* conversion
/// → `onError` (or defer so Python raises the same error).
/// The `$toX` shorthands ARE `$convert: {input: <expr>, to: "X"}` with no
/// `onNull` / `onError`. mongod routes every one through the same conversion --
/// which is why a failure names `$convert` even when the caller wrote `$toInt`
/// -- and so does the pure engine.
///
/// They used to be six separate implementations here, and they had drifted:
/// `$toBool` and `$convert {to: "bool"}` disagreed on the empty string inside
/// this one engine, and `$toInt` / `$toLong` / `$toDouble` / `$toDecimal` all
/// deferred on a string source long after `$convert` learned to parse one --
/// so on the standalone Rust server `{$toInt: "5"}` reported that the server
/// could not do `$toInt`. One implementation, one behaviour.
fn op_to_shorthand(arg: &Bson, ctx: &Ctx, code: i32) -> R {
    // mongod treats a ONE-ELEMENT array as the argument itself, so
    // `{$toInt: [1]}` is `{$toInt: 1}`. Any other length is the 50723 parse
    // error, caught before this. These operators are not in `FIXED_ARITY` --
    // that table drives a different, 16020-shaped complaint -- so the unwrap
    // `apply_op` does for single-argument operators never reached them.
    let arg = match arg {
        Bson::Array(a) if a.len() == 1 => &a[0],
        other => other,
    };
    let v = eval(arg, ctx)?;
    if matches!(v, Bson::Null | Bson::Undefined) {
        return Ok(Bson::Null);
    }
    match convert_with(&v, code, &PLAIN_CONVERSION) {
        Conv::Ok(out) => Ok(out),
        // With no `onError` to catch it, a named failure IS the answer.
        Conv::Named(fault) | Conv::Fatal(fault) => Err(fault),
        Conv::Unsupported => Err(unsupported_conversion(&v, code)),
        Conv::Failed => Err(Fallback::Defer),
    }
}

fn op_convert(arg: &Bson, ctx: &Ctx) -> R {
    let spec = arg.as_document().ok_or(Fallback::Defer)?;
    // Both are present: `check_required_fields` refuses the spec otherwise.
    let (Some(input), Some(to)) = (spec.get("input"), spec.get("to")) else {
        return Err(Fallback::Defer);
    };
    let value = eval(input, ctx)?;
    let target = eval(to, ctx)?;
    let on_null = || match spec.get("onNull") {
        Some(on) => eval_field_value(on, ctx),
        None => Ok(Bson::Null),
    };
    // A null target answers null (after a null input's `onNull`); any other is
    // checked BEFORE the input is: an unknown one fails beside a null input too
    // (measured 8.2.11, 2026-10-22).
    if is_null(&target) {
        return if is_null(&value) {
            on_null()
        } else {
            Ok(Bson::Null)
        };
    }
    let (code, subtype) = convert_target(&target)?;
    if matches!(value, Bson::Null) {
        return on_null();
    }
    let format = convert_format(spec, ctx)?;
    let big_endian = convert_byte_order(spec, ctx)?;
    // A string to binData, or binData to a string, has no default format:
    // mongod refuses the pair outright, and `onError` does not catch it.
    match (&value, code, format) {
        (Bson::String(_), 5, None) => return Err(missing_format("string", "binData")),
        (Bson::Binary(_), 2, None) => return Err(missing_format("binData", "string")),
        _ => {}
    }
    let opts = ConvOpts {
        format,
        big_endian,
        subtype,
    };
    match convert_with(&value, code, &opts) {
        Conv::Ok(v) => Ok(v),
        Conv::Failed => match spec.get("onError") {
            Some(on) => eval_field_value(on, ctx),
            None => Err(Fallback::Defer), // Python raises "$convert failed"
        },
        Conv::Named(fault) => match spec.get("onError") {
            Some(on) => eval_field_value(on, ctx),
            None => Err(fault),
        },
        Conv::Fatal(fault) => Err(fault),
        // `onError` catches an unsupported PAIR exactly as it catches a
        // conversion that failed -- probed 8.2.11, where
        // `{$convert: {input: ObjectId(), to: "int", onError: "E"}}` answers
        // "E". This arm ignored `onError` and deferred, so the one form that
        // exists to survive a bad conversion was the one that could not.
        Conv::Unsupported => match spec.get("onError") {
            Some(on) => eval_field_value(on, ctx),
            None => Err(unsupported_conversion(&value, code)),
        },
    }
}

/// `$toUUID`: `$convert` to binData subtype 4 in the `uuid` format, with no
/// `onError`. Measured 8.2.11, 2026-10-20: a UUID string, a subtype-4
/// binData (itself) and a number (its bytes, under subtype 4) all convert.
fn op_to_uuid(arg: &Bson, ctx: &Ctx) -> R {
    let arg = match arg {
        Bson::Array(a) if a.len() == 1 => &a[0],
        other => other,
    };
    let v = eval(arg, ctx)?;
    if matches!(v, Bson::Null | Bson::Undefined) {
        return Ok(Bson::Null);
    }
    let opts = ConvOpts {
        format: Some(BinFormat::Uuid),
        big_endian: false,
        subtype: 4,
    };
    match convert_with(&v, 5, &opts) {
        Conv::Ok(out) => Ok(out),
        Conv::Named(fault) | Conv::Fatal(fault) => Err(fault),
        Conv::Unsupported => Err(unsupported_conversion(&v, 5)),
        Conv::Failed => Err(Fallback::Defer),
    }
}

/// `$convert`'s `format`: how a string and a binData map to each other.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BinFormat {
    Auto,
    Base64,
    Base64Url,
    Hex,
    Utf8,
    Uuid,
}

/// The options `$convert` takes beyond `input` and `to`.
struct ConvOpts {
    format: Option<BinFormat>,
    big_endian: bool,
    /// The binData subtype `to` names (0 unless it says otherwise).
    subtype: u8,
}

const PLAIN_CONVERSION: ConvOpts = ConvOpts {
    format: Some(BinFormat::Auto),
    big_endian: false,
    subtype: 0,
};

fn missing_format(from: &str, to: &str) -> Fallback {
    Fallback::mongo(
        4341115,
        format!("Format must be speficied when converting from '{from}' to '{to}'"),
    )
}

/// `format`, evaluated: null or absent is none at all. Measured 8.2.11.
fn convert_format(spec: &Document, ctx: &Ctx) -> Result<Option<BinFormat>, Fallback> {
    let Some(e) = spec.get("format") else {
        return Ok(None);
    };
    match eval(e, ctx)? {
        Bson::Null | Bson::Undefined => Ok(None),
        Bson::String(f) => Ok(Some(match f.as_str() {
            "auto" => BinFormat::Auto,
            "base64" => BinFormat::Base64,
            "base64url" => BinFormat::Base64Url,
            "hex" => BinFormat::Hex,
            "utf8" => BinFormat::Utf8,
            "uuid" => BinFormat::Uuid,
            _ => {
                return Err(Fallback::mongo(
                    4341125,
                    format!("Invalid 'format' argument for $convert: {f}"),
                ))
            }
        })),
        other => Err(Fallback::mongo(
            4341114,
            format!(
                "$convert requires that 'format' be a string, found: {} with value {}",
                type_name(&other),
                crate::aggregate::render_value_compact(&other)
            ),
        )),
    }
}

/// `byteOrder`, evaluated: `true` for "big". Null or absent is little.
fn convert_byte_order(spec: &Document, ctx: &Ctx) -> Result<bool, Fallback> {
    let Some(e) = spec.get("byteOrder") else {
        return Ok(false);
    };
    match eval(e, ctx)? {
        Bson::Null | Bson::Undefined => Ok(false),
        Bson::String(o) if o == "little" => Ok(false),
        Bson::String(o) if o == "big" => Ok(true),
        Bson::String(o) => Err(Fallback::mongo(
            9130002,
            format!("Invalid 'byteOrder' argument for $convert: {o}"),
        )),
        other => Err(Fallback::mongo(
            9130001,
            format!(
                "$convert requires that 'byteOrder' be a string, found: {} with value {}",
                type_name(&other),
                crate::aggregate::render_value_compact(&other)
            ),
        )),
    }
}

/// `to`: a type name or code, or `{type, subtype}`. The subtype matters only
/// to binData and is checked only there; other keys are ignored.
fn convert_target(target: &Bson) -> Result<(i32, u8), Fallback> {
    let Bson::Document(d) = target else {
        return Ok((convert_target_code(target)?, 0));
    };
    let Some(t) = d.get("type") else {
        return Err(Fallback::mongo(
            9,
            "$convert's 'to' argument must be a string or number, but is missing",
        ));
    };
    let code = convert_target_code(t)?;
    let subtype = match d.get("subtype") {
        Some(s) if code == 5 => bindata_subtype(s)?,
        _ => 0,
    };
    Ok((code, subtype))
}

/// A binData subtype number: an integral number naming one of BSON's
/// subtypes (0 to 9, or a user-defined 128 to 255). Measured 8.2.11.
fn bindata_subtype(s: &Bson) -> Result<u8, Fallback> {
    let n: f64 = match s {
        Bson::Int32(n) => f64::from(*n),
        Bson::Int64(n) => *n as f64,
        Bson::Double(d) => *d,
        Bson::Decimal128(_) => decimal_as_f64(s).unwrap_or(f64::NAN),
        other => {
            return Err(Fallback::mongo(
                4341108,
                format!(
                    "For BinData, $convert's 'subtype' argument must be a number, but is {}",
                    type_name(other)
                ),
            ))
        }
    };
    if n.fract() != 0.0 || !n.is_finite() {
        return Err(Fallback::mongo(
            4341106,
            "In $convert, numeric 'subtype' argument is not an integer",
        ));
    }
    if (0.0..=9.0).contains(&n) || (128.0..=255.0).contains(&n) {
        return Ok(n as u8);
    }
    Err(Fallback::mongo(
        4341107,
        format!(
            "In $convert, numeric value for 'subtype' does not correspond to a BinData type: {}",
            n as i64
        ),
    ))
}

/// One conversion with `$convert`'s options: the binData pairs here, and
/// everything else through [`convert_value`].
fn convert_with(value: &Bson, code: i32, opts: &ConvOpts) -> Conv {
    match (value, code) {
        (Bson::Binary(b), 5) => {
            if u8::from(b.subtype) == opts.subtype {
                Conv::Ok(value.clone())
            } else {
                Conv::Named(Fallback::mongo(
                    241,
                    "Conversions between different BinData subtypes are not supported",
                ))
            }
        }
        (Bson::String(text), 5) => {
            let format = opts.format.unwrap_or(BinFormat::Auto);
            let decoded = if (format == BinFormat::Uuid) != (opts.subtype == 4) {
                Err("Only the 'uuid' format is allowed with the UUID subtype".to_string())
            } else {
                decode_bindata_string(text, format)
            };
            match decoded {
                Ok(bytes) => Conv::Ok(make_binary(opts.subtype, bytes)),
                Err(reason) => Conv::Named(Fallback::mongo(
                    241,
                    format!(
                        "Failed to parse BinData '{text}' in $convert with no onError value: \
                         {reason}"
                    ),
                )),
            }
        }
        (Bson::Int32(n), 5) => Conv::Ok(make_binary(
            opts.subtype,
            ordered(n.to_le_bytes().to_vec(), opts.big_endian),
        )),
        (Bson::Int64(n), 5) => Conv::Ok(make_binary(
            opts.subtype,
            ordered(n.to_le_bytes().to_vec(), opts.big_endian),
        )),
        (Bson::Double(d), 5) => Conv::Ok(make_binary(
            opts.subtype,
            ordered(d.to_le_bytes().to_vec(), opts.big_endian),
        )),
        (_, 5) => Conv::Unsupported,
        (Bson::Binary(b), 2) => {
            let sub = u8::from(b.subtype);
            match encode_bindata_string(sub, &b.bytes, opts.format.unwrap_or(BinFormat::Auto)) {
                Ok(text) => Conv::Ok(Bson::String(text)),
                Err(reason) => {
                    let hex: String = b.bytes.iter().map(|c| format!("{c:02X}")).collect();
                    Conv::Named(Fallback::mongo(
                        241,
                        format!(
                            "Failed to convert 'BinData({sub}, \"{hex}\")' to string in \
                             $convert with no onError value: {reason}"
                        ),
                    ))
                }
            }
        }
        // binData read as a number: `byteOrder` says which end is first. A
        // length no number has is left alone, so the error shows the bytes as
        // given.
        (Bson::Binary(b), 1 | 16 | 18)
            if opts.big_endian && matches!(b.bytes.len(), 1 | 2 | 4 | 8) =>
        {
            let mut reversed = b.clone();
            reversed.bytes.reverse();
            convert_value(&Bson::Binary(reversed), code)
        }
        _ => convert_value(value, code),
    }
}

fn ordered(mut bytes: Vec<u8>, big_endian: bool) -> Vec<u8> {
    if big_endian {
        bytes.reverse();
    }
    bytes
}

fn make_binary(subtype: u8, bytes: Vec<u8>) -> Bson {
    Bson::Binary(bson::Binary {
        subtype: bson::spec::BinarySubtype::from(subtype),
        bytes,
    })
}

/// A string read as binData bytes in `format`, with mongod's reasons for a
/// string that does not parse. Measured 8.2.11, 2026-10-20.
fn decode_bindata_string(text: &str, format: BinFormat) -> Result<Vec<u8>, String> {
    match format {
        BinFormat::Auto => Err("Invalid format 'auto'".to_string()),
        BinFormat::Utf8 => Ok(text.as_bytes().to_vec()),
        BinFormat::Base64 => base64_decode(text, false),
        BinFormat::Base64Url => base64_decode(text, true),
        BinFormat::Hex => {
            let b = text.as_bytes();
            if b.len() % 2 == 1 {
                return Err("Hex blob with odd digit count".to_string());
            }
            b.chunks(2)
                .map(|pair| {
                    let digit = |c: u8| {
                        (c as char).to_digit(16).ok_or_else(|| {
                            format!("The character \\x{c:02x} failed to parse from hex.")
                        })
                    };
                    Ok((digit(pair[0])? * 16 + digit(pair[1])?) as u8)
                })
                .collect()
        }
        BinFormat::Uuid => parse_uuid(text).ok_or_else(|| format!("Invalid UUID string: {text}")),
    }
}

/// The canonical 8-4-4-4-12 hex form, either case; nothing else.
fn parse_uuid(text: &str) -> Option<Vec<u8>> {
    let b = text.as_bytes();
    if b.len() != 36 || [8, 13, 18, 23].iter().any(|&i| b[i] != b'-') {
        return None;
    }
    let digits: Vec<u8> = b.iter().copied().filter(|c| *c != b'-').collect();
    if digits.len() != 32 {
        return None;
    }
    digits
        .chunks(2)
        .map(|p| {
            let hi = (p[0] as char).to_digit(16)?;
            let lo = (p[1] as char).to_digit(16)?;
            Some((hi * 16 + lo) as u8)
        })
        .collect()
}

/// mongod's base64 reader. Standard base64 must come in whole quartets
/// ("invalid base64"); base64url may drop its padding, but a lone trailing
/// character is still "invalid base64". Padding only at the end, and only
/// as much as a quartet's tail allows.
fn base64_decode(text: &str, url: bool) -> Result<Vec<u8>, String> {
    let b = text.as_bytes();
    if (!url && !b.len().is_multiple_of(4)) || (url && b.len() % 4 == 1) {
        return Err("invalid base64".to_string());
    }
    let bad = || "Invalid base64 character".to_string();
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => u32::from(c - b'A'),
            b'a'..=b'z' => u32::from(c - b'a') + 26,
            b'0'..=b'9' => u32::from(c - b'0') + 52,
            b'+' if !url => 62,
            b'/' if !url => 63,
            b'-' if url => 62,
            b'_' if url => 63,
            _ => return None,
        })
    };
    let mut out = Vec::with_capacity(b.len() / 4 * 3);
    let quartets = b.len().div_ceil(4);
    for (qi, quad) in b.chunks(4).enumerate() {
        let last = qi + 1 == quartets;
        let pad = quad.iter().rev().take_while(|c| **c == b'=').count();
        if pad > 2 || (pad > 0 && !last) {
            return Err(bad());
        }
        let data = &quad[..quad.len() - pad];
        if data.len() < 2 {
            return Err(bad());
        }
        let mut n = 0u32;
        for (i, c) in data.iter().enumerate() {
            n |= value(*c).ok_or_else(bad)? << (18 - 6 * i);
        }
        let take = data.len() - 1;
        for i in 0..take {
            out.push((n >> (16 - 8 * i)) as u8);
        }
    }
    Ok(out)
}

/// binData bytes as a string in `format`. `auto` is the UUID form for a
/// 16-byte subtype 4 and base64 for everything else. Measured 8.2.11.
fn encode_bindata_string(subtype: u8, bytes: &[u8], format: BinFormat) -> Result<String, String> {
    let uuid = || {
        if subtype != 4 || bytes.len() != 16 {
            return Err("BinData does not represent a valid UUID".to_string());
        }
        let hex: String = bytes.iter().map(|c| format!("{c:02x}")).collect();
        Ok(format!(
            "{}-{}-{}-{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        ))
    };
    match format {
        BinFormat::Auto if subtype == 4 && bytes.len() == 16 => uuid(),
        BinFormat::Auto | BinFormat::Base64 => Ok(base64_encode(bytes)),
        BinFormat::Base64Url => Ok(base64_encode(bytes)
            .trim_end_matches('=')
            .replace('+', "-")
            .replace('/', "_")),
        BinFormat::Hex => Ok(bytes.iter().map(|c| format!("{c:02X}")).collect()),
        BinFormat::Utf8 => std::str::from_utf8(bytes)
            .map(str::to_string)
            .map_err(|_| "BinData does not represent a valid UTF-8 string".to_string()),
        BinFormat::Uuid => uuid(),
    }
}

/// BSON's types by number and by the name mongod gives them (0 is
/// "missing"). Every one is a valid `$convert` target; the ones it cannot
/// convert to are 241 "Unsupported conversion" (measured 8.2.11, 2026-10-22).
const BSON_TYPE_NAMES: &[(i32, &str)] = &[
    (-1, "minKey"),
    (0, "missing"),
    (1, "double"),
    (2, "string"),
    (3, "object"),
    (4, "array"),
    (5, "binData"),
    (6, "undefined"),
    (7, "objectId"),
    (8, "bool"),
    (9, "date"),
    (10, "null"),
    (11, "regex"),
    (12, "dbPointer"),
    (13, "javascript"),
    (14, "symbol"),
    (15, "javascriptWithScope"),
    (16, "int"),
    (17, "timestamp"),
    (18, "long"),
    (19, "decimal"),
    (127, "maxKey"),
];

/// A `$convert` target, as mongod reads it: a type name (2 "Unknown type
/// name"), or a number that is an int32 (9 "not an integer") naming a BSON
/// type (9 "does not correspond"); anything else is 9 "must be a string or
/// number". Measured 8.2.11, 2026-10-22.
fn convert_target_code(target: &Bson) -> Result<i32, Fallback> {
    let number = match target {
        Bson::String(s) => {
            return BSON_TYPE_NAMES
                .iter()
                .find(|(_, name)| name == s)
                .map(|(code, _)| *code)
                .ok_or_else(|| Fallback::mongo(2, format!("Unknown type name: {s}")));
        }
        Bson::Int32(n) => f64::from(*n),
        Bson::Int64(n) => *n as f64,
        Bson::Double(d) => *d,
        Bson::Decimal128(_) => decimal_as_f64(target).unwrap_or(f64::NAN),
        other => {
            return Err(Fallback::mongo(
                9,
                format!(
                    "$convert's 'to' argument must be a string or number, but is {}",
                    type_name(other)
                ),
            ))
        }
    };
    if !number.is_finite() || number.fract() != 0.0 || number.abs() > f64::from(i32::MAX) {
        return Err(Fallback::mongo(
            9,
            "In $convert, numeric 'to' argument is not an integer",
        ));
    }
    let code = number as i32;
    if BSON_TYPE_NAMES.iter().any(|(c, _)| *c == code) {
        Ok(code)
    } else {
        Err(Fallback::mongo(
            9,
            format!(
                "In $convert, numeric value for 'to' does not correspond to a BSON type: {code}"
            ),
        ))
    }
}

/// mongod's numeric-string syntax, which is C's `strtod` and NOT the host
/// language's number parser. `str::parse` (like Python's `float()`) accepts
/// things mongod refuses -- leading/trailing whitespace above all -- so these
/// gates run BEFORE any parse. Mirrors `expressions.py::_STRICT_*_RE`.
fn strict_int_syntax(v: &str) -> bool {
    let body = v.strip_prefix(['+', '-']).unwrap_or(v);
    !body.is_empty() && body.bytes().all(|c| c.is_ascii_digit())
}

/// How much of `v` C's `strtod` would consume, in bytes. Used both as the
/// whole-string gate (`consumed == v.len()`) and to tell mongod's two "not a
/// number" reasons apart: nothing consumed at all versus a valid prefix with
/// junk after it.
fn strtod_prefix_len(v: &str) -> usize {
    let b = v.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let rest = &v[i..];
    let low = rest.to_ascii_lowercase();
    for word in ["infinity", "inf", "nan"] {
        if low.starts_with(word) {
            return i + word.len();
        }
    }
    let start_digits = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let int_digits = i - start_digits;
    let mut frac_digits = 0;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
            frac_digits += 1;
        }
    }
    if int_digits == 0 && frac_digits == 0 {
        return 0; // strtod consumed nothing, not even the sign
    }
    // An exponent counts only if it is complete: "1e" consumes just "1".
    let before_exp = i;
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        let exp_start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            return before_exp;
        }
    }
    i
}

fn strict_float_syntax(v: &str) -> bool {
    !v.is_empty() && strtod_prefix_len(v) == v.len()
}

/// mongod's hexadecimal gate is a LITERAL `startsWith("0x")` -- lower-case
/// only, and with no sign allowed before it. Probed 8.2.11 (2026-09-01):
/// `"0x10"` is "Illegal hexadecimal input", while `"0X10"`, `"-0x10"` and
/// `"+0x10"` all slip past and go to the ordinary per-target parser.
fn hex_prefixed(v: &str) -> bool {
    v.starts_with("0x")
}

/// C99 hexadecimal-FLOAT syntax, which `strtod` reads and `f64::from_str` does
/// not. Only reachable for the spellings [`hex_prefixed`] lets through, and
/// mongod really does convert those: `$toDouble: "0X1f"` is 31.0 and `"-0x10"`
/// is -16.0. Refusing them was a wrong ANSWER, not just a wrong message.
fn parse_hex_float(v: &str) -> Option<f64> {
    let (neg, body) = match v.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, v.strip_prefix('+').unwrap_or(v)),
    };
    let body = body
        .strip_prefix("0x")
        .or_else(|| body.strip_prefix("0X"))?;
    let (digits, exp) = match body.find(['p', 'P']) {
        Some(i) => (&body[..i], body[i + 1..].parse::<i32>().ok()?),
        None => (body, 0),
    };
    let (int_part, frac_part) = match digits.split_once('.') {
        Some((a, b)) => (a, b),
        None => (digits, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }
    let mut value = 0.0f64;
    for c in int_part.chars() {
        value = value * 16.0 + c.to_digit(16)? as f64;
    }
    let mut scale = 1.0f64 / 16.0;
    for c in frac_part.chars() {
        value += c.to_digit(16)? as f64 * scale;
        scale /= 16.0;
    }
    value *= 2f64.powi(exp);
    Some(if neg { -value } else { value })
}

/// The spellings that legitimately MEAN infinity, so an infinite parse result
/// is the answer rather than an out-of-range failure.
fn spells_infinity(v: &str) -> bool {
    let body = v.strip_prefix(['+', '-']).unwrap_or(v).to_ascii_lowercase();
    body == "inf" || body == "infinity"
}

/// mongod's ConversionFailure for an unreadable numeric string. Two shapes,
/// both probed on 8.2.11 (2026-09-01); the operator is always named `$convert`
/// even when the caller wrote `$toInt`, because mongod routes every conversion
/// through it. Mirrors `expressions.py::_number_parse_error`.
fn number_parse_error(value: &str, reason: &str) -> Fallback {
    let message = if reason == HEX_REASON {
        format!("Illegal hexadecimal input in $convert with no onError value: {value}")
    } else {
        format!("Failed to parse number '{value}' in $convert with no onError value: {reason}")
    };
    Fallback::mongo(241, message)
}

const HEX_REASON: &str = "<hex>";

/// The reasons are NOT the same set per target -- int says "No digits" where
/// double says "Empty string", double alone separates "consumed nothing" from
/// "consumed a prefix", and decimal has only the one. That asymmetry is
/// mongod's, measured, not a simplification here.
fn parse_int_string(value: &str) -> Result<i128, Fallback> {
    if value.is_empty() {
        return Err(number_parse_error(value, "No digits"));
    }
    if hex_prefixed(value) {
        return Err(number_parse_error(value, HEX_REASON));
    }
    if !strict_int_syntax(value) {
        return Err(number_parse_error(value, "Did not consume whole string."));
    }
    value.parse::<i128>().map_err(|_| Fallback::Defer) // past i128 -> Python
}

/// Gate a string for the DECIMAL target. Decimal has only one failure reason
/// beyond the empty and hex cases -- unlike double, it does not separate "did
/// not consume any digits" from "did not consume whole string". That asymmetry
/// is mongod's, measured on 8.2.11 (2026-09-01), and it is also why decimal
/// does NOT get the hex-float acceptance double has: `$toDecimal: "0X1f"` is a
/// failure where `$toDouble: "0X1f"` is 31.0.
fn parse_decimal_string(value: &str) -> Result<(), Fallback> {
    if value.is_empty() {
        return Err(number_parse_error(value, "Empty string"));
    }
    if hex_prefixed(value) {
        return Err(number_parse_error(value, HEX_REASON));
    }
    if !strict_float_syntax(value) {
        return Err(number_parse_error(
            value,
            "Failed to parse string to decimal",
        ));
    }
    Ok(())
}

fn parse_float_string(value: &str) -> Result<f64, Fallback> {
    if value.is_empty() {
        return Err(number_parse_error(value, "Empty string"));
    }
    if value.starts_with(char::is_whitespace) {
        return Err(number_parse_error(value, "Leading whitespace"));
    }
    if hex_prefixed(value) {
        return Err(number_parse_error(value, HEX_REASON));
    }
    if !strict_float_syntax(value) {
        if let Some(hex) = parse_hex_float(value) {
            return Ok(hex);
        }
        return Err(number_parse_error(
            value,
            if strtod_prefix_len(value) == 0 {
                "Did not consume any digits"
            } else {
                "Did not consume whole string."
            },
        ));
    }
    // Rust's `f64::from_str` accepts exactly this syntax once the gates above
    // have passed, and both engines land on the same libm-rounded value.
    let parsed = value.parse::<f64>().map_err(|_| Fallback::Defer)?;
    // `strtod` reports a magnitude it cannot represent as a RANGE error rather
    // than saturating: `$toDouble: "1e400"` is a 241, not `inf`.
    if parsed.is_infinite() && !spells_infinity(value) {
        return Err(number_parse_error(value, "Out of range"));
    }
    // And one too SMALL for a normal double: a subnormal result, or zero from
    // a string with a non-zero digit, is `strtod`'s ERANGE too -- `"1e-400"`,
    // `"4.9e-324"` and `"2.2250738585072011e-308"` are 241, the smallest
    // normal `"2.2250738585072014e-308"` parses (measured 8.2.11, 2026-10-22).
    // Microsoft's C runtime, which the Windows build's `strtod` is, reports
    // only the underflow to zero: mongod 8.2.11 for Windows converts `"4.9e-324"`
    // to `5e-324` and `"2.2250738585072011e-308"` to its subnormal, and
    // refuses `"1e-400"` (RM-10040).
    let mantissa = value.split(['e', 'E']).next().unwrap_or("");
    let underflowed = if parsed == 0.0 {
        mantissa.bytes().any(|b| (b'1'..=b'9').contains(&b))
    } else {
        !cfg!(target_env = "msvc") && parsed.abs() < f64::MIN_POSITIVE
    };
    if underflowed {
        return Err(number_parse_error(value, "Out of range"));
    }
    Ok(parsed)
}

/// A `Decimal128` as the nearest `f64`, via its own string rendering.
///
/// `to_string` emits `NaN` / `Infinity` / `-Infinity`, which Rust's `f64`
/// parser does not accept in that spelling, so they are mapped explicitly.
///
/// **This SATURATES, and is therefore never a classifier.** decimal128's range
/// is far wider than `f64`'s, so a finite `Decimal128("1E+6144")` comes back as
/// `f64::INFINITY` and a finite `Decimal128("1E-6176")` as `0.0`. Asking this
/// function "is the argument infinite?" or "is it zero?" answered YES for
/// ordinary finite decimals and put six operators onto the wrong branch. Use
/// `decimal_is_special` / `decimal_is_zero`, which read the decimal itself.
fn decimal_as_f64(v: &Bson) -> Option<f64> {
    let Bson::Decimal128(d) = v else { return None };
    let text = d.to_string();
    match text.as_str() {
        t if t.eq_ignore_ascii_case("nan") || t.eq_ignore_ascii_case("-nan") => Some(f64::NAN),
        t if t.eq_ignore_ascii_case("infinity") => Some(f64::INFINITY),
        t if t.eq_ignore_ascii_case("-infinity") => Some(f64::NEG_INFINITY),
        t => t.parse::<f64>().ok(),
    }
}

/// The `f64` behind a `Decimal128` that is NaN or ±Infinity, or `None` for a
/// FINITE decimal.
///
/// The special values carry no precision, so an operator can answer them with
/// ordinary `f64` arithmetic and hand back a `Decimal128` -- no 34-digit
/// decimal math needed. A finite decimal still defers: `$sqrt(Decimal("2.5"))`
/// is `1.581138830084189665999446772216359` on mongod and reproducing that
/// needs real decimal transcendentals.
fn decimal_special_f64(v: &Bson) -> Option<f64> {
    // Classified from the decimal's own text, NOT from `decimal_as_f64`: that
    // saturates, so a finite `Decimal128("1E+6144")` looked infinite here and
    // `$degreesToRadians` answered `Infinity` where mongod answers
    // `1.745329251994329576923690768488613E+6142` (measured 8.2.11, 2026-09-07).
    let Bson::Decimal128(d) = v else { return None };
    let text = d.to_string();
    let low = text.to_ascii_lowercase();
    if low.contains("nan") {
        return Some(f64::NAN);
    }
    if low.contains("inf") {
        return Some(if text.starts_with('-') {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        });
    }
    None
}

/// Whether a `Decimal128` is NaN or an infinity -- read from the decimal, so a
/// large FINITE decimal is not mistaken for one.
fn decimal_is_special(v: &Bson) -> bool {
    decimal_special_f64(v).is_some()
}

/// `Decimal128("NaN")` / `("Infinity")` / `("-Infinity")` for a non-finite `f64`.
///
/// mongod keeps the argument's type through these operators, so a decimal in
/// gives a decimal out -- `$sqrt(Decimal128("Infinity"))` is
/// `Decimal128("Infinity")`, not the double.
fn decimal_special_bson(f: f64) -> Bson {
    use std::str::FromStr;
    let text = if f.is_nan() {
        "NaN"
    } else if f > 0.0 {
        "Infinity"
    } else {
        "-Infinity"
    };
    bson::Decimal128::from_str(text)
        .map(Bson::Decimal128)
        .unwrap_or(Bson::Double(f))
}

/// `Decimal128("0")` -- what `$exp` of a Decimal `-Infinity` answers.
fn decimal_zero_bson() -> Bson {
    use std::str::FromStr;
    bson::Decimal128::from_str("0")
        .map(Bson::Decimal128)
        .unwrap_or(Bson::Double(0.0))
}

/// Whether a `Decimal128` is large enough that `f64` holds it as a NORMAL
/// value -- IEEE's "tininess after rounding", which is what mongod reports.
///
/// The boundary is NOT `f64::MIN_POSITIVE` and NOT `is_normal()` on the parsed
/// double. Tininess is decided by rounding the exact value to a 53-bit
/// significand with an UNBOUNDED exponent and asking whether THAT is below
/// `2^-1022`, so the cut sits a quarter of a subnormal ULP below `f64::MIN_POSITIVE`,
/// at exactly `2^-1022 - 2^-1076`. A plain `parse::<f64>()` cannot see it:
/// subnormal spacing is twice as coarse, so every value in
/// `[2^-1022 - 2^-1075, 2^-1022)` parses UP to `f64::MIN_POSITIVE` and looks
/// normal, while mongod refuses the lower half of that band.
///
/// Bisected against 8.2.11 on 2026-09-07: `2.2250738585072012595738212570267910E-308`
/// converts and `…569813160E-308` is a 241, and the cut between them is
/// `2^-1022 - 2^-1076` to every digit measured.
///
/// The constant is that cut TRUNCATED to decimal128's 34 digits, and the test is
/// STRICTLY greater: the real cut lies between this truncation and the next
/// 34-digit value, so no representable argument can fall in the gap.
fn decimal_reaches_normal_double(v: &Bson) -> bool {
    const MIN_NORMAL_CUT: &str = "2.225073858507201259573821257020768E-308";
    let (Some(x), Some(cut)) = (
        crate::decimal::from_bson(v),
        crate::decimal::parse(MIN_NORMAL_CUT),
    ) else {
        return false;
    };
    crate::decimal::cmp_abs(&x, &cut) == Some(std::cmp::Ordering::Greater)
}

/// Whether a `Decimal128` is NEGATIVE zero. `f64` loses the distinction the
/// moment it is compared (`-0.0 == 0.0`), so this reads the decimal's own text.
fn decimal_is_negative_zero(v: &Bson) -> bool {
    matches!(v, Bson::Decimal128(d) if d.to_string().starts_with('-'))
}

/// Whether a `Decimal128` is zero -- of EITHER sign, since `$toBool` of
/// `Decimal128("-0")` is false.
fn decimal_is_zero(v: &Bson) -> bool {
    // The COEFFICIENT decides, not an `f64` round-trip: `Decimal128("1E-6176")`
    // underflows to `0.0` as a double, so `$toBool` of it answered `false`
    // where mongod answers `true` (measured 8.2.11, 2026-09-07).
    matches!(crate::decimal::from_bson(v), Some(crate::decimal::Dec::Fin { coeff, .. })
        if coeff.iter().all(|c| *c == 0))
}

/// The target-type name mongod prints in a conversion error, from the numeric
/// `to` code `$convert` takes.
fn conversion_target_name(code: i32) -> &'static str {
    BSON_TYPE_NAMES
        .iter()
        .find(|(c, _)| *c == code)
        .map_or("unknown", |(_, name)| name)
}

/// mongod's `241` for a `binData` whose byte length no numeric target accepts.
///
/// The rendering is mongod's own: subtype, then the bytes as UPPERCASE hex in
/// quotes, then the length. Measured 8.2.11, 2026-09-08.
fn bindata_length_error(sub_type: u8, bytes: &[u8]) -> Fallback {
    let hex: String = bytes.iter().map(|b| format!("{b:02X}")).collect();
    Fallback::mongo(
        241,
        format!(
            "Failed to convert 'BinData({sub_type}, \"{hex}\")' to number in \
             $convert because of invalid length: {}",
            bytes.len()
        ),
    )
}

/// A `binData`'s bytes as a LITTLE-ENDIAN two's-complement integer: `BinData(0, "FF")` is -1 (measured 8.2.11, 2026-10-20).
///
/// Only 1, 2, 4 and 8 bytes are accepted, and the target narrows it further:
/// `$toInt` takes 1 / 2 / 4 and `$toLong` 1 / 2 / 4 / 8. Little-endian is
/// measured, not assumed -- `BinData(0, "01020304")` is `67305985`
/// (`0x04030201`), not `16909060`.
fn bindata_as_int(bytes: &[u8]) -> Option<i128> {
    match bytes.len() {
        1 => Some(i128::from(bytes[0] as i8)),
        2 => Some(i128::from(i16::from_le_bytes([bytes[0], bytes[1]]))),
        4 => Some(i128::from(i32::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3],
        ]))),
        8 => Some(i128::from(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]) as i64)),
        _ => None,
    }
}

/// mongod's `241` for a pair of types it will not convert between.
///
/// `Conv::Unsupported` used to reach the wire as `Fallback::Defer`, i.e. "the
/// Rust server does not support `$toInt`" for what is really an ObjectId that
/// no server converts. 40 shapes in the expression sweep.
fn unsupported_conversion(value: &Bson, code: i32) -> Fallback {
    Fallback::mongo(
        241,
        format!(
            "Unsupported conversion from {} to {} in $convert with no onError value",
            crate::query::bson_type_name(value),
            conversion_target_name(code),
        ),
    )
}

/// mongod's `241` for a value too large for the target integer type.
///
/// The tail is the SOURCE rendered, and only for the types that have a
/// rendering: a double prints in C++ `%g` form (`3e+09`), a decimal its own
/// (`1E+40`), and an int or long prints NOTHING -- the message ends on a bare
/// `": "`. Probed 8.2.11 (2026-09-02); the empty tail is mongod's, not a
/// truncation here.
fn overflow_conversion(value: &Bson) -> Fallback {
    let rendered = match value {
        Bson::Double(d) => format_double_g(*d),
        Bson::Decimal128(d) => d.to_string(),
        _ => String::new(),
    };
    Fallback::mongo(
        241,
        format!(
            "Conversion would overflow target type in $convert with no onError \
             value: {rendered}"
        ),
    )
}

/// mongod's `241` for a NaN or infinite double aimed at an integer type. It
/// names WHICH, and mentions no target type -- two messages, probed 8.2.11.
fn nonfinite_conversion(d: f64) -> Fallback {
    Fallback::mongo(
        241,
        format!(
            "Attempt to convert {} value to integer type in $convert with no onError value",
            if d.is_nan() { "NaN" } else { "infinity" }
        ),
    )
}

fn convert_value(value: &Bson, code: i32) -> Conv {
    // A string that is not UTF-8 (RM-222) converts as a string: to a string
    // it is itself, to a bool true, to a date through timelib's byte parser,
    // and to anything else by parsing its text -- which fails, as on mongod.
    // The message then quotes the string's bytes (escaped here; the reply
    // writes them back), and an ObjectId's length is counted in bytes, as
    // mongod counts it (measured 8.2.11, 2026-10-27).
    if let Some(b) = invalid_utf8(value) {
        let lossy = String::from_utf8_lossy(b).into_owned();
        return match code {
            2 => Conv::Ok(value.clone()),
            8 => Conv::Ok(Bson::Boolean(true)),
            9 => match free_form_date(b, None) {
                Ok(ms) => Conv::Ok(Bson::DateTime(bson::DateTime::from_millis(ms))),
                Err(FreeFormError::Conversion(msg)) => Conv::Named(Fallback::mongo(241, msg)),
                Err(FreeFormError::Other(f)) => Conv::Named(f),
            },
            _ => match convert_value(&Bson::String(lossy.clone()), code) {
                Conv::Named(Fallback::Mongo {
                    code,
                    message,
                    folded,
                    exec,
                    bare,
                }) => {
                    let quoted = format!("'{}'", crate::bsondoc::message_escape(b));
                    let mut message = message.replacen(&format!("'{lossy}'"), &quoted, 1);
                    let chars = format!("found {}", lossy.chars().count());
                    if message.ends_with(&chars) {
                        message.truncate(message.len() - chars.len());
                        message.push_str(&format!("found {}", b.len()));
                    }
                    Conv::Named(Fallback::Mongo {
                        code,
                        message,
                        folded,
                        exec,
                        bare,
                    })
                }
                other => other,
            },
        };
    }
    match code {
        // double
        1 => match value {
            Bson::Boolean(b) => Conv::Ok(Bson::Double(if *b { 1.0 } else { 0.0 })),
            Bson::Int32(n) => Conv::Ok(Bson::Double(*n as f64)),
            Bson::Int64(n) => Conv::Ok(Bson::Double(*n as f64)),
            Bson::Double(_) => Conv::Ok(value.clone()),
            Bson::String(s) => match parse_float_string(s) {
                Ok(d) => Conv::Ok(Bson::Double(d)),
                Err(Fallback::Defer) => Conv::Unsupported,
                Err(e) => Conv::Named(e),
            },
            // NaN and the infinities convert as themselves (probed 8.2.11:
            // `$toDouble` of `Decimal128("Infinity")` is `inf`), and so does a
            // zero of either sign. Every OTHER decimal converts only when the
            // correctly-rounded double is NORMAL: mongod raises 241 both when
            // the magnitude overflows `f64` AND when it lands on a subnormal,
            // so `Decimal128("4.9E-324")` -- representable as a subnormal
            // double -- is still a 241. Boundaries measured on 8.2.11
            // (2026-09-07): `2.2250738585072013E-308` converts and
            // `…012E-308` does not; `1.7976931348623158E+308` converts and
            // `1.797693134862315808E+308` does not. Saturating to `inf` / `0.0`
            // here was a silently wrong VALUE where mongod errors.
            Bson::Decimal128(_) => match decimal_as_f64(value) {
                Some(d) if d.is_nan() || d.is_infinite() => {
                    if decimal_is_special(value) {
                        Conv::Ok(Bson::Double(d))
                    } else {
                        Conv::Named(overflow_conversion(value))
                    }
                }
                // A true zero keeps its sign.
                Some(d) if decimal_is_zero(value) => Conv::Ok(Bson::Double(d)),
                Some(d) if decimal_reaches_normal_double(value) => Conv::Ok(Bson::Double(d)),
                Some(_) => Conv::Named(overflow_conversion(value)),
                None => Conv::Unsupported,
            },
            // binData's BYTES are the float's own representation -- 4 bytes are
            // an `f32` widened, 8 an `f64`. Nothing is parsed and no other
            // length is accepted (`$toInt` takes 1 and 2, this does not).
            // Measured 8.2.11, 2026-09-08.
            Bson::Binary(b) => match b.bytes.len() {
                4 => Conv::Ok(Bson::Double(f64::from(f32::from_le_bytes([
                    b.bytes[0], b.bytes[1], b.bytes[2], b.bytes[3],
                ])))),
                8 => Conv::Ok(Bson::Double(f64::from_le_bytes([
                    b.bytes[0], b.bytes[1], b.bytes[2], b.bytes[3], b.bytes[4], b.bytes[5],
                    b.bytes[6], b.bytes[7],
                ]))),
                _ => Conv::Named(bindata_length_error(b.subtype.into(), &b.bytes)),
            },
            // A date is its epoch milliseconds. mongod converts it to double,
            // long and decimal but REFUSES int (241) -- so this cannot be
            // folded into one "numeric" arm.
            Bson::DateTime(dt) => Conv::Ok(Bson::Double(dt.timestamp_millis() as f64)),
            _ => Conv::Unsupported,
        },
        // objectId
        7 => match value {
            Bson::ObjectId(_) => Conv::Ok(value.clone()),
            Bson::String(text) => match text.parse::<bson::oid::ObjectId>() {
                Ok(oid) => Conv::Ok(Bson::ObjectId(oid)),
                // mongod reports the LENGTH only when the length is actually
                // wrong; a 24-character string holding a non-hex character
                // names that CHARACTER instead (probed 8.2.11) -- "expected 24
                // but found 24" is a sentence the server never says.
                Err(_) => {
                    let count = text.chars().count();
                    let reason = match text.chars().find(|c| !c.is_ascii_hexdigit()) {
                        Some(bad) if count == 24 => {
                            format!("Invalid character found in hex string: {bad}")
                        }
                        _ => format!(
                            "Invalid string length for parsing to OID, expected 24 but \
                             found {count}"
                        ),
                    };
                    Conv::Named(Fallback::mongo(
                        241,
                        format!(
                            "Failed to parse objectId '{text}' in $convert with no \
                             onError value: {reason}"
                        ),
                    ))
                }
            },
            _ => Conv::Unsupported,
        },
        // string
        2 => match to_string_value(value) {
            Ok(Some(text)) => Conv::Ok(Bson::String(text)),
            Err(fault) => Conv::Fatal(fault),
            // Binary wants a base64 encoder this crate does not carry, and
            // JavaScript is a ConversionFailure mongod names -- both to Python.
            Ok(None) => Conv::Unsupported,
        },
        // bool — non-(bool/int/double/string/Decimal128) is truthy.
        8 => match value {
            Bson::Boolean(_) => Conv::Ok(value.clone()),
            Bson::Int32(n) => Conv::Ok(Bson::Boolean(*n != 0)),
            Bson::Int64(n) => Conv::Ok(Bson::Boolean(*n != 0)),
            Bson::Double(d) => Conv::Ok(Bson::Boolean(*d != 0.0)),
            // Every string is true, the EMPTY one included (probed 8.2.11).
            // `op_to_bool` above already had this rule and cited the probe;
            // THIS copy still had Python's own truthiness (`!s.is_empty()`),
            // so `$toBool: ""` and `$convert: {input: "", to: "bool"}` -- the
            // same operation -- disagreed with each other inside one engine.
            Bson::String(_) => Conv::Ok(Bson::Boolean(true)),
            // Zero (either sign) is false; EVERYTHING else is true, NaN and
            // the infinities included -- probed 8.2.11, where `$toBool` of
            // `Decimal128("NaN")` is `true`, not an error and not false.
            Bson::Decimal128(_) => Conv::Ok(Bson::Boolean(!decimal_is_zero(value))),
            _ => Conv::Ok(Bson::Boolean(true)),
        },
        // int (16) / long (18)
        16 | 18 => match value {
            // Epoch milliseconds -- but only for the LONG target. `$toInt` of a
            // date is `241 Unsupported conversion from date to int`, probed.
            Bson::DateTime(dt) if code == 18 => Conv::Ok(Bson::Int64(dt.timestamp_millis())),
            // binData is REINTERPRETED as a little-endian integer, not parsed:
            // `BinData(0, "7A")` is `122`. `$toInt` takes 1 / 2 / 4 bytes and
            // `$toLong` also 8; every other length is a length error, and the
            // subtype is ignored. Measured 8.2.11, 2026-09-08.
            Bson::Binary(b) => {
                let ok = matches!(b.bytes.len(), 1 | 2 | 4) || (code == 18 && b.bytes.len() == 8);
                match ok.then(|| bindata_as_int(&b.bytes)).flatten() {
                    Some(n) => match wrap_int(n, code) {
                        Conv::Failed => Conv::Named(overflow_conversion(value)),
                        other => other,
                    },
                    None => Conv::Named(bindata_length_error(b.subtype.into(), &b.bytes)),
                }
            }
            Bson::Boolean(b) => match wrap_int(i128::from(*b), code) {
                Conv::Failed => Conv::Named(overflow_conversion(value)),
                other => other,
            },
            Bson::Int32(n) => match wrap_int(*n as i128, code) {
                Conv::Failed => Conv::Named(overflow_conversion(value)),
                other => other,
            },
            Bson::Int64(n) => match wrap_int(*n as i128, code) {
                Conv::Failed => Conv::Named(overflow_conversion(value)),
                other => other,
            },
            // For an int the DOUBLE is range-checked before it truncates:
            // 2147483647.5 overflows, where its truncation would fit
            // (measured 8.2.11, 2026-10-22).
            Bson::Double(d) if code == 16 && (*d > i32::MAX as f64 || *d < i32::MIN as f64) => {
                Conv::Named(if d.is_finite() {
                    overflow_conversion(value)
                } else {
                    nonfinite_conversion(*d)
                })
            }
            Bson::Double(d) if d.is_finite() && *d >= i64::MIN as f64 && *d <= i64::MAX as f64 => {
                match wrap_int(d.trunc() as i128, code) {
                    Conv::Failed => Conv::Named(overflow_conversion(value)),
                    other => other,
                }
            }
            // NaN and the infinities are named as such; a FINITE double that
            // simply will not fit is an overflow, and echoes its own value.
            // Both used to land in one arm, so `$toLong: 1e30` reported
            // "Attempt to convert infinity value" for a finite number.
            Bson::Double(d) if !d.is_finite() => Conv::Named(nonfinite_conversion(*d)),
            Bson::Double(_) => Conv::Named(overflow_conversion(value)),
            Bson::String(s) => match parse_int_string(s) {
                // From a STRING, mongod reports an out-of-range value as a
                // parse failure carrying the original text -- not as the
                // "Conversion would overflow target type" a numeric input gets.
                Ok(n) => match wrap_int(n, code) {
                    Conv::Failed => Conv::Named(number_parse_error(s, "Overflow")),
                    other => other,
                },
                Err(Fallback::Defer) => Conv::Unsupported,
                Err(e) => Conv::Named(e),
            },
            // A decimal TRUNCATES toward zero (2.5 -> 2, -2.5 -> -2), and each
            // failure has its own wording -- three different messages under one
            // code, probed 8.2.11.
            Bson::Decimal128(d) => {
                let text = d.to_string();
                if crate::query::is_nan_bson(value) {
                    return Conv::Named(Fallback::mongo(
                        241,
                        "Attempt to convert NaN value to integer type in $convert with no \
                         onError value",
                    ));
                }
                if text
                    .trim_start_matches('-')
                    .eq_ignore_ascii_case("infinity")
                {
                    return Conv::Named(Fallback::mongo(
                        241,
                        "Attempt to convert infinity value to integer type in $convert with \
                         no onError value",
                    ));
                }
                // The overflow message echoes the decimal's OWN rendering
                // (`1E+30`), not a normalised form.
                let overflow = || {
                    Conv::Named(Fallback::mongo(
                        241,
                        format!(
                            "Conversion would overflow target type in $convert with no \
                             onError value: {text}"
                        ),
                    ))
                };
                match crate::decimal::parse(&text)
                    .as_ref()
                    .and_then(crate::decimal::trunc_to_i64)
                {
                    Some(n) => match wrap_int(i128::from(n), code) {
                        Conv::Failed => overflow(),
                        other => other,
                    },
                    None => overflow(),
                }
            }
            _ => Conv::Unsupported,
        },
        // decimal (the full $toDecimal set, incl. parseable strings)
        19 => match value {
            Bson::Decimal128(_) => Conv::Ok(value.clone()),
            Bson::Boolean(b) => decimal_conv(if *b { "1" } else { "0" }),
            Bson::Int32(n) => decimal_conv(&n.to_string()),
            Bson::Int64(n) => decimal_conv(&n.to_string()),
            // NaN and the infinities convert as themselves. This arm used to
            // require `is_finite`, so they fell through to `Unsupported` and
            // `$toDecimal` of `inf` was a 241 where mongod answers
            // `Decimal128("Infinity")` (measured 8.2.11, 2026-09-08).
            Bson::Double(d) if !d.is_finite() => decimal_conv(if d.is_nan() {
                "NaN"
            } else if *d > 0.0 {
                "Infinity"
            } else {
                "-Infinity"
            }),
            // 15 significant digits, as `$toDecimal` — mongod-probed 6.0.16.
            Bson::Double(d) if d.is_finite() => {
                match crate::decimal::from_bson(&Bson::Double(*d))
                    .and_then(|v| crate::decimal::to_bson(&v))
                {
                    Some(b) => Conv::Ok(b),
                    None => Conv::Unsupported,
                }
            }
            Bson::String(s) => match parse_decimal_string(s) {
                Ok(()) => decimal_conv(s),
                Err(e) => Conv::Named(e),
            },
            // Epoch milliseconds, like the long and double targets.
            Bson::DateTime(dt) => decimal_conv(&dt.timestamp_millis().to_string()),
            _ => Conv::Unsupported,
        },
        // date — passthrough only. int/float/string -> Python: the oracle
        // builds a *tz-aware* datetime for the numeric path, which wouldn't
        // compare equal to a bson-decoded naive datetime, so we defer it.
        9 => match value {
            // bool -> date is UNSUPPORTED (241 "Unsupported conversion from bool
            // to date"), not a supported conversion that failed. `onError`
            // covers both, which is why one stood in for the other for as long
            // as the difference was invisible -- a defer either way.
            Bson::Boolean(_) => Conv::Unsupported,
            Bson::DateTime(_) => Conv::Ok(value.clone()),
            // An int32 is NOT convertible to a date -- only a LONG is epoch
            // milliseconds (probed 8.2.11: `{$toDate: 1}` answers
            // `241 Unsupported conversion from int to date`, the same class as
            // bool -> date above). This converted it, so `{$toDate: 1}` gave
            // 1970-01-01T00:00:00.001Z where mongod refuses outright.
            Bson::Int32(_) => Conv::Unsupported,
            // long / double: milliseconds since the Unix epoch -> date.
            Bson::Int64(n) => Conv::Ok(Bson::DateTime(bson::DateTime::from_millis(*n))),
            Bson::Double(d) if d.is_finite() => {
                // `as i64` SATURATES in Rust, so a double beyond int64 became
                // year 292278994 instead of overflowing: `{$toDate: 1e308}`
                // answered a date where mongod reports 241 (probed 8.2.11,
                // 2026-09-03).
                if !(i64::MIN as f64..=i64::MAX as f64).contains(d) {
                    return Conv::Named(overflow_conversion(value));
                }
                Conv::Ok(Bson::DateTime(bson::DateTime::from_millis(*d as i64)))
            }
            Bson::Double(d) => Conv::Named(nonfinite_conversion(*d)),
            // An ObjectId's generation time and a Timestamp's seconds field are
            // both dates to mongod, and `timestamp_bearing_millis` already
            // extracts them for the date extractors. These deferred, which the
            // standalone server reports as "operator not supported" for
            // `{$toDate: ObjectId(...)}` -- an operation mongod answers.
            Bson::ObjectId(_) | Bson::Timestamp(_) => match timestamp_bearing_millis(value) {
                Some(ms) => Conv::Ok(Bson::DateTime(bson::DateTime::from_millis(ms))),
                None => Conv::Unsupported,
            },
            // A decimal is epoch milliseconds, like a long (probed 8.2.11).
            // A NON-FINITE one is named -- `$toDate` of `Decimal128("NaN")` is
            // "Attempt to convert NaN value to integer type", not a conversion
            // that merely failed -- and one out of int64 range overflows.
            // Both used to be `Conv::Failed`, which on this server reads as
            // "the Rust server does not support this operator": false, and a
            // different code from mongod's 241 (measured 8.2.11, 2026-09-08).
            Bson::Decimal128(_) => match crate::decimal::parse(&value.to_string()) {
                Some(crate::decimal::Dec::Nan) => Conv::Named(nonfinite_conversion(f64::NAN)),
                Some(crate::decimal::Dec::Inf(_)) => {
                    Conv::Named(nonfinite_conversion(f64::INFINITY))
                }
                Some(d) => match crate::decimal::trunc_to_i64(&d) {
                    Some(ms) => Conv::Ok(Bson::DateTime(bson::DateTime::from_millis(ms))),
                    None => Conv::Named(overflow_conversion(value)),
                },
                None => Conv::Failed,
            },
            // A date STRING is a supported conversion that mongod parses, so it
            // must not be reported as an unsupported PAIR -- `{$toDate:
            // "2026-01-02"}` is an everyday call and mongod answers it.
            //
            // A FAILED parse now carries mongod's code (241) and, for the two
            // shapes whose text is reproducible, its exact message. It used to
            // return `Conv::Failed`, which on this server surfaces as
            // "aggregation pipeline uses a stage or operator not supported" --
            // false, because `$toDate` IS supported and the STRING was at
            // fault, and a different code (2) from mongod's.
            //
            // The per-position timelib diagnostic ("Error parsing date string
            // 'abc'; 0: passing a time zone identifier ...") is still NOT
            // reproduced -- it needs timelib's own scanner, its timezone
            // abbreviation tables and its per-position error accumulation. This
            // matches `secantus.expressions._parse_date_string`, so the two
            // servers agree; the shared gap is documented in `tasks/backlog-rust-mongodb.md`.
            Bson::String(text) => match free_form_date(text.as_bytes(), None) {
                Ok(ms) => Conv::Ok(Bson::DateTime(bson::DateTime::from_millis(ms))),
                Err(FreeFormError::Conversion(msg)) => Conv::Named(Fallback::mongo(241, msg)),
                Err(FreeFormError::Other(f)) => Conv::Named(f),
            },
            _ => Conv::Unsupported,
        },
        _ => Conv::Unsupported,
    }
}

fn wrap_int(n: i128, code: i32) -> Conv {
    // int (16) targets int32, long (18) targets int64; out of range overflows
    // (Python raises 241 -> onError, else "$convert failed").
    let (lo, hi) = if code == 18 {
        (i64::MIN as i128, i64::MAX as i128)
    } else {
        (i32::MIN as i128, i32::MAX as i128)
    };
    if !(lo..=hi).contains(&n) {
        return Conv::Failed;
    }
    if code == 18 {
        Conv::Ok(Bson::Int64(n as i64))
    } else {
        Conv::Ok(Bson::Int32(n as i32))
    }
}

fn decimal_conv(s: &str) -> Conv {
    match decimal128_from_str(s) {
        Ok(Some(d)) => Conv::Ok(Bson::Decimal128(d)),
        Ok(None) => Conv::Failed,
        Err(reason) => Conv::Named(number_parse_error(s, reason)),
    }
}

/// A numeric string as mongod's `$convert` makes it a Decimal128.
///
/// mongod ROUNDS TOWARD ZERO to 34 significant digits (`1.23…12345|9` is
/// `…1234`, `-9999…9|9.5` is `-9.999…E+34`) and fails only on IEEE 754's two
/// range conditions: OVERFLOW past an adjusted exponent of 6144, and UNDERFLOW
/// for a SUBNORMAL result (adjusted exponent below -6143) that is also
/// inexact -- so `1E-6176` parses where `1E-6177` and a 35-digit
/// `1.23…E-6150` do not. Measured on 8.2.11, 2026-09-19. `str::parse` on the
/// bson type rejected every string past 34 digits, which mongod accepts.
///
/// `Ok(None)` for input this does not model (non-finite spellings the
/// syntax gate let through that the bson parser also refuses).
fn decimal128_from_str(s: &str) -> Result<Option<bson::Decimal128>, &'static str> {
    const DIGITS: usize = 34;
    const EMIN: i64 = -6143;
    const EMAX: i64 = 6144;
    const ETINY: i64 = -6176;
    const EXP_MAX: i64 = 6111; // largest stored exponent (clamped form)
    let t = s.trim();
    let (neg, body) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let (mantissa, exp_part) = match body.find(['e', 'E']) {
        Some(p) => (&body[..p], Some(&body[p + 1..])),
        None => (body, None),
    };
    let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if !int_part
        .bytes()
        .chain(frac_part.bytes())
        .all(|b| b.is_ascii_digit())
        || (int_part.is_empty() && frac_part.is_empty())
    {
        // NaN / Infinity spellings: the bson parser already handles them.
        return Ok(t.parse::<bson::Decimal128>().ok());
    }
    let written_exp: i64 = match exp_part {
        Some(e) => match e.parse::<i64>() {
            Ok(v) => v,
            // An exponent too large for i64 overflows or underflows outright.
            Err(_) if e.starts_with('-') => {
                return Err("Conversion from string to decimal would underflow")
            }
            Err(_) => return Err("Conversion from string to decimal would overflow"),
        },
        None => 0,
    };
    let all = format!("{int_part}{frac_part}");
    let digits = all.trim_start_matches('0');
    let mut exp = written_exp - frac_part.len() as i64;
    let sign = if neg { "-" } else { "" };
    if digits.is_empty() {
        // Zero keeps its sign and its exponent, clamped into range.
        let e = exp.clamp(ETINY, EXP_MAX);
        return Ok(format!("{sign}0E{e}").parse().ok());
    }
    let mut coef = digits.to_string();
    let mut inexact = false;
    let adjusted = exp + coef.len() as i64 - 1;
    if adjusted > EMAX {
        return Err("Conversion from string to decimal would overflow");
    }
    // Truncate to 34 digits, then to the exponent floor.
    let mut keep = coef.len().min(DIGITS) as i64;
    if exp + (coef.len() as i64 - keep) < ETINY {
        keep = (coef.len() as i64 - (ETINY - exp)).max(0);
    }
    let keep = keep as usize;
    if keep < coef.len() {
        inexact = coef.as_bytes()[keep..].iter().any(|b| *b != b'0');
        exp += (coef.len() - keep) as i64;
        coef.truncate(keep);
    }
    if adjusted < EMIN && inexact {
        return Err("Conversion from string to decimal would underflow");
    }
    if coef.is_empty() {
        coef.push('0');
    }
    if exp > EXP_MAX {
        // Clamped form: fold the excess exponent into trailing zeros.
        coef.push_str(&"0".repeat((exp - EXP_MAX) as usize));
        exp = EXP_MAX;
    }
    Ok(format!("{sign}{coef}E{exp}").parse().ok())
}

/// `$toString` -- mongod's `$convert` to string. See `coerce_to_string` for
/// how this differs from the conversion `$toLower` / `$toUpper` use. Defers on
/// the types mongod rejects with ConversionFailure (241), which needs a code
/// this engine can't name.
/// mongod's `$convert`-to-string rendering. `None` for the values this engine
/// cannot render: Binary (base64, no encoder here) and JavaScript / the other
/// ConversionFailure types. Shared by `$toString` and `$convert {to: "string"}`
/// -- they are the same operation in mongod, and two copies is exactly how
/// `$toBool` and `$convert {to: "bool"}` came to disagree inside one engine.
fn to_string_value(v: &Bson) -> Result<Option<String>, Fallback> {
    Ok(Some(match v {
        Bson::Int32(n) => n.to_string(),
        Bson::Int64(n) => n.to_string(),
        Bson::Boolean(b) => (if *b { "true" } else { "false" }).to_string(),
        Bson::Double(d) => format_double_roundtrip(*d),
        Bson::Decimal128(d) => d.to_string(),
        Bson::ObjectId(oid) => oid.to_hex(),
        Bson::DateTime(dt) => render_date(dt.timestamp_millis(), "%Y-%m-%dT%H:%M:%S.%LZ")?,
        Bson::String(s) => s.clone(),
        // binData stringifies in the `auto` format: base64, except the UUID
        // form for a 16-byte subtype 4. Measured 8.2.11, 2026-10-20.
        Bson::Binary(b) => {
            match encode_bindata_string(u8::from(b.subtype), &b.bytes, BinFormat::Auto) {
                Ok(s) => s,
                Err(_) => return Ok(None),
            }
        }
        _ => return Ok(None),
    }))
}

/// Standard base64 with padding. Small enough not to earn a dependency, and
/// this is the only caller.
fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * i)) & 0x3F) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

// --- regex expression operators -----------------------------------------
// $regexMatch / $regexFind / $regexFindAll, mirroring the pure-Python ops. Each
// evaluates `input` first and, if it isn't a string, returns the empty result
// (false / null / []) *before* touching the regex — matching Python's
// short-circuit. `regex` + optional `options` are compiled via the shared
// `regexutil` (linear engine, else backtracking). $regexMatch uses `is_match`
// and the positional finds use `captures` — both served by whichever engine
// compiled the pattern (the backtracking `fancy-regex` is Python-`re`-compatible,
// so lookaround / backreference captures parity-match too); only a pattern
// neither engine compiles, or a backtrack-limit error, defers.

/// Compile `{regex, options?}` from an already-validated (input-is-string) spec.
///
/// A pattern PCRE refuses is mongod's `51111 Invalid Regex in <op>: <PCRE's
/// message>` (measured 8.2.11, 2026-10-16, for a pattern over the length limit
/// and for an unclosed group); one the checker does not recognise still defers.
fn compile_regex(
    spec: &Document,
    ctx: &Ctx,
    op: &str,
) -> Result<std::rc::Rc<regexutil::CompiledRegex>, Fallback> {
    let pattern = match spec.get("regex") {
        Some(e) => eval(e, ctx)?,
        None => return Err(Fallback::Defer), // Python `_resolve_regex` raises
    };
    // A null `options` is no options (measured 8.2.11).
    let options = match spec.get("options") {
        Some(e) => Some(eval(e, ctx)?).filter(|v| !is_null(v)),
        None => None,
    };
    regexutil::compile_shared(&pattern, options.as_ref()).map_err(|_| {
        let pat = match &pattern {
            Bson::String(s) => Some(s.as_str()),
            Bson::RegularExpression(r) => Some(r.pattern.as_str()),
            _ => None,
        };
        // mongod compiles a CONSTANT regex while it optimizes the pipeline,
        // whatever the input is, so the refusal is reported under "Failed to
        // optimize pipeline" rather than the executor's wrapper.
        let vars: Vec<String> = ctx.constant_vars();
        let constant = ["regex", "options"].iter().all(|k| {
            spec.get(*k)
                .is_none_or(|e| crate::aggregate::is_constant_expression(e, &vars))
        });
        match pat.and_then(regexutil::pcre_compile_error) {
            Some(msg) => Fallback::mongo(51111, format!("Invalid Regex in {op}: {msg}"))
                .with_folded(constant),
            None => Fallback::Defer,
        }
    })
}

/// The regex operators' `regex` and `options`, checked as mongod 8.2.11
/// checks them -- BEFORE the input, so they fail beside a null one: `regex` a
/// string or regex (51105), `options` a string (51106) and not beside a
/// regex's own flags (51107, an empty string included), no NUL in either
/// (51109 / 51110), and only the flags `imsxu` (51108). A constant pair fails
/// while the pipeline is optimized. `Ok(false)` when `regex` is null: the
/// operator's empty result. Measured 2026-10-22.
fn check_regex_args(spec: &Document, ctx: &Ctx, op: &str) -> Result<bool, Fallback> {
    let vars: Vec<String> = ctx.constant_vars();
    let constant = ["regex", "options"].iter().all(|k| {
        spec.get(*k)
            .is_none_or(|e| crate::aggregate::is_constant_expression(e, &vars))
    });
    let fail =
        |code: i32, message: String| Err(Fallback::mongo(code, message).with_folded(constant));
    let regex = eval_opt(spec.get("regex"), ctx)?;
    let options = eval_opt(spec.get("options"), ctx)?;
    let (pattern, own_flags) = match &regex {
        v if is_null(v) => return Ok(false),
        Bson::String(s) => (s.as_str(), ""),
        Bson::RegularExpression(r) => (r.pattern.as_str(), r.options.as_str()),
        // A pattern that is not UTF-8 does not compile (RM-222).
        v if invalid_utf8(v).is_some() => {
            let fault = invalid_utf8(v)
                .and_then(crate::rawstr::pcre2_utf8_error)
                .unwrap_or("UTF-8 error");
            return fail(51111, format!("Invalid Regex in {op}: {fault}"));
        }
        _ => {
            return fail(
                51105,
                format!("{op} needs 'regex' to be of type string or regex"),
            )
        }
    };
    let options = match &options {
        v if is_null(v) => None,
        Bson::String(s) => Some(s.as_str()),
        _ => return fail(51106, format!("{op} needs 'options' to be of type string")),
    };
    if options.is_some() && !own_flags.is_empty() {
        return fail(
            51107,
            format!("{op}: found regex option(s) specified in both 'regex' and 'option' fields"),
        );
    }
    if pattern.contains('\0') {
        return fail(
            51109,
            format!("{op}: regular expression cannot contain an embedded null byte"),
        );
    }
    let flags = options.unwrap_or(own_flags);
    if flags.contains('\0') {
        return fail(
            51110,
            format!("{op}: regular expression options cannot contain an embedded null byte"),
        );
    }
    if let Some(bad) = flags.chars().find(|c| !"imsxu".contains(*c)) {
        return fail(51108, format!("{op} invalid flag in regex options: {bad}"));
    }
    Ok(true)
}

/// The evaluated `input`, or `None` for a null one (the operator's empty
/// result); anything else that is not a string is 51104.
fn regex_input(spec: &Document, ctx: &Ctx, op: &str) -> Result<Option<String>, Fallback> {
    Ok(match eval_opt(spec.get("input"), ctx)? {
        Bson::String(s) => Some(s),
        v if is_null(&v) => None,
        // PCRE2 checks the subject is UTF-8 before it matches, and mongod
        // reports the check's verdict (measured 8.2.11, 2026-10-27; RM-222).
        v if invalid_utf8(&v).is_some() => {
            let fault = invalid_utf8(&v)
                .and_then(crate::rawstr::pcre2_utf8_error)
                .unwrap_or("UTF-8 error");
            return Err(Fallback::mongo(
                51156,
                format!(
                    "Error occurred while executing the regular expression in {op}. Result \
                     code: {fault}"
                ),
            )
            .with_folded(false));
        }
        _ => {
            return Err(
                Fallback::mongo(51104, format!("{op} needs 'input' to be of type string"))
                    .with_folded(false),
            )
        }
    })
}

/// `{match, idx, captures}` for one hit — `idx` is a code-point index, captures
/// are the matched substring or `null` (Python `m.groups()`).
fn regex_match_doc(m: regexutil::RegexMatch) -> Bson {
    let captures: Vec<Bson> = m
        .captures
        .into_iter()
        .map(|c| c.map(Bson::String).unwrap_or(Bson::Null))
        .collect();
    let mut d = Document::new();
    d.insert("match", Bson::String(m.text));
    d.insert("idx", Bson::Int32(m.codepoint_idx as i32));
    d.insert("captures", Bson::Array(captures));
    Bson::Document(d)
}

fn op_regex_match(arg: &Bson, ctx: &Ctx) -> R {
    let spec = arg.as_document().ok_or(Fallback::Defer)?;
    if !check_regex_args(spec, ctx, "$regexMatch")? {
        return Ok(Bson::Boolean(false));
    }
    let Some(s) = regex_input(spec, ctx, "$regexMatch")? else {
        return Ok(Bson::Boolean(false));
    };
    let re = compile_regex(spec, ctx, "$regexMatch")?;
    Ok(Bson::Boolean(re.is_match(&s)))
}

fn op_regex_find(arg: &Bson, ctx: &Ctx) -> R {
    let spec = arg.as_document().ok_or(Fallback::Defer)?;
    if !check_regex_args(spec, ctx, "$regexFind")? {
        return Ok(Bson::Null);
    }
    let Some(s) = regex_input(spec, ctx, "$regexFind")? else {
        return Ok(Bson::Null);
    };
    let re = compile_regex(spec, ctx, "$regexFind")?;
    match re.find_first(&s).map_err(|_| Fallback::Defer)? {
        None => Ok(Bson::Null),
        Some(m) => Ok(regex_match_doc(m)),
    }
}

fn op_regex_find_all(arg: &Bson, ctx: &Ctx) -> R {
    let spec = arg.as_document().ok_or(Fallback::Defer)?;
    if !check_regex_args(spec, ctx, "$regexFindAll")? {
        return Ok(Bson::Array(Vec::new()));
    }
    let Some(s) = regex_input(spec, ctx, "$regexFindAll")? else {
        return Ok(Bson::Array(Vec::new()));
    };
    let re = compile_regex(spec, ctx, "$regexFindAll")?;
    let matches = re.find_all(&s).map_err(|_| Fallback::Defer)?;
    Ok(Bson::Array(
        matches.into_iter().map(regex_match_doc).collect(),
    ))
}

// --- math ---------------------------------------------------------------

/// The f64 for a unary math operator, naming the type error. Decimal128
/// still defers -- it is numeric to mongod, so the operator has a real answer
/// and computing it needs the decimal engine -- but a bool / string / document /
/// date operand is a type error mongod states, and stating it is the difference
/// between the standalone Rust server saying "$ln only supports numeric types,
/// not string" and saying it cannot do `$ln`.
fn math_float_named(v: &Bson, op: &str, code: i32) -> Result<f64, Fallback> {
    if matches!(v, Bson::Decimal128(_)) {
        return Err(Fallback::Defer);
    }
    if matches!(v, Bson::Boolean(_)) || as_float_like(v).is_none() {
        return Err(Fallback::mongo(
            code,
            format!(
                "{op} only supports numeric types, not {}",
                crate::query::bson_type_name(v)
            ),
        ));
    }
    Ok(as_float_like(v).expect("checked numeric above"))
}

/// The `$log` / `$pow` type guards, which do NOT use the shared "only supports
/// numeric types" wording -- each names the argument position instead, with its
/// own code. Probed 8.2.11.
/// `math_operand_named`, but a Decimal128 yields its f64 value instead of
/// deferring -- enough to run mongod's DOMAIN checks, which are exact whatever
/// the operand's type. The caller defers the computation separately.
fn math_operand_domain(v: &Bson, message: &str, code: i32) -> Result<f64, Fallback> {
    if matches!(v, Bson::Decimal128(_)) {
        return decimal_as_f64(v).ok_or(Fallback::Defer);
    }
    math_operand_named(v, message, code)
}

fn math_operand_named(v: &Bson, message: &str, code: i32) -> Result<f64, Fallback> {
    if matches!(v, Bson::Decimal128(_)) {
        return Err(Fallback::Defer);
    }
    if matches!(v, Bson::Boolean(_)) || as_float_like(v).is_none() {
        return Err(Fallback::mongo(
            code,
            format!("{message}{}", crate::query::bson_type_name(v)),
        ));
    }
    Ok(as_float_like(v).expect("checked numeric above"))
}

fn op_abs(arg: &Bson, ctx: &Ctx) -> R {
    match eval(arg, ctx)? {
        Bson::Null | Bson::Undefined => Ok(Bson::Null),
        Bson::Int32(n) => Ok(int_result((n as i128).abs(), false)),
        // mongod refuses rather than widening to a double (probed 8.2.11,
        // 2026-10-16); this answered 9.223372036854776e18.
        Bson::Int64(i64::MIN) => Err(Fallback::mongo(28680, "can't take $abs of long long min")),
        Bson::Int64(n) => Ok(int_result((n as i128).abs(), true)),
        Bson::Double(d) => Ok(Bson::Double(d.abs())),
        // A decimal's absolute value is its own rendering with the sign
        // dropped -- no arithmetic, so the quantum survives (`$abs` of
        // `Decimal128("-2.50")` is `2.50`). `-0` becomes `0` and `-Infinity`
        // becomes `Infinity`; `NaN` stays `NaN`. Probed 8.2.11 -- this used to
        // defer, which on the standalone server is an error for input mongod
        // answers.
        ref v @ Bson::Decimal128(_) => match decimal_abs(v) {
            Some(out) => Ok(out),
            None => Err(Fallback::Defer),
        },
        // Named here, not deferred: a defer reached `find`'s `$expr` as "not
        // supported" (probed 8.2.11: 28765 for bool, string, array, object
        // and date alike).
        other => Err(Fallback::mongo(
            28765,
            format!(
                "$abs only supports numeric types, not {}",
                crate::query::bson_type_name(&other)
            ),
        )),
    }
}

/// A `Decimal128` with its sign dropped, re-parsed from the unsigned text so
/// the coefficient and exponent -- and therefore the quantum -- are untouched.
fn decimal_abs(v: &Bson) -> Option<Bson> {
    let Bson::Decimal128(d) = v else { return None };
    let text = d.to_string();
    if crate::query::is_nan_bson(v) {
        return Some(v.clone());
    }
    let unsigned = text.strip_prefix('-').unwrap_or(&text);
    unsigned
        .parse::<bson::Decimal128>()
        .ok()
        .map(Bson::Decimal128)
}

fn op_floor_ceil(arg: &Bson, ctx: &Ctx, ceil: bool) -> R {
    match eval(arg, ctx)? {
        Bson::Null => Ok(Bson::Null),
        // math.floor/ceil of an int returns it unchanged.
        v @ (Bson::Int32(_) | Bson::Int64(_)) => Ok(v),
        // Type-preserving: a double in is a double out (`$ceil` of 1.5 is
        // 2.0, not 2), an int stays an int. Probed 8.2.11.
        Bson::Double(d) => Ok(Bson::Double(if ceil { d.ceil() } else { d.floor() })),
        // `$ceil` / `$floor` of a decimal INFINITY is NaN on mongod -- not the
        // infinity `$trunc` / `$round` pass through, and not the `inf` a
        // DOUBLE infinity gives these same two operators. An asymmetry, and
        // measured rather than reasoned (probed 8.2.11, 2026-09-03).
        Bson::Decimal128(d) if is_decimal_infinite(&Bson::Decimal128(d)) => Ok(Bson::Decimal128(
            "NaN".parse().map_err(|_| Fallback::Defer)?,
        )),
        // A decimal rounds to an INTEGER quantum, so `{$ceil:
        // Decimal128("2.00")}` is `2` and not `2.00` (probed 8.2.11). These two
        // are the decimal spec's `quantize`, so an integral value needing more
        // than 34 digits is an Invalid Operation and answers NaN --
        // `$floor(Decimal128("1E+34"))` is `NaN` while `$trunc` of the same
        // input is `1.000000000000000000000000000000000E+34` (measured 8.2.11,
        // 2026-09-07). That asymmetry is why the rule lives here rather than in
        // `round_to_exp`, which `$trunc` / `$round` share.
        v @ Bson::Decimal128(_) => {
            let d = crate::decimal::from_bson(&v).ok_or(Fallback::Defer)?;
            let mode = if ceil {
                crate::decimal::RoundMode::Ceil
            } else {
                crate::decimal::RoundMode::Floor
            };
            match crate::decimal::quantize_integral(&d, mode) {
                Some(r) => crate::decimal::to_bson(&r).ok_or(Fallback::Defer),
                None => Ok(Bson::Decimal128(
                    "NaN".parse().map_err(|_| Fallback::Defer)?,
                )),
            }
        }
        _ => Err(Fallback::Defer),
    }
}

/// Whether a Decimal128 is +/-Infinity.
fn is_decimal_infinite(v: &Bson) -> bool {
    matches!(
        crate::decimal::from_bson(v),
        Some(crate::decimal::Dec::Inf(_))
    )
}

/// Round a Decimal128 to `target_exp` and hand back BSON.
fn decimal_rounded(v: &Bson, target_exp: i32, mode: crate::decimal::RoundMode) -> R {
    let d = crate::decimal::from_bson(v).ok_or(Fallback::Defer)?;
    let rounded = crate::decimal::round_to_exp(&d, target_exp, mode).ok_or(Fallback::Defer)?;
    crate::decimal::to_bson(&rounded).ok_or(Fallback::Defer)
}

/// Render a number the way these domain-error messages carry it, which is
/// Python's `str()` on the operand: an int has no decimal point, a double
/// always keeps one (`0.0`, not `0`), and the non-finites are lowercase.
/// `format_double_roundtrip` is the `$toString` form and deliberately DROPS a
/// whole double's `.0`, so it is the wrong renderer here.
fn py_num_str(v: &Bson) -> String {
    match v {
        Bson::Int32(n) => n.to_string(),
        Bson::Int64(n) => n.to_string(),
        Bson::Double(d) if d.is_nan() => "nan".to_string(),
        Bson::Double(d) if d.is_infinite() => (if *d > 0.0 { "inf" } else { "-inf" }).to_string(),
        Bson::Double(d) => {
            let t = format_double_roundtrip(*d);
            if t.contains('.') || t.contains('e') {
                t
            } else {
                format!("{t}.0")
            }
        }
        other => format!("{other}"),
    }
}

fn op_sqrt(arg: &Bson, ctx: &Ctx) -> R {
    match eval(arg, ctx)? {
        Bson::Null => Ok(Bson::Null),
        v => {
            // A DECIMAL argument is answered in decimal throughout, and every
            // question about it -- sign, NaN, infinity -- is asked of the
            // DECIMAL, never of an `f64` rendering of it. `decimal_as_f64`
            // saturates: a finite `Decimal128("1E+6144")` becomes `f64::INFINITY`
            // and a finite `Decimal128("1E-6176")` becomes `0.0`, so routing on
            // it answered `$sqrt` of a large finite decimal with `Infinity`
            // (measured against 8.2.11, which returns `1.00000000000000000E+3072`).
            if matches!(v, Bson::Decimal128(_)) {
                let d = crate::decimal::parse(&v.to_string()).ok_or(Fallback::Defer)?;
                // IEEE 754 requires
                // square root to be correctly rounded (unlike the
                // transcendentals, where mongod's own answer is 1-2 ULP off the
                // true value -- see
                // `tools/probes/decimal_transcendental_rule.py`), so this is
                // reproducible without matching anyone's approximation error.
                // `decimal::sqrt` also carries the IDEAL-EXPONENT rule that
                // makes `sqrt(4)` `2` and `sqrt(0.00)` `0.0`, and answers NaN /
                // +Infinity / negatives itself.
                let r = crate::decimal::sqrt(&d).ok_or_else(|| {
                    Fallback::mongo(28714, "$sqrt's argument must be greater than or equal to 0")
                })?;
                return crate::decimal::to_bson(&r).ok_or(Fallback::Defer);
            }
            let f = math_float_named(&v, "$sqrt", 28765)?;
            // NaN passes through as sqrt(nan) = nan; a negative argument is a
            // domain error mongod names, and `$sqrt` is the one operator in
            // this family that omits the ", but is <v>" suffix the others carry
            // (probed 8.2.11).
            if f < 0.0 {
                Err(Fallback::mongo(
                    28714,
                    "$sqrt's argument must be greater than or equal to 0",
                ))
            } else {
                Ok(Bson::Double(f.sqrt()))
            }
        }
    }
}

// `$exp`: e**x. Numeric -> Double; null -> null; bool / Decimal128 / non-numeric
// -> Python (which raises 28765). Mirrors `expressions._op_exp`.
fn op_exp(arg: &Bson, ctx: &Ctx) -> R {
    match eval(arg, ctx)? {
        Bson::Null => Ok(Bson::Null),
        v => {
            // `exp(-Infinity)` is Decimal `0`, not `-Infinity`, so this goes
            // through `f64::exp` rather than returning the argument.
            if let Some(f) = decimal_special_f64(&v) {
                return Ok(if f.is_nan() || f.is_infinite() && f > 0.0 {
                    decimal_special_bson(f)
                } else {
                    decimal_zero_bson()
                });
            }
            // `exp(+-0)` is Decimal `1` -- an EVEN-like case, the sign of the
            // zero does not survive. Measured 8.2.11, 2026-09-07.
            if matches!(v, Bson::Decimal128(_)) && decimal_is_zero(&v) {
                return decimal_from_text("1");
            }
            // Outside a decimal `exp`'s reach, but inside CERTAINTY: two regions
            // where the answer does not depend on any series at all.
            //
            // `e^x` overflows decimal128 past `x ~ 14149.9` and underflows below
            // `x ~ -14220.5`, so |x| >= 1E+5 is decided by SIGN alone --
            // `Infinity` or `0E-6176` (note the minimum quantum: `$exp` of a
            // decimal `-Infinity` is instead a bare `0`). At the other end,
            // |x| <= 1E-40 puts `e^x - 1` forty orders below the 34-digit
            // resolution at 1, so the answer is exactly `1`. Both regions
            // measured on 8.2.11 (2026-09-07), and both thresholds are far
            // inside the true boundaries rather than at them -- the boundary
            // itself needs the series and stays refused.
            if matches!(v, Bson::Decimal128(_)) {
                if let Some(crate::decimal::Dec::Fin { sign, coeff, exp }) =
                    crate::decimal::from_bson(&v)
                {
                    let digits = coeff.iter().skip_while(|c| **c == 0).count();
                    let adjusted = exp + digits as i32 - 1;
                    // Two regions answered without a series -- and the series
                    // must not see them: `e^x` past `x ~ 14149.9` has no
                    // decimal128 result to compute, and below `1E-40` the whole
                    // answer is the leading 1.
                    if adjusted >= 5 {
                        return if sign < 0 {
                            decimal_from_text("0E-6176")
                        } else {
                            decimal_from_text("Infinity")
                        };
                    }
                    if adjusted <= -40 {
                        return decimal_from_text("1");
                    }
                }
                let d = crate::decimal::parse(&v.to_string()).ok_or(Fallback::Defer)?;
                let r = crate::decimal::exp(&d).ok_or(Fallback::Defer)?;
                return crate::decimal::to_bson(&r).ok_or(Fallback::Defer);
            }
            Ok(Bson::Double(math_float_named(&v, "$exp", 28765)?.exp()))
        }
    }
}

/// The expressions 8.2 added, which mongod 8.2.11 refuses (224) while the
/// feature compatibility version is 8.0 (measured 2026-10-20).
pub const ADDED_IN_82: &[&str] = &[
    "$sigmoid",
    "$similarityCosine",
    "$similarityDotProduct",
    "$similarityEuclidean",
];

thread_local! {
    /// Whether the command this thread runs is parsed under FCV 8.0.
    static FCV_BEFORE_82: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Restores the previous FCV gate when dropped.
pub struct FcvGuard(bool);

impl Drop for FcvGuard {
    fn drop(&mut self) {
        FCV_BEFORE_82.with(|g| g.set(self.0));
    }
}

/// Whether this thread's command is parsed under a feature compatibility
/// version before 8.2.
pub fn fcv_before_82() -> bool {
    FCV_BEFORE_82.with(std::cell::Cell::get)
}

/// Parse this thread's expressions under a feature compatibility version
/// before 8.2 (`true`) until the guard drops: the features 8.2 added are
/// refused.
#[must_use]
pub fn gate_fcv(before_82: bool) -> FcvGuard {
    FcvGuard(FCV_BEFORE_82.with(|g| g.replace(before_82)))
}

/// `$sigmoid` (8.2): what mongod 8.2.11 rewrites it to when it parses it,
/// `1 / (1 + e^(-x))` written in the operators it already has, so a
/// non-numeric argument fails in `$multiply` and `explain` prints this form
/// (measured 2026-10-20).
pub fn sigmoid_form(arg: &Bson) -> Bson {
    let minus = bson::doc! { "$multiply": [-1, arg.clone()] };
    let exp = bson::doc! { "$exp": [minus] };
    let sum = bson::doc! { "$add": [1, exp] };
    Bson::Document(bson::doc! { "$divide": [1, sum] })
}

/// `$sigmoid`'s parse-time check: a literal string or array is refused
/// before the rewrite (mongod 8.2.11); anything else goes to `$multiply`.
fn sigmoid_parse(arg: &Bson) -> Result<(), Fallback> {
    let refused = match arg {
        Bson::String(s) => !s.starts_with('$'),
        Bson::Array(_) => true,
        _ => false,
    };
    if refused {
        return Err(Fallback::mongo(
            14,
            format!(
                "$sigmoid only supports numeric types, not {}",
                crate::query::bson_type_name(arg)
            ),
        )
        .bare());
    }
    Ok(())
}

/// The two vector expressions and the `score` flag of a `$similarity*`
/// argument, or mongod 8.2.11's parse error for it (measured 2026-10-20):
/// `[a, b]`, or `{vectors: [a, b], score: <bool>}`.
fn similarity_parse(op: &str, arg: &Bson) -> Result<(Bson, Bson, bool), Fallback> {
    let two = |items: &[Bson]| match items {
        [a, b] => Ok((a.clone(), b.clone())),
        _ => Err(Fallback::mongo(10413209, format!("{op} requires exactly two vectors")).bare()),
    };
    match arg {
        Bson::Array(items) => two(items).map(|(a, b)| (a, b, false)),
        Bson::Document(d) => {
            if let Some(unknown) = d.keys().find(|k| *k != "vectors" && *k != "score") {
                return Err(Fallback::mongo(
                    10413207,
                    format!("{op} found an unknown argument: {unknown}"),
                )
                .bare());
            }
            let score = match d.get("score") {
                None => false,
                Some(Bson::Boolean(b)) => *b,
                Some(_) => {
                    return Err(Fallback::mongo(
                        10413206,
                        "score must be a boolean, but found object",
                    )
                    .bare())
                }
            };
            match d.get("vectors") {
                None => two(&[]).map(|(a, b)| (a, b, score)),
                Some(Bson::Array(items)) => two(items).map(|(a, b)| (a, b, score)),
                Some(other) => Err(Fallback::mongo(
                    10413205,
                    format!(
                        "vectors must be an array of expressions, but found {}",
                        crate::query::bson_type_name(other)
                    ),
                )
                .bare()),
            }
        }
        other => Err(Fallback::mongo(
            10413208,
            format!(
                "{op} only supports an object or array as an argument, but found{}",
                crate::query::bson_type_name(other)
            ),
        )
        .bare()),
    }
}

/// `$similarityCosine` / `$similarityDotProduct` / `$similarityEuclidean`
/// (8.2): a double, computed in binary floating point whatever the
/// elements' types; null when either vector is null or missing. With
/// `score: true` it is rescaled to [0, 1] as mongod rescales it: `(1 + x) /
/// 2` for the cosine and the dot product, `1 / (1 + d)` for the distance.
/// mongod never folds these, so even literal vectors fail at execution.
fn op_similarity(op: &str, arg: &Bson, ctx: &Ctx) -> R {
    let (first, second, score) = similarity_parse(op, arg)?;
    let a = eval(&first, ctx)?;
    let b = eval(&second, ctx)?;
    if matches!(a, Bson::Null | Bson::Undefined) || matches!(b, Bson::Null | Bson::Undefined) {
        return Ok(Bson::Null);
    }
    let vector = |v: &Bson, which: &str, array_code: i32| match v {
        Bson::Array(items) => Ok(items.clone()),
        other => Err(Fallback::mongo(
            array_code,
            format!(
                "{which} argument to {op} must be an array, but is of type: {}",
                crate::query::bson_type_name(other)
            ),
        )
        .with_folded(false)),
    };
    let a = vector(&a, "First", 10413200)?;
    let b = vector(&b, "Second", 10413201)?;
    if a.len() != b.len() {
        return Err(Fallback::mongo(
            10413202,
            format!(
                "Array arguments to {op} must be the same size, but the first is of size {} \
                 and the second is of size {}",
                a.len(),
                b.len()
            ),
        )
        .with_folded(false));
    }
    let numbers = |items: &[Bson], which: &str, code: i32| {
        items
            .iter()
            .map(|v| match v {
                Bson::Int32(n) => Ok(f64::from(*n)),
                Bson::Int64(n) => Ok(*n as f64),
                Bson::Double(d) => Ok(*d),
                Bson::Decimal128(d) => d.to_string().parse::<f64>().map_err(|_| Fallback::Defer),
                _ => Err(Fallback::mongo(
                    code,
                    format!("All elements in the {which} argument to {op} must be numeric"),
                )
                .with_folded(false)),
            })
            .collect::<Result<Vec<f64>, Fallback>>()
    };
    let a = numbers(&a, "first", 10413203)?;
    let b = numbers(&b, "second", 10413204)?;
    let dot = || a.iter().zip(&b).fold(0.0, |acc, (x, y)| acc + x * y);
    let value = match op {
        "$similarityDotProduct" => {
            let d = dot();
            if score {
                (1.0 + d) / 2.0
            } else {
                d
            }
        }
        "$similarityEuclidean" => {
            let d = a
                .iter()
                .zip(&b)
                .fold(0.0, |acc, (x, y)| acc + (x - y) * (x - y))
                .sqrt();
            if score {
                1.0 / (1.0 + d)
            } else {
                d
            }
        }
        _ => {
            let norm = |v: &[f64]| v.iter().fold(0.0, |acc, x| acc + x * x).sqrt();
            let (na, nb) = (norm(&a), norm(&b));
            let c = if na == 0.0 || nb == 0.0 {
                0.0
            } else {
                dot() / (na * nb)
            };
            if score {
                (1.0 + c) / 2.0
            } else {
                c
            }
        }
    };
    Ok(Bson::Double(value))
}

// `$ln`: natural log. A non-positive argument is mongod's Location28766 —
// defer so Python raises it (NaN passes through as ln(nan) = nan). Mirrors
// `expressions._op_ln`.
fn op_ln(arg: &Bson, ctx: &Ctx) -> R {
    match eval(arg, ctx)? {
        Bson::Null => Ok(Bson::Null),
        v => {
            // The DOMAIN check applies by VALUE, so a non-positive DECIMAL
            // raises it too -- `Decimal128("-1")` and `("0")` included, where
            // this used to fall through and answer NaN / -Infinity. NaN is not
            // non-positive, and mongod answers a DOUBLE nan for $ln of a
            // Decimal NaN -- the one place here that does not keep the type.
            if matches!(v, Bson::Decimal128(_)) {
                let d = crate::decimal::parse(&v.to_string()).ok_or(Fallback::Defer)?;
                // NaN is not non-positive, and mongod answers a DOUBLE nan for
                // $ln of a decimal NaN -- the one place here that does not
                // keep the argument's type.
                if matches!(d, crate::decimal::Dec::Nan) {
                    return Ok(Bson::Double(f64::NAN));
                }
                // The DOMAIN check is asked of the DECIMAL, never of an `f64`
                // rendering: that saturates, so a finite `Decimal128("1E-6176")`
                // read as `0.0` was reported as non-positive, and a finite
                // `Decimal128("1E+6144")` read as an infinity was answered with
                // `Infinity` instead of its logarithm.
                match crate::decimal::ln(&d) {
                    Some(r) => return crate::decimal::to_bson(&r).ok_or(Fallback::Defer),
                    None => {
                        return Err(Fallback::mongo(
                            28766,
                            format!(
                                "$ln's argument must be a positive number, but is {}",
                                crate::format_double_g(decimal_as_f64(&v).unwrap_or(f64::NAN))
                            ),
                        ));
                    }
                }
            }
            let f = math_float_named(&v, "$ln", 28765)?;
            if f <= 0.0 {
                Err(Fallback::mongo(
                    28766,
                    format!(
                        // mongod renders the operand as a DOUBLE here, in
                        // its VALUE form -- an Int32 `-2147483648` comes back
                        // as `-2.14748e+09`, not as itself.
                        "$ln's argument must be a positive number, but is {}",
                        crate::format_double_g(f)
                    ),
                ))
            } else {
                Ok(Bson::Double(f.ln()))
            }
        }
    }
}

fn op_log10(arg: &Bson, ctx: &Ctx) -> R {
    match eval(arg, ctx)? {
        Bson::Null => Ok(Bson::Null),
        v => {
            // The DOMAIN check applies by VALUE, so a non-positive DECIMAL
            // raises it too -- `Decimal128("-1")` and `("0")` included, where
            // this used to fall through and answer NaN / -Infinity. NaN is not
            // non-positive, and mongod answers a DOUBLE nan for $log10 of a
            // Decimal NaN -- the one place here that does not keep the type.
            if matches!(v, Bson::Decimal128(_)) {
                let d = crate::decimal::parse(&v.to_string()).ok_or(Fallback::Defer)?;
                // NaN is not non-positive, and mongod answers a DOUBLE nan for
                // $log10 of a decimal NaN -- the one place here that does not
                // keep the argument's type.
                if matches!(d, crate::decimal::Dec::Nan) {
                    return Ok(Bson::Double(f64::NAN));
                }
                // The DOMAIN check is asked of the DECIMAL, never of an `f64`
                // rendering: that saturates, so a finite `Decimal128("1E-6176")`
                // read as `0.0` was reported as non-positive, and a finite
                // `Decimal128("1E+6144")` read as an infinity was answered with
                // `Infinity` instead of its logarithm.
                match crate::decimal::log10(&d) {
                    Some(r) => return crate::decimal::to_bson(&r).ok_or(Fallback::Defer),
                    None => {
                        return Err(Fallback::mongo(
                            28761,
                            format!(
                                "$log10's argument must be a positive number, but is {}",
                                crate::format_double_g(decimal_as_f64(&v).unwrap_or(f64::NAN))
                            ),
                        ));
                    }
                }
            }
            let f = math_float_named(&v, "$log10", 28765)?;
            // NaN passes through as log10(nan) = nan.
            if f <= 0.0 {
                Err(Fallback::mongo(
                    28761,
                    format!(
                        "$log10's argument must be a positive number, but is {}",
                        crate::format_double_g(f)
                    ),
                ))
            } else {
                Ok(Bson::Double(f.log10()))
            }
        }
    }
}

// `$log`: [number, base] -> log_base(number). Null if any arg is null; an
// out-of-domain arg (n <= 0, base <= 0, base == 1) is mongod's 28758 / 28759.
fn op_log(arg: &Bson, ctx: &Ctx) -> R {
    let vals = eval_args(arg, ctx)?;
    if vals.len() != 2 {
        return Err(Fallback::Defer); // Python raises on a non-2 arg
    }
    if is_null(&vals[0]) || is_null(&vals[1]) {
        return Ok(Bson::Null);
    }
    // The four checks run in this order on mongod: argument TYPE (28756), base
    // TYPE (28757), argument DOMAIN (28758), base DOMAIN (28759) -- probed
    // 8.2.11 (2026-09-03). The domain checks must therefore see a Decimal128
    // rather than deferring on it, or `{$log: [Decimal128("2.5"), 1]}` reports
    // the operator unsupported where mongod names the bad base.
    let n = math_operand_domain(&vals[0], "$log's argument must be numeric, not ", 28756)?;
    let base = math_operand_domain(&vals[1], "$log's base must be numeric, not ", 28757)?;
    // Out-of-domain args, named rather than deferred (NaN passes through).
    if n <= 0.0 {
        return Err(Fallback::mongo(
            28758,
            format!(
                "$log's argument must be a positive number, but is {}",
                crate::format_double_g(n)
            ),
        ));
    }
    if base <= 0.0 || base == 1.0 {
        return Err(Fallback::mongo(
            28759,
            format!(
                "$log's base must be a positive number not equal to 1, but is {}",
                py_num_str(&vals[1])
            ),
        ));
    }
    // A decimal operand makes both decimal, and mongod's answer is
    // `ln(n) / ln(base)` in Decimal128 (`Decimal128::logarithm(base)`). Each
    // `ln` is correctly rounded here -- the authorised last-digit divergence
    // of the decimal transcendentals.
    if vals.iter().any(|v| matches!(v, Bson::Decimal128(_))) {
        let dn = crate::decimal::from_bson(&vals[0]).ok_or(Fallback::Defer)?;
        let db = crate::decimal::from_bson(&vals[1]).ok_or(Fallback::Defer)?;
        // A NaN answers a DOUBLE nan, as `$ln` does (measured 8.2.11).
        if matches!(dn, crate::decimal::Dec::Nan) || matches!(db, crate::decimal::Dec::Nan) {
            return Ok(Bson::Double(f64::NAN));
        }
        let r = crate::decimal::ln(&dn)
            .zip(crate::decimal::ln(&db))
            .and_then(|(a, b)| crate::decimal::div(&a, &b))
            .ok_or(Fallback::Defer)?;
        return crate::decimal::to_bson(&r).ok_or(Fallback::Defer);
    }
    // CPython's math.log(n, base) is log(n)/log(base); same operations -> same
    // result under the shared platform libm.
    Ok(Bson::Double(n.ln() / base.ln()))
}

// `$pow`: [base, exp]. Both integer types with a non-negative exponent give an
// exact integer (Python `int**int`); anything else (a float operand, a negative
// exponent, or integer overflow past int64) is a Double / defers. Mirrors
// `expressions._op_pow`.
fn op_pow(arg: &Bson, ctx: &Ctx) -> R {
    let vals = eval_args(arg, ctx)?;
    if vals.len() != 2 {
        return Err(Fallback::Defer);
    }
    if is_null(&vals[0]) || is_null(&vals[1]) {
        return Ok(Bson::Null);
    }
    // The type guard runs before the integer fast path below: `as_float_like`
    // would otherwise coerce a bool to 1.0 and answer a number where mongod
    // refuses.
    let is_dec = |v: &Bson| matches!(v, Bson::Decimal128(_));
    // `math_operand_named` refuses a decimal outright, so it only vets the
    // other kinds -- base first, as mongod reports them.
    if !is_dec(&vals[0]) {
        math_operand_named(&vals[0], "$pow's base must be numeric, not ", 28762)?;
    }
    if !is_dec(&vals[1]) {
        math_operand_named(&vals[1], "$pow's exponent must be numeric, not ", 28763)?;
    }
    if is_dec(&vals[0]) || is_dec(&vals[1]) {
        // One decimal operand makes the answer a decimal, whichever side it is.
        let (Some(b), Some(e)) = (
            crate::decimal::from_bson(&vals[0]),
            crate::decimal::from_bson(&vals[1]),
        ) else {
            return Err(Fallback::Defer);
        };
        return match crate::decimal::pow(&b, &e) {
            Err(crate::decimal::ZeroToNegativePower) => Err(Fallback::mongo(
                28764,
                "$pow cannot take a base of 0 and a negative exponent",
            )),
            Ok(r) => r
                .as_ref()
                .and_then(crate::decimal::to_bson)
                .ok_or(Fallback::Defer),
        };
    }
    if let (b @ (Bson::Int32(_) | Bson::Int64(_)), e @ (Bson::Int32(_) | Bson::Int64(_))) =
        (&vals[0], &vals[1])
    {
        let base = as_int_like(b).unwrap();
        let exp = as_int_like(e).unwrap();
        if exp >= 0 {
            // An integral result keeps an integral width; one that outgrows
            // i128 falls through to the double path below, where mongod also
            // lands (`$pow: [10, 400]` is `inf`).
            if let Some(r) = u32::try_from(exp).ok().and_then(|e| base.checked_pow(e)) {
                return Ok(int_result(r, is_int64(b) || is_int64(e)));
            }
        } else if base == 1 || base == -1 {
            // The one integral answer a negative exponent has: mongod keeps
            // it integral, `{$pow: [1, -5]}` is int32 1 and `[-1, -5]` is -1
            // (measured 8.2.11, 2026-10-22).
            let r = if base == 1 || exp % 2 == 0 { 1 } else { -1 };
            return Ok(int_result(r, is_int64(b) || is_int64(e)));
        }
        // any other negative exponent -> float, handled below.
    }
    let (Some(a), Some(b)) = (as_float_like(&vals[0]), as_float_like(&vals[1])) else {
        return Err(Fallback::Defer);
    };
    if a == 0.0 && b < 0.0 {
        return Err(Fallback::mongo(
            28764,
            "$pow cannot take a base of 0 and a negative exponent",
        ));
    }
    // f64::powf already yields NaN for a negative base with a fractional
    // exponent (matching mongod / the Python complex->NaN guard).
    Ok(Bson::Double(a.powf(b)))
}

// Shared arg parse for `$round` / `$trunc`: `[n, place?]` or a bare `n`. A
// non-integer `place` becomes 0 (mirrors the Python impls). An empty list defers
// (Python raises / index-errors).
/// The inclusive range mongod accepts for a `$round` / `$trunc` precision.
const PRECISION_MIN: i64 = -20;
const PRECISION_MAX: i64 = 100;

/// `Value::integral()` is a 32-BIT test, not a "has no fractional part" test,
/// which is why an int64 precision of 2^31 is refused as "not integral" while
/// 2^31 - 1 gets as far as the range check. Probed 8.2.11, 2026-09-01.
const INT32_MIN_F: f64 = i32::MIN as f64;
const INT32_MAX_F: f64 = i32::MAX as f64;

/// Validate a `$round` / `$trunc` precision the way mongod does. Three steps in
/// this order, each with its own code:
///
/// 1. `Value::coerceToLong` — a non-numeric (string, bool, ...) is
///    Location16004, a double NaN / Infinity is Location31109.
/// 2. `Value::integral()` — Location51082.
/// 3. the `[-20, 100]` bounds — Location51083.
///
/// `Ok(None)` means a null / missing precision, which makes the whole operator
/// null. Mirrors `expressions.py::_round_precision`.
fn round_precision(place: &Bson, op: &str) -> Result<Option<i64>, Fallback> {
    let value: f64 = match place {
        Bson::Null | Bson::Undefined => return Ok(None),
        Bson::Int32(n) => *n as f64,
        Bson::Int64(n) => *n as f64,
        Bson::Double(d) => *d,
        // The canonical decimal string parses exactly over the whole region
        // this function can accept; anything it cannot represent is far outside
        // the int32 window and lands on Location51082 either way.
        // A decimal NaN or infinity is not integral (51082): only a DOUBLE
        // goes through `coerceToLong`'s 31109 first (measured 8.2.11,
        // 2026-10-22).
        Bson::Decimal128(d) => {
            let value = d.to_string().parse::<f64>().unwrap_or(f64::NAN);
            if value.is_finite() {
                value
            } else {
                f64::MAX
            }
        }
        other => {
            return Err(Fallback::mongo(
                16004,
                format!(
                    "can't convert from BSON type {} to long",
                    crate::query::bson_type_name(other)
                ),
            ));
        }
    };
    if !value.is_finite() {
        return Err(Fallback::mongo(
            31109,
            format!(
                "Can't coerce out of range value {} to long",
                format_double_g(value)
            ),
        ));
    }
    if !(INT32_MIN_F..=INT32_MAX_F).contains(&value) || value.fract() != 0.0 {
        return Err(Fallback::mongo(
            51082,
            // The doubled space after "to" is mongod's own.
            format!("precision argument to  {op} must be a integral value"),
        ));
    }
    let n = value as i64;
    if !(PRECISION_MIN..=PRECISION_MAX).contains(&n) {
        return Err(Fallback::mongo(
            51083,
            format!(
                "cannot apply {op} with precision value {n} value must be in \
                 [{PRECISION_MIN}, {PRECISION_MAX}]"
            ),
        ));
    }
    Ok(Some(n))
}

/// `$round` / `$trunc`'s value and place, in mongod's order (8.2.11,
/// 2026-10-22): a null or missing value is null before the place is even
/// looked at (`{$round: [null, 200]}` is null, not 51083), a non-number is
/// 51081 whatever the place, and only then is the place validated. `None`
/// means the answer is null.
fn round_trunc_args(arg: &Bson, ctx: &Ctx, op: &str) -> Result<Option<(Bson, i32)>, Fallback> {
    let (value, place) = match arg {
        Bson::Array(a) if !a.is_empty() => (&a[0], a.get(1)),
        Bson::Array(_) => return Err(Fallback::Defer),
        other => (other, None),
    };
    let n = eval(value, ctx)?;
    if is_null(&n) {
        return Ok(None);
    }
    if !matches!(
        n,
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
    ) {
        return Err(Fallback::mongo(
            51081,
            format!(
                "{op} only supports numeric types, not {}",
                crate::query::bson_type_name(&n)
            ),
        ));
    }
    let place = match place {
        // A null precision makes the whole operator null, which is distinct
        // from a precision of 0.
        Some(p) => match round_precision(&eval(p, ctx)?, op)? {
            Some(p) => p as i32,
            None => return Ok(None),
        },
        None => 0,
    };
    Ok(Some((n, place)))
}

/// A double rounded as mongod rounds it: converted to a Decimal128 of 34
/// significant digits, rounded there, and converted back. So it is the
/// double's exact binary value that rounds, not its shortest decimal text:
/// `{$round: [2.675, 2]}` is 2.67 and `{$trunc: [1.45, 2]}` 1.44, because
/// those doubles sit just below 2.675 and 1.45 (measured 8.2.11,
/// 2026-10-22). `(x * 10^p).round() / 10^p`, which stood here, rounded the
/// text, lost digits at large magnitudes and overflowed `1e300` to infinity.
fn double_rounded(x: f64, place: i32, mode: crate::decimal::RoundMode) -> R {
    if !x.is_finite() {
        return Ok(Bson::Double(x));
    }
    let d = crate::decimal::parse(&format!("{x:.33e}")).ok_or(Fallback::Defer)?;
    let rounded = crate::decimal::round_to_exp(&d, -place, mode).ok_or(Fallback::Defer)?;
    crate::decimal::to_string(&rounded)
        .parse::<f64>()
        .map(Bson::Double)
        .map_err(|_| Fallback::Defer)
}

// `$round`: round-half-to-even. An int stays an int (unchanged for place >= 0;
// rounded to the 10^|place| place for place < 0); a double rounds through a
// Decimal128 (`double_rounded`).
/// `v` rounded half-to-even at `10^power`, entirely in integers.
///
/// `power` is non-negative. Ties go to the even multiple, which is what
/// `$round` does at every other place.
fn round_half_even_i128(v: i128, power: i32) -> i128 {
    let Some(scale) = 10i128.checked_pow(power as u32) else {
        return 0; // rounding to a place wider than the value: everything drops
    };
    let quotient = v / scale;
    let remainder = (v % scale).abs();
    let half = scale / 2;
    let bump = remainder > half || (remainder == half && quotient % 2 != 0);
    let adjusted = if bump {
        quotient + if v < 0 { -1 } else { 1 }
    } else {
        quotient
    };
    adjusted * scale
}

fn op_round(arg: &Bson, ctx: &Ctx) -> R {
    let Some((n, place)) = round_trunc_args(arg, ctx, "$round")? else {
        return Ok(Bson::Null);
    };
    match n {
        Bson::Int32(_) | Bson::Int64(_) => {
            if place >= 0 {
                return Ok(n);
            }
            // INTEGER arithmetic, not f64: `9223372036854775807` does not
            // survive a round trip through a double, and mongod keeps it
            // exactly -- `{$round: [Int64(2**63 - 1), -2]}` is
            // `9223372036854775800` (probed 8.2.11, 2026-09-03).
            let iv = as_int_like(&n).unwrap();
            let rounded = round_half_even_i128(iv, -place);
            // Rounding UP out of int64 is an error on mongod, not a widening
            // to double: `{$round: [Int64(2**63 - 1), -1]}` needs
            // 9223372036854775810 and reports 51080 instead.
            if i64::try_from(rounded).is_err() {
                return Err(Fallback::mongo(
                    51080,
                    format!(
                        "invalid conversion from Decimal128 result in $round \
                         resulting from arguments: [{iv}, {place}]"
                    ),
                ));
            }
            // mongod widens an int32 result only past int32's TOP: one below
            // its bottom is cast back to int32 and wraps, so
            // `{$round: [-2147483648, -1]}` is int32 2147483646 (measured
            // 8.2.11, 2026-10-22).
            if matches!(n, Bson::Int32(_)) && rounded <= i32::MAX as i128 {
                return Ok(Bson::Int32(rounded as i64 as i32));
            }
            Ok(int_result(rounded, is_int64(&n)))
        }
        Bson::Double(d) => double_rounded(d, place, crate::decimal::RoundMode::HalfEven),
        // The RESULT keeps the requested place as its quantum: `2.567` at
        // place 2 is `2.57`, and `25` at place -1 is `2E+1`.
        v @ Bson::Decimal128(_) => decimal_rounded(&v, -place, crate::decimal::RoundMode::HalfEven),
        _ => Err(Fallback::Defer),
    }
}

// `$trunc`: truncate toward zero to `place` decimals. An integer stays an
// integer; a double truncates through a Decimal128 (`double_rounded`).
fn op_trunc(arg: &Bson, ctx: &Ctx) -> R {
    let Some((n, place)) = round_trunc_args(arg, ctx, "$trunc")? else {
        return Ok(Bson::Null);
    };
    match n {
        // Toward ZERO at the requested place, keeping it as the quantum:
        // `2.567` at place 2 is `2.56`, not the `2.57` `$round` gives.
        Bson::Decimal128(_) => decimal_rounded(&n, -place, crate::decimal::RoundMode::Trunc),
        _ => {
            // An INTEGER truncates in integer arithmetic: a double round trip
            // loses `9223372036854775807`, which mongod keeps exactly.
            if matches!(n, Bson::Int32(_) | Bson::Int64(_)) {
                let iv = as_int_like(&n).expect("checked integer above");
                let kept = if place >= 0 {
                    iv
                } else {
                    match 10i128.checked_pow((-place) as u32) {
                        Some(scale) => iv - (iv % scale),
                        None => 0, // truncating to a place wider than the value
                    }
                };
                return Ok(int_result(kept, is_int64(&n)));
            }
            let Bson::Double(x) = n else {
                return Err(Fallback::Defer); // round_trunc_args admits numbers only
            };
            double_rounded(x, place, crate::decimal::RoundMode::Trunc)
        }
    }
}

/// A `$sortArray` direction: any number equal to 1 or -1 (`-1.0`,
/// `Decimal128("-1")` and a long all count, measured 8.2.11).
fn sort_array_direction(v: &Bson) -> Option<i32> {
    if !matches!(
        v,
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
    ) || crate::query::is_nan_bson(v)
    {
        return None;
    }
    let n = numeric::classify(v)?;
    [1, -1].into_iter().find(|d| {
        numeric::classify(&Bson::Int32(*d))
            .is_some_and(|k| numeric::cmp(&n, &k) == Some(std::cmp::Ordering::Equal))
    })
}

/// `$sortArray`'s parse, as mongod 8.2.11 checks it: an object (2942500) of
/// `input` and `sortBy` (2942501), both present (2942502 / 2942503); `sortBy`
/// a number that is 1 or -1 (2942506), or a non-empty document whose every
/// value is (2942505); anything else 2942507. Measured 2026-10-22.
fn sort_array_parse(arg: &Bson) -> Result<(), Fallback> {
    let refuse = |code: i32, message: String| Err(Fallback::mongo(code, message).bare());
    let Bson::Document(d) = arg else {
        return refuse(
            2942500,
            format!(
                "$sortArray requires an object as an argument, found: {}",
                type_name(arg)
            ),
        );
    };
    if let Some(k) = d.keys().find(|k| !matches!(k.as_str(), "input" | "sortBy")) {
        return refuse(
            2942501,
            format!("$sortArray found an unknown argument: {k}"),
        );
    }
    if !d.contains_key("input") {
        return refuse(
            2942502,
            "$sortArray requires 'input' to be specified".into(),
        );
    }
    let Some(sort_by) = d.get("sortBy") else {
        return refuse(
            2942503,
            "$sortArray requires 'sortBy' to be specified".into(),
        );
    };
    match sort_by {
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_) => {
            if sort_array_direction(sort_by).is_none() {
                return refuse(
                    2942506,
                    "The $sort element value must be either 1 or -1".into(),
                );
            }
        }
        Bson::Document(fields) => {
            if fields.is_empty() {
                return refuse(
                    2942505,
                    "BadValue: The sort pattern is empty when it should be a set of fields.".into(),
                );
            }
            if fields.values().any(|v| sort_array_direction(v).is_none()) {
                return refuse(
                    2942505,
                    "BadValue: The sort element value must be either 1 or -1".into(),
                );
            }
        }
        _ => return refuse(
            2942507,
            "The $sort is invalid: use 1/-1 to sort the whole element, or {field:1/-1} to sort \
                 embedded fields"
                .into(),
        ),
    }
    Ok(())
}

// The sort key for one `$sortArray` element under a `sortBy` field: the field's
// value in a document element; anything else -- a scalar, or a document
// without the field -- is missing, which sorts as null and keeps its place
// among the others (`[3, 1, {a: 0}]` by `{a: 1}` stays `[3, 1, {a: 0}]` on
// mongod 8.2.11; this used to sort a scalar by its own value).
fn sort_array_field_value(elem: &Bson, field: &str) -> Bson {
    match elem {
        Bson::Document(d) => paths::get_path(d, field).cloned().unwrap_or(Bson::Null),
        _ => Bson::Null,
    }
}

/// `$sortArray`: `{input, sortBy}` (checked by `sort_array_parse`). `sortBy` is
/// a direction (sort whole elements) or a `{field: direction, ...}` document;
/// the order is BSON order (`order::cmp`). mongod sorts the array with
/// `std::sort` and its `PatternValueCmp`, which is not stable: elements whose
/// keys tie come where the build's C++ library leaves them
/// ([`crate::stl::build_sort`]; measured on mongod 8.2.11 for Windows, whose
/// order over 40 and 100 tied elements is MSVC's, RM-10036).
fn op_sort_array(arg: &Bson, ctx: &Ctx) -> R {
    let spec = arg.as_document().ok_or(Fallback::Defer)?;
    let (Some(input), Some(sort_by)) = (spec.get("input"), spec.get("sortBy")) else {
        return Err(Fallback::Defer);
    };
    let input = eval(input, ctx)?;
    let mut out = match input {
        v if is_null(&v) => return Ok(Bson::Null),
        Bson::Array(a) => a,
        other => {
            return Err(Fallback::mongo(
                2942504,
                format!(
                    "The input argument to $sortArray must be an array, but was of type: {}",
                    type_name(&other)
                ),
            )
            .with_folded(false))
        }
    };
    if !out.iter().all(crate::order::is_sortable) {
        return Err(Fallback::Defer);
    }
    match sort_by {
        Bson::Document(fields) => {
            // `PatternValueCmp`: the first field whose values differ decides.
            let pattern: Vec<(&String, bool)> = fields
                .iter()
                .map(|(f, d)| (f, sort_array_direction(d) == Some(-1)))
                .collect();
            crate::stl::build_sort(&mut out, &|a: &Bson, b: &Bson| {
                for (field, desc) in &pattern {
                    let o = crate::order::cmp(
                        &sort_array_field_value(a, field),
                        &sort_array_field_value(b, field),
                    );
                    if o != std::cmp::Ordering::Equal {
                        return (if *desc { o.reverse() } else { o }) == std::cmp::Ordering::Less;
                    }
                }
                false
            });
        }
        direction => {
            let desc = sort_array_direction(direction) == Some(-1);
            crate::stl::build_sort(&mut out, &|a: &Bson, b: &Bson| {
                let o = crate::order::cmp(a, b);
                (if desc { o.reverse() } else { o }) == std::cmp::Ordering::Less
            });
        }
    }
    Ok(Bson::Array(out))
}

// --- $dateToParts (timezone-aware; `iso8601: true` switches to ISO parts) ---

fn op_date_to_parts(arg: &Bson, ctx: &Ctx) -> R {
    let Bson::Document(d) = arg else {
        return Err(Fallback::Defer);
    };
    precheck_constant_timezone(d, ctx, None)?;
    // mongod 8.2.11 checks `iso8601` first -- a non-boolean is 40521 even
    // beside a null date -- then answers null for a null one or a null date;
    // the date may be a Timestamp or an ObjectId, and anything else is 16006.
    let iso8601 = match d.get("iso8601").map(|e| eval(e, ctx)).transpose()? {
        None => false,
        Some(Bson::Boolean(b)) => b,
        Some(v) if is_null(&v) => return Ok(Bson::Null),
        Some(v) => {
            return Err(Fallback::mongo(
                40521,
                format!("iso8601 must evaluate to a bool, found {}", type_name(&v)),
            ))
        }
    };
    let date = eval_opt(d.get("date"), ctx)?;
    match date_like_ms(&date) {
        _ if is_null(&date) => Ok(Bson::Null),
        None => Err(Fallback::mongo(
            16006,
            format!("can't convert from BSON type {} to Date", type_name(&date)),
        )),
        Some(base) => {
            // A `timezone` shifts the instant into that zone before the parts are
            // read (instant→wall-clock, unambiguous); absent/UTC leaves it in UTC.
            let tz = eval_timezone(d.get("timezone"), ctx, None)?;
            if matches!(tz, TzArg::Null) {
                return Ok(Bson::Null);
            }
            let millis = base + timezone_offset_ms(tz.as_spec(), base)?;
            let days = millis.div_euclid(86_400_000);
            let ms = millis.rem_euclid(86_400_000);
            let (y, m, dy) = civil_from_days(days);
            let mut out = Document::new();
            if iso8601 {
                let (iso_year, iso_week) = iso_year_week(y, m, dy).ok_or(Fallback::Defer)?;
                let iso_dow = (days + 3).rem_euclid(7) + 1;
                out.insert("isoWeekYear".to_string(), Bson::Int32(iso_year as i32));
                out.insert("isoWeek".to_string(), Bson::Int32(iso_week as i32));
                out.insert("isoDayOfWeek".to_string(), Bson::Int32(iso_dow as i32));
            } else {
                out.insert("year".to_string(), Bson::Int32(y as i32));
                out.insert("month".to_string(), Bson::Int32(m as i32));
                out.insert("day".to_string(), Bson::Int32(dy as i32));
            }
            out.insert("hour".to_string(), Bson::Int32((ms / 3_600_000) as i32));
            out.insert(
                "minute".to_string(),
                Bson::Int32(((ms / 60_000) % 60) as i32),
            );
            out.insert("second".to_string(), Bson::Int32(((ms / 1000) % 60) as i32));
            out.insert("millisecond".to_string(), Bson::Int32((ms % 1000) as i32));
            Ok(Bson::Document(out))
        }
    }
}

/// A `$dateFromParts` component as an `i64`: an integral int, long, double or
/// decimal that fits 64 bits, as mongod's `integral64Bit()` reads it. `None`
/// for anything else (bool, a fractional or non-finite number, a string...).
fn dfp_int(v: &Bson) -> Option<i64> {
    match v {
        Bson::Int32(x) => Some(*x as i64),
        Bson::Int64(x) => Some(*x),
        Bson::Double(x) if x.is_finite() && x.fract() == 0.0 && x.abs() < 9.2e18 => Some(*x as i64),
        Bson::Decimal128(_) => {
            let d = crate::decimal::from_bson(v)?;
            if crate::decimal::is_integral(&d) {
                crate::decimal::trunc_to_i64(&d)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Read one `$dateFromParts` component, as mongod's
/// `evaluateNumberWithDefault[AndBounds]`: absent -> `default`; nullish ->
/// `Ok(None)` (the operator answers null); not an integer -> 40515; and, for a
/// `bounded` component, outside a 16-bit range -> 31034 (probed 8.2.11,
/// 2026-10-16: month, day, hour, minute, isoWeek and isoDayOfWeek are
/// bounded; year and isoWeekYear have their own range check, and second and
/// millisecond none at all).
fn dfp_comp(
    d: &Document,
    name: &str,
    default: i64,
    bounded: bool,
    ctx: &Ctx,
) -> Result<Option<i64>, Fallback> {
    let Some(e) = d.get(name) else {
        return Ok(Some(default));
    };
    let v = eval(e, ctx)?;
    if matches!(v, Bson::Null | Bson::Undefined) {
        return Ok(None);
    }
    let Some(n) = dfp_int(&v) else {
        return Err(Fallback::mongo(
            40515,
            format!(
                "'{name}' must evaluate to an integer, found {} with value {}",
                type_name(&v),
                crate::aggregate::render_value_compact(&v)
            ),
        ));
    };
    if bounded && !(-32768..=32767).contains(&n) {
        return Err(Fallback::mongo(
            31034,
            format!(
                "'{name}' must evaluate to a value in the range [-32768, 32767]; \
                 value {n} is not in range"
            ),
        ));
    }
    Ok(Some(n))
}

/// Days since 1970-01-01 of the Monday of ISO week 1 of `iso_year`, via `chrono`.
fn iso_week1_monday_days(iso_year: i64) -> Option<i64> {
    use chrono::{Datelike, NaiveDate, Weekday};
    let d = NaiveDate::from_isoywd_opt(i32::try_from(iso_year).ok()?, 1, Weekday::Mon)?;
    Some(days_from_civil(
        d.year() as i64,
        d.month() as i64,
        d.day() as i64,
    ))
}

fn op_date_from_parts(arg: &Bson, ctx: &Ctx) -> R {
    let Bson::Document(d) = arg else {
        return Err(Fallback::Defer);
    };
    precheck_constant_timezone(d, ctx, None)?;
    // mongod's `ExpressionDateFromParts::evaluate`, in its order (probed
    // 8.2.11, 2026-10-16): the time of day, then the zone, then the date --
    // and a null anywhere answers null, short-circuiting what follows it, so
    // `{year: null, month: "x"}` is null while `{month: null, hour: "x"}` is
    // the hour's error.
    macro_rules! comp {
        ($name:literal, $default:literal, $bounded:literal) => {
            match dfp_comp(d, $name, $default, $bounded, ctx)? {
                Some(v) => v,
                None => return Ok(Bson::Null),
            }
        };
    }
    let hour = comp!("hour", 0, true);
    let minute = comp!("minute", 0, true);
    let second = comp!("second", 0, false);
    let ms = comp!("millisecond", 0, false);
    let tz = match eval_timezone(d.get("timezone"), ctx, None)? {
        TzArg::Null => return Ok(Bson::Null),
        tz => tz,
    };
    let total_days = if d.contains_key("year") {
        let year = comp!("year", 1970, false);
        let month = comp!("month", 1, true);
        let day = comp!("day", 1, true);
        if !(1..=9999).contains(&year) {
            return Err(Fallback::mongo(
                40523,
                format!("'year' must evaluate to an integer in the range 1 to 9999, found {year}"),
            ));
        }
        // Rollover is mongod's: month 13 is the next January, day 0 the last
        // of the month before, and the result may leave 1..9999 (`{year:
        // 9999, month: 13}` is a date in 10000).
        let total_months = year * 12 + (month - 1);
        days_from_civil(
            total_months.div_euclid(12),
            total_months.rem_euclid(12) + 1,
            1,
        ) + (day - 1)
    } else if d.contains_key("isoWeekYear") {
        let iso_year = comp!("isoWeekYear", 1970, false);
        let iso_week = comp!("isoWeek", 1, true);
        let iso_dow = comp!("isoDayOfWeek", 1, true);
        if !(1..=9999).contains(&iso_year) {
            return Err(Fallback::mongo(
                31095,
                format!(
                    "'isoWeekYear' must evaluate to an integer in the range 1 to 9999, found {iso_year}"
                ),
            ));
        }
        iso_week1_monday_days(iso_year).ok_or(Fallback::Defer)? + (iso_week - 1) * 7 + (iso_dow - 1)
    } else {
        // A parse error mongod raises before evaluation (40516); the command
        // layer's argument check reports it, so this is unreachable there.
        return Err(Fallback::Defer);
    };
    let local = (|| {
        total_days
            .checked_mul(86_400_000)?
            .checked_add(hour * 3_600_000 + minute * 60_000)?
            .checked_add(second.checked_mul(1_000)?)?
            .checked_add(ms)
    })()
    .ok_or(Fallback::Defer)?;
    // The parts ARE a local wall clock, so this is the wall-clock -> instant
    // direction.
    let millis = tz_instant_from_local_ms(tz.as_spec(), local)?;
    Ok(Bson::DateTime(bson::DateTime::from_millis(millis)))
}

/// `$tsSecond` (seconds) / `$tsIncrement` (increment) of a BSON Timestamp, as a
/// long. Null / missing → null; a non-timestamp defers (Python raises 5687301/2).
fn op_ts_field(arg: &Bson, ctx: &Ctx, seconds: bool) -> R {
    match eval(arg, ctx)? {
        Bson::Null => Ok(Bson::Null),
        Bson::Timestamp(ts) => Ok(Bson::Int64(if seconds {
            ts.time as i64
        } else {
            ts.increment as i64
        })),
        // The leading space is mongod's own, not a typo here (probed 8.2.11).
        other => Err(wrong_type(
            if seconds { 5687301 } else { 5687302 },
            &format!(
                " Argument to $ts{} must be a timestamp, but is {{}}",
                if seconds { "Second" } else { "Increment" }
            ),
            arg,
            &other,
            ctx,
        )),
    }
}

// --- wrong-typed operands: mongod's error, not a defer ------------------
//
// Every helper below exists because an operator that had to REFUSE an argument
// could only `Fallback::Defer`, and a defer on the standalone Rust server is an
// error saying the OPERATOR is unsupported. `{$size: 1}` told the client this
// server cannot do `$size`; it can, and 1 is not an array. Probed against
// mongod 8.2.11 (2026-09-02) one operator at a time -- the wordings below are
// mongod's own and are NOT interchangeable ("found: {}" vs "but is {}" vs
// "but was of type: {}", and `$tsSecond`'s verbatim leading space).

/// True when `arg` is a field path (or `$$REMOVE`) that resolves to nothing.
///
/// [`eval`] reports an absent field and an explicit null alike as `Bson::Null`,
/// but mongod's wrong-type messages distinguish them: `{$size: "$nosuch"}` says
/// `missing` where `{$size: null}` says `null`. Only the message needs the
/// distinction, so it is recovered while one is being built rather than
/// threaded through evaluation -- which would change the value path, and the
/// value path is right.
fn operand_is_missing(arg: &Bson, ctx: &Ctx) -> bool {
    // A query filter's sort key is missing (`op_meta`; RM-633).
    if let Bson::Document(d) = arg {
        return d.len() == 1
            && matches!(d.get("$meta"), Some(Bson::String(k)) if k == "sortKey")
            && in_query_filter();
    }
    let Bson::String(s) = arg else { return false };
    if s == "$$REMOVE" {
        return true;
    }
    match s.strip_prefix('$') {
        Some(path) if !path.starts_with('$') => expr_path(ctx.doc, path).is_none(),
        _ => false,
    }
}

/// The type name mongod prints for `value`, which `arg` evaluated to.
fn operand_type_name(arg: &Bson, value: &Bson, ctx: &Ctx) -> &'static str {
    if matches!(value, Bson::Null | Bson::Undefined) && operand_is_missing(arg, ctx) {
        "missing"
    } else {
        crate::query::bson_type_name(value)
    }
}

/// mongod's rejection of a wrong-typed operand, ready for the wire. `template`
/// carries one `{}` where the operand's type name goes.
///
/// The constant-folding verdict is deliberately NOT stamped here: `eval` already
/// applies it to any `folded: None` error, from the whole operator argument,
/// which is what mongod uses (`{$log: ["$n", 1]}` is an executor error despite
/// its constant base). Stamping it again from the offending sub-expression
/// would disagree with that on operators whose bad operand is the constant one.
fn wrong_type(code: i32, template: &str, arg: &Bson, value: &Bson, ctx: &Ctx) -> Fallback {
    Fallback::mongo(
        code,
        template.replace("{}", operand_type_name(arg, value, ctx)),
    )
}

/// The BSON type string mongod's `$type` reports for a value.
fn type_name(v: &Bson) -> &'static str {
    if let Some((t, _)) = crate::bsondoc::as_raw_text(v) {
        return crate::bsondoc::raw_text_type_name(t);
    }
    if crate::bsondoc::as_invalid_utf8(v).is_some() {
        return "string";
    }
    match v {
        Bson::Null => "null",
        Bson::Boolean(_) => "bool",
        Bson::Int32(_) => "int",
        Bson::Int64(_) => "long",
        Bson::Double(_) => "double",
        Bson::Decimal128(_) => "decimal",
        Bson::String(_) => "string",
        Bson::Binary(_) => "binData",
        Bson::ObjectId(_) => "objectId",
        Bson::DateTime(_) => "date",
        Bson::Timestamp(_) => "timestamp",
        Bson::RegularExpression(_) => "regex",
        Bson::MinKey => "minKey",
        Bson::MaxKey => "maxKey",
        Bson::Array(_) => "array",
        Bson::Document(_) => "object",
        Bson::Undefined => "undefined",
        Bson::Symbol(_) => "symbol",
        Bson::JavaScriptCode(_) => "javascript",
        Bson::JavaScriptCodeWithScope(_) => "javascriptWithScope",
        Bson::DbPointer(_) => "dbPointer",
    }
}

/// `$type`: the BSON type string. A field path that doesn't resolve yields
/// `"missing"` (mongod distinguishes an absent field from an explicit null).
fn op_type(arg: &Bson, ctx: &Ctx) -> R {
    if let Bson::String(s) = arg {
        // `$$REMOVE` IS the missing value -- probed.
        if s == "$$REMOVE" {
            return Ok(Bson::String("missing".into()));
        }
        if let Some(path) = s.strip_prefix('$') {
            if !path.starts_with('$') && expr_path(ctx.doc, path).is_none() {
                return Ok(Bson::String("missing".into()));
            }
        }
    }
    // Any other operand that evaluates to missing -- a `$meta` mongod has no
    // value for, a `$getField` of an absent field -- is "missing" too.
    match eval_field(arg, ctx)? {
        Field::Missing => Ok(Bson::String("missing".into())),
        Field::Value(v) => Ok(Bson::String(type_name(&v).into())),
    }
}

/// `$isNumber`: true for int / long / double / decimal (not bool).
fn op_is_number(arg: &Bson, ctx: &Ctx) -> R {
    Ok(Bson::Boolean(matches!(
        eval(arg, ctx)?,
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
    )))
}

/// `$toHashedIndexKey`: mongod's hashed-index key of the value (see
/// [`crate::hashed`]). The argument is one expression, an array literal
/// included: `{$toHashedIndexKey: [1]}` hashes the array `[1]`, and a missing
/// value hashes as null (mongod 8.2.11).
/// `$_internalFindAllValuesAtPath`'s path, as mongod 8.2.11's parser takes
/// it: one constant (a `$literal` included, in a list of one or not), a
/// string, a valid `FieldPath` (measured 2026-11-13). A list of another
/// length is the 16020 arity check's.
fn find_all_values_path(arg: &Bson) -> Result<Option<&str>, Fallback> {
    let arg = match arg {
        Bson::Array(a) if a.len() == 1 => &a[0],
        Bson::Array(_) => return Ok(None),
        other => other,
    };
    let constant = match arg {
        // The operand parses before the const check (RM-594).
        Bson::String(s) if s == "$" => return crate::expr_parse::operand(arg).map(|_| None),
        Bson::String(s) if s.starts_with('$') => None,
        Bson::Document(d) if d.len() == 1 => d.get("$literal").or_else(|| d.get("$const")),
        Bson::Document(_) | Bson::Array(_) => None,
        other => Some(other),
    };
    let Some(constant) = constant else {
        return Err(Fallback::mongo(
            5511201,
            "Expected const expression as argument to _internalFindAllValuesAtPath",
        )
        .bare());
    };
    let Bson::String(path) = constant else {
        return Err(Fallback::mongo(
            9567004,
            "$_internalFindAllValuesAtPath requires argument to be a string",
        )
        .bare());
    };
    if let Some(e) = crate::expr_parse::field_path_error(path) {
        return Err(e);
    }
    Ok(Some(path))
}

/// `$_internalFindAllValuesAtPath`: every value at a dotted path, as a
/// collection's `distinct` reads them -- an array met on the way is walked,
/// one at its end gives its elements -- once each, in BSON order under the
/// collation (mongod's `BSONElementSet`). mongod runs a `distinct` of a
/// view through it (RM-493).
fn op_find_all_values_at_path(arg: &Bson, ctx: &Ctx) -> R {
    let Some(path) = find_all_values_path(arg)? else {
        return Err(Fallback::Defer);
    };
    let (found, _) = crate::get_path_values(ctx.doc, path);
    let mut values: Vec<Bson> = Vec::new();
    for v in found {
        match v {
            Bson::Array(items) => values.extend(items.iter().cloned()),
            other => values.push(other.clone()),
        }
    }
    values.sort_by(crate::order::cmp);
    values.dedup_by(|later, first| crate::order::cmp(later, first) == std::cmp::Ordering::Equal);
    Ok(Bson::Array(values))
}

fn op_to_hashed_index_key(arg: &Bson, ctx: &Ctx) -> R {
    let v = eval(arg, ctx)?;
    Ok(crate::hashed::operator_key((!is_missing(&v)).then_some(&v)))
}

/// `$isArray`: true iff the argument is an array.
fn op_is_array(arg: &Bson, ctx: &Ctx) -> R {
    Ok(Bson::Boolean(matches!(eval(arg, ctx)?, Bson::Array(_))))
}

/// `$strcasecmp`: case-insensitive compare of two strings → -1 / 0 / 1. A null
/// operand is the empty string; the upper-casing is ASCII-only, like `$toUpper`
/// (mongod reports `strcasecmp("ß", "SS")` as 1, not 0); a non-string,
/// non-integer operand defers.
fn op_strcasecmp(arg: &Bson, ctx: &Ctx) -> R {
    let vals = eval_args(arg, ctx)?;
    if vals.len() != 2 {
        return Err(Fallback::Defer);
    }
    let to_str = |v: &Bson| -> Result<Vec<u8>, Fallback> {
        // mongod coerces each operand with the SAME rule `$toLower` uses -- a
        // double, date or Decimal128 all render, and only the types that rule
        // rejects are 16007. This listed int and long alone and deferred the
        // rest, so `{$strcasecmp: [1.5, 1]}` reported `$strcasecmp` unsupported
        // where mongod answers 1 (probed 8.2.11, 2026-09-03).
        if !is_case_convertible(v) {
            return Err(Fallback::mongo(
                16007,
                format!(
                    "can't convert from BSON type {} to String",
                    crate::query::bson_type_name(v)
                ),
            ));
        }
        coerce_to_bytes(v).map(|mut t| {
            t.make_ascii_uppercase();
            t
        })
    };
    let (a, b) = (to_str(&vals[0])?, to_str(&vals[1])?);
    Ok(Bson::Int32(match a.cmp(&b) {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }))
}

/// `$replaceOne` / `$replaceAll`: replace occurrence(s) of `find` in `input` with
/// `replacement`. Any null input/find/replacement → null; a non-string one defers
/// (Python raises 51745). Mirrors the pure `_op_replace`.
fn op_replace(arg: &Bson, ctx: &Ctx, all: bool) -> R {
    let Bson::Document(d) = arg else {
        return Err(Fallback::Defer);
    };
    let (Some(ie), Some(fe), Some(re)) = (d.get("input"), d.get("find"), d.get("replacement"))
    else {
        return Err(Fallback::Defer);
    };
    let (iv, fv, rv) = (eval(ie, ctx)?, eval(fe, ctx)?, eval(re, ctx)?);
    // Each argument's type in turn, a null one let by, and only then a null
    // answer: `{input: "$nope", find: 1}` is the `find` error (measured
    // 8.2.11, 2026-10-23). A non-string here answered "not supported".
    let op = if all { "$replaceAll" } else { "$replaceOne" };
    for (v, name, code) in [
        (&iv, "input", 10503904),
        (&fv, "find", 10503901),
        (&rv, "replacement", 10503902),
    ] {
        if !matches!(v, Bson::Null | Bson::Undefined | Bson::String(_)) && invalid_utf8(v).is_none()
        {
            return Err(Fallback::mongo(
                code,
                format!(
                    "{op} requires that '{name}' be a string, found: {}",
                    crate::aggregate::render_value_compact(v)
                ),
            ));
        }
    }
    // Any of the three not UTF-8 (RM-222): replace in the bytes.
    if [&iv, &fv, &rv].iter().any(|v| invalid_utf8(v).is_some()) {
        let (Some(input), Some(find), Some(with)) =
            (str_bytes(&iv), str_bytes(&fv), str_bytes(&rv))
        else {
            return Ok(Bson::Null);
        };
        let out = crate::rawstr::replace(input, find, with, all);
        fits_a_string(out.len())?;
        return Ok(bytes_string(out));
    }
    let (Bson::String(input), Bson::String(find), Bson::String(rep)) = (iv, fv, rv) else {
        return Ok(Bson::Null);
    };
    let out = if all {
        input.replace(&find, &rep)
    } else {
        input.replacen(&find, &rep, 1)
    };
    fits_a_string(out.len())?;
    Ok(Bson::String(out))
}

// --- $range -------------------------------------------------------------

const RANGE_MEMORY_LIMIT: i128 = 100 * 1024 * 1024;

/// One `$range` argument. mongod has a separate code for each position and for
/// each of the two ways it can be wrong -- non-numeric vs not representable as
/// a 32-bit integer -- so this takes both. These used to defer, which on the
/// standalone Rust server told the client `$range` itself was unsupported.
///
/// The "type:bool" run-together in the STEP message is mongod's own; the
/// starting and ending messages have the space. Probed 8.2.11, 2026-09-01.
/// How mongod renders the operand in `$range`'s "32-bit integer" complaint.
///
/// NOT the same rule as `trig_operand_repr`, which is the point of having two:
/// `$range` keeps an integer's digits (`1099511627776`) where `$acos` converts
/// to double first and prints `1.09951e+12`. A decimal keeps its own
/// representation in both. Probed 8.2.11 (2026-09-03).
fn range_operand_repr(b: &Bson) -> String {
    match b {
        Bson::Int32(n) => n.to_string(),
        Bson::Int64(n) => n.to_string(),
        Bson::Decimal128(d) => d.to_string(),
        other => format_double_g(as_float_like(other).unwrap_or(f64::NAN)),
    }
}

fn range_int(b: &Bson, which: &str, numeric_code: i32, repr_code: i32) -> Result<i64, Fallback> {
    // A Decimal128 IS numeric here -- it fails the 32-bit check below, not the
    // type check. `as_float_like` does not cover it, so without this
    // `{$range: [Decimal128("2.5"), 1]}` reported the wrong code (34443 rather
    // than 34444).
    let is_decimal = matches!(b, Bson::Decimal128(_));
    if matches!(b, Bson::Boolean(_)) || (!is_decimal && as_float_like(b).is_none()) {
        let sep = if numeric_code == 34447 { "" } else { " " };
        return Err(Fallback::mongo(
            numeric_code,
            format!(
                "$range requires a numeric {which} value, found value of type:{sep}{}",
                if matches!(b, Bson::Undefined) {
                    "missing"
                } else {
                    crate::query::bson_type_name(b)
                }
            ),
        ));
    }
    let too_wide = || {
        Err(Fallback::mongo(
            repr_code,
            format!(
                "$range requires {} {which} value that can be represented as a \
                 32-bit integer, found value: {}",
                if which == "ending" { "an" } else { "a" },
                range_operand_repr(b)
            ),
        ))
    };
    match coerce_index(b) {
        // 32-BIT, not 64: `{$range: [Int64(2**40), 1]}` is this error on mongod,
        // where accepting the i64 built a range of a trillion elements and
        // answered `[]`.
        IdxCoerce::Int(i) if i32::try_from(i).is_ok() => Ok(i),
        _ => too_wide(),
    }
}

fn op_range(arg: &Bson, ctx: &Ctx) -> R {
    let Bson::Array(a) = arg else {
        return Err(Fallback::Defer);
    };
    if !(2..=3).contains(&a.len()) {
        return Err(Fallback::Defer);
    }
    // mongod validates all three for TYPE first, then all three for
    // representability -- so `{$range: ["x", 5.5]}` reports the string, not the
    // 5.5. Matching that order is why the two checks are separate codes here.
    // A missing operand is named "missing" in the error, as mongod names it.
    let start_v = eval_field_value(&a[0], ctx)?;
    let end_v = eval_field_value(&a[1], ctx)?;
    let step_v = if a.len() == 3 {
        eval_field_value(&a[2], ctx)?
    } else {
        Bson::Int32(1)
    };
    let start = range_int(&start_v, "starting", 34443, 34444)? as i128;
    let end = range_int(&end_v, "ending", 34445, 34446)? as i128;
    let step = range_int(&step_v, "step", 34447, 34448)? as i128;
    if step == 0 {
        return Err(Fallback::mongo(
            34449,
            "$range requires a non-zero step value",
        ));
    }
    // mongod's limit is on MEMORY, estimated before building anything: 16
    // bytes per element plus 40, with the element count taken as the TRUNCATED
    // quotient (so `[0, 20000000, 3]` is estimated at 6666666 elements, not
    // 6666667). Over 100 MiB is 146. Measured 8.2.11 (2026-09-30). This used to
    // refuse anything past 100,000 elements, which mongod answers happily.
    let delta = end - start;
    if (delta > 0) == (step > 0) && delta != 0 {
        let bytes = 16 * (delta / step).abs() + 40;
        if bytes > RANGE_MEMORY_LIMIT {
            return Err(Fallback::mongo(
                146,
                format!(
                    "$range would use too much memory ({bytes} bytes) and cannot spill to \
                     disk. Memory limit: {RANGE_MEMORY_LIMIT} bytes"
                ),
            ));
        }
        room_for_values((delta / step).unsigned_abs() as usize)?;
    }
    let mut out = Vec::new();
    let mut i = start;
    while (step > 0 && i < end) || (step < 0 && i > end) {
        out.push(int_to_bson(i).ok_or(Fallback::Defer)?);
        i += step;
    }
    Ok(Bson::Array(out))
}

fn op_str_len_bytes(arg: &Bson, ctx: &Ctx) -> R {
    let v = eval(arg, ctx)?;
    if let Some(b) = str_bytes(&v) {
        return Ok(Bson::Int32(b.len() as i32)); // byte length
    }
    Err(wrong_type(
        34473,
        "$strLenBytes requires a string argument, found: {}",
        arg,
        &v,
        ctx,
    ))
}

// --- string index / substr / trim --------------------------------------

fn find_slice<T: PartialEq>(hay: &[T], needle: &[T]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > hay.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).find(|&i| hay[i..i + needle.len()] == *needle)
}

/// Emulate Python `str.find(sub, start, end)` (or `bytes.find`). CPython's
/// `adjust_indices` clamps `end` to `[0, len]` but only floors `start` at 0 —
/// it is NOT capped at `len` (unlike slice indexing), so `start > end` (incl.
/// `start > len`) yields -1 even for an empty needle. The match must lie within
/// `[start, end)`; the result is an index in the original sequence (or -1).
fn index_of_window<T: PartialEq>(hay: &[T], needle: &[T], start: i64, end: i64) -> i32 {
    let n = hay.len() as i64;
    let e = if end > n {
        n
    } else if end < 0 {
        (end + n).max(0)
    } else {
        end
    };
    let s = if start < 0 { (start + n).max(0) } else { start };
    if s > e {
        return -1; // empty/invalid window -> not found (matches CPython)
    }
    match find_slice(&hay[s as usize..e as usize], needle) {
        Some(r) => (s + r as i64) as i32,
        None => -1,
    }
}

fn op_index_of(arg: &Bson, ctx: &Ctx, bytes: bool) -> R {
    let Bson::Array(a) = arg else {
        return Err(Fallback::Defer);
    };
    if !(2..=4).contains(&a.len()) {
        return Err(Fallback::Defer);
    }
    let s = eval(&a[0], ctx)?;
    if is_null(&s) {
        return Ok(Bson::Null);
    }
    // One code per POSITION -- 40091/40092 for `$indexOfBytes` and 40093/40094
    // for `$indexOfCP`, probed 8.2.11 (2026-09-02).
    let (first_code, second_code) = if bytes {
        (40091, 40092)
    } else {
        (40093, 40094)
    };
    let name = if bytes { "$indexOfBytes" } else { "$indexOfCP" };
    // A string that is not UTF-8 on either side (RM-222): mongod's byte walk.
    if let Some(hay) = str_bytes(&s) {
        let needle_v = eval(&a[1], ctx)?;
        if let Some(needle) = str_bytes(&needle_v) {
            if invalid_utf8(&s).is_some() || invalid_utf8(&needle_v).is_some() {
                let op = name;
                let bound = |idx: usize, which: &str, ctx: &Ctx| -> Result<Option<i64>, Fallback> {
                    if a.len() <= idx {
                        return Ok(None);
                    }
                    index_of_pos(op, which, &eval(&a[idx], ctx)?).map(Some)
                };
                let start = bound(2, "starting", ctx)?.unwrap_or(0).max(0) as usize;
                let end = bound(3, "ending", ctx)?.map(|e| e.max(0) as usize);
                return Ok(Bson::Int32(if bytes {
                    crate::rawstr::index_of_bytes(hay, needle, start, end)
                } else {
                    crate::rawstr::index_of_cp(hay, needle, start, end)
                        .map_err(|(code, msg)| Fallback::mongo(code, msg))?
                }));
            }
        }
    }
    let Bson::String(s) = &s else {
        return Err(wrong_type(
            first_code,
            &format!("{name} requires a string as the first argument, found: {{}}"),
            &a[0],
            &s,
            ctx,
        ));
    };
    let s = s.clone();
    let needle_v = eval(&a[1], ctx)?;
    let Bson::String(needle) = &needle_v else {
        return Err(wrong_type(
            second_code,
            &format!("{name} requires a string as the second argument, found: {{}}"),
            &a[1],
            &needle_v,
            ctx,
        ));
    };
    let needle = needle.clone();
    let len = if bytes { s.len() } else { s.chars().count() } as i64;
    // start/end must be a non-negative int or whole double (mongod). These used
    // to DEFER so Python would raise the exact error -- which works on the
    // Python server and tells a client of the standalone Rust server that
    // `$indexOfCP` is unsupported.
    let op = if bytes { "$indexOfBytes" } else { "$indexOfCP" };
    let bound = |idx: usize, which: &str, default: i64, ctx: &Ctx| -> Result<i64, Fallback> {
        if a.len() <= idx {
            return Ok(default);
        }
        index_of_pos(op, which, &eval(&a[idx], ctx)?)
    };
    let (start, end) = (bound(2, "starting", 0, ctx)?, bound(3, "ending", len, ctx)?);
    let idx = if bytes {
        index_of_window(s.as_bytes(), needle.as_bytes(), start, end)
    } else {
        let hay: Vec<char> = s.chars().collect();
        let nd: Vec<char> = needle.chars().collect();
        index_of_window(&hay, &nd, start, end)
    };
    Ok(Bson::Int32(idx))
}

/// A `$substrBytes` index, coerced to a long the way mongod coerces it: a
/// double truncates and one no long holds is 31109; a decimal rounds half to
/// even (`1.5` is 2) and one no long holds -- NaN, an infinity, 1E+20 -- is
/// `INT64_MIN`, Decimal128's invalid-conversion result, so as a start it is
/// 50752 "(got: -9223372036854775808)" and as a length it means "to the
/// end". Anything else is not a number. Measured 8.2.11, 2026-10-20 and
/// 2026-10-22.
fn substr_bytes_index(
    v: &Bson,
    code: i32,
    label: &str,
    arg: &Bson,
    ctx: &Ctx,
) -> Result<i64, Fallback> {
    let out_of_range = |shown: String| {
        Fallback::mongo(
            31109,
            format!("Can't coerce out of range value {shown} to long"),
        )
    };
    let in_range = |d: f64| (-9.223_372_036_854_776e18..9.223_372_036_854_776e18).contains(&d);
    match v {
        Bson::Int32(n) => Ok(i64::from(*n)),
        Bson::Int64(n) => Ok(*n),
        Bson::Double(d) if in_range(*d) => Ok(d.trunc() as i64),
        Bson::Double(d) => Err(out_of_range(format_double_g(*d))),
        Bson::Decimal128(_) => Ok(crate::decimal::from_bson(v)
            .and_then(|d| crate::decimal::round_to_exp(&d, 0, crate::decimal::RoundMode::HalfEven))
            .and_then(|d| crate::decimal::trunc_to_i64(&d))
            .unwrap_or(i64::MIN)),
        other => Err(wrong_type(
            code,
            &format!("$substrBytes:  {label} must be a numeric type (is BSON type {{}})"),
            arg,
            other,
            ctx,
        )),
    }
}

fn op_substr_bytes(arg: &Bson, ctx: &Ctx) -> R {
    let Bson::Array(a) = arg else {
        return Err(Fallback::Defer);
    };
    if a.len() != 3 {
        return Err(Fallback::Defer);
    }
    let s = eval(&a[0], ctx)?;
    if is_null(&s) {
        return Ok(Bson::String(String::new()));
    }
    // Coerced, not required to be a string -- the same rule `$substrCP` uses.
    if !is_case_convertible(&s) {
        return Err(Fallback::mongo(
            16007,
            format!(
                "can't convert from BSON type {} to String",
                crate::query::bson_type_name(&s)
            ),
        ));
    }
    let s = coerce_to_bytes(&s)?;
    let start_v = eval(&a[1], ctx)?;
    let length_v = eval(&a[2], ctx)?;
    let start = substr_bytes_index(&start_v, 16034, "starting index", &a[1], ctx)?;
    let length = substr_bytes_index(&length_v, 16035, "length", &a[2], ctx)?;
    let bytes = s.as_slice();
    let blen = bytes.len() as i64;
    // A negative start is refused; a negative length means "to the end".
    // These four refusals deferred; mongod's texts, double space and all,
    // measured 8.2.11, 2026-10-20.
    if start < 0 {
        return Err(Fallback::mongo(
            50752,
            format!("$substrBytes:  starting index must be non-negative (got: {start})"),
        ));
    }
    // mongod rejects a byte range whose start is a UTF-8 continuation byte, or
    // whose end splits a character -- even for an empty (length 0) range, which
    // the from_utf8 check below would miss. Python raises 28656 / 28657 here;
    // the core defers.
    if start < blen && (bytes[start as usize] & 0xC0) == 0x80 {
        return Err(Fallback::mongo(
            28656,
            "$substrBytes:  Invalid range, starting index is a UTF-8 continuation byte.",
        ));
    }
    let end = if length < 0 {
        blen
    } else {
        start.saturating_add(length)
    };
    if (0..blen).contains(&end) && (bytes[end as usize] & 0xC0) == 0x80 {
        return Err(Fallback::mongo(
            28657,
            "$substrBytes:  Invalid range, ending index is in the middle of a UTF-8 character.",
        ));
    }
    let stop = if length < 0 {
        blen
    } else {
        start.saturating_add(length)
    };
    let (s_i, e_i) = (norm_index(start, blen), norm_index(stop, blen));
    let slice: &[u8] = if s_i >= e_i {
        &[]
    } else {
        &bytes[s_i as usize..e_i as usize]
    };
    // The bytes in range, as mongod returns them: the checks above keep a
    // valid string's slice valid, and a string that is not UTF-8 keeps its
    // bytes (RM-222).
    Ok(bytes_string(slice.to_vec()))
}

/// The code points `$trim` / `$ltrim` / `$rtrim` strip when no `chars` is
/// given. This is mongod's documented table, confirmed by probe against 8.2.11
/// (2026-09-01) -- it is NOT "Unicode whitespace": U+0085, U+2028, U+2029,
/// U+202F, U+205F and U+3000 are all whitespace to Python and to Rust, and
/// mongod leaves every one of them in place. Kept in lockstep with
/// `secantus.expressions.TRIM_WHITESPACE`.
const TRIM_WHITESPACE: [char; 20] = [
    '\u{0000}', '\u{0009}', '\u{000a}', '\u{000b}', '\u{000c}', '\u{000d}', '\u{0020}', '\u{00a0}',
    '\u{1680}', '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}', '\u{2005}', '\u{2006}',
    '\u{2007}', '\u{2008}', '\u{2009}', '\u{200a}',
];

#[derive(Clone, Copy)]
enum TrimSide {
    Both,
    Left,
    Right,
}

fn op_trim(arg: &Bson, ctx: &Ctx, side: TrimSide) -> R {
    let Bson::Document(d) = arg else {
        return Err(Fallback::Defer);
    };
    let input = eval_opt(d.get("input"), ctx)?;
    if is_null(&input) {
        return Ok(Bson::Null);
    }
    // mongod names the operator and renders the value (probed 8.2.11,
    // 2026-10-16); these deferred, which on this server read as "$trim is
    // not supported".
    let name = match side {
        TrimSide::Both => "$trim",
        TrimSide::Left => "$ltrim",
        TrimSide::Right => "$rtrim",
    };
    let refuse = |code: i32, what: &str, v: &Bson| {
        Fallback::mongo(
            code,
            format!(
                "{name} requires {what} to be a string, got {} (of type {}) instead.",
                crate::aggregate::render_value_compact(v),
                type_name(v)
            ),
        )
    };
    // A string that is not UTF-8 in the input or the `chars` (RM-222): trim
    // the bytes, splitting `chars` into code points as mongod does.
    if invalid_utf8(&input).is_some()
        || d.get("chars")
            .is_some_and(|e| matches!(eval(e, ctx), Ok(ref v) if invalid_utf8(v).is_some()))
    {
        let Some(s) = str_bytes(&input) else {
            return Err(refuse(50699, "its input", &input));
        };
        let chars = match d.get("chars") {
            Some(e) => eval(e, ctx)?,
            None => Bson::String(TRIM_WHITESPACE.iter().collect()),
        };
        if is_null(&chars) {
            return Ok(Bson::Null);
        }
        let Some(cb) = str_bytes(&chars) else {
            return Err(refuse(50700, "'chars'", &chars));
        };
        // mongod names the three operators together here (measured 8.2.11,
        // 2026-10-27).
        let points = crate::rawstr::trim_code_points(cb).map_err(|(code, msg)| {
            Fallback::mongo(
                code,
                format!("Failed to parse \"chars\" argument to $trim/$ltrim/$rtrim: {msg}"),
            )
        })?;
        let (left, right) = match side {
            TrimSide::Both => (true, true),
            TrimSide::Left => (true, false),
            TrimSide::Right => (false, true),
        };
        return Ok(bytes_string(
            crate::rawstr::trim(s, &points, left, right).to_vec(),
        ));
    }
    let Bson::String(s) = input else {
        return Err(refuse(50699, "its input", &input));
    };
    // With no `chars`, mongod trims a FIXED table of 20 whitespace code points
    // (TRIM_WHITESPACE) -- not "whatever the language calls whitespace". Probed
    // 8.2.11 (2026-09-01): mongod leaves U+2028 / U+3000 in place, where both
    // Python's `str.strip()` and Rust's `str::trim` remove them. Deferring here
    // made the standalone Rust server error on the *default* form of the
    // operator, which is the common one.
    let chars = match d.get("chars") {
        Some(e) => eval(e, ctx)?,
        None => Bson::String(TRIM_WHITESPACE.iter().collect()),
    };
    if is_null(&chars) {
        return Ok(Bson::Null); // chars: null -> null result (mongod)
    }
    let Bson::String(chars) = chars else {
        return Err(refuse(50700, "'chars'", &chars));
    };
    let pat = |c: char| chars.contains(c);
    let trimmed = match side {
        TrimSide::Both => s.trim_matches(pat),
        TrimSide::Left => s.trim_start_matches(pat),
        TrimSide::Right => s.trim_end_matches(pat),
    };
    Ok(Bson::String(trimmed.to_string()))
}

fn op_array_to_object(arg: &Bson, ctx: &Ctx) -> R {
    let value = eval(arg, ctx)?;
    let entries = match &value {
        Bson::Null => return Ok(Bson::Null),
        Bson::Array(a) => a.clone(),
        _ => {
            return Err(wrong_type(
                40386,
                "$arrayToObject requires an array input, found: {}",
                arg,
                &value,
                ctx,
            ))
        }
    };
    // The FIRST element sets the form, and every later one must share it.
    // Each refusal is mongod's own, measured 8.2.11, 2026-10-20 (these all
    // deferred, and a mixed list answered an object).
    let consistent = |code: i32, seen: &str, found: &Bson| {
        Fallback::mongo(
            code,
            format!(
                "$arrayToObject requires a consistent input format. Elements mustall be arrays \
                 or all be objects. {seen} was detected, now found: {}",
                type_name(found)
            ),
        )
    };
    let objects = matches!(entries.first(), Some(Bson::Document(_)));
    let mut out = Document::new();
    for (i, e) in entries.into_iter().enumerate() {
        match e {
            Bson::Document(d) if objects => {
                if d.len() != 2 {
                    return Err(Fallback::mongo(
                        40392,
                        format!(
                            "$arrayToObject requires an object keys of 'k' and 'v'. Found \
                             incorrect number of keys:{}",
                            d.len()
                        ),
                    ));
                }
                let (Some(k), Some(v)) = (d.get("k"), d.get("v")) else {
                    return Err(Fallback::mongo(
                        40393,
                        format!(
                            "$arrayToObject requires an object with keys 'k' and 'v'. Missing \
                             either or both keys from: {}",
                            crate::aggregate::render_value_compact(&Bson::Document(d.clone()))
                        ),
                    ));
                };
                // A key that is not UTF-8 names the field of those bytes (RM-222).
                if let Some(b) = invalid_utf8(k) {
                    out.insert(crate::bsondoc::escape_key(b), v.clone());
                    continue;
                }
                let Bson::String(k) = k else {
                    return Err(Fallback::mongo(
                        40394,
                        format!(
                            "$arrayToObject requires an object with keys 'k' and 'v', where the \
                             value of 'k' must be of type string. Found type: {}",
                            type_name(k)
                        ),
                    ));
                };
                if k.contains('\0') {
                    return Err(Fallback::mongo(
                        4940401,
                        "Key field cannot contain an embedded null byte",
                    ));
                }
                out.insert(k.clone(), v.clone());
            }
            Bson::Array(pair) if !objects => {
                if pair.len() != 2 {
                    return Err(Fallback::mongo(
                        40397,
                        format!(
                            "$arrayToObject requires an array of size 2 arrays,found array of \
                             size: {}",
                            pair.len()
                        ),
                    ));
                }
                if let Some(b) = invalid_utf8(&pair[0]) {
                    out.insert(crate::bsondoc::escape_key(b), pair[1].clone());
                    continue;
                }
                let Bson::String(k) = &pair[0] else {
                    return Err(Fallback::mongo(
                        40395,
                        format!(
                            "$arrayToObject requires an array of key-value pairs, where the key \
                             must be of type string. Found key type: {}",
                            type_name(&pair[0])
                        ),
                    ));
                };
                if k.contains('\0') {
                    return Err(Fallback::mongo(
                        4940400,
                        "Key field cannot contain an embedded null byte",
                    ));
                }
                out.insert(k.clone(), pair[1].clone());
            }
            // A first element that is neither a `{k, v}` document nor a pair
            // is named by TYPE -- probed 8.2.11 (2026-09-03).
            other if i > 0 && objects => return Err(consistent(40391, "Object", &other)),
            other if i > 0 => return Err(consistent(40396, "Array", &other)),
            other => {
                return Err(Fallback::mongo(
                    40398,
                    format!(
                        "Unrecognised input type format for $arrayToObject: {}",
                        crate::query::bson_type_name(&other)
                    ),
                ))
            }
        }
    }
    Ok(Bson::Document(out))
}

/// Python `==` (used by `$in` membership and `$eq` element semantics, and by
/// the diff engine): numbers bridge with bool-as-int, strings/null/oid/date/etc.
/// by type, arrays/docs structurally. `Err(Fallback::Defer)` for Decimal128
/// (uncertain) and exotic types.
pub fn py_eq(a: &Bson, b: &Bson) -> Result<bool, Fallback> {
    // Symbol / JS-Code (with or without scope) compare by value — used by the
    // oplog update-diff to detect a changed Code/Symbol field, and by `$eq`.
    // Cross-type and other exotic values (DbPointer / Undefined) still defer.
    match (a, b) {
        (Bson::Symbol(x), Bson::Symbol(y)) => return Ok(x == y),
        (Bson::JavaScriptCode(x), Bson::JavaScriptCode(y)) => return Ok(x == y),
        (Bson::JavaScriptCodeWithScope(x), Bson::JavaScriptCodeWithScope(y)) => {
            return Ok(x.code == y.code && x.scope == y.scope)
        }
        _ => {}
    }
    // JavaScript is its own BSON type, so a `Code` is never equal to a string,
    // a number or anything else -- the same-type cases are answered above, and
    // `Code` vs `CodeWithScope` are different types too. This fell through to
    // the `is_exotic` defer below, which on the standalone server made
    // `$addToSet: Code("ab")` into `["ab"]` answer `BadValue` instead of
    // appending, and `$set` of a `Code` value fail outright (the oplog
    // update-diff walks every field through here).
    {
        let js = |v: &Bson| {
            matches!(
                v,
                Bson::JavaScriptCode(_) | Bson::JavaScriptCodeWithScope(_)
            )
        };
        if js(a) || js(b) {
            return Ok(false);
        }
    }
    // Decimal128 used to defer here, and the cost of that was out of all
    // proportion to the operator: the oplog update-diff walks every field of
    // the OLD and NEW document through `py_eq`, so a single Decimal128 anywhere
    // in a document made `compute_update_description` defer -- and a defer on
    // the standalone Rust server is an error, so `{$set: {z: 1}}` against a
    // document holding one answered "query uses a construct the Rust server
    // does not support". A collection with a Decimal128 field was effectively
    // un-updatable (probed 2026-09-01).
    //
    // `numeric::classify` has handled Decimal128 all along -- only the
    // `fast_cmp_numberish` path above declines it -- so the comparison is
    // already available; equality just was not asking for it. NaN equals NaN
    // for query purposes (see the note below), which `numeric::cmp` reports as
    // incomparable, so that case is answered before asking.
    if matches!(a, Bson::Decimal128(_)) || matches!(b, Bson::Decimal128(_)) {
        if is_exotic(a) || is_exotic(b) {
            return Err(Fallback::Defer);
        }
        let (Some(na), Some(nb)) = (numeric::classify(a), numeric::classify(b)) else {
            // One side is not a number at all: different BSON types, not equal.
            return Ok(false);
        };
        if crate::query::is_nan_bson(a) || crate::query::is_nan_bson(b) {
            return Ok(crate::query::is_nan_bson(a) && crate::query::is_nan_bson(b));
        }
        return Ok(numeric::cmp(&na, &nb) == Some(std::cmp::Ordering::Equal));
    }
    if is_exotic(a) || is_exotic(b) {
        return Err(Fallback::Defer);
    }
    // A bool is NOT a number to mongod, so `{$eq: [true, 1]}` is false. The
    // numberish fast path below treats them together (Python's `True == 1`),
    // which answered true. Guarded here rather than in `numeric::is_numberish`,
    // which the arithmetic paths also use.
    if matches!(a, Bson::Boolean(_)) != matches!(b, Bson::Boolean(_)) {
        return Ok(false);
    }
    // NaN equals NaN, and `fast_cmp_numberish` reports it as INCOMPARABLE --
    // so `{$eq: [NaN, NaN]}` answered false for two plain doubles while the
    // Decimal128 branch above got it right, leaving the operator's answer
    // dependent on which numeric type happened to hold the NaN. mongod says
    // true for all four combinations (probed 8.2.11, 2026-09-09).
    if crate::query::is_nan_bson(a) || crate::query::is_nan_bson(b) {
        return Ok(crate::query::is_nan_bson(a) && crate::query::is_nan_bson(b));
    }
    if let Some(r) = numeric::fast_cmp_numberish(a, b) {
        return Ok(r == Some(std::cmp::Ordering::Equal));
    }
    if numeric::is_numberish(a) != numeric::is_numberish(b) {
        return Ok(false);
    }
    Ok(match (a, b) {
        (Bson::Null, Bson::Null) => true,
        // Each is a type with one value (RM-234): with no arm here they fell to
        // `false`, so `{$eq: [MinKey, MinKey]}` was false and `$ne` true.
        (Bson::MinKey, Bson::MinKey) | (Bson::MaxKey, Bson::MaxKey) => true,
        // Equal by the active collation when an aggregation or update runs
        // with one. The change-stream diff turns it off first (`diff.rs`):
        // whether a write CHANGED a value is never a collation question.
        (Bson::String(x), Bson::String(y)) => {
            x == y || crate::collation::active_compare(x, y) == std::cmp::Ordering::Equal
        }
        (Bson::ObjectId(x), Bson::ObjectId(y)) => x == y,
        (Bson::DateTime(x), Bson::DateTime(y)) => x == y,
        (Bson::Timestamp(x), Bson::Timestamp(y)) => x == y,
        (Bson::Binary(x), Bson::Binary(y)) => x.subtype == y.subtype && x.bytes == y.bytes,
        (Bson::RegularExpression(x), Bson::RegularExpression(y)) => {
            x.pattern == y.pattern && x.options == y.options
        }
        (Bson::Array(x), Bson::Array(y)) => {
            if x.len() != y.len() {
                false
            } else {
                for (xe, ye) in x.iter().zip(y) {
                    if !py_eq(xe, ye)? {
                        return Ok(false);
                    }
                }
                true
            }
        }
        // Field by field IN ORDER, as mongod compares documents (RM-235):
        // `{b: 1, a: 1}` is not `{a: 1, b: 1}`. Looking each name up in the
        // other document made them equal.
        (Bson::Document(x), Bson::Document(y)) => {
            if x.len() != y.len() {
                false
            } else {
                for ((xk, xv), (yk, yv)) in x.iter().zip(y) {
                    if xk != yk || !py_eq(xv, yv)? {
                        return Ok(false);
                    }
                }
                true
            }
        }
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_updates_pipeline_reads_no_metadata() {
        // Measured 8.2.11, 2026-12-29.
        let read = || {
            evaluate(
                &doc! {},
                &bson::bson!({"$ifNull": [{"$meta": "textScore"}, 7]}),
                &Vars::new(),
            )
        };
        assert!(read().is_err());
        assert_eq!(super::with_metadata_missing(read).unwrap(), Bson::Int32(7));
        assert!(read().is_err());
    }

    #[test]
    fn date_arithmetic_rounds_as_mongod_does() {
        // Measured on mongod 8.2.11, 2026-10-20 (RM-212).
        let base = bson::DateTime::from_millis(1_577_836_800_000);
        let d = doc! {"d": base, "e": bson::DateTime::from_millis(1_577_923_200_000)};
        let ms = |v: Bson| match v {
            Bson::DateTime(t) => t.timestamp_millis() - base.timestamp_millis(),
            other => panic!("not a date: {other:?}"),
        };
        let eval = |e: Bson| evaluate(&d, &e, &Vars::new());
        assert_eq!(
            ms(eval(bson::bson!({"$add": ["$d", 1.5, 1.5]})).unwrap()),
            4
        );
        assert_eq!(ms(eval(bson::bson!({"$add": ["$d", -0.5]})).unwrap()), -1);
        let half = "2.5".parse::<bson::Decimal128>().unwrap();
        assert_eq!(ms(eval(bson::bson!({"$add": ["$d", half]})).unwrap()), 2);
        assert_eq!(
            ms(eval(bson::bson!({"$subtract": ["$d", 2.5]})).unwrap()),
            -3
        );
        assert_eq!(
            eval(bson::bson!({"$subtract": ["$e", "$d"]})).unwrap(),
            Bson::Int64(86_400_000)
        );
        assert_eq!(eval(bson::bson!({"$add": []})).unwrap(), Bson::Int32(0));
        assert_eq!(
            eval(bson::bson!({"$add": ["$d", "$e"]}))
                .unwrap_err()
                .as_mongo()
                .map(|e| e.0),
            Some(16612)
        );
        assert_eq!(
            eval(bson::bson!({"$subtract": ["$d", f64::NAN]}))
                .unwrap_err()
                .as_mongo()
                .map(|e| e.0),
            Some(15)
        );
        assert_eq!(
            eval(bson::bson!({"$subtract": [5, "$d"]}))
                .unwrap_err()
                .as_mongo()
                .map(|e| e.1.to_string()),
            Some("can't $subtract date from int".to_string())
        );
    }

    use super::*;
    use bson::doc;

    fn ev(doc: Document, expr: Bson) -> Bson {
        evaluate(&doc, &expr, &Vars::new()).expect("should not fall back")
    }

    /// Mongod 8.2.11, 2027-01-01.
    #[test]
    fn concat_arrays_of_one_operand_without_a_list() {
        let d = doc! {"a": [1, 2], "n": Bson::Null, "k": 5};
        for (operand, expected) in [
            (Bson::from("$a"), bson::bson!([1, 2])),
            (Bson::from("$n"), Bson::Null),
            (Bson::from("$missing"), Bson::Null),
            (Bson::Null, Bson::Null),
            (bson::bson!({"$literal": [1]}), bson::bson!([1])),
        ] {
            let expr = Bson::Document(doc! {"$concatArrays": operand.clone()});
            assert_eq!(ev(d.clone(), expr), expected, "{operand}");
        }
    }

    #[test]
    fn paths_and_literals() {
        assert_eq!(ev(doc! {"a": 5}, Bson::String("$a".into())), Bson::Int32(5));
        assert_eq!(
            ev(doc! {}, Bson::String("hi".into())),
            Bson::String("hi".into())
        );
        assert_eq!(ev(doc! {}, Bson::String("$missing".into())), Bson::Null);
    }

    #[test]
    fn unknown_expr_operator_detected() {
        assert_eq!(
            first_unknown_expr_operator(&bson::bson!({"$notreal": [1, 2]})),
            Some("$notreal".to_string())
        );
        // Nested inside a recognised operator's argument.
        assert_eq!(
            first_unknown_expr_operator(&bson::bson!({"$add": [1, {"$bogus": 2}]})),
            Some("$bogus".to_string())
        );
        // A field-path / literal / recognised operator is not "unknown".
        assert_eq!(
            first_unknown_expr_operator(&Bson::String("$a".into())),
            None
        );
        assert_eq!(
            first_unknown_expr_operator(&bson::bson!({"$add": [1, 2]})),
            None
        );
    }

    #[test]
    fn unknown_expr_operator_flags_a_name_off_the_list() {
        // The only non-tautological half of the old `known_expr_ops_all_route`:
        // a name absent from the list is reported. Looping over KNOWN_EXPR_OPS
        // and asserting `first_unknown_expr_operator` accepts each one proved
        // nothing at all -- that function's entire body is a lookup in
        // KNOWN_EXPR_OPS, so the assertion was the list agreeing with itself and
        // could never fail, whatever drifted.
        assert_eq!(
            first_unknown_expr_operator(&bson::bson!({"$definitelyNotAnOp": 1})),
            Some("$definitelyNotAnOp".to_string())
        );
        for op in KNOWN_EXPR_OPS {
            let expr = Bson::Document(doc! { *op: Bson::Array(vec![]) });
            assert_eq!(first_unknown_expr_operator(&expr), None, "{op}");
        }
    }

    #[test]
    fn every_dispatched_operator_is_on_the_known_list() {
        // The direction that actually drifted, and the one nothing checked:
        // an operator `apply_op` handles but KNOWN_EXPR_OPS omits is REJECTED
        // as unknown before the evaluator runs. `$stdDevPop` / `$stdDevSamp`
        // sat that way -- implemented, tested, and unreachable through a
        // pipeline -- until a differential run against mongod 8.2.11 found it.
        //
        // Match arms cannot be enumerated at runtime, so this reads the source.
        // Crude, and that is the point: it needs no cooperation from the code
        // it guards, so adding an arm without listing the name fails here.
        let src = include_str!("expressions.rs");
        let body = match src.find("\nmod tests") {
            Some(i) => &src[..i],
            None => src,
        };

        let mut missing: Vec<&str> = Vec::new();
        for line in body.lines() {
            let line = line.trim();
            // `"$op" => ...` and `"$a" | "$b" => ...`, but not the `_ =>` arm
            // and not a string that merely contains `=>` elsewhere.
            let Some(arrow) = line.find("=>") else {
                continue;
            };
            let head = line[..arrow].trim();
            if !head.starts_with('"') {
                continue;
            }
            for name in head.split('|') {
                let name = name.trim().trim_matches('"');
                if name.starts_with('$')
                    && !KNOWN_EXPR_OPS.contains(&name)
                    && !missing.contains(&name)
                {
                    missing.push(name);
                }
            }
        }

        assert!(
            missing.is_empty(),
            "dispatched by apply_op but absent from KNOWN_EXPR_OPS, so a \
             pipeline using them gets `168 Unrecognized expression`: {missing:?}"
        );
    }

    #[test]
    fn rand_returns_double_in_unit_interval() {
        for _ in 0..256 {
            match evaluate(&doc! {}, &bson::bson!({"$rand": {}}), &Vars::new()).unwrap() {
                Bson::Double(v) => assert!((0.0..1.0).contains(&v), "out of range: {v}"),
                other => panic!("$rand returned non-double: {other:?}"),
            }
        }
        // Non-empty / wrong-typed argument defers (Python raises a parse error).
        assert!(evaluate(&doc! {}, &bson::bson!({"$rand": {"x": 1}}), &Vars::new()).is_err());
        assert!(evaluate(&doc! {}, &bson::bson!({"$rand": 5}), &Vars::new()).is_err());
    }

    #[test]
    fn comparison_and_logic() {
        assert_eq!(
            ev(doc! {"a": 5, "b": 3}, bson::bson!({"$gt": ["$a", "$b"]})),
            Bson::Boolean(true)
        );
        assert_eq!(
            ev(doc! {"a": 1, "b": 3}, bson::bson!({"$gt": ["$a", "$b"]})),
            Bson::Boolean(false)
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$eq": [1, 1.0]})),
            Bson::Boolean(true)
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$and": [true, {"$eq": [1, 1]}]})),
            Bson::Boolean(true)
        );
    }

    #[test]
    fn arithmetic() {
        assert_eq!(
            ev(doc! {}, bson::bson!({"$add": [1, 2, 3]})),
            Bson::Int32(6)
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$subtract": [10, 3]})),
            Bson::Int32(7)
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$multiply": [2, 2.5]})),
            Bson::Double(5.0)
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$divide": [9, 2]})),
            Bson::Double(4.5)
        );
        assert_eq!(ev(doc! {}, bson::bson!({"$add": ["$x", 1]})), Bson::Null); // missing -> null
    }

    #[test]
    fn control_flow_and_arrays() {
        assert_eq!(
            ev(
                doc! {"a": 5},
                bson::bson!({"$cond": [{"$gt": ["$a", 0]}, "pos", "neg"]})
            ),
            Bson::String("pos".into())
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$ifNull": ["$x", 7]})),
            Bson::Int32(7)
        );
        assert_eq!(
            ev(
                doc! {"a": [10, 20, 30]},
                bson::bson!({"$arrayElemAt": ["$a", -1]})
            ),
            Bson::Int32(30)
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$in": [2, [1, 2, 3]]})),
            Bson::Boolean(true)
        );
    }

    #[test]
    fn new_expression_ops() {
        let ts = doc! {"t": Bson::Timestamp(bson::Timestamp { time: 1700000000, increment: 7 })};
        assert_eq!(
            ev(ts.clone(), bson::bson!({"$tsSecond": "$t"})),
            Bson::Int64(1700000000)
        );
        assert_eq!(
            ev(ts.clone(), bson::bson!({"$tsIncrement": "$t"})),
            Bson::Int64(7)
        );
        assert_eq!(ev(ts, bson::bson!({"$tsSecond": "$x"})), Bson::Null); // missing -> null
                                                                          // $type incl. missing.
        assert_eq!(
            ev(doc! {"a": 5i32}, bson::bson!({"$type": "$a"})),
            Bson::String("int".into())
        );
        assert_eq!(
            ev(doc! {"a": [1]}, bson::bson!({"$type": "$a"})),
            Bson::String("array".into())
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$type": "$zzz"})),
            Bson::String("missing".into())
        );
        // $isNumber / $isArray.
        assert_eq!(
            ev(doc! {"a": 5i32}, bson::bson!({"$isNumber": "$a"})),
            Bson::Boolean(true)
        );
        assert_eq!(
            ev(doc! {"a": true}, bson::bson!({"$isNumber": "$a"})),
            Bson::Boolean(false)
        );
        assert_eq!(
            ev(doc! {"a": [1]}, bson::bson!({"$isArray": "$a"})),
            Bson::Boolean(true)
        );
        // $strcasecmp (null -> "").
        assert_eq!(
            ev(doc! {}, bson::bson!({"$strcasecmp": ["abc", "ABC"]})),
            Bson::Int32(0)
        );
        assert_eq!(
            ev(
                doc! {"n": Bson::Null},
                bson::bson!({"$strcasecmp": ["$n", "a"]})
            ),
            Bson::Int32(-1)
        );
        // $replaceOne / $replaceAll.
        assert_eq!(
            ev(
                doc! {},
                bson::bson!({"$replaceOne": {"input": "abcabc", "find": "bc", "replacement": "X"}})
            ),
            Bson::String("aXabc".into())
        );
        assert_eq!(
            ev(
                doc! {},
                bson::bson!({"$replaceAll": {"input": "abcabc", "find": "bc", "replacement": "X"}})
            ),
            Bson::String("aXaX".into())
        );
        // ISO-week $dateFromParts.
        let iso = ev(
            doc! {},
            bson::bson!({"$dateFromParts": {"isoWeekYear": 2023, "isoWeek": 5, "isoDayOfWeek": 3}}),
        );
        assert_eq!(
            iso.as_datetime().unwrap().timestamp_millis(),
            1_675_209_600_000
        ); // 2023-02-01
           // Error paths defer.
        assert!(evaluate(
            &doc! {"a": 5i32},
            &bson::bson!({"$tsSecond": "$a"}),
            &Vars::new()
        )
        .is_err());
        assert!(evaluate(
            &doc! {},
            &bson::bson!({"$replaceOne": {"input": "a", "find": 5, "replacement": "b"}}),
            &Vars::new()
        )
        .is_err());
    }

    #[test]
    fn set_operators() {
        let arr = |xs: &[i32]| Bson::Array(xs.iter().map(|x| Bson::Int32(*x)).collect());
        // setUnion / setIntersection sorted; setDifference first-array order.
        assert_eq!(
            ev(doc! {}, bson::bson!({"$setUnion": [[3, 1, 2], [5, 4]]})),
            arr(&[1, 2, 3, 4, 5])
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$setUnion": [[3, 3, 1], [1, 2]]})),
            arr(&[1, 2, 3])
        );
        assert_eq!(
            ev(
                doc! {},
                bson::bson!({"$setIntersection": [[3, 1, 2, 5], [2, 5, 1]]})
            ),
            arr(&[1, 2, 5])
        );
        assert_eq!(
            ev(
                doc! {},
                bson::bson!({"$setDifference": [[5, 3, 1, 2], [3]]})
            ),
            arr(&[5, 1, 2])
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$setEquals": [[1, 2], [2, 1]]})),
            Bson::Boolean(true)
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$setIsSubset": [[1, 2], [1, 2, 3]]})),
            Bson::Boolean(true)
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$allElementsTrue": [[1, true]]})),
            Bson::Boolean(true)
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$allElementsTrue": [[1, 0]]})),
            Bson::Boolean(false)
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$anyElementTrue": [[0, false, 1]]})),
            Bson::Boolean(true)
        );
        // $cmp / sizes / degrees.
        assert_eq!(ev(doc! {}, bson::bson!({"$cmp": [1, 2]})), Bson::Int32(-1));
        assert_eq!(ev(doc! {}, bson::bson!({"$cmp": [5, 5]})), Bson::Int32(0));
        assert_eq!(
            ev(doc! {}, bson::bson!({"$binarySize": "héllo"})),
            Bson::Int32(6)
        );
        assert_eq!(
            ev(doc! {"a": 5i32}, bson::bson!({"$bsonSize": "$$ROOT"})),
            Bson::Int32(12)
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$degreesToRadians": 180})),
            Bson::Double(std::f64::consts::PI)
        );
        // A non-array set arg / cross-type-sortless element defers.
        assert!(evaluate(
            &doc! {},
            &bson::bson!({"$setUnion": [[1], 5]}),
            &Vars::new()
        )
        .is_err());
    }

    #[test]
    fn trig() {
        assert_eq!(ev(doc! {}, bson::bson!({"$sin": 0})), Bson::Double(0.0));
        assert_eq!(ev(doc! {}, bson::bson!({"$cos": 0})), Bson::Double(1.0_f64));
        assert_eq!(
            ev(doc! {}, bson::bson!({"$asin": 1})),
            Bson::Double(std::f64::consts::FRAC_PI_2)
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$atan2": [1, 1]})),
            Bson::Double(std::f64::consts::FRAC_PI_4)
        );
        // atanh(±1) -> ±inf (not a domain error).
        assert_eq!(
            ev(doc! {}, bson::bson!({"$atanh": 1})),
            Bson::Double(f64::INFINITY)
        );
        // null -> null.
        assert_eq!(ev(doc! {}, bson::bson!({"$sin": Bson::Null})), Bson::Null);
        // Domain / type violations defer to Python.
        for expr in [
            bson::bson!({"$asin": 5}),            // out of [-1,1]
            bson::bson!({"$acosh": 0.5}),         // < 1
            bson::bson!({"$sin": f64::INFINITY}), // non-finite
            bson::bson!({"$cos": "hi"}),          // non-numeric
            bson::bson!({"$atan2": ["hi", 1]}),   // atan2 non-numeric
        ] {
            assert!(evaluate(&doc! {}, &expr, &Vars::new()).is_err());
        }
    }

    #[test]
    fn date_from_parts() {
        let ms = |v: &Bson| v.as_datetime().unwrap().timestamp_millis();
        // 2023-06-15T00:00Z
        let basic = ev(
            doc! {},
            bson::bson!({"$dateFromParts": {"year": 2023, "month": 6, "day": 15}}),
        );
        assert_eq!(ms(&basic), 1_686_787_200_000);
        // month 13 rolls to 2024-01-01.
        let roll = ev(
            doc! {},
            bson::bson!({"$dateFromParts": {"year": 2023, "month": 13, "day": 1}}),
        );
        assert_eq!(ms(&roll), 1_704_067_200_000);
        // day 0 -> last of previous month (2023-05-31); ms 1500 -> +1.5s.
        let d0 = ev(
            doc! {},
            bson::bson!({"$dateFromParts": {"year": 2023, "month": 6, "day": 0}}),
        );
        assert_eq!(ms(&d0), 1_685_491_200_000);
        // integral double accepted; defaults month/day=1.
        let dflt = ev(doc! {}, bson::bson!({"$dateFromParts": {"year": 2023.0}}));
        assert_eq!(ms(&dflt), 1_672_531_200_000); // 2023-01-01
                                                  // fixed-offset timezone: local 12:00 +05:00 -> 07:00 UTC.
        let tz = ev(
            doc! {},
            bson::bson!({"$dateFromParts": {"year": 2023, "month": 6, "day": 15, "hour": 12, "timezone": "+05:00"}}),
        );
        assert_eq!(ms(&tz), 1_686_787_200_000 + 7 * 3_600_000);
        // null component -> null.
        assert_eq!(
            ev(
                doc! {},
                bson::bson!({"$dateFromParts": {"year": Bson::Null}})
            ),
            Bson::Null
        );
        // A NAMED zone is answered now, not deferred -- the parts are a local
        // wall clock, so 2023-01-01T00:00 in New York (EST) is 05:00Z. mongod
        // 8.2.11 agrees (probed 2026-09-01).
        assert_eq!(
            evaluate(
                &doc! {},
                &bson::bson!({"$dateFromParts": {"year": 2023, "timezone": "America/New_York"}}),
                &Vars::new()
            )
            .unwrap(),
            Bson::DateTime(bson::DateTime::from_millis(1_672_549_200_000))
        );
        // Non-integral, missing year, out-of-range year -> an error.
        for bad in [
            bson::bson!({"$dateFromParts": {"year": 2023, "month": 6.5}}),
            bson::bson!({"$dateFromParts": {"month": 6}}),
            bson::bson!({"$dateFromParts": {"year": 10000}}),
        ] {
            assert!(evaluate(&doc! {}, &bad, &Vars::new()).is_err());
        }
    }

    /// The code and message `spec` fails with; mongod 8.2.11's are in the
    /// callers (probed 2026-10-16, RM-139 / RM-126).
    fn dfp_error(d: Document, spec: Bson) -> (i32, String) {
        let e = evaluate(&d, &bson::bson!({"$dateFromParts": spec}), &Vars::new()).unwrap_err();
        let (code, msg) = e.as_mongo().expect("a mongod error, not a defer");
        (code, msg.to_string())
    }

    #[test]
    fn date_from_parts_errors_are_mongods() {
        let (c, m) = dfp_error(doc! {}, bson::bson!({"year": 2017, "month": 40000}));
        assert_eq!(c, 31034);
        assert_eq!(
            m,
            "'month' must evaluate to a value in the range [-32768, 32767]; value 40000 is not in range"
        );
        for part in ["day", "hour", "minute"] {
            let mut spec = doc! {"year": 2017};
            spec.insert(part, -32769);
            assert_eq!(dfp_error(doc! {}, Bson::Document(spec)).0, 31034, "{part}");
        }
        let (c, m) = dfp_error(doc! {}, bson::bson!({"year": 1, "month": "x"}));
        assert_eq!(
            (c, m.as_str()),
            (
                40515,
                "'month' must evaluate to an integer, found string with value \"x\""
            )
        );
        assert_eq!(dfp_error(doc! {}, bson::bson!({"year": true})).0, 40515);
        let (c, m) = dfp_error(doc! {}, bson::bson!({"year": 0}));
        assert_eq!(
            (c, m.as_str()),
            (
                40523,
                "'year' must evaluate to an integer in the range 1 to 9999, found 0"
            )
        );
        assert_eq!(
            dfp_error(doc! {}, bson::bson!({"isoWeekYear": 10000})).0,
            31095
        );
        assert_eq!(
            dfp_error(
                doc! {},
                bson::bson!({"isoWeekYear": 2017, "isoWeek": 40000})
            )
            .0,
            31034
        );
        let (c, m) = dfp_error(doc! {}, bson::bson!({"year": 1, "timezone": 5}));
        assert_eq!(
            (c, m.as_str()),
            (40517, "timezone must evaluate to a string, found int")
        );
    }

    #[test]
    fn date_from_parts_follows_mongods_evaluation_order() {
        let ev = |spec: Bson| {
            evaluate(
                &doc! {"n": Bson::Null},
                &bson::bson!({"$dateFromParts": spec}),
                &Vars::new(),
            )
        };
        // A null year short-circuits the month's type error ...
        assert_eq!(
            ev(bson::bson!({"year": "$n", "month": "x"})).unwrap(),
            Bson::Null
        );
        // ... but the time of day is read first, so the hour's error wins
        // over a null month.
        assert_eq!(
            dfp_error(
                doc! {"n": Bson::Null},
                bson::bson!({"year": 2000, "month": "$n", "hour": "x"})
            )
            .0,
            40515
        );
        // The zone is read before the date.
        assert_eq!(
            dfp_error(
                doc! {},
                bson::bson!({"year": 2000, "month": "x", "timezone": "Bad/Zone"})
            )
            .0,
            40485
        );
        // A month type error beats the year's range check.
        assert_eq!(
            dfp_error(doc! {}, bson::bson!({"year": 0, "month": "x"})).0,
            40515
        );
        // second and millisecond are unbounded; a decimal is an integer.
        assert!(ev(bson::bson!({"year": 2017, "second": 40000, "millisecond": 40000})).is_ok());
        assert_eq!(
            ev(bson::bson!({"year": Bson::Decimal128("6".parse().unwrap())})).unwrap(),
            Bson::DateTime(bson::DateTime::from_millis(
                days_from_civil(6, 1, 1) * 86_400_000
            ))
        );
    }

    #[test]
    fn a_date_operators_timezone_is_an_expression() {
        let d = doc! {"d": bson::DateTime::from_millis(1_710_052_200_000), "tz": "+05:00", "n": Bson::Null};
        let ev = |e: Bson| evaluate(&d, &e, &Vars::new()).unwrap();
        assert_eq!(
            ev(bson::bson!({"$hour": {"date": "$d", "timezone": "$tz"}})),
            Bson::Int32(11)
        );
        assert_eq!(
            ev(bson::bson!({"$hour": {"date": "$d", "timezone": "$n"}})),
            Bson::Null
        );
        assert_eq!(
            ev(bson::bson!({"$hour": {"date": "$d", "timezone": Bson::Null}})),
            Bson::Null
        );
        assert_eq!(
            ev(bson::bson!({"$dateToString": {"date": "$d", "timezone": "$tz"}})),
            Bson::String("2024-03-10T11:30:00.000".into())
        );
        assert_eq!(
            ev(bson::bson!({"$dateTrunc": {"date": "$d", "unit": "day", "timezone": "$n"}})),
            Bson::Null
        );
        // A computed zone is checked per document; a constant one at parse time.
        let e = evaluate(
            &d,
            &bson::bson!({"$hour": {"date": "$d", "timezone": {"$concat": ["$tz", "x"]}}}),
            &Vars::new(),
        )
        .unwrap_err();
        assert!(matches!(
            e,
            Fallback::Mongo {
                code: 40485,
                folded: Some(false),
                ..
            }
        ));
        let e = evaluate(
            &d,
            &bson::bson!({"$hour": {"date": "$n", "timezone": 5}}),
            &Vars::new(),
        )
        .unwrap_err();
        assert!(matches!(
            e,
            Fallback::Mongo {
                code: 40517,
                folded: Some(true),
                ..
            }
        ));
        // mongod's fixed offsets: `+HH` and out-of-range minutes are zones.
        assert_eq!(
            ev(bson::bson!({"$hour": {"date": "$d", "timezone": "+05"}})),
            Bson::Int32(11)
        );
        assert_eq!(
            ev(bson::bson!({"$hour": {"date": "$d", "timezone": "+05:60"}})),
            Bson::Int32(12)
        );
    }

    #[test]
    fn date_to_string_named_timezone() {
        // Named IANA zone: DST-correct, instant→wall-clock (matches Python
        // zoneinfo). 2023-07-15T16:30Z is EDT (-04:00) → 12:30; 2023-01-15T16:30Z
        // is EST (-05:00) → 11:30. Same UTC hour-of-day, one hour apart locally.
        let summer = bson::DateTime::from_millis(1_689_438_600_000);
        let winter = bson::DateTime::from_millis(1_673_800_200_000);
        assert_eq!(
            ev(
                doc! {"d": summer},
                bson::bson!({"$dateToString": {"date": "$d", "format": "%Y-%m-%d %H:%M", "timezone": "America/New_York"}})
            ),
            Bson::String("2023-07-15 12:30".into())
        );
        assert_eq!(
            ev(
                doc! {"d": winter},
                bson::bson!({"$dateToString": {"date": "$d", "format": "%Y-%m-%d %H:%M", "timezone": "America/New_York"}})
            ),
            Bson::String("2023-01-15 11:30".into())
        );
        // Europe/Dublin in summer is IST (+01:00) → 17:30.
        assert_eq!(
            ev(
                doc! {"d": summer},
                bson::bson!({"$dateToString": {"date": "$d", "format": "%H:%M", "timezone": "Europe/Dublin"}})
            ),
            Bson::String("17:30".into())
        );
    }

    #[test]
    fn date_to_parts_timezone() {
        // 2023-01-15T16:30:45Z is EST (-05:00) in New York → local hour 11, still
        // the 15th. Bare (no tz) reads UTC hour 16. Fixed offset shifts too.
        let winter = bson::DateTime::from_millis(1_673_800_245_000);
        let d = doc! {"d": winter};
        let utc = ev(d.clone(), bson::bson!({"$dateToParts": {"date": "$d"}}));
        assert_eq!(utc.as_document().unwrap().get_i32("hour").unwrap(), 16);
        let ny = ev(
            d.clone(),
            bson::bson!({"$dateToParts": {"date": "$d", "timezone": "America/New_York"}}),
        );
        let nyd = ny.as_document().unwrap();
        assert_eq!(nyd.get_i32("hour").unwrap(), 11);
        assert_eq!(nyd.get_i32("day").unwrap(), 15);
        assert_eq!(nyd.get_i32("second").unwrap(), 45);
        let off = ev(
            d,
            bson::bson!({"$dateToParts": {"date": "$d", "timezone": "+05:30"}}),
        );
        assert_eq!(off.as_document().unwrap().get_i32("hour").unwrap(), 22);
    }

    #[test]
    fn date_extractors_timezone_object_form() {
        // 2023-01-15T16:30Z is EST (-05:00) in New York → local hour 11, still the
        // 15th. A bare date reads UTC (hour 16). Fixed-offset and named zones agree.
        let winter = bson::DateTime::from_millis(1_673_800_200_000);
        let d = doc! {"d": winter};
        assert_eq!(ev(d.clone(), bson::bson!({"$hour": "$d"})), Bson::Int32(16));
        assert_eq!(
            ev(
                d.clone(),
                bson::bson!({"$hour": {"date": "$d", "timezone": "America/New_York"}})
            ),
            Bson::Int32(11)
        );
        assert_eq!(
            ev(
                d.clone(),
                bson::bson!({"$dayOfMonth": {"date": "$d", "timezone": "America/New_York"}})
            ),
            Bson::Int32(15)
        );
        assert_eq!(
            ev(
                d.clone(),
                bson::bson!({"$hour": {"date": "$d", "timezone": "-05:00"}})
            ),
            Bson::Int32(11)
        );
        // No timezone in the object form reads UTC.
        assert_eq!(
            ev(d.clone(), bson::bson!({"$hour": {"date": "$d"}})),
            Bson::Int32(16)
        );
        // Summer: New York is EDT (-04:00) → hour 12 from 16:30Z.
        let summer = bson::DateTime::from_millis(1_689_438_600_000);
        assert_eq!(
            ev(
                doc! {"d": summer},
                bson::bson!({"$hour": {"date": "$d", "timezone": "America/New_York"}})
            ),
            Bson::Int32(12)
        );
    }

    /// `$toUpper` / `$toLower` / `$strcasecmp` / `$trim` are ASCII-case and
    /// fixed-whitespace, which is mongod's behaviour (probed 8.2.11,
    /// 2026-09-01) — non-ASCII input is handled natively, NOT deferred.
    #[test]
    fn ascii_case_and_trim_are_native() {
        let up = |s: &str| evaluate(&doc! {}, &bson::bson!({"$toUpper": s}), &Vars::new()).unwrap();
        assert_eq!(up("Ünïcodé"), Bson::String("ÜNïCODé".into()));
        assert_eq!(up("straße"), Bson::String("STRAßE".into()));
        assert_eq!(
            evaluate(
                &doc! {},
                &bson::bson!({"$toLower": "ΣΊΣΥΦΟΣ"}),
                &Vars::new()
            )
            .unwrap(),
            Bson::String("ΣΊΣΥΦΟΣ".into())
        );
        // .upper()/full case folding would fold ß to SS and report 0 here.
        assert_eq!(
            evaluate(
                &doc! {},
                &bson::bson!({"$strcasecmp": ["ß", "SS"]}),
                &Vars::new()
            )
            .unwrap(),
            Bson::Int32(1)
        );
        // Default (no `chars`) trim: ASCII space goes, U+3000 and U+2028 stay.
        let trim = |s: &str| {
            evaluate(
                &doc! {},
                &bson::bson!({"$trim": {"input": s}}),
                &Vars::new(),
            )
            .unwrap()
        };
        assert_eq!(trim("  pad\t\n"), Bson::String("pad".into()));
        assert_eq!(
            trim("\u{3000}pad\u{3000}"),
            Bson::String("\u{3000}pad\u{3000}".into())
        );
        assert_eq!(
            trim("\u{2028}pad\u{2028}"),
            Bson::String("\u{2028}pad\u{2028}".into())
        );
    }

    #[test]
    fn unsupported_falls_back() {
        // An *unknown* zone name still defers (Python resolves it or raises), as
        // does string $add.
        let d = bson::DateTime::from_millis(1_689_438_600_000);
        assert!(evaluate(
            &doc! {"d": d},
            &bson::bson!({"$dateToString": {"date": "$d", "timezone": "Not/AZone"}}),
            &Vars::new()
        )
        .is_err());
        assert!(evaluate(&doc! {}, &bson::bson!({"$add": ["a", "b"]}), &Vars::new()).is_err());
    }

    #[test]
    fn max_n_min_n() {
        let d = doc! {"a": [3i32, 1i32, 4i32, 1i32, 5i32, 9i32, 2i32, 6i32]};
        assert_eq!(
            ev(d.clone(), bson::bson!({"$maxN": {"n": 3, "input": "$a"}})),
            Bson::Array(vec![Bson::Int32(9), Bson::Int32(6), Bson::Int32(5)])
        );
        assert_eq!(
            ev(d.clone(), bson::bson!({"$minN": {"n": 3, "input": "$a"}})),
            Bson::Array(vec![Bson::Int32(1), Bson::Int32(1), Bson::Int32(2)])
        );
        // Null elements are ignored.
        let dn =
            doc! {"a": [Bson::Int32(3), Bson::Null, Bson::Int32(1), Bson::Null, Bson::Int32(5)]};
        assert_eq!(
            ev(dn.clone(), bson::bson!({"$maxN": {"n": 2, "input": "$a"}})),
            Bson::Array(vec![Bson::Int32(5), Bson::Int32(3)])
        );
        assert_eq!(
            ev(dn, bson::bson!({"$minN": {"n": 2, "input": "$a"}})),
            Bson::Array(vec![Bson::Int32(1), Bson::Int32(3)])
        );
        // null / missing / non-array input, invalid n, bool element -> error (defer).
        assert!(evaluate(
            &d,
            &bson::bson!({"$maxN": {"n": 2, "input": "$missing"}}),
            &Vars::new()
        )
        .is_err());
        assert!(evaluate(
            &d,
            &bson::bson!({"$maxN": {"n": 2, "input": Bson::Null}}),
            &Vars::new()
        )
        .is_err());
        assert!(evaluate(
            &d,
            &bson::bson!({"$maxN": {"n": 0, "input": "$a"}}),
            &Vars::new()
        )
        .is_err());
        // Booleans are ordered (rank 90, above the numerics at 30), so this
        // returns the bool rather than deferring. It used to assert `is_err()`
        // — a test pinning a LIMITATION, which went stale the moment
        // `order::is_sortable` learned about bools. mongod: `[true]`, probed.
        let db = doc! {"a": [Bson::Boolean(true), Bson::Int32(1)]};
        assert_eq!(
            evaluate(
                &db,
                &bson::bson!({"$maxN": {"n": 1, "input": "$a"}}),
                &Vars::new()
            )
            .unwrap(),
            Bson::Array(vec![Bson::Boolean(true)])
        );
    }

    #[test]
    fn first_n_last_n() {
        let d = doc! {"a": [10i32, 20i32, 30i32, 40i32, 50i32]};
        assert_eq!(
            ev(d.clone(), bson::bson!({"$firstN": {"n": 2, "input": "$a"}})),
            Bson::Array(vec![Bson::Int32(10), Bson::Int32(20)])
        );
        assert_eq!(
            ev(d.clone(), bson::bson!({"$lastN": {"n": 2, "input": "$a"}})),
            Bson::Array(vec![Bson::Int32(40), Bson::Int32(50)])
        );
        // n larger than the array -> whole array.
        assert_eq!(
            ev(
                d.clone(),
                bson::bson!({"$firstN": {"n": 10, "input": "$a"}})
            ),
            Bson::Array(vec![
                Bson::Int32(10),
                Bson::Int32(20),
                Bson::Int32(30),
                Bson::Int32(40),
                Bson::Int32(50)
            ])
        );
        // An integral double n is accepted (mongod does).
        assert_eq!(
            ev(
                d.clone(),
                bson::bson!({"$firstN": {"n": 2.0, "input": "$a"}})
            ),
            Bson::Array(vec![Bson::Int32(10), Bson::Int32(20)])
        );
        // null / missing / non-array input, invalid n -> error (defer; mongod raises).
        assert!(evaluate(
            &d,
            &bson::bson!({"$firstN": {"n": 2, "input": "$missing"}}),
            &Vars::new()
        )
        .is_err());
        assert!(evaluate(
            &d,
            &bson::bson!({"$firstN": {"n": 2, "input": Bson::Null}}),
            &Vars::new()
        )
        .is_err());
        assert!(evaluate(
            &d,
            &bson::bson!({"$firstN": {"n": 0, "input": "$a"}}),
            &Vars::new()
        )
        .is_err());
        assert!(evaluate(
            &d,
            &bson::bson!({"$lastN": {"n": 1.5, "input": "$a"}}),
            &Vars::new()
        )
        .is_err());
        assert!(evaluate(
            &d,
            &bson::bson!({"$firstN": {"n": 2, "input": 5}}),
            &Vars::new()
        )
        .is_err());
    }

    #[test]
    fn bitwise_ops() {
        let d = doc! {"a": 12i32, "b": 10i32, "big": 65280i64, "neg": -5i32};
        assert_eq!(
            ev(d.clone(), bson::bson!({"$bitAnd": ["$a", "$b"]})),
            Bson::Int32(8)
        );
        assert_eq!(
            ev(d.clone(), bson::bson!({"$bitOr": ["$a", "$b", 1]})),
            Bson::Int32(15)
        );
        assert_eq!(
            ev(d.clone(), bson::bson!({"$bitXor": ["$a", "$b"]})),
            Bson::Int32(6)
        );
        assert_eq!(
            ev(d.clone(), bson::bson!({"$bitNot": "$a"})),
            Bson::Int32(-13)
        );
        assert_eq!(
            ev(d.clone(), bson::bson!({"$bitNot": "$neg"})),
            Bson::Int32(4)
        );
        // Any long operand -> long result.
        assert_eq!(
            ev(d.clone(), bson::bson!({"$bitAnd": ["$big", 255i32]})),
            Bson::Int64(0)
        );
        // Empty list -> identity (all-ones for and, 0 for or/xor); null -> null.
        assert_eq!(ev(d.clone(), bson::bson!({"$bitAnd": []})), Bson::Int32(-1));
        assert_eq!(ev(d.clone(), bson::bson!({"$bitOr": []})), Bson::Int32(0));
        assert_eq!(
            ev(d.clone(), bson::bson!({"$bitAnd": ["$a", "$missing"]})),
            Bson::Null
        );
        // Non-integer operand defers (Python raises the type error).
        assert!(evaluate(&d, &bson::bson!({"$bitAnd": ["$a", 1.5]}), &Vars::new()).is_err());
        assert!(evaluate(&d, &bson::bson!({"$bitNot": true}), &Vars::new()).is_err());
    }

    #[test]
    fn string_and_object_ops() {
        assert_eq!(
            ev(doc! {}, bson::bson!({"$concat": ["a", "b", "c"]})),
            Bson::String("abc".into())
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$toUpper": "abc"})),
            Bson::String("ABC".into())
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$strLenCP": "hello"})),
            Bson::Int32(5)
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$split": ["a,b,c", ","]})),
            Bson::Array(vec!["a".into(), "b".into(), "c".into()])
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$substrCP": ["hello", 1, 3]})),
            Bson::String("ell".into())
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$slice": [[1, 2, 3, 4], 2]})),
            Bson::Array(vec![Bson::Int32(1), Bson::Int32(2)])
        );
        assert_eq!(
            ev(doc! {}, bson::bson!({"$indexOfArray": [[1, 2, 3], 2]})),
            Bson::Int32(1)
        );
        assert_eq!(
            ev(
                doc! {},
                bson::bson!({"$mergeObjects": [{"a": 1}, {"b": 2}]})
            ),
            Bson::Document(doc! {"a": 1, "b": 2})
        );
    }

    #[test]
    fn scope_ops() {
        assert_eq!(
            ev(
                doc! {},
                bson::bson!({"$map": {"input": [1, 2, 3], "in": {"$add": ["$$this", 10]}}})
            ),
            Bson::Array(vec![Bson::Int32(11), Bson::Int32(12), Bson::Int32(13)])
        );
        assert_eq!(
            ev(
                doc! {},
                bson::bson!({"$filter": {"input": [1, 2, 3, 4], "as": "n",
                    "cond": {"$gt": ["$$n", 2]}}})
            ),
            Bson::Array(vec![Bson::Int32(3), Bson::Int32(4)])
        );
        assert_eq!(
            ev(
                doc! {},
                bson::bson!({"$reduce": {"input": [1, 2, 3], "initialValue": 0,
                    "in": {"$add": ["$$value", "$$this"]}}})
            ),
            Bson::Int32(6)
        );
        assert_eq!(
            ev(
                doc! {"x": 5},
                bson::bson!({"$let": {"vars": {"d": {"$add": ["$x", 1]}},
                    "in": {"$multiply": ["$$d", 2]}}})
            ),
            Bson::Int32(12)
        );
    }

    #[test]
    fn date_extractors() {
        // 2026-06-05T12:34:56Z (a Friday)
        let dt = Bson::DateTime(bson::DateTime::from_millis(1_780_662_896_000));
        let d = doc! {"d": dt};
        assert_eq!(
            ev(d.clone(), bson::bson!({"$year": "$d"})),
            Bson::Int32(2026)
        );
        assert_eq!(ev(d.clone(), bson::bson!({"$month": "$d"})), Bson::Int32(6));
        assert_eq!(
            ev(d.clone(), bson::bson!({"$dayOfMonth": "$d"})),
            Bson::Int32(5)
        );
        assert_eq!(ev(d.clone(), bson::bson!({"$hour": "$d"})), Bson::Int32(12));
        assert_eq!(
            ev(d.clone(), bson::bson!({"$minute": "$d"})),
            Bson::Int32(34)
        );
        assert_eq!(
            ev(d.clone(), bson::bson!({"$second": "$d"})),
            Bson::Int32(56)
        );
        assert_eq!(ev(d, bson::bson!({"$dayOfWeek": "$d"})), Bson::Int32(6)); // Friday
    }

    /// Both renderings, pinned to values measured against mongod 8.2.11 via
    /// `$toLower` (the `%g` form) and `$toString` (the round-trip form). The
    /// two disagree for exactly the values that need more than six
    /// significant digits, which is why they are separate functions.
    #[test]
    fn double_renderings_match_mongod() {
        for (input, g, roundtrip) in [
            (0.0, "0", "0"),
            (1.0, "1", "1"),
            (-1.0, "-1", "-1"),
            (1.5, "1.5", "1.5"),
            (4.0, "4", "4"),
            (0.1, "0.1", "0.1"),
            (1e-7, "1e-07", "1e-07"),
            (1e20, "1e+20", "1e+20"),
            (1099511627776.0, "1.09951e+12", "1099511627776"),
            (123456789.0, "1.23457e+08", "123456789"),
            (1234567.0, "1.23457e+06", "1234567"),
            (123456.0, "123456", "123456"),
            (0.000123456789, "0.000123457", "0.000123456789"),
            #[allow(clippy::approx_constant)] // a measured input, not an attempt at PI
            (3.14159265358979, "3.14159", "3.14159265358979"),
            (1e300, "1e+300", "1e+300"),
            (-2.5e-8, "-2.5e-08", "-2.5e-08"),
            (1.0 / 3.0, "0.333333", "0.3333333333333333"),
            (9007199254740992.0, "9.0072e+15", "9007199254740992"),
        ] {
            assert_eq!(format_double_g(input), g, "%g of {input}");
            assert_eq!(
                format_double_roundtrip(input),
                roundtrip,
                "round-trip of {input}"
            );
        }
        assert_eq!(format_double_g(f64::NAN), "nan");
        assert_eq!(format_double_g(f64::INFINITY), "inf");
        assert_eq!(format_double_g(f64::NEG_INFINITY), "-inf");
        assert_eq!(format_double_roundtrip(f64::NAN), "NaN");
        assert_eq!(format_double_roundtrip(f64::INFINITY), "Infinity");
        assert_eq!(format_double_roundtrip(f64::NEG_INFINITY), "-Infinity");
    }

    /// `long` is contagious, an int32 result that outgrows its width widens,
    /// and one past int64 saturates to a double. Probed 8.2.11.
    #[test]
    fn integer_width_matches_mongod() {
        let d = bson::doc! {"small": 5i64, "big": i64::MAX};
        assert_eq!(
            ev(d.clone(), bson::bson!({"$add": ["$small", 1]})),
            Bson::Int64(6)
        );
        assert_eq!(ev(d.clone(), bson::bson!({"$add": [1, 2]})), Bson::Int32(3));
        assert_eq!(
            ev(d.clone(), bson::bson!({"$add": [2147483647, 1]})),
            Bson::Int64(2147483648)
        );
        assert_eq!(
            ev(d.clone(), bson::bson!({"$abs": -2147483648i64})),
            Bson::Int64(2147483648)
        );
        assert_eq!(
            ev(d.clone(), bson::bson!({"$trunc": "$small"})),
            Bson::Int64(5)
        );
        assert_eq!(
            ev(d.clone(), bson::bson!({"$floor": "$small"})),
            Bson::Int64(5)
        );
        assert_eq!(
            ev(d.clone(), bson::bson!({"$pow": ["$small", 2]})),
            Bson::Int64(25)
        );
        assert_eq!(
            ev(d.clone(), bson::bson!({"$add": ["$big", 1]})),
            Bson::Double(9.223372036854776e18)
        );
        assert_eq!(
            ev(d.clone(), bson::bson!({"$pow": [2, 64]})),
            Bson::Double(1.8446744073709552e19)
        );
        assert_eq!(
            ev(d.clone(), bson::bson!({"$pow": [10, 400]})),
            Bson::Double(f64::INFINITY)
        );
        // Type-preserving rounding: a double stays a double.
        assert_eq!(
            ev(d.clone(), bson::bson!({"$ceil": 1.5})),
            Bson::Double(2.0)
        );
        assert_eq!(
            ev(d.clone(), bson::bson!({"$floor": 1.5})),
            Bson::Double(1.0)
        );
        // `$mod` truncates toward zero, so the sign follows the dividend.
        assert_eq!(
            ev(d.clone(), bson::bson!({"$mod": [-5, 2]})),
            Bson::Int32(-1)
        );
        assert_eq!(
            ev(d.clone(), bson::bson!({"$mod": [5, -2]})),
            Bson::Int32(1)
        );
        assert_eq!(
            ev(d.clone(), bson::bson!({"$mod": [-5.5, 2.0]})),
            Bson::Double(-1.5)
        );
    }
}

#[cfg(test)]
mod set_equals_arity_tests {
    //! `{$setEquals: []}` PANICKED the server thread: `arrays.first()` handled
    //! the empty case and the `&arrays[1..]` on the next line did not, so any
    //! client could take a request thread down with a two-character argument.
    //! mongod answers 17045, which is also what makes the slice safe.

    use super::*;
    use bson::{doc, Bson};

    fn eval_expr(expr: Bson) -> Result<Bson, Fallback> {
        evaluate(&doc! {}, &expr, &Vars::new())
    }

    #[test]
    fn an_empty_argument_list_does_not_panic() {
        let err = eval_expr(bson::bson!({"$setEquals": []})).expect_err("expected an error");
        assert_eq!(
            err.as_mongo(),
            Some((17045, "$setEquals needs at least two arguments had: 0"))
        );
    }

    #[test]
    fn one_argument_is_refused_too() {
        let err = eval_expr(bson::bson!({"$setEquals": [[1, 2]]})).expect_err("expected an error");
        assert_eq!(
            err.as_mongo(),
            Some((17045, "$setEquals needs at least two arguments had: 1"))
        );
    }

    #[test]
    fn two_or_more_still_compare() {
        assert_eq!(
            eval_expr(bson::bson!({"$setEquals": [[1, 2], [2, 1]]})).unwrap(),
            Bson::Boolean(true)
        );
        assert_eq!(
            eval_expr(bson::bson!({"$setEquals": [[1], [2]]})).unwrap(),
            Bson::Boolean(false)
        );
        assert_eq!(
            eval_expr(bson::bson!({"$setEquals": [[1], [1], [1]]})).unwrap(),
            Bson::Boolean(true)
        );
    }
}

#[cfg(test)]
mod std_dev_expression_tests {
    //! The `$group` ACCUMULATOR forms shipped long ago; the EXPRESSION forms did
    //! not, so all 56 shapes in the probe corpus answered "operator not
    //! supported by the Rust server" where mongod computes a number. On the
    //! standalone server that is an error, not a fallback.
    //!
    //! Values probed against mongod 8.2.11 (2026-09-02).

    use super::*;
    use bson::{doc, Bson};

    fn eval_expr(expr: Bson) -> Bson {
        evaluate(&doc! {}, &expr, &Vars::new()).expect("should evaluate")
    }

    fn approx(v: Bson) -> f64 {
        match v {
            Bson::Double(d) => d,
            other => panic!("expected a double, got {other:?}"),
        }
    }

    #[test]
    fn population_and_sample_differ_by_their_denominator() {
        assert!(
            (approx(eval_expr(bson::bson!({"$stdDevPop": [1, 2, 3]}))) - 0.816_496_580_927_726)
                .abs()
                < 1e-12
        );
        assert!((approx(eval_expr(bson::bson!({"$stdDevSamp": [1, 2, 3]}))) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn a_single_value_is_zero_for_pop_and_null_for_samp() {
        assert_eq!(
            eval_expr(bson::bson!({"$stdDevPop": [5]})),
            Bson::Double(0.0)
        );
        assert_eq!(eval_expr(bson::bson!({"$stdDevSamp": [5]})), Bson::Null);
    }

    #[test]
    fn non_numeric_members_are_skipped_not_errors() {
        // Probed: `$stdDevPop` over [5, "x", 7] is 1.0 -- the string is dropped,
        // leaving two values, not an error and not a zero.
        let got = approx(eval_expr(bson::bson!({"$stdDevPop": [5, "x", 7]})));
        assert!((got - 1.0).abs() < 1e-12, "{got}");
    }

    #[test]
    fn a_bool_is_not_a_number_here_either() {
        // Bools alone leave no values at all.
        assert_eq!(
            eval_expr(bson::bson!({"$stdDevPop": [true, false]})),
            Bson::Null
        );
    }

    #[test]
    fn an_empty_or_null_argument_is_null() {
        assert_eq!(eval_expr(bson::bson!({"$stdDevPop": []})), Bson::Null);
        assert_eq!(
            eval_expr(bson::bson!({"$stdDevPop": Bson::Null})),
            Bson::Null
        );
    }

    #[test]
    fn a_single_non_array_value_is_one_element() {
        assert_eq!(eval_expr(bson::bson!({"$stdDevPop": 5})), Bson::Double(0.0));
        assert_eq!(eval_expr(bson::bson!({"$stdDevSamp": 5})), Bson::Null);
    }

    #[test]
    fn the_numeric_widths_all_count() {
        let got = approx(eval_expr(bson::bson!({"$stdDevPop": [1i32, 2i64, 3.0f64]})));
        assert!((got - 0.816_496_580_927_726).abs() < 1e-12, "{got}");
    }
}

#[cfg(test)]
mod timestamp_bearing_date_tests {
    //! mongod accepts every BSON type that CARRIES a timestamp as a date, so
    //! `{$year: ObjectId("64b7f9a2…")}` answers 2023. This engine deferred, and
    //! on the standalone server a defer is an ERROR -- so 13 shapes refused
    //! input mongod answers. The Python engine took the same fix.
    //!
    //! Probed against mongod 8.2.11 (2026-09-02).

    use super::*;
    use bson::{doc, oid::ObjectId, Bson};

    /// Generated 2023-07-19 14:56:34 UTC -- the first four bytes are the
    /// generation time in seconds.
    fn oid() -> ObjectId {
        ObjectId::parse_str("64b7f9a2c1d2e3f4a5b6c7d8").unwrap()
    }

    fn eval_expr(expr: Bson) -> Bson {
        evaluate(&doc! {}, &expr, &Vars::new()).expect("should evaluate")
    }

    #[test]
    fn an_objectid_is_a_date() {
        assert_eq!(eval_expr(bson::bson!({"$year": oid()})), Bson::Int32(2023));
        assert_eq!(
            eval_expr(bson::bson!({"$dayOfMonth": oid()})),
            Bson::Int32(19)
        );
        assert_eq!(eval_expr(bson::bson!({"$hour": oid()})), Bson::Int32(14));
        assert_eq!(eval_expr(bson::bson!({"$minute": oid()})), Bson::Int32(56));
    }

    #[test]
    fn a_timestamp_is_a_date() {
        let ts = Bson::Timestamp(bson::Timestamp {
            time: 1_689_778_594,
            increment: 1,
        });
        assert_eq!(eval_expr(bson::bson!({"$year": ts})), Bson::Int32(2023));
    }

    #[test]
    fn a_one_element_array_is_the_argument_itself() {
        assert_eq!(
            eval_expr(bson::bson!({"$year": [oid()]})),
            Bson::Int32(2023)
        );
    }

    /// RM-533, measured 8.2.11 (2026-11-14): the literal array of one is
    /// unwrapped before evaluation, so a field path in it is the operand --
    /// null when missing -- and a `{date: ...}` in it is an object expression,
    /// not the options form. An array VALUE is not unwrapped: 16006.
    #[test]
    fn the_unwrapped_element_is_an_operand_and_an_array_value_is_refused() {
        let t = Bson::DateTime(bson::DateTime::from_millis(1_578_528_000_000));
        let row = doc! {"t": t.clone(), "a": [t]};
        let eval_in = |expr: Bson| evaluate(&row, &expr, &Vars::new());
        assert_eq!(
            eval_in(bson::bson!({"$isoWeek": ["$t"]})).unwrap(),
            Bson::Int32(2)
        );
        assert_eq!(
            eval_in(bson::bson!({"$year": ["$missing"]})).unwrap(),
            Bson::Null
        );
        for (expr, ty) in [
            (bson::bson!({"$year": "$a"}), "array"),
            (bson::bson!({"$year": {"date": "$a"}}), "array"),
            (bson::bson!({"$isoWeek": [{"date": "$t"}]}), "object"),
        ] {
            let err = format!("{:?}", eval_in(expr.clone()).unwrap_err());
            assert!(
                err.contains("16006")
                    && err.contains(&format!("can't convert from BSON type {ty} to Date")),
                "{expr}: {err}"
            );
        }
    }

    #[test]
    fn the_object_form_takes_them_too() {
        assert_eq!(
            eval_expr(bson::bson!({"$year": {"date": oid()}})),
            Bson::Int32(2023)
        );
    }

    #[test]
    fn a_real_date_and_null_are_unchanged() {
        let dt = Bson::DateTime(bson::DateTime::from_millis(1_689_778_594_000));
        assert_eq!(eval_expr(bson::bson!({"$year": dt})), Bson::Int32(2023));
        assert_eq!(eval_expr(bson::bson!({"$year": Bson::Null})), Bson::Null);
    }

    #[test]
    fn types_with_no_timestamp_in_them_still_defer() {
        // 16006 territory -- named by the Python oracle, not answered here.
        for bad in [
            Bson::Int32(5),
            Bson::String("x".into()),
            Bson::Boolean(true),
        ] {
            let expr = bson::bson!({"$year": bad});
            assert!(evaluate(&doc! {}, &expr, &Vars::new()).is_err());
        }
    }
}

#[cfg(test)]
mod decimal_conversion_tests {
    //! `Decimal128` operands reaching `$abs` and the `$toX` conversions.
    //!
    //! All of these DEFERRED, and a defer on the standalone Rust server is an
    //! error -- so a collection holding decimals could not be converted or
    //! absolute-valued at all. Every value below was probed against mongod
    //! 8.2.11 (2026-09-02).

    use super::*;
    use bson::{doc, Bson};

    fn dec(s: &str) -> Bson {
        Bson::Decimal128(s.parse().unwrap())
    }

    fn eval_expr(expr: Bson) -> Result<Bson, Fallback> {
        evaluate(&doc! {}, &expr, &Vars::new())
    }

    fn ok(expr: Bson) -> Bson {
        eval_expr(expr).expect("should evaluate")
    }

    #[test]
    fn abs_drops_the_sign_and_keeps_the_quantum() {
        // No arithmetic happens, so trailing zeros survive.
        assert_eq!(ok(bson::bson!({"$abs": dec("-2.50")})), dec("2.50"));
        assert_eq!(ok(bson::bson!({"$abs": dec("2.5")})), dec("2.5"));
        assert_eq!(ok(bson::bson!({"$abs": dec("-0")})), dec("0"));
        assert_eq!(ok(bson::bson!({"$abs": dec("-Infinity")})), dec("Infinity"));
    }

    #[test]
    fn abs_of_nan_is_nan() {
        let got = ok(bson::bson!({"$abs": dec("NaN")}));
        assert!(crate::query::is_nan_bson(&got), "{got:?}");
    }

    #[test]
    fn to_double_takes_every_decimal() {
        assert_eq!(
            ok(bson::bson!({"$toDouble": dec("2.5")})),
            Bson::Double(2.5)
        );
        assert_eq!(
            ok(bson::bson!({"$toDouble": dec("-2.5")})),
            Bson::Double(-2.5)
        );
        assert_eq!(
            ok(bson::bson!({"$toDouble": dec("Infinity")})),
            Bson::Double(f64::INFINITY)
        );
        match ok(bson::bson!({"$toDouble": dec("NaN")})) {
            Bson::Double(d) => assert!(d.is_nan()),
            other => panic!("expected a double NaN, got {other:?}"),
        }
    }

    #[test]
    fn to_bool_is_zero_versus_everything_else() {
        assert_eq!(ok(bson::bson!({"$toBool": dec("0")})), Bson::Boolean(false));
        assert_eq!(
            ok(bson::bson!({"$toBool": dec("-0")})),
            Bson::Boolean(false)
        );
        assert_eq!(
            ok(bson::bson!({"$toBool": dec("2.5")})),
            Bson::Boolean(true)
        );
        // NaN and infinity are TRUE, not errors -- probed.
        assert_eq!(
            ok(bson::bson!({"$toBool": dec("NaN")})),
            Bson::Boolean(true)
        );
        assert_eq!(
            ok(bson::bson!({"$toBool": dec("Infinity")})),
            Bson::Boolean(true)
        );
    }

    #[test]
    fn to_int_and_to_long_truncate_toward_zero() {
        assert_eq!(ok(bson::bson!({"$toInt": dec("2.5")})), Bson::Int32(2));
        assert_eq!(ok(bson::bson!({"$toInt": dec("-2.5")})), Bson::Int32(-2));
        assert_eq!(ok(bson::bson!({"$toLong": dec("2.5")})), Bson::Int64(2));
        assert_eq!(ok(bson::bson!({"$toLong": dec("-2.5")})), Bson::Int64(-2));
        assert_eq!(ok(bson::bson!({"$toInt": dec("1E-30")})), Bson::Int32(0));
    }

    #[test]
    fn the_three_integer_failures_have_three_different_messages() {
        let nan = eval_expr(bson::bson!({"$toInt": dec("NaN")})).unwrap_err();
        assert_eq!(
            nan.as_mongo(),
            Some((
                241,
                "Attempt to convert NaN value to integer type in $convert with no onError value"
            ))
        );
        let inf = eval_expr(bson::bson!({"$toInt": dec("-Infinity")})).unwrap_err();
        assert_eq!(
            inf.as_mongo(),
            Some((
                241,
                "Attempt to convert infinity value to integer type in $convert with no \
                 onError value"
            ))
        );
        // The overflow message echoes the decimal's OWN rendering.
        let over = eval_expr(bson::bson!({"$toInt": dec("1E+30")})).unwrap_err();
        assert_eq!(
            over.as_mongo(),
            Some((
                241,
                "Conversion would overflow target type in $convert with no onError value: 1E+30"
            ))
        );
    }

    #[test]
    fn int_overflows_where_long_still_fits() {
        // 2147483648 is out of int32 range but well inside int64.
        assert!(eval_expr(bson::bson!({"$toInt": dec("2147483648")})).is_err());
        assert_eq!(
            ok(bson::bson!({"$toLong": dec("2147483648")})),
            Bson::Int64(2_147_483_648)
        );
    }

    #[test]
    fn on_error_still_covers_a_failed_conversion() {
        assert_eq!(
            ok(bson::bson!({
                "$convert": {"input": dec("NaN"), "to": "int", "onError": "nope"}
            })),
            Bson::String("nope".into())
        );
    }
}

#[cfg(test)]
mod decimal_string_tests {
    //! `$toDecimal` / `$convert` to decimal of a numeric string, against mongod
    //! 8.2.11 (probed 2026-09-19). mongod truncates toward zero to 34 digits
    //! and fails only on IEEE overflow / subnormal-and-inexact underflow.

    use super::*;

    fn conv(s: &str) -> Result<String, String> {
        match decimal128_from_str(s) {
            Ok(Some(d)) => Ok(d.to_string()),
            Ok(None) => Err("unmodelled".into()),
            Err(reason) => Err(reason.into()),
        }
    }

    #[test]
    fn the_bson_parser_alone_rejected_what_mongod_accepts() {
        // Why this conversion is hand-rolled: the bson crate refuses a 35th
        // digit that mongod simply truncates away.
        assert!("1.2345678901234567890123456789012345"
            .parse::<bson::Decimal128>()
            .is_err());
    }

    #[test]
    fn truncates_toward_zero_to_34_digits() {
        let cases = [
            (
                "1.2345678901234567890123456789012345",
                "1.234567890123456789012345678901234",
            ),
            (
                "1.23456789012345678901234567890123459",
                "1.234567890123456789012345678901234",
            ),
            (
                "1.99999999999999999999999999999999999",
                "1.999999999999999999999999999999999",
            ),
            (
                "-1.99999999999999999999999999999999999",
                "-1.999999999999999999999999999999999",
            ),
            (
                "-99999999999999999999999999999999999.5",
                "-9.999999999999999999999999999999999E+34",
            ),
            (
                "0.1234567890123456789012345678901234567",
                "0.1234567890123456789012345678901234",
            ),
            (
                "9999999999999999999999999999999999.9",
                "9999999999999999999999999999999999",
            ),
            (
                "1.000000000000000000000000000000000000000000",
                "1.000000000000000000000000000000000",
            ),
        ];
        for (input, want) in cases {
            assert_eq!(conv(input), Ok(want.to_string()), "{input}");
        }
    }

    #[test]
    fn range_limits_are_ieee() {
        let under = Err("Conversion from string to decimal would underflow".to_string());
        let over = Err("Conversion from string to decimal would overflow".to_string());
        assert_eq!(conv("1E-6176"), Ok("1E-6176".into()));
        assert_eq!(conv("1E-6177"), under);
        assert_eq!(conv("1.5E-6180"), under);
        assert_eq!(conv("1E-7000"), under);
        assert_eq!(conv("1.2345678901234567890123456789012345E-6150"), under);
        // Normal range: inexact is fine, only a SUBNORMAL inexact underflows.
        assert!(conv("1.2345678901234567890123456789012345E-6140").is_ok());
        assert_eq!(conv("1E+6145"), over);
        assert_eq!(conv("1E+7000"), over);
        assert_eq!(conv("1234567890123456789012345678901234567E+6120"), over);
        assert_eq!(
            conv("9.999999999999999999999999999999999E+6144"),
            Ok("9.999999999999999999999999999999999E+6144".into())
        );
    }
}

/// Index / count arguments must be whole numbers that fit in 32 bits, a whole
/// decimal counts as one, and a `$range` is bounded by its memory estimate.
/// Every expected value measured on mongod 8.2.11, 2026-09-30.
#[cfg(test)]
mod int32_argument_tests {
    use super::*;
    use bson::{bson, Decimal128};
    use std::str::FromStr;

    fn run(expr: Bson) -> Result<Bson, (i32, String)> {
        evaluate(&Document::new(), &expr, &Vars::new()).map_err(|f| match f.as_mongo() {
            Some((c, m)) => (c, m.to_string()),
            None => (0, "defer".into()),
        })
    }

    fn dec(s: &str) -> Bson {
        Bson::Decimal128(Decimal128::from_str(s).unwrap())
    }

    #[test]
    fn slice_takes_a_whole_decimal_and_counts_from_a_normalised_start() {
        assert_eq!(
            run(bson!({"$slice": [[1, 2, 3], dec("1")]})),
            Ok(bson!([1]))
        );
        assert_eq!(
            run(bson!({"$slice": [[1, 2, 3], dec("1"), dec("1")]})),
            Ok(bson!([2]))
        );
        assert_eq!(run(bson!({"$slice": [[1, 2, 3], -1, 1]})), Ok(bson!([3])));
        assert_eq!(
            run(bson!({"$slice": [[1, 2, 3], -2147483648_i64]})),
            Ok(bson!([1, 2, 3]))
        );
    }

    #[test]
    fn slice_refuses_out_of_range_and_non_positive_counts() {
        let e = |x| run(x).unwrap_err();
        assert_eq!(
            e(bson!({"$slice": [[1, 2, 3], 3e9]})),
            (
                28726,
                "Second argument to $slice can't be represented as a 32-bit integer: 3e+09".into()
            )
        );
        assert_eq!(
            e(bson!({"$slice": [[1, 2, 3], -2147483649_i64]})).1,
            "Second argument to $slice can't be represented as a 32-bit integer: -2.14748e+09"
        );
        assert_eq!(
            e(bson!({"$slice": [[1, 2, 3], 0, 1.5]})),
            (
                28728,
                "Third argument to $slice can't be represented as a 32-bit integer: 1.5".into()
            )
        );
        assert_eq!(
            e(bson!({"$slice": [[1, 2, 3], 0, 0]})),
            (28729, "Third argument to $slice must be positive: 0".into())
        );
        assert_eq!(e(bson!({"$slice": [[1, 2, 3], dec("1.5")]})).0, 28726);
    }

    #[test]
    fn substr_cp_checks_32_bits_and_renders_each_type_its_own_way() {
        assert_eq!(
            run(bson!({"$substrCP": ["abc", dec("1"), dec("1")]})),
            Ok(bson!("b"))
        );
        let e = |x| run(x).unwrap_err();
        assert_eq!(
            e(bson!({"$substrCP": ["abc", 0, 3000000000_i64]})).1,
            "$substrCP: length cannot be represented as a 32-bit integral value: 3000000000"
        );
        assert_eq!(
            e(bson!({"$substrCP": ["abc", 3e9, 1]})).1,
            "$substrCP: starting index cannot be represented as a 32-bit integral value: 3e+09"
        );
        assert_eq!(
            e(bson!({"$substrCP": ["abc", 0, dec("3E+9")]})).1,
            "$substrCP: length cannot be represented as a 32-bit integral value: 3E+9"
        );
    }

    #[test]
    fn index_of_takes_a_whole_decimal_and_refuses_past_int32() {
        assert_eq!(
            run(bson!({"$indexOfCP": ["abc", "b", dec("1")]})),
            Ok(Bson::Int32(1))
        );
        assert_eq!(
            run(bson!({"$indexOfArray": [[1, 2], 2, dec("1")]})),
            Ok(Bson::Int32(1))
        );
        assert_eq!(
            run(bson!({"$indexOfCP": ["abc", "b", 3e9]})).unwrap_err(),
            (
                40096,
                "$indexOfCPrequires an integral starting index, found a value of type: double, \
                 with value: 3e+09"
                    .into()
            )
        );
        assert_eq!(
            run(bson!({"$indexOfArray": [[1], 1, 0, 3000000000_i64]}))
                .unwrap_err()
                .0,
            9711600
        );
    }

    #[test]
    fn range_is_bounded_by_memory_not_by_a_count() {
        let big = run(bson!({"$range": [0, 200000]})).unwrap();
        assert_eq!(big.as_array().map(Vec::len), Some(200000));
        assert_eq!(
            run(bson!({"$range": [0, 20000000, 3]})).unwrap_err(),
            (
                146,
                "$range would use too much memory (106666696 bytes) and cannot spill to disk. \
                 Memory limit: 104857600 bytes"
                    .into()
            )
        );
        // Opposite directions build nothing, so estimate nothing.
        assert_eq!(run(bson!({"$range": [0, -7000000, 1]})), Ok(bson!([])));
    }
}

#[cfg(test)]
mod log_decimal_tests {
    //! `$log` with a decimal operand used to be refused outright. Measured on
    //! mongod 8.2.11 (2026-10-06).
    use super::*;
    use bson::{bson, Decimal128};
    use std::str::FromStr;

    fn run(expr: Bson) -> Bson {
        evaluate(&Document::new(), &expr, &Vars::new()).expect("evaluates")
    }

    fn dec(s: &str) -> Bson {
        Bson::Decimal128(Decimal128::from_str(s).unwrap())
    }

    #[test]
    fn answers_a_decimal_logarithm_as_mongod_does() {
        // The quantum is mongod's: `2` exactly, but `3.000...` (34 digits).
        assert_eq!(run(bson!({"$log": [dec("100"), dec("10")]})), dec("2"));
        assert_eq!(
            run(bson!({"$log": [dec("1000"), dec("10")]})),
            dec("3.000000000000000000000000000000000")
        );
        assert_eq!(
            run(bson!({"$log": [dec("8"), 2]})),
            dec("3.000000000000000000000000000000000")
        );
        assert_eq!(
            run(bson!({"$log": [8, dec("2")]})),
            dec("3.000000000000000000000000000000000")
        );
        // A NaN answers a DOUBLE nan, as `$ln` does.
        assert!(matches!(
            run(bson!({"$log": [dec("NaN"), dec("10")]})),
            Bson::Double(d) if d.is_nan()
        ));
    }
}

#[cfg(test)]
mod added_in_82_tests {
    use super::*;
    use bson::doc;

    fn value(expr: Bson) -> Result<Bson, Option<(i32, String)>> {
        evaluate(&doc! {"x": 2, "v": [1, 2]}, &expr, &Vars::new())
            .map_err(|e| e.as_mongo().map(|(c, m)| (c, m.to_string())))
    }

    /// mongod 8.2.11's answers (2026-10-20).
    #[test]
    fn sigmoid_and_similarity_answer_as_mongod_does() {
        let f = |b: Bson| b.as_f64().unwrap();
        assert_eq!(f(value(Bson::Document(doc! {"$sigmoid": 0})).unwrap()), 0.5);
        assert_eq!(
            f(value(Bson::Document(doc! {"$sigmoid": "$x"})).unwrap()),
            0.8807970779778823
        );
        assert_eq!(
            value(Bson::Document(doc! {"$sigmoid": Bson::Null})),
            Ok(Bson::Null)
        );
        let cos = Bson::Document(doc! {"$similarityCosine": [[1, 2], [1, 2]]});
        assert_eq!(f(value(cos).unwrap()), 0.9999999999999998);
        let dot = Bson::Document(
            doc! {"$similarityDotProduct": {"vectors": [[1, 2], [2, 1]], "score": true}},
        );
        assert_eq!(f(value(dot).unwrap()), 2.5);
        let euclid = Bson::Document(doc! {"$similarityEuclidean": [[1, 2], [4, 6]]});
        assert_eq!(f(value(euclid).unwrap()), 5.0);
        let zero = Bson::Document(doc! {"$similarityCosine": [[0, 0], [1, 1]]});
        assert_eq!(f(value(zero).unwrap()), 0.0);
        let sizes = Bson::Document(doc! {"$similarityCosine": ["$v", [3]]});
        assert_eq!(value(sizes).unwrap_err().unwrap().0, 10413202);
        let text = Bson::Document(doc! {"$similarityCosine": [[1, "a"], [1, 1]]});
        assert_eq!(value(text).unwrap_err().unwrap().0, 10413203);
    }

    #[test]
    fn the_parse_checks_and_the_fcv_gate() {
        let refused = |op: &str, arg: Bson| check_required_fields(op, &arg).unwrap_err();
        assert_eq!(
            refused("$sigmoid", Bson::String("x".into()))
                .as_mongo()
                .unwrap()
                .0,
            14
        );
        assert!(check_required_fields("$sigmoid", &Bson::Boolean(true)).is_ok());
        let one = Bson::Array(vec![Bson::Array(vec![])]);
        assert_eq!(
            refused("$similarityCosine", one).as_mongo().unwrap().0,
            10413209
        );
        let _gate = gate_fcv(true);
        let gated = refused("$similarityEuclidean", Bson::Array(vec![]));
        assert_eq!(gated.as_mongo().unwrap().0, 224);
    }
}

#[cfg(test)]
mod find_all_values_at_path_tests {
    //! `$_internalFindAllValuesAtPath`, which mongod 8.2.11 runs a `distinct`
    //! of a view through (RM-493; measured 2026-11-13).
    use super::*;
    use bson::{bson, doc};

    fn values(doc: &Document, arg: Bson) -> Result<Bson, Fallback> {
        evaluate(
            doc,
            &bson!({"$_internalFindAllValuesAtPath": arg}),
            &Vars::new(),
        )
    }

    fn code(r: Result<Bson, Fallback>) -> i32 {
        r.expect_err("refused")
            .as_mongo()
            .expect("mongod's error")
            .0
    }

    #[test]
    fn reads_every_value_once_in_order() {
        let d = doc! {"a": {"b": [1, 2, [3, 4], {"c": 1}]}};
        assert_eq!(
            values(&d, bson!("a.b")).unwrap(),
            bson!([1, 2, {"c": 1}, [3, 4]])
        );
        let d = doc! {"a": [{"b": 1}, {"b": [5, 1.0]}, {"b": null}]};
        assert_eq!(values(&d, bson!(["a.b"])).unwrap(), bson!([null, 1, 5]));
        assert_eq!(
            values(&d, bson!({"$literal": "a.0"})).unwrap(),
            bson!([{"b": 1}])
        );
        assert_eq!(values(&doc! {}, bson!("a.b")).unwrap(), bson!([]));
    }

    #[test]
    fn parses_as_mongod_does() {
        assert_eq!(code(values(&doc! {}, bson!(1))), 9567004);
        assert_eq!(code(values(&doc! {}, Bson::Null)), 9567004);
        assert_eq!(code(values(&doc! {}, bson!("$a.b"))), 5511201);
        assert_eq!(code(values(&doc! {}, bson!("$"))), 16872);
        assert_eq!(
            code(values(&doc! {}, bson!({"$concat": ["a", ".b"]}))),
            5511201
        );
        assert_eq!(code(values(&doc! {}, bson!(""))), 40352);
        assert_eq!(code(values(&doc! {}, bson!("a..b"))), 15998);
        assert_eq!(code(values(&doc! {}, bson!("a.$b"))), 16410);
    }
}

#[cfg(test)]
mod stored_undefined_tests {
    //! RM-635: a stored `undefined` is a value, not MISSING. mongod 8.2.11's
    //! `$type` says "undefined" for it where it says "missing" for an absent
    //! field, and a stage that writes a field writes one and omits the other.

    use super::*;
    use bson::{doc, Bson};

    fn ty(d: &Document, expr: Bson) -> Bson {
        evaluate(d, &bson::bson!({ "$type": expr }), &Vars::new()).unwrap()
    }

    fn name(s: &str) -> Bson {
        Bson::String(s.into())
    }

    #[test]
    fn type_tells_undefined_from_missing_on_every_route_to_the_value() {
        let d = doc! {"a": Bson::Undefined, "b": [Bson::Undefined, 1], "o": {"x": Bson::Undefined}};
        assert_eq!(ty(&d, "$a".into()), name("undefined"));
        assert_eq!(ty(&d, "$o.x".into()), name("undefined"));
        assert_eq!(ty(&d, "$nope".into()), name("missing"));
        assert_eq!(
            ty(&d, bson::bson!({"$arrayElemAt": ["$b", 0]})),
            name("undefined")
        );
        assert_eq!(
            ty(&d, bson::bson!({"$arrayElemAt": ["$b", 9]})),
            name("missing")
        );
        assert_eq!(ty(&d, bson::bson!({"$first": "$b"})), name("undefined"));
        assert_eq!(
            ty(&d, bson::bson!({"$cond": [true, "$a", 1]})),
            name("undefined")
        );
        assert_eq!(ty(&d, bson::bson!({"$getField": "a"})), name("undefined"));
        assert_eq!(ty(&d, bson::bson!({"$getField": "zz"})), name("missing"));
        assert_eq!(
            evaluate(
                &d,
                &bson::bson!({"$let": {"vars": {"v": "$a"}, "in": {"$type": "$$v"}}}),
                &Vars::new()
            )
            .unwrap(),
            name("undefined")
        );
        assert_eq!(
            evaluate(
                &d,
                &bson::bson!({"$map": {"input": "$b", "in": {"$type": "$$this"}}}),
                &Vars::new()
            )
            .unwrap(),
            Bson::Array(vec![name("undefined"), name("int")])
        );
    }

    #[test]
    fn a_variable_bound_to_missing_stays_apart_from_every_value() {
        let d = doc! {"a": Bson::Undefined, "n": Bson::Null};
        let vars = Document::new();
        let let_in = |bound: &str, body: Bson| {
            evaluate(
                &d,
                &bson::bson!({"$let": {"vars": {"v": bound}, "in": body}}),
                &Vars::from(&vars),
            )
            .unwrap()
        };
        // MISSING is a case of its own: neither null nor `undefined`.
        assert_eq!(
            let_in("$nope", bson::bson!({"$type": "$$v"})),
            name("missing")
        );
        assert_eq!(
            let_in("$a", bson::bson!({"$type": "$$v"})),
            name("undefined")
        );
        assert_eq!(let_in("$n", bson::bson!({"$type": "$$v"})), name("null"));
        assert_eq!(
            let_in("$nope", bson::bson!({"$eq": ["$$v", Bson::Null]})),
            Bson::Boolean(false)
        );
        // A binding of a value hides an outer binding of MISSING, and the
        // other way about.
        assert_eq!(
            let_in(
                "$nope",
                bson::bson!({"$let": {"vars": {"v": "$a"}, "in": {"$type": "$$v"}}})
            ),
            name("undefined")
        );
        assert_eq!(
            let_in(
                "$a",
                bson::bson!({"$let": {"vars": {"v": "$nope"}, "in": {"$type": "$$v"}}})
            ),
            name("missing")
        );
        // Arithmetic takes a stored `undefined` for null, as MISSING is (RM-761).
        assert_eq!(
            evaluate(&d, &bson::bson!({"$add": ["$a", 1]}), &Vars::from(&vars)).unwrap(),
            Bson::Null
        );
        assert_eq!(
            evaluate(
                &d,
                &bson::bson!({"$multiply": ["$a", 2]}),
                &Vars::from(&vars)
            )
            .unwrap(),
            Bson::Null
        );
    }

    #[test]
    fn a_field_value_writes_undefined_and_omits_missing() {
        let d = doc! {"a": Bson::Undefined};
        let vars = Document::new();
        assert_eq!(
            evaluate_field(&d, &"$a".into(), &Vars::from(&vars)).unwrap(),
            Field::Value(Bson::Undefined)
        );
        assert_eq!(
            evaluate_field(&d, &"$nope".into(), &Vars::from(&vars)).unwrap(),
            Field::Missing
        );
        // The carrier never leaves the engine: a member of a document literal
        // is written as the `undefined` it holds.
        assert_eq!(
            evaluate(
                &d,
                &bson::bson!({"w": "$a", "m": "$nope"}),
                &Vars::from(&vars)
            )
            .unwrap(),
            Bson::Document(doc! {"w": Bson::Undefined})
        );
        // Where the value is an operand, it is what it was before: not a number.
        assert_eq!(
            evaluate(&d, &"$a".into(), &Vars::from(&vars)).unwrap(),
            Bson::Undefined
        );
    }
}
