//! `$group` (and `$sortByCount`) — Rust port of `secantus.aggregate._stage_group`
//! and its accumulators. The trickiest pipeline stage to reproduce faithfully:
//!
//! * **Group-key bucketing** follows mongod's value equality: numbers by value
//!   across types (`1 == 1.0 == Decimal128("1")`, every NaN together), a bool
//!   never equal to a number, and documents compared field by field IN ORDER
//!   (`{a: 1, b: 2}` and `{b: 2, a: 1}` are two groups). Each key value is
//!   canonicalised into a hashable `GKey`, keeping first-seen `_id` and
//!   insertion order.
//!
//! * **Accumulators** reproduce mongod's exact numeric semantics: `$sum`/`$avg`
//!   accumulate only numeric operands (int stays int, any float widens; string
//!   / bool / null / missing are ignored, Decimal128 → defer); an all-non-numeric
//!   `$sum` is `0`, `$avg` is null. `$min`/`$max` ignore null / missing and order
//!   every other value by BSON cross-type order (`order::bson_lt`, the relation
//!   `ordering._SortKey` uses). `$addToSet` membership uses Python `==`
//!   (`expressions::py_eq`).
//!
//! Any unported / deferring construct returns `Err(Fallback::Defer)` and the pure-Python
//! `$group` runs instead.

use crate::vars::Vars;
use std::cmp::Ordering;
use std::collections::HashMap;

use bson::{Bson, Document};

use crate::decimal;
use crate::expressions;
use crate::fallback::Fallback;
use crate::memlimit;
use crate::numeric::{self, as_int_like, int_to_bson, NumVal};
use crate::summation::DoubleDoubleSum;

/// This module used to be `Result<T, ()>`, which DISCARDED every error the
/// expression evaluator named. `$group` therefore answered the generic
/// "not supported by the Rust server" for errors reported correctly everywhere
/// else -- `{$group: {_id: null, x: {$first: {$ln: 0}}}}` lost mongod's 28766,
/// and a missing required argument lost its code too. Carrying `Fallback` lets a
/// NAMED error through; `Fallback::Defer` is the same "cannot reproduce this"
/// signal the unit `()` used to be, so every site that had one behaves as before.
type R<T> = Result<T, Fallback>;

fn eval(expr: &Bson, doc: &Document, vars: &Vars) -> R<Bson> {
    expressions::evaluate(doc, expr, vars)
}

/// Evaluate an accumulator input, distinguishing a missing field from an explicit
/// null: a top-level absent field path yields `None` (skip), everything else
/// (incl. a present null) yields `Some(value)`. Mirrors
/// `expressions.evaluate_or_missing`; `$push` / `$addToSet` skip missing values as
/// mongod does.
pub(crate) fn eval_or_missing(expr: &Bson, doc: &Document, vars: &Vars) -> R<Option<Bson>> {
    if let Bson::String(s) = expr {
        if let Some(path) = s.strip_prefix('$') {
            if !path.starts_with('$') {
                return Ok(crate::paths::get_path(doc, path).cloned());
            }
        }
    }
    // An expression can evaluate to MISSING too (`$ifNull` of two missing
    // fields, a `$meta` with no metadata), and `$push` / `$addToSet` skip it
    // as mongod does. A real `undefined` is a value (RM-635).
    Ok(expressions::evaluate_field(doc, expr, vars)?.into_value())
}

/// The group key for `d`. A missing key is null. So is the missing field
/// of a ONE-field document `_id` (`{a: "$nope"}` groups under `{a: null}`),
/// while a document of several fields drops a missing one as any object
/// expression does (`{a: "$nope", b: "$b"}` groups under `{b: ..}`):
/// measured 8.2.11.
fn group_key(id_expr: &Bson, d: &Document, vars: &Vars) -> R<Bson> {
    if let Bson::Document(spec) = id_expr {
        if spec.len() == 1 {
            let (k, e) = spec.iter().next().unwrap();
            if !k.starts_with('$') {
                let v = key_value(e, d, vars)?;
                return Ok(Bson::Document(bson::doc! { k.clone(): v }));
            }
        }
    }
    key_value(id_expr, d, vars)
}

/// A key expression's value: null when it is MISSING, and a real `undefined`
/// as itself, a key of its own apart from null (RM-635).
fn key_value(expr: &Bson, d: &Document, vars: &Vars) -> R<Bson> {
    Ok(match expressions::evaluate_field(d, expr, vars)? {
        expressions::Field::Missing => Bson::Null,
        expressions::Field::Value(v) => v,
    })
}

/// Canonical, hashable group-key.
///
/// Matches mongod's bucketing: `1 == 1.0` share a bucket, the signed zeros
/// share one, and so does every NaN -- but a BOOL is its own, because a bool is
/// not a number to mongod. Measured 8.2.11 (2026-09-09):
///
/// ```text
///     _id=0      <- 0, 0.0, -0.0
///     _id=False  <- False
///     _id=True   <- True
///     _id=1      <- 1, 1.0
/// ```
///
/// This comment used to claim `1 == 1.0 == true` share a bucket, and the code
/// implemented that -- so six documents collapsed into TWO buckets keyed by
/// truthiness. Both the claim and the NaN bug before it came from describing
/// this type as mirroring "Python dict equality" rather than mongod: Python
/// keys a NaN by identity and treats `True == 1`, and mongod does neither.
/// Also used by `$densify` for partition keys.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum GKey {
    Null,
    Num(NumVal), // int / int64 / double, normalised (1 == 1.0)
    /// A bool is NOT a number to mongod, so it never shares a numeric bucket.
    Bool(bool),
    /// The types that used to `Defer` -- which on the standalone Rust server is
    /// an ERROR, so ONE MinKey (or Timestamp, Binary, Regex, Code) anywhere in
    /// the grouped field failed the whole `$group`. Each buckets by exact
    /// value, with no special rule: two equal values share a bucket and a
    /// different one does not (measured 8.2.11, 2026-09-09 across all six).
    MinKey,
    MaxKey,
    Timestamp(u32, u32),
    Binary(u8, Vec<u8>),
    Regex(String, String),
    Code(String),
    Str(String),
    /// A string under the active collation: its sort key, so two strings the
    /// collation calls equal share a bucket.
    Collated(Vec<u8>),
    Date(i64),
    Oid([u8; 12]),
    /// Fields in the document's own order: mongod keys `{a: 1, b: 2}` and
    /// `{b: 2, a: 1}` apart (measured 8.2.11, 2026-10-22).
    Doc(Vec<(String, GKey)>),
    Arr(Vec<GKey>),
    /// Every NaN, of any numeric type, buckets together.
    ///
    /// mongod groups two `NaN`s into ONE bucket, and merges a double NaN with
    /// a `Decimal128` NaN into that same bucket (probed 8.2.11, 2026-09-05).
    /// This used to `Err(Fallback::Defer)` and defer, on the grounds that "NaN never equals
    /// itself in a dict probe" -- true of Python, and the reason the pure
    /// engine put every NaN in its own bucket until it was fixed. Deferring
    /// also meant the STANDALONE Rust server, which has no Python behind a
    /// defer, could not group a NaN at all.
    Nan,
    /// A BSON `undefined`: a key of its own, apart from null and MISSING
    /// (RM-635).
    Undefined,
}

/// Canonicalise a key value, or `Err(Fallback::Defer)` for a type we don't bucket faithfully
/// (non-NaN Decimal128, Binary/Timestamp/Regex/Min/MaxKey, exotic).
pub fn gkey(v: &Bson) -> R<GKey> {
    match v {
        Bson::Null => Ok(GKey::Null),
        Bson::Boolean(b) => Ok(GKey::Bool(*b)),
        // Decimal128 belongs here with the rest: mongod buckets int `1`,
        // double `1.0`, `Decimal128("1")` and `Decimal128("1.0")` together
        // under one key (measured 8.2.11, 2026-09-09), and `NumVal` is a
        // normalised digit form that already collapses all four. Only a
        // non-NaN decimal used to reach the `Defer` at the bottom -- which on
        // the standalone server is an ERROR, so one decimal anywhere in the
        // grouped field failed the whole `$group`.
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_) => {
            match numeric::classify(v) {
                Some(NumVal::Nan) => Ok(GKey::Nan),
                Some(n) => Ok(GKey::Num(n)),
                None => Err(Fallback::Defer),
            }
        }
        Bson::String(s) => Ok(match crate::collation::active() {
            Some(c) => GKey::Collated(crate::collation::sort_key(s, &c)),
            None => GKey::Str(s.clone()),
        }),
        Bson::DateTime(d) => Ok(GKey::Date(d.timestamp_millis())),
        Bson::ObjectId(o) => Ok(GKey::Oid(o.bytes())),
        Bson::Document(d) => {
            let mut items: Vec<(String, GKey)> = Vec::with_capacity(d.len());
            for (k, val) in d {
                items.push((k.clone(), gkey(val)?));
            }
            Ok(GKey::Doc(items))
        }
        Bson::Array(a) => {
            let mut items = Vec::with_capacity(a.len());
            for val in a {
                items.push(gkey(val)?);
            }
            Ok(GKey::Arr(items))
        }
        Bson::MinKey => Ok(GKey::MinKey),
        Bson::MaxKey => Ok(GKey::MaxKey),
        Bson::Timestamp(t) => Ok(GKey::Timestamp(t.time, t.increment)),
        Bson::Binary(b) => Ok(GKey::Binary(b.subtype.into(), b.bytes.clone())),
        Bson::RegularExpression(r) => Ok(GKey::Regex(r.pattern.clone(), r.options.clone())),
        Bson::JavaScriptCode(c) => Ok(GKey::Code(c.clone())),
        Bson::Undefined => Ok(GKey::Undefined),
        // DbPointer / Symbol / CodeWithScope remain unbucketed --
        // nobody has measured them.
        _ => Err(Fallback::Defer),
    }
}

/// A running `$sum` / `$avg` total, as mongod keeps one (`AccumulatorSum`,
/// `AccumulatorAvg`, 8.2): the widest numeric type seen, every non-decimal
/// value in one compensated [`DoubleDoubleSum`] (ints and longs exactly),
/// and decimals in a decimal total of their own, joined only at the end.
/// `{$sum: <int | long | double literal>}` is mongod's constant sum instead:
/// a plain sum in the literal's type, widening on overflow.
// Not `Copy`: the decimal arm owns its coefficient digits.
#[derive(Clone)]
// `pub(crate)` only because it is reachable through the `pub(crate) Acc` the
// `windowfields` module reuses; not part of any real cross-module API.
pub(crate) enum Num {
    Sum {
        /// The widest non-decimal type seen (mongod's `nonDecimalTotalType`);
        /// the total is a decimal (`totalType`) when `decimal` is set.
        width: Width,
        total: DoubleDoubleSum,
        decimal: Option<decimal::Dec>,
    },
    Const(ConstSum),
}

/// mongod's numeric widening order (`Value::getWidestNumeric`).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Width {
    Int,
    Long,
    Double,
}

#[derive(Clone, Copy)]
pub(crate) enum ConstSum {
    Int(i32),
    Long(i64),
    Double(f64),
}

impl Num {
    pub(crate) fn zero() -> Num {
        Num::Sum {
            width: Width::Int,
            total: DoubleDoubleSum::default(),
            decimal: None,
        }
    }

    /// A constant sum, when `arg` is an int / long / double literal (mongod's
    /// `getConstantArgument`; a decimal literal takes the general path).
    pub(crate) fn constant_for(arg: &Bson) -> Option<Num> {
        let lit = match arg {
            Bson::Document(d) if d.len() == 1 => d.get("$literal")?,
            other => other,
        };
        Some(Num::Const(match lit {
            Bson::Int32(_) => ConstSum::Int(0),
            Bson::Int64(_) => ConstSum::Long(0),
            Bson::Double(_) => ConstSum::Double(0.0),
            _ => return None,
        }))
    }

    /// Move the running total out, leaving a zero behind.
    fn take(&mut self) -> Num {
        std::mem::replace(self, Num::zero())
    }

    /// Add one numeric value. A non-numeric one is `Err(Fallback::Defer)`;
    /// the callers skip those first, as mongod ignores them.
    pub(crate) fn add(self, v: &Bson) -> R<Num> {
        match self {
            Num::Const(c) => Ok(Num::Const(const_add(c, v)?)),
            Num::Sum {
                width,
                mut total,
                decimal: dec,
            } => {
                let (w, dec) = match v {
                    Bson::Int32(i) => {
                        total.add_int(*i);
                        (Width::Int, dec)
                    }
                    Bson::Int64(i) => {
                        total.add_long(*i);
                        (Width::Long, dec)
                    }
                    Bson::Double(d) => {
                        total.add_double(*d);
                        (Width::Double, dec)
                    }
                    Bson::Decimal128(_) => {
                        let x = decimal::from_bson_accumulator(v).ok_or(Fallback::Defer)?;
                        let sum = match dec {
                            // mongod starts the decimal total at Decimal128(0).
                            None => decimal::add(&decimal_zero()?, &x),
                            Some(d) => decimal::add(&d, &x),
                        };
                        (Width::Int, Some(sum.ok_or(Fallback::Defer)?))
                    }
                    _ => return Err(Fallback::Defer),
                };
                Ok(Num::Sum {
                    width: width.max(w),
                    total,
                    decimal: dec,
                })
            }
        }
    }

    /// The decimal total plus the non-decimal one as a decimal.
    fn decimal_total(total: &DoubleDoubleSum, dec: Option<decimal::Dec>) -> R<decimal::Dec> {
        let rest = total.get_decimal().ok_or(Fallback::Defer)?;
        let dec = match dec {
            Some(d) => d,
            None => decimal_zero()?,
        };
        decimal::add(&dec, &rest).ok_or(Fallback::Defer)
    }

    /// `AccumulatorSum::getValue`.
    pub(crate) fn into_bson(self) -> R<Bson> {
        match self {
            Num::Const(ConstSum::Int(i)) => Ok(Bson::Int32(i)),
            Num::Const(ConstSum::Long(i)) => Ok(Bson::Int64(i)),
            Num::Const(ConstSum::Double(d)) => Ok(Bson::Double(d)),
            Num::Sum {
                total,
                decimal: dec @ Some(_),
                ..
            } => decimal::to_bson(&Num::decimal_total(&total, dec)?).ok_or(Fallback::Defer),
            Num::Sum { width, total, .. } => match width {
                Width::Int if total.fits_long() => {
                    let v = total.get_long();
                    Ok(i32::try_from(v).map_or(Bson::Int64(v), Bson::Int32))
                }
                Width::Int | Width::Long if total.fits_long() => Ok(Bson::Int64(total.get_long())),
                _ => Ok(Bson::Double(total.get_double())),
            },
        }
    }

    /// `AccumulatorAvg::getValue` over `count` values (`count > 0`).
    pub(crate) fn average(self, count: i64) -> R<Bson> {
        match self {
            Num::Sum {
                total,
                decimal: dec @ Some(_),
                ..
            } => {
                let sum = Num::decimal_total(&total, dec)?;
                decimal::to_bson(&decimal::div_int(&sum, count).ok_or(Fallback::Defer)?)
                    .ok_or(Fallback::Defer)
            }
            Num::Sum { total, .. } => Ok(Bson::Double(total.get_double() / count as f64)),
            // `$avg` never takes the constant path.
            Num::Const(_) => Err(Fallback::Defer),
        }
    }
}

fn decimal_zero() -> R<decimal::Dec> {
    decimal::parse("0").ok_or(Fallback::Defer)
}

/// `AccumulatorSum::_processInternalConstant`: int overflows to long, long to
/// double; a double is a plain sum.
pub(crate) fn const_add(c: ConstSum, v: &Bson) -> R<ConstSum> {
    let as_long = |v: &Bson| -> R<i64> {
        Ok(match v {
            Bson::Int32(i) => i64::from(*i),
            Bson::Int64(i) => *i,
            // `coerceToLong` of a double truncates.
            Bson::Double(d) => *d as i64,
            _ => return Err(Fallback::Defer),
        })
    };
    let as_double = |v: &Bson| -> R<f64> {
        Ok(match v {
            Bson::Int32(i) => f64::from(*i),
            Bson::Int64(i) => *i as f64,
            Bson::Double(d) => *d,
            _ => return Err(Fallback::Defer),
        })
    };
    Ok(match c {
        ConstSum::Int(t) => {
            let Bson::Int32(i) = v else {
                return Err(Fallback::Defer);
            };
            match t.checked_add(*i) {
                Some(s) => ConstSum::Int(s),
                None => const_add(ConstSum::Long(i64::from(t)), v)?,
            }
        }
        ConstSum::Long(t) => match t.checked_add(as_long(v)?) {
            Some(s) => ConstSum::Long(s),
            None => ConstSum::Double(t as f64 + as_double(v)?),
        },
        ConstSum::Double(t) => ConstSum::Double(t + as_double(v)?),
    })
}

/// One accumulator's running state.
// Shared with `windowfields` (`$setWindowFields`), which reuses the same
// per-op accumulator state / step / finalize logic over sliding document
// windows rather than whole groups — hence `pub(crate)`.
#[derive(Clone)]
pub(crate) enum Acc {
    Sum(Num),
    Count(i64),
    Avg(Option<(Num, i64)>), // None until the first numeric value (finalises to null)
    Min(Option<Bson>),       // None == "unset or null-equivalent"
    Max(Option<Bson>),
    // None == not yet seen any doc; Some(None) == the value was missing,
    // which mongod holds as the missing value and outputs as null.
    First(Option<Option<Bson>>),
    Last(Option<Option<Bson>>),
    Push(Capped),
    AddToSet(Capped),
    // `$mergeObjects`: merge each per-doc operand document into the accumulator
    // (later keys override earlier — `dict.update` semantics). A null/missing
    // operand is skipped; a non-null, non-document operand defers to Python
    // (which raises Location 40400). An all-missing group still yields `{}`.
    MergeObjects(Document),
    // `$stdDevPop` / `$stdDevSamp`: Welford's running state over the numeric
    // values. `pop` selects population (÷n, 0 for a single value) vs sample
    // (÷n-1, null for <2 values).
    StdDev {
        state: Welford,
        pop: bool,
    },
    // `$firstN` / `$lastN` / `$maxN` / `$minN` accumulators: collect the per-doc
    // `input` value; result computed at finalize. `n` is parsed from the spec on
    // the first `apply` (constant across the group). `$firstN`/`$lastN` keep null
    // values; `$maxN`/`$minN` drop them (mongod-faithful, three-way verified).
    //
    // At most `n` values are kept, as mongod's engines keep them
    // ([`nelem_take`]), and `mem` is the running engine's estimate of those.
    NElem {
        kind: NElemKind,
        n: Option<usize>,
        vals: Vec<Bson>,
        mem: usize,
    },
    // `$median` / `$percentile`: collect numeric values (int / long / double /
    // Decimal128 as f64; bool and NaN excluded — mongod-probed 7.0.12), then
    // compute mongod's discrete percentile (`sorted[max(0, ceil(p*n) - 1)]`,
    // returned as a double; null / per-p nulls when no value was seen) at
    // finalize. `ps` parses from the spec on the first apply (None = $median).
    // An invalid spec defers to Python, which raises mongod's exact error.
    //
    // `digest` is mongod's t-digest, fed as the values arrive: a `$group`
    // answers, counts its memory and spills from it. A window answers from
    // `values`, which only it keeps ([`keep_values`]).
    Percentile {
        is_median: bool,
        ps: Option<Vec<f64>>,
        values: Option<Vec<f64>>,
        digest: crate::tdigest::TDigest,
    },
    // `$top` / `$bottom` / `$topN` / `$bottomN`: the best `n` of the
    // `(sortBy-values, output)` pairs, kept as mongod's engines keep them
    // ([`topn_take`]), with their estimate in `mem`. `n` and the sort
    // directions are parsed on first apply.
    TopN {
        kind: TopNKind,
        n: Option<usize>,
        dirs: Vec<bool>, // true == descending
        items: Vec<(Vec<Bson>, Bson)>,
        mem: usize,
    },
    // `$concatArrays` / `$setUnion` (accumulators since 8.1): every element of
    // each array operand, in order; `$setUnion` keeps the first of equal ones.
    ConcatArrays(Capped),
    SetUnion(Capped),
    // `$accumulator`: user JavaScript, which this server -- like a mongod
    // started with `--noscripting` -- cannot run.
    Script,
}

#[derive(Clone, Copy)]
pub(crate) enum NElemKind {
    First,
    Last,
    Max,
    Min,
}

#[derive(Clone, Copy)]
pub(crate) enum TopNKind {
    Top,
    Bottom,
    TopN,
    BottomN,
}

/// The values an array-building accumulator (`$push`, `$addToSet`,
/// `$concatArrays`, `$setUnion`) has collected, and mongod's estimate of
/// their memory in the engine that collects them. Each refuses (146) once
/// that estimate passes 100 MiB, with the engine's own words: spilling the
/// `$group` would not make one array smaller (RM-211).
#[derive(Clone, Default)]
pub(crate) struct Capped {
    pub(crate) items: Vec<Bson>,
    /// Classic: the values' `Value` sizes; SBE: their value sizes. Neither
    /// counts the classic accumulator's own size (`ACCUMULATOR_BASE`).
    pub(crate) mem: usize,
    /// Where a set of more than [`Capped::FEW`] values holds each.
    held: Option<Box<Held>>,
}

/// The values of a set, by their hash.
#[derive(Clone, Default)]
struct Held {
    by_hash: HashMap<u64, Vec<u32>>,
    /// Those of the types [`gkey`] knows no key of.
    others: Vec<u32>,
    /// How many of the set's values are here.
    count: usize,
}

/// Whether two values of a set are the same one.
fn same_member(a: &Bson, b: &Bson) -> R<bool> {
    // A BSON `undefined` is its own value: equal to another one and to nothing
    // else, null included (RM-635).
    if matches!(a, Bson::Undefined) || matches!(b, Bson::Undefined) {
        return Ok(matches!((a, b), (Bson::Undefined, Bson::Undefined)));
    }
    expressions::py_eq(a, b).map_err(|_| Fallback::Defer)
}

fn hash_of(key: &GKey) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish()
}

impl Capped {
    /// A set of so many values is searched one by one.
    const FEW: usize = 16;

    pub(crate) fn of(items: Vec<Bson>, mem: usize) -> Capped {
        Capped {
            items,
            mem,
            held: None,
        }
    }

    /// Whether the set holds a value equal to `v`.
    fn holds(&mut self, v: &Bson) -> R<bool> {
        let any = |items: &[Bson]| {
            for held in items {
                if same_member(v, held)? {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        if self.items.len() <= Self::FEW {
            return any(&self.items);
        }
        let held = self.held.get_or_insert_default();
        for (at, item) in self.items.iter().enumerate().skip(held.count) {
            match gkey(item) {
                Ok(key) => held.by_hash.entry(hash_of(&key)).or_default(),
                Err(_) => &mut held.others,
            }
            .push(at as u32);
        }
        held.count = self.items.len();
        let Ok(key) = gkey(v) else {
            return any(&self.items);
        };
        let alike = held.by_hash.get(&hash_of(&key)).into_iter().flatten();
        for at in alike.chain(&held.others) {
            if same_member(v, &self.items[*at as usize])? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `$push`: `AccumulatorPush::processInternal` (classic), SBE's
    /// `addToArrayCapped`.
    pub(crate) fn push(&mut self, v: Bson) -> R<()> {
        let size = memlimit::classic_size(&v);
        self.push_sized(v, size)
    }

    /// [`Capped::push`] of a value the classic engine counts at `size`
    /// (`Value::getApproximateSize`: a document an expression object built
    /// counts its storage, [`crate::docstore::produced_size`]).
    pub(crate) fn push_sized(&mut self, v: Bson, size: usize) -> R<()> {
        if crate::sbe::active() {
            let elem = memlimit::sbe_size(&v);
            if self.mem + elem >= memlimit::budgets().push {
                return Err(Fallback::mongo(
                    146,
                    format!(
                        "Used too much memory for a single array. Memory limit: {} bytes. The \
                         array contains {} elements and is of size {} bytes. The element being \
                         added has size {elem} bytes.",
                        memlimit::budgets().push,
                        self.items.len(),
                        self.mem
                    ),
                ));
            }
            self.mem += elem;
            self.items.push(v);
            return Ok(());
        }
        self.mem += size;
        self.items.push(v);
        if memlimit::PUSH_BASE + self.mem > memlimit::budgets().push {
            return Err(Fallback::mongo(
                146,
                format!(
                    "$push used too much memory and cannot spill to disk. Memory limit: {} bytes",
                    memlimit::budgets().push
                ),
            ));
        }
        Ok(())
    }

    /// `$addToSet`: the value unless an equal one is there already
    /// (`AccumulatorAddToSet`, SBE's `addToSetCapped`).
    pub(crate) fn add(&mut self, v: Bson) -> R<()> {
        let size = memlimit::classic_size(&v);
        self.add_sized(v, size)
    }

    /// [`Capped::add`] of a value the classic engine counts at `size`.
    pub(crate) fn add_sized(&mut self, v: Bson, size: usize) -> R<()> {
        if self.holds(&v)? {
            return Ok(());
        }
        if crate::sbe::active() {
            let elem = memlimit::sbe_size(&v);
            if self.mem + elem >= memlimit::budgets().add_to_set {
                return Err(Fallback::mongo(
                    146,
                    format!(
                        "Used too much memory for a single set. Memory limit: {} bytes. The set \
                         contains {} elements and is of size {} bytes. The element being added \
                         has size {elem} bytes.",
                        memlimit::budgets().add_to_set,
                        self.items.len(),
                        self.mem
                    ),
                ));
            }
            self.mem += elem;
            self.items.push(v);
            return Ok(());
        }
        self.mem += size;
        self.items.push(v);
        let used = memlimit::ACCUMULATOR_BASE + self.mem;
        if used > memlimit::budgets().add_to_set {
            return Err(Fallback::mongo(
                146,
                format!(
                    "$addToSet used too much memory and cannot spill to disk. Used: {used} \
                     bytes. Memory limit: {} bytes",
                    memlimit::budgets().add_to_set
                ),
            ));
        }
        Ok(())
    }

    /// `$concatArrays`: every element of `values`, in order
    /// (`AccumulatorConcatArrays::addValuesFromArray`, SBE's
    /// `concatArraysCapped`).
    pub(crate) fn concat(&mut self, values: Vec<Bson>) -> R<()> {
        if crate::sbe::active() {
            // SBE counts the operand array as one value (measured 8.2.11:
            // `["x" * 100, 1]` is 129 bytes, nine more than its BSON).
            let whole = Bson::Array(values);
            let added = memlimit::sbe_size(&whole);
            let Bson::Array(values) = whole else {
                unreachable!("built as an array above")
            };
            if self.mem + added >= memlimit::budgets().concat_arrays {
                // mongod names the size of its two-slot state array here,
                // not of the values (vm_builtin_agg.cpp, 8.2.1). The count
                // it gives for the operand is a value it never set (8.2.11
                // printed 87684434848907256); the operand's length stands in
                // for that.
                return Err(Fallback::mongo(
                    146,
                    format!(
                        "Used too much memory for a single array. Memory limit: {}. \
                         Concatentating array of 2 elements and {} bytes with array of {} \
                         elements and {added} bytes.",
                        memlimit::budgets().concat_arrays,
                        self.mem,
                        values.len()
                    ),
                ));
            }
            self.mem += added;
            self.items.extend(values);
            return Ok(());
        }
        let whole = Bson::Array(values);
        self.mem += memlimit::classic_size(&whole);
        let Bson::Array(values) = whole else {
            unreachable!("built as an array above")
        };
        self.items.extend(values);
        if memlimit::PUSH_BASE + self.mem > memlimit::budgets().concat_arrays {
            // mongod reports the limit as what was used (8.2.1's message).
            return Err(Fallback::mongo(
                146,
                format!(
                    "$concatArrays used too much memory and spilling to disk will not reduce \
                     memory usage. Used: {} bytes",
                    memlimit::budgets().concat_arrays
                ),
            ));
        }
        Ok(())
    }

    /// `$setUnion`: each element of `values` no equal one is there for
    /// (`AccumulatorSetUnion::addValues`, SBE's `setUnionCapped`).
    pub(crate) fn union(&mut self, values: Vec<Bson>) -> R<()> {
        for e in values {
            gkey(&e)?;
            if self.holds(&e)? {
                continue;
            }
            let sbe = crate::sbe::active();
            self.mem += if sbe {
                memlimit::sbe_size(&e)
            } else {
                memlimit::classic_size(&e)
            };
            self.items.push(e);
            if sbe && self.mem >= memlimit::budgets().set_union {
                return Err(Fallback::mongo(
                    146,
                    format!(
                        "Used too much memory for a single array. Memory limit: {}. Current set \
                         has {} elements and is {} bytes.",
                        memlimit::budgets().set_union,
                        self.items.len(),
                        self.mem
                    ),
                ));
            }
            let used = memlimit::ACCUMULATOR_BASE + self.mem;
            if !sbe && used > memlimit::budgets().set_union {
                return Err(Fallback::mongo(
                    146,
                    format!(
                        "$setUnion used too much memory and spilling to disk will not reduce \
                         memory usage. Used: {used}bytes. Memory limit: {} bytes",
                        memlimit::budgets().set_union
                    ),
                ));
            }
        }
        Ok(())
    }
}

struct Compiled<'a> {
    field: &'a str,
    op: &'a str,
    arg: &'a Bson,
}

pub(crate) fn new_acc(op: &str) -> R<Acc> {
    Ok(match op {
        "$sum" => Acc::Sum(Num::zero()),
        "$count" => Acc::Count(0),
        "$avg" => Acc::Avg(None),
        "$min" => Acc::Min(None),
        "$max" => Acc::Max(None),
        "$first" => Acc::First(None),
        "$last" => Acc::Last(None),
        "$push" => Acc::Push(Capped::default()),
        "$addToSet" => Acc::AddToSet(Capped::default()),
        "$mergeObjects" => Acc::MergeObjects(Document::new()),
        "$stdDevPop" => Acc::StdDev {
            state: Welford::default(),
            pop: true,
        },
        "$stdDevSamp" => Acc::StdDev {
            state: Welford::default(),
            pop: false,
        },
        "$firstN" => Acc::NElem {
            kind: NElemKind::First,
            n: None,
            vals: Vec::new(),
            mem: 0,
        },
        "$lastN" => Acc::NElem {
            kind: NElemKind::Last,
            n: None,
            vals: Vec::new(),
            mem: 0,
        },
        "$maxN" => Acc::NElem {
            kind: NElemKind::Max,
            n: None,
            vals: Vec::new(),
            mem: 0,
        },
        "$minN" => Acc::NElem {
            kind: NElemKind::Min,
            n: None,
            vals: Vec::new(),
            mem: 0,
        },
        "$top" => Acc::TopN {
            kind: TopNKind::Top,
            n: None,
            dirs: Vec::new(),
            items: Vec::new(),
            mem: 0,
        },
        "$bottom" => Acc::TopN {
            kind: TopNKind::Bottom,
            n: None,
            dirs: Vec::new(),
            items: Vec::new(),
            mem: 0,
        },
        "$topN" => Acc::TopN {
            kind: TopNKind::TopN,
            n: None,
            dirs: Vec::new(),
            items: Vec::new(),
            mem: 0,
        },
        "$bottomN" => Acc::TopN {
            kind: TopNKind::BottomN,
            n: None,
            dirs: Vec::new(),
            items: Vec::new(),
            mem: 0,
        },
        "$median" => Acc::Percentile {
            is_median: true,
            ps: None,
            values: None,
            digest: crate::tdigest::TDigest::new(),
        },
        "$percentile" => Acc::Percentile {
            is_median: false,
            ps: None,
            values: None,
            digest: crate::tdigest::TDigest::new(),
        },
        "$concatArrays" => Acc::ConcatArrays(Capped::default()),
        "$setUnion" => Acc::SetUnion(Capped::default()),
        "$accumulator" => Acc::Script,
        _ => return Err(Fallback::Defer), // unsupported accumulator -> Python (raises or handles)
    })
}

/// Have a `$median` / `$percentile` keep every value it takes, which a
/// window answers from: a `$group` answers from the digest alone, and would
/// hold eight bytes for every document otherwise.
pub(crate) fn keep_values(acc: &mut Acc) {
    if let Acc::Percentile { values, .. } = acc {
        values.get_or_insert_with(Vec::new);
    }
}

/// A fresh accumulator to merge spilled states into: mongod's
/// `startNewGroup`, whose initializer gives the N accumulators their `n`.
pub(crate) fn merging_acc(op: &str, arg: &Bson, vars: &Vars) -> R<Acc> {
    let mut acc = new_acc(op)?;
    match &mut acc {
        Acc::NElem { n, .. } => {
            let Bson::Document(d) = arg else {
                return Err(Fallback::Defer);
            };
            *n = Some(group_n(d.get("n").ok_or(Fallback::Defer)?, vars)?);
        }
        Acc::TopN { kind, n, dirs, .. } => {
            let Bson::Document(d) = arg else {
                return Err(Fallback::Defer);
            };
            let Some(Bson::Document(sortby)) = d.get("sortBy") else {
                return Err(Fallback::Defer);
            };
            *n = Some(match kind {
                TopNKind::TopN | TopNKind::BottomN => {
                    group_n(d.get("n").ok_or(Fallback::Defer)?, vars)?
                }
                TopNKind::Top | TopNKind::Bottom => 1,
            });
            *dirs = sortby
                .values()
                .map(|v| as_int_like(v) == Some(-1))
                .collect();
        }
        Acc::Percentile {
            is_median: false,
            ps,
            ..
        } => {
            *ps = percentile_spec(arg, "$percentile")?.1;
        }
        _ => {}
    }
    Ok(acc)
}

fn is_null(b: &Bson) -> bool {
    matches!(b, Bson::Null)
}

/// The f64 a value contributes to `$median` / `$percentile`, or None to skip
/// it. mongod-probed: int / long / double / Decimal128 count (as doubles),
/// bool and NaN are excluded, everything else is skipped. The Decimal128 →
/// f64 path is `str::parse` on the decimal string — the same correctly-rounded
/// conversion as Python's `float(Decimal(...))`.
pub(crate) fn percentile_f64(v: &Bson) -> Option<f64> {
    let f = match v {
        Bson::Int32(n) => *n as f64,
        Bson::Int64(n) => *n as f64,
        Bson::Double(d) => *d,
        Bson::Decimal128(d) => d.to_string().parse::<f64>().ok()?,
        _ => return None,
    };
    (!f.is_nan()).then_some(f)
}

/// mongod's discrete percentile over sorted values:
/// `sorted[max(0, ceil(p*n) - 1)]` as a double; null when no value was seen.
pub(crate) fn percentile_rank(sorted_values: &[f64], p: f64) -> Bson {
    if sorted_values.is_empty() {
        return Bson::Null;
    }
    let idx = ((p * sorted_values.len() as f64).ceil() as i64 - 1).max(0) as usize;
    Bson::Double(sorted_values[idx.min(sorted_values.len() - 1)])
}

/// A `$group`'s `$median` / `$percentile` finalize: mongod's t-digest
/// ([`crate::tdigest`]), fed the values in the order the group saw them, so
/// its buffer flushes where mongod's does, and merged with the digests a
/// spill wrote. Null (per `p`, null for the whole
/// array) when no value was seen, as `computePercentiles` answers `{}`.
fn percentile_tdigest(
    is_median: bool,
    ps: Option<Vec<f64>>,
    mut digest: crate::tdigest::TDigest,
) -> Bson {
    if is_median {
        return digest.percentile(0.5).map_or(Bson::Null, Bson::Double);
    }
    let ps = ps.unwrap_or_default();
    match ps
        .iter()
        .map(|p| digest.percentile(*p))
        .collect::<Option<Vec<_>>>()
    {
        Some(out) => Bson::Array(out.into_iter().map(Bson::Double).collect()),
        None => Bson::Array(ps.iter().map(|_| Bson::Null).collect()),
    }
}

/// Shared `$median` / `$percentile` finalize: sort (no NaN was collected) and
/// rank; a percentile with no parsed `ps` (impossible for a non-empty group)
/// yields an empty array.
fn percentile_finalize(is_median: bool, ps: Option<Vec<f64>>, mut values: Vec<f64>) -> Bson {
    values.sort_by(|a, b| a.partial_cmp(b).expect("NaN excluded at collect"));
    if is_median {
        percentile_rank(&values, 0.5)
    } else {
        Bson::Array(
            ps.unwrap_or_default()
                .iter()
                .map(|p| percentile_rank(&values, *p))
                .collect(),
        )
    }
}

/// `arg == 1 and not isinstance(arg, bool)` in Python — the literal-count
/// fast path. A bool operand is *not* one here (mongod ignores it in `$sum`).
pub(crate) fn apply_acc(acc: &mut Acc, arg: &Bson, doc: &Document, vars: &Vars) -> R<()> {
    match acc {
        Acc::Sum(running) => {
            // A numeric literal is mongod's constant sum; the first document
            // switches a fresh total over to it (the argument never changes).
            if matches!(running, Num::Sum { .. }) {
                if let Some(c) = Num::constant_for(arg) {
                    *running = c;
                }
            }
            // mongod sums only numeric operands (int / long / double / decimal);
            // string / bool / null / missing / array / doc are ignored.
            if let v @ (Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)) =
                eval(arg, doc, vars)?
            {
                *running = running.take().add(&v)?;
            }
        }
        Acc::Count(n) => *n += 1,
        Acc::Avg(state) => {
            // Averages only numeric values; an all-non-numeric group finalises
            // to null.
            if let v @ (Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)) =
                eval(arg, doc, vars)?
            {
                let (total, count) = state.take().unwrap_or((Num::zero(), 0));
                *state = Some((total.add(&v)?, count + 1));
            }
        }
        Acc::Min(cur) => update_extreme(cur, eval(arg, doc, vars)?, Ordering::Less)?,
        Acc::Max(cur) => update_extreme(cur, eval(arg, doc, vars)?, Ordering::Greater)?,
        Acc::First(slot) => {
            if slot.is_none() {
                // `if field not in bucket` — set once (even to null or
                // missing).
                *slot = Some(eval_or_missing(arg, doc, vars)?);
            }
        }
        Acc::Last(slot) => *slot = Some(eval_or_missing(arg, doc, vars)?),
        Acc::Push(list) => {
            if let Some(v) = eval_or_missing(arg, doc, vars)? {
                let size = counted_size(arg, &v);
                list.push_sized(v, size)?;
            }
        }
        Acc::AddToSet(list) => {
            let Some(v) = eval_or_missing(arg, doc, vars)? else {
                return Ok(());
            };
            let size = counted_size(arg, &v);
            list.add_sized(v, size)?;
        }
        Acc::MergeObjects(merged) => {
            // Null / undefined / missing -> skip; a document merges, later
            // keys winning; anything else is mongod's classic-engine 40400.
            if let Some(v) = eval_or_missing(arg, doc, vars)? {
                match v {
                    Bson::Null | Bson::Undefined => {}
                    Bson::Document(d) => {
                        for (k, val) in d {
                            merged.insert(k, val);
                        }
                    }
                    _ if crate::sbe::active() => {
                        return Err(Fallback::mongo(
                            5911200,
                            "$mergeObjects only supports objects",
                        ))
                    }
                    other => {
                        return Err(Fallback::mongo(
                            40400,
                            format!(
                                "$mergeObjects requires object inputs, but input {} is of type {}",
                                crate::query::bson_value_repr(&other),
                                crate::query::bson_type_name(&other)
                            ),
                        ))
                    }
                }
            }
        }
        Acc::ConcatArrays(items) => {
            if let Some(v) = eval_or_missing(arg, doc, vars)? {
                items.concat(array_operand("$concatArrays", v)?)?;
            }
        }
        Acc::SetUnion(items) => {
            if let Some(v) = eval_or_missing(arg, doc, vars)? {
                items.union(array_operand("$setUnion", v)?)?;
            }
        }
        Acc::Script => return Err(no_script_engine()),
        Acc::StdDev { state, .. } => {
            // mongod counts only int / long / double / decimal. bool, null,
            // string, array and document values are silently *skipped*, not
            // errors (probed 6.0.16: `$stdDevPop` over [5, "x", 7] is 1.0, and
            // over bools alone is null).
            //
            // This used to defer the whole group on any non-numeric, with a
            // comment saying Python would raise — which it did, with a bare
            // TypeError that escaped as "internal server error". It also folded
            // bool to 0/1 "matching the pure evaluator", which mongod does not.
            // Both sides are fixed together.
            let v = eval(arg, doc, vars)?;
            // `percentile_f64` is the same domain (int/long/double/decimal,
            // bool and NaN excluded) and handles Decimal128, which
            // `numeric_f64` does not — mongod answers a double even for decimal
            // input (probed: $stdDevPop over Decimal128 5 and 7 is 1.0).
            // Unlike a percentile, NaN takes part: mongod's Welford step
            // carries it into the answer (measured 8.2.11: `$stdDevPop` of
            // NaN and 1, of a decimal NaN and 1, is NaN).
            let f = percentile_f64(&v).or(match &v {
                Bson::Double(d) => Some(*d),
                Bson::Decimal128(_) => Some(f64::NAN),
                _ => None,
            });
            if let Some(f) = f {
                state.take(f);
            }
        }
        Acc::Percentile {
            is_median,
            ps,
            values,
            digest,
        } => {
            let op = if *is_median { "$median" } else { "$percentile" };
            let (input, parsed) = percentile_spec(arg, op)?;
            if !*is_median && ps.is_none() {
                *ps = parsed;
            }
            let v = eval(input, doc, vars)?;
            if let Some(f) = percentile_f64(&v) {
                if let Some(values) = values {
                    values.push(f);
                }
                digest.incorporate(f);
            }
        }
        Acc::NElem { kind, n, vals, mem } => {
            // `arg` is `{n, input}`. Validate n (positive integral; integral double
            // accepted) and require `input`; anything invalid defers to Python,
            // which raises the exact mongod code. SBE collects `input` per doc,
            // null included (finalize drops nulls for max/min only); the
            // classic engine keeps what mongod's does.
            let Bson::Document(d) = arg else {
                return Err(Fallback::Defer);
            };
            let nn = group_n(d.get("n").ok_or(Fallback::Defer)?, vars)?;
            *n = Some(nn);
            let v = eval(d.get("input").ok_or(Fallback::Defer)?, doc, vars)?;
            nelem_take(*kind, nn, vals, mem, v)?;
        }
        Acc::TopN {
            kind,
            n,
            dirs,
            items,
            mem,
        } => {
            // `arg` is `{n?, sortBy, output}`. Any invalid shape defers to Python,
            // which raises the exact mongod code (5788002-5, 10065, 5787908).
            let Bson::Document(d) = arg else {
                return Err(Fallback::Defer);
            };
            let has_n = matches!(kind, TopNKind::TopN | TopNKind::BottomN);
            if has_n != d.contains_key("n") {
                return Err(Fallback::Defer); // topN/bottomN need n; top/bottom reject it
            }
            let Some(Bson::Document(sortby)) = d.get("sortBy") else {
                return Err(Fallback::Defer); // missing / non-object sortBy
            };
            if !d.contains_key("output") {
                return Err(Fallback::Defer);
            }
            let nn = if has_n {
                group_n(d.get("n").unwrap(), vars)?
            } else {
                1
            };
            *n = Some(nn);
            if dirs.is_empty() {
                *dirs = sortby
                    .values()
                    .map(|v| as_int_like(v) == Some(-1))
                    .collect();
            }
            // A `sortBy` key is built as a `$sort`'s only when two or more of
            // its paths meet an array. Then SBE refuses what a `$sort` does,
            // and the classic engine refuses parallel arrays even when the
            // paths meet ONE array (`a.x`, `a.y` over `[{x: [1], y: 2}]`) and
            // never the ambiguous index (16746). Below two, neither refuses:
            // `x.0` over `[{a: 5}, {"0": 6}]` is 16746 to a `$sort` and sorts
            // here. Measured 8.2.1, 2026-11-08 (RM-332).
            let refusal_paths: Vec<&str> = sortby.keys().map(String::as_str).collect();
            let refusal = if crate::paths::sort_paths_meeting_arrays(doc, &refusal_paths) < 2 {
                None
            } else if crate::sbe::active() {
                crate::paths::sort_key_refusal(doc, &refusal_paths)
            } else {
                Some(crate::paths::SortKeyRefusal::ParallelArrays)
            };
            match refusal {
                None => {}
                Some(crate::paths::SortKeyRefusal::ParallelArrays) => {
                    return Err(Fallback::mongo(2, crate::paths::PARALLEL_ARRAYS_MESSAGE)
                        .with_folded(false));
                }
                Some(crate::paths::SortKeyRefusal::Ambiguous(part, items)) => {
                    return Err(Fallback::mongo(
                        16746,
                        crate::paths::ambiguous_sort_message(part, items),
                    )
                    .with_folded(false));
                }
            }
            let sort_vals: Vec<Bson> = sortby
                .keys()
                .map(|f| {
                    crate::paths::get_path(doc, f)
                        .cloned()
                        .unwrap_or(Bson::Null)
                })
                .collect();
            let output = eval(d.get("output").unwrap(), doc, vars)?;
            topn_take(*kind, nn, dirs, items, mem, (sort_vals, output))?;
        }
    }
    Ok(())
}

/// `AccumulatorN::validateN`, as mongod's classic engine checks `n` when a
/// group starts: a number, integral, and positive. (When mongod runs the
/// `$group` in SBE -- a `$group` after only `$match` / `$sort` / `$limit` /
/// `$project` -- the same mistakes are 7548606 / 7548607 instead; see
/// RM-280.)
fn validate_n(v: &Bson) -> R<usize> {
    let shown = crate::query::bson_value_repr(v);
    let not_integral = || {
        Fallback::mongo(
            5787903,
            format!("Value for 'n' must be of integral type, but found {shown}"),
        )
    };
    let n: i64 = match v {
        Bson::Int32(x) => i64::from(*x),
        Bson::Int64(x) => *x,
        Bson::Double(x) if x.is_nan() || x.fract() != 0.0 => return Err(not_integral()),
        Bson::Double(x) => *x as i64,
        Bson::Decimal128(_) => decimal::decimal_to_i64_exact(v).ok_or_else(not_integral)?,
        _ => {
            return Err(Fallback::mongo(
                5787902,
                format!("Value for 'n' must be of integral type, but found {shown}"),
            ))
        }
    };
    if n <= 0 {
        return Err(Fallback::mongo(
            5787908,
            format!("'n' must be greater than 0, found {n}"),
        ));
    }
    usize::try_from(n).map_err(|_| Fallback::Defer)
}

/// An N-accumulator's `n`: an initializer, evaluated against an EMPTY
/// document -- not the group's documents, and not its key either: `n: "$k"`
/// and `n: "$_id"` are both missing (measured 8.2.11, 2026-10-22).
fn group_n(n_expr: &Bson, vars: &Vars) -> R<usize> {
    // A constant double mongod cannot make a long fails while it optimizes
    // the pipeline, before any group starts.
    if let Bson::Double(d) = n_expr {
        if !(d.is_finite() && (-9.223_372_036_854_776e18..9.223_372_036_854_776e18).contains(d)) {
            let shown = if d.is_nan() {
                "nan".to_string()
            } else if *d > 0.0 {
                "inf".to_string()
            } else {
                "-inf".to_string()
            };
            let shown = if d.is_finite() {
                crate::format_double_g(*d)
            } else {
                shown
            };
            return Err(parse_error(
                31109,
                format!(
                    "Failed to optimize pipeline :: caused by :: Can't coerce out of range value \
                     {shown} to long"
                ),
            ));
        }
    }
    if crate::sbe::active() {
        return sbe_n(n_expr, vars);
    }
    match eval_or_missing(n_expr, &Document::new(), vars)? {
        Some(v) => validate_n(&v),
        None => Err(Fallback::mongo(
            5787902,
            "Value for 'n' must be of integral type, but found MISSING",
        )),
    }
}

/// `n` as SBE takes it: exactly a positive long. A constant `n` is checked
/// when the stage is built, so its error has no executor wrapper (7548606);
/// any other is evaluated, against an empty document as the classic engine
/// does, when a group starts (7548607). Measured 8.2.11, 2026-10-23.
fn sbe_n(n_expr: &Bson, vars: &Vars) -> R<usize> {
    const MSG: &str = "parameter 'n' must be coercible to a positive 64-bit integer";
    let constant =
        crate::aggregate::is_constant_expression(n_expr, &vars.keys().cloned().collect::<Vec<_>>());
    let n = eval_or_missing(n_expr, &Document::new(), vars)?
        .and_then(|v| exact_long(&v))
        .filter(|n| *n > 0);
    match n {
        Some(n) => usize::try_from(n).map_err(|_| Fallback::Defer),
        None if constant => Err(Fallback::mongo(7548606, MSG).bare()),
        None => Err(Fallback::mongo(7548607, MSG)),
    }
}

/// A number that is exactly a long, as SBE converts one.
fn exact_long(v: &Bson) -> Option<i64> {
    match v {
        Bson::Int32(n) => Some(i64::from(*n)),
        Bson::Int64(n) => Some(*n),
        Bson::Double(f) => (f.is_finite()
            && f.trunc() == *f
            && (-9.223_372_036_854_776e18..9.223_372_036_854_776e18).contains(f))
        .then_some(*f as i64),
        Bson::Decimal128(_) => decimal::decimal_to_i64_exact(v),
        _ => None,
    }
}

/// The array a `$concatArrays` / `$setUnion` accumulator takes from one
/// document, or mongod's TypeMismatch.
fn array_operand(op: &str, v: Bson) -> R<Vec<Bson>> {
    match v {
        Bson::Array(a) => Ok(a),
        other => Err(Fallback::mongo(
            14,
            format!(
                "{op} requires array inputs, but input {} is of type {}",
                crate::query::bson_value_repr(&other),
                crate::query::bson_type_name(&other)
            ),
        )),
    }
}

/// What a mongod without a JavaScript engine answers when a document reaches
/// `$accumulator` (measured 8.2.11 `--noscripting`, 2026-10-22). Over no
/// documents it is never called, and the pipeline succeeds there too.
fn no_script_engine() -> Fallback {
    Fallback::mongo(
        31264,
        "Cannot run server-side javascript without the javascript engine enabled",
    )
}

/// Stable-sort the `(sort_values, output)` items by the `sortBy` directions and
/// return the top/bottom output(s). `$top`/`$bottom` return a single value;
/// `$topN`/`$bottomN` return an array. A sort value outside the sortable subset
/// defers to Python (its `_SortKey` handles the wider set). Mirrors the pure
/// `_topn_finalize`.
/// Two documents' sort keys compared under `sortBy`: an array sorts by its
/// smallest element (its largest, descending), as in every other sort.
fn pattern_cmp(a: &[Bson], b: &[Bson], dirs: &[bool]) -> Ordering {
    for (i, desc) in dirs.iter().enumerate() {
        let ord = match (a.get(i), b.get(i)) {
            (Some(x), Some(y)) => crate::order::cmp(
                &crate::order::sort_repr(x.clone(), *desc),
                &crate::order::sort_repr(y.clone(), *desc),
            ),
            _ => Ordering::Equal,
        };
        let ord = if *desc { ord.reverse() } else { ord };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

fn topn_result(kind: TopNKind, n: usize, dirs: &[bool], items: Vec<(Vec<Bson>, Bson)>) -> R<Bson> {
    let kept = topn_kept(kind, n, dirs, items)?;
    let outputs: Vec<Bson> = kept.into_iter().map(|(_, o)| o).collect();
    Ok(match kind {
        TopNKind::Top | TopNKind::Bottom => outputs.into_iter().next().unwrap_or(Bson::Null),
        TopNKind::TopN | TopNKind::BottomN => Bson::Array(outputs),
    })
}

/// The items a `$top` / `$bottom` (N) keeps, with their sort keys, in sort
/// order.
pub(crate) fn topn_kept(
    kind: TopNKind,
    n: usize,
    dirs: &[bool],
    items: Vec<Keyed>,
) -> R<Vec<Keyed>> {
    for (sv, _) in &items {
        if !sv.iter().all(crate::order::is_sortable) {
            return Err(Fallback::Defer);
        }
    }
    let n = if matches!(kind, TopNKind::Top | TopNKind::Bottom) {
        1
    } else {
        n
    };
    let top = matches!(kind, TopNKind::Top | TopNKind::TopN);
    Ok(if crate::sbe::active() {
        sbe_top_bottom_n(items, n, top, dirs)
    } else {
        classic_top_bottom_n(items, n, top, dirs)
    })
}

pub(crate) type Keyed = (Vec<Bson>, Bson);

/// `$topN` / `$bottomN` as the classic engine keeps them
/// (`AccumulatorTopBottomN`, 8.2.11): a multimap in sort order, a document
/// placed after those that sort equal to it. A full map takes a document only
/// when it is strictly better than the worst kept -- for the top the last, for
/// the bottom the first -- and drops that one. Of documents that sort equal the
/// first seen stays: `$bottom` over 1, 1.0, 1L is the int (RM-288).
fn classic_top_bottom_n(items: Vec<Keyed>, n: usize, top: bool, dirs: &[bool]) -> Vec<Keyed> {
    let mut kept: Vec<Keyed> = Vec::new();
    for item in items {
        classic_top_bottom_step(&mut kept, item, n, top, dirs);
    }
    kept
}

/// One document into a classic `$top` / `$bottom` (N)'s map, as
/// [`classic_top_bottom_n`] describes: `None` when the map does not take
/// it, else the item it displaced, if any.
fn classic_top_bottom_step(
    kept: &mut Vec<Keyed>,
    item: Keyed,
    n: usize,
    top: bool,
    dirs: &[bool],
) -> Option<Option<Keyed>> {
    let mut out = None;
    if kept.len() >= n {
        if top {
            if pattern_cmp(&kept[kept.len() - 1].0, &item.0, dirs) != Ordering::Greater {
                return None;
            }
            out = kept.pop();
        } else {
            if pattern_cmp(&item.0, &kept[0].0, dirs) != Ordering::Greater {
                return None;
            }
            out = Some(kept.remove(0));
        }
    }
    let at = kept.partition_point(|k| pattern_cmp(&k.0, &item.0, dirs) != Ordering::Greater);
    kept.insert(at, item);
    Some(out)
}

/// What a classic `$top` / `$bottom` (N) counts for an item it keeps
/// (`AccumulatorTopBottomN::_processValue`, 8.2): its sort key's and its
/// output's `getApproximateSize` and `sizeof(KeyOutPair)`, two `Value`s. The
/// key is the one sort field's value, or an array of them; an array field
/// gives the element it sorts by.
fn topn_item_size(item: &Keyed, dirs: &[bool]) -> usize {
    let mut keys: Vec<Bson> = item
        .0
        .iter()
        .zip(dirs)
        .map(|(k, desc)| crate::order::sort_repr(k.clone(), *desc))
        .collect();
    let key = if keys.len() == 1 {
        keys.pop().expect("one key")
    } else {
        Bson::Array(keys)
    };
    memlimit::classic_size(&key) + memlimit::classic_size(&item.1) + 2 * memlimit::VALUE
}

/// What a `$top` / `$bottom` (N) whose window drops documents counts for
/// `doc` (`WindowFunctionTopBottomN`, r8.2.11; RM-10050): the value its
/// executor queues, the `{output, sortFields0, ...}` document `arg`'s
/// parsed form builds (`ExpressionObject`; a missing field left out), and
/// the item its
/// removable `AccumulatorTopBottomN` keeps for it, sized as `$group`'s
/// ([`topn_item_size`]) -- a removable one keeps every item, not `n`.
/// `None` for a spec `$group` would not take.
pub(crate) fn window_top_bottom_sizes(arg: &Bson, doc: &Document, vars: &Vars) -> Option<usize> {
    let d = arg.as_document()?;
    let Some(Bson::Document(sort_by)) = d.get("sortBy") else {
        return None;
    };
    let output = eval_or_missing(d.get("output")?, doc, vars).ok()?;
    let mut input = Document::new();
    if let Some(v) = &output {
        input.insert("output", v.clone());
    }
    for (i, field) in sort_by.keys().enumerate() {
        if let Ok(Some(v)) = eval_or_missing(&Bson::String(format!("${field}")), doc, vars) {
            input.insert(format!("sortFields{i}"), v);
        }
    }
    let dirs: Vec<bool> = sort_by
        .values()
        .map(|v| as_int_like(v) == Some(-1))
        .collect();
    let sort_vals: Vec<Bson> = sort_by
        .keys()
        .map(|f| {
            crate::paths::get_path(doc, f)
                .cloned()
                .unwrap_or(Bson::Null)
        })
        .collect();
    let item = (sort_vals, output.unwrap_or(Bson::Null));
    let built = memlimit::built_document_size_reserved(&input, 1 + sort_by.len(), |_, v| {
        crate::docstore::held(v)
    });
    Some(memlimit::VALUE + built + topn_item_size(&item, &dirs))
}

/// What an engine counts for an item its `$top` / `$bottom` (N) keeps:
/// [`topn_item_size`], or SBE's sizes of the key and the output, a compound
/// key being an array of its parts (measured 8.2.12 from the least limits
/// that let one item through).
fn topn_engine_size(item: &Keyed, dirs: &[bool]) -> usize {
    if !crate::sbe::active() {
        return topn_item_size(item, dirs);
    }
    let parts: usize = item
        .0
        .iter()
        .zip(dirs)
        .map(|(k, desc)| memlimit::sbe_size(&crate::order::sort_repr(k.clone(), *desc)))
        .sum();
    let key = if item.0.len() == 1 {
        parts
    } else {
        memlimit::SBE_ARRAY + parts
    };
    key + memlimit::sbe_size(&item.1)
}

/// One document into a `$top` / `$bottom` (N): mongod keeps at most `n`
/// items, an item it drops releasing its memory (8.2.11's
/// `SimpleMemoryUsageToken`), so `mem` is the kept items' estimate. The
/// classic engine keeps them in sort order, SBE as a heap that
/// [`sbe_top_bottom_n`] sorts at the end.
pub(crate) fn topn_take(
    kind: TopNKind,
    n: usize,
    dirs: &[bool],
    items: &mut Vec<Keyed>,
    mem: &mut usize,
    item: Keyed,
) -> R<()> {
    if !item.0.iter().all(crate::order::is_sortable) {
        return Err(Fallback::Defer);
    }
    let top = matches!(kind, TopNKind::Top | TopNKind::TopN);
    let size = topn_engine_size(&item, dirs);
    let taken = if crate::sbe::active() {
        sbe_top_bottom_step(items, item, n, top, dirs)
    } else {
        classic_top_bottom_step(items, item, n, top, dirs)
    };
    if let Some(out) = taken {
        *mem += size;
        if let Some(out) = out {
            *mem -= topn_engine_size(&out, dirs);
        }
    }
    Ok(())
}

/// `$topN` / `$bottomN` as SBE keeps them (`aggTopBottomNAdd` and
/// `aggTopBottomNFinalize`, 8.2.11): a heap whose root is the worst kept, a
/// document replacing it when it sorts strictly before it (after it, for the
/// bottom), and the heap sorted into sort order at the end.
pub(crate) fn sbe_top_bottom_n(
    items: Vec<Keyed>,
    n: usize,
    top: bool,
    dirs: &[bool],
) -> Vec<Keyed> {
    // A heap `topn_take` kept is taken again unchanged: no item is better
    // placed above its parent than where it stands.
    let mut heap: Vec<Keyed> = Vec::new();
    for item in items {
        sbe_top_bottom_step(&mut heap, item, n, top, dirs);
    }
    crate::stl::sort_unless_libcxx(&mut heap, &|a: &Keyed, b: &Keyed| {
        pattern_cmp(&a.0, &b.0, dirs) == Ordering::Less
    });
    heap
}

/// One document into an SBE `$top` / `$bottom` (N)'s heap: `None` when the
/// heap does not take it, else the item it displaced, if any.
fn sbe_top_bottom_step(
    heap: &mut Vec<Keyed>,
    item: Keyed,
    n: usize,
    top: bool,
    dirs: &[bool],
) -> Option<Option<Keyed>> {
    let heap_less = |a: &Keyed, b: &Keyed| {
        let o = pattern_cmp(&a.0, &b.0, dirs);
        if top {
            o == Ordering::Less
        } else {
            o == Ordering::Greater
        }
    };
    heap_step(heap, item, n, &heap_less)
}

/// One value into a heap of at most `n` whose root is the worst kept: taken
/// while there is room, and then in the root's place when it is `better`.
/// `None` when it is not taken, else the value it displaced, if any.
fn heap_step<T>(
    heap: &mut Vec<T>,
    v: T,
    n: usize,
    better: &impl Fn(&T, &T) -> bool,
) -> Option<Option<T>> {
    if heap.len() < n {
        heap.push(v);
        crate::stl::push_heap(heap, better);
        return Some(None);
    }
    if heap.is_empty() || !better(&v, &heap[0]) {
        return None;
    }
    crate::stl::pop_heap(heap, better);
    let out = std::mem::replace(heap.last_mut().expect("full"), v);
    crate::stl::push_heap(heap, better);
    Some(Some(out))
}

/// Finalize an N-element accumulator to its result list. `$firstN`/`$lastN` keep
/// nulls (first/last `n` in insertion order); `$maxN`/`$minN` drop nulls, then sort
/// via the `order::cmp`/`is_sortable` contract (`$maxN` descending, `$minN`
/// ascending) — an element outside the sortable subset defers the group to Python.
pub(crate) fn nelem_result(kind: NElemKind, n: usize, vals: Vec<Bson>) -> R<Vec<Bson>> {
    match kind {
        NElemKind::First => {
            let k = n.min(vals.len());
            Ok(vals[..k].to_vec())
        }
        NElemKind::Last => {
            let k = n.min(vals.len());
            Ok(vals[vals.len() - k..].to_vec())
        }
        NElemKind::Max | NElemKind::Min => {
            let nn: Vec<Bson> = vals.into_iter().filter(|x| !is_null(x)).collect();
            if !nn.iter().all(crate::order::is_sortable) {
                return Err(Fallback::Defer);
            }
            let largest = matches!(kind, NElemKind::Max);
            if !crate::sbe::active() {
                return Ok(classic_min_max_n(nn, n, largest));
            }
            Ok(sbe_min_max_n(nn, n, largest))
        }
    }
}

/// `$maxN` / `$minN` as the classic engine keeps them: a multimap of at most
/// `n` values, equal ones in the order they came. A value enters a full map
/// only when it is strictly better than the worst kept, which goes; `$maxN`
/// reads the map from the end, so of equal values the latest comes first
/// (`[1, 1.0, 1L]` is `[1L, 1.0, 1]`; SBE answers `[1, 1.0, 1L]`; measured
/// 8.2.11, 2026-10-23).
fn classic_min_max_n(vals: Vec<Bson>, n: usize, largest: bool) -> Vec<Bson> {
    let mut kept: Vec<Bson> = Vec::new();
    for v in vals {
        classic_min_max_step(&mut kept, v, n, largest);
    }
    if largest {
        kept.reverse();
    }
    kept
}

/// One value into a classic `$maxN` / `$minN`'s multimap (ascending, as
/// [`classic_min_max_n`] describes): `None` when the map does not take it,
/// else the value it displaced, if any.
fn classic_min_max_step(
    kept: &mut Vec<Bson>,
    v: Bson,
    n: usize,
    largest: bool,
) -> Option<Option<Bson>> {
    let mut out = None;
    if kept.len() >= n {
        if largest {
            if crate::order::cmp(&v, &kept[0]) != Ordering::Greater {
                return None;
            }
            out = Some(kept.remove(0));
        } else {
            if crate::order::cmp(&v, kept.last().expect("full")) != Ordering::Less {
                return None;
            }
            out = kept.pop();
        }
    }
    let at = kept.partition_point(|k| crate::order::cmp(k, &v) != Ordering::Greater);
    kept.insert(at, v);
    Some(out)
}

/// One value into a `$firstN` / `$lastN` / `$maxN` / `$minN`, as mongod's
/// accumulator takes it (`AccumulatorFirstLastN` /
/// `AccumulatorMinMaxN::_processValue`, 8.2.11): it keeps at most `n` values
/// -- the first, the last, the largest or the smallest; `$maxN` / `$minN`
/// skip a null -- and counts each one it keeps at the engine's size of it,
/// released when the value goes, so `mem` is the kept values' estimate.
/// `vals` holds what [`nelem_result`] finalizes to the same answer: the kept
/// values, for `$maxN` / `$minN` in the classic multimap's order or as SBE's
/// heap, and for `$lastN` the last `n` of what it holds (trimmed from the
/// front in batches).
pub(crate) fn nelem_take(
    kind: NElemKind,
    n: usize,
    vals: &mut Vec<Bson>,
    mem: &mut usize,
    v: Bson,
) -> R<()> {
    match kind {
        NElemKind::First => {
            if vals.len() < n {
                *mem += memlimit::engine_size(&v);
                vals.push(v);
            }
        }
        NElemKind::Last => {
            *mem += memlimit::engine_size(&v);
            vals.push(v);
            if vals.len() > n {
                *mem -= memlimit::engine_size(&vals[vals.len() - 1 - n]);
                if vals.len() >= 2 * n {
                    vals.drain(..vals.len() - n);
                }
            }
        }
        NElemKind::Max | NElemKind::Min => {
            if is_null(&v) {
                return Ok(());
            }
            if !crate::order::is_sortable(&v) {
                return Err(Fallback::Defer);
            }
            let size = memlimit::engine_size(&v);
            let largest = matches!(kind, NElemKind::Max);
            let taken = if crate::sbe::active() {
                sbe_min_max_step(vals, v, n, largest)
            } else {
                classic_min_max_step(vals, v, n, largest)
            };
            if let Some(out) = taken {
                *mem += size;
                if let Some(out) = out {
                    *mem -= memlimit::engine_size(&out);
                }
            }
        }
    }
    Ok(())
}

/// Count again what an N accumulator read back from disk keeps.
pub(crate) fn count_n_memory(acc: &mut Acc) {
    match acc {
        Acc::NElem { vals, mem, n, .. } => {
            // A `$lastN` holds values it no longer keeps.
            let from = n.map_or(0, |n| vals.len().saturating_sub(n));
            *mem = vals[from..].iter().map(memlimit::engine_size).sum();
        }
        Acc::TopN {
            items, dirs, mem, ..
        } => *mem = items.iter().map(|i| topn_engine_size(i, dirs)).sum(),
        _ => {}
    }
}

/// Where an N accumulator runs, which decides whether and by what name it
/// is refused for its memory (measured 8.2.12).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum NHost {
    /// A `$group`: `$firstN` / `$lastN` of one is run as `$first` / `$last`,
    /// which nothing limits, and `$topN` / `$bottomN` of one as `$top` /
    /// `$bottom`.
    Group,
    /// Any other accumulator or window function: run as it is written.
    AsWritten,
}

/// Refuse (146) an N accumulator that keeps more than
/// `internalQueryTopNAccumulatorBytes`: spilling the stage would not make
/// one accumulator smaller. SBE refuses when what it keeps REACHES the
/// limit, the classic engine when it and the accumulator pass it.
pub(crate) fn check_n_memory(acc: &Acc, host: NHost) -> R<()> {
    let (mem, one) = match acc {
        Acc::NElem { mem, n, .. } | Acc::TopN { mem, n, .. } => (*mem, *n == Some(1)),
        _ => return Ok(()),
    };
    let one = one && host == NHost::Group;
    let limit = memlimit::budgets().top_n;
    let name = match acc {
        Acc::NElem { kind, .. } => match kind {
            NElemKind::First | NElemKind::Last if one => return Ok(()),
            NElemKind::First => "$firstN",
            NElemKind::Last => "$lastN",
            NElemKind::Max => "$maxN",
            NElemKind::Min => "$minN",
        },
        Acc::TopN { kind, .. } => match kind {
            TopNKind::TopN if !one => "$topN",
            TopNKind::BottomN if !one => "$bottomN",
            TopNKind::Top | TopNKind::TopN => "$top",
            TopNKind::Bottom | TopNKind::BottomN => "$bottom",
        },
        _ => return Ok(()),
    };
    if crate::sbe::active() {
        if mem >= limit {
            return Err(Fallback::mongo(
                146,
                format!(
                    "Accumulator used too much memory and spilling to disk cannot reduce memory \
                     consumption any further. Memory limit: {limit} bytes"
                ),
            ));
        }
        return Ok(());
    }
    n_memory_refusal(name, classic_base(acc) + mem)
}

/// The array forms of `$firstN` / `$lastN` / `$maxN` / `$minN`: mongod runs
/// the accumulator over the array's elements, in the classic engine.
pub(crate) fn n_of_array(kind: NElemKind, n: usize, values: Vec<Bson>) -> R<Vec<Bson>> {
    let _classic = crate::sbe::enter(false);
    let mut acc = Acc::NElem {
        kind,
        n: Some(n),
        vals: Vec::new(),
        mem: 0,
    };
    for v in values {
        if let Acc::NElem { vals, mem, .. } = &mut acc {
            nelem_take(kind, n, vals, mem, v)?;
        }
        check_n_memory(&acc, NHost::AsWritten)?;
    }
    match acc {
        Acc::NElem { vals, .. } => nelem_result(kind, n, vals),
        _ => unreachable!("built above"),
    }
}

/// What a `$top` / `$bottom` (N) whose window drops documents keeps for
/// `doc`: every document of the window is an item ([`topn_item_size`]).
pub(crate) fn window_top_bottom_item(arg: &Bson, doc: &Document, vars: &Vars) -> Option<usize> {
    let mut acc = new_acc("$top").ok()?;
    let d = arg.as_document()?;
    let mut one = d.clone();
    one.remove("n");
    let _classic = crate::sbe::enter(false);
    apply_acc(&mut acc, &Bson::Document(one), doc, vars).ok()?;
    match acc {
        Acc::TopN { mem, .. } => Some(mem),
        _ => None,
    }
}

/// The classic engine's refusal of an N accumulator named `name` that
/// counts `used` bytes, if that is over the limit.
pub(crate) fn n_memory_refusal(name: &str, used: usize) -> R<()> {
    let limit = memlimit::budgets().top_n;
    if used <= limit {
        return Ok(());
    }
    Err(Fallback::mongo(
        146,
        format!(
            "{name} used too much memory and spilling to disk cannot reduce memory consumption \
             any further. Used: {used} bytes. Memory limit: {limit} bytes"
        ),
    ))
}

/// `$maxN` / `$minN` as SBE keeps them (`aggMinMaxN`, 8.2.11): a heap of at
/// most `n` values whose root is the worst kept; a value replaces the root
/// when it is strictly better, and the heap is sorted best first at the end.
pub(crate) fn sbe_min_max_n(vals: Vec<Bson>, n: usize, largest: bool) -> Vec<Bson> {
    // As for `sbe_top_bottom_n`, a heap already kept is taken unchanged.
    let mut heap: Vec<Bson> = Vec::new();
    for v in vals {
        sbe_min_max_step(&mut heap, v, n, largest);
    }
    crate::stl::sort_unless_libcxx(&mut heap, &|a: &Bson, b: &Bson| {
        better_extreme(a, b, largest)
    });
    heap
}

fn better_extreme(a: &Bson, b: &Bson, largest: bool) -> bool {
    let o = crate::order::cmp(a, b);
    if largest {
        o == Ordering::Greater
    } else {
        o == Ordering::Less
    }
}

/// One value into an SBE `$maxN` / `$minN`'s heap ([`heap_step`]).
fn sbe_min_max_step(
    heap: &mut Vec<Bson>,
    v: Bson,
    n: usize,
    largest: bool,
) -> Option<Option<Bson>> {
    heap_step(heap, v, n, &|a: &Bson, b: &Bson| {
        better_extreme(a, b, largest)
    })
}

/// Population / sample standard deviation as mongod computes it: Welford's
/// online algorithm in document order, in doubles, the `m2` update a multiply
/// and then an add, as mongod's Linux build -- the exemplar -- compiles it
/// (RM-231: matches 8.2.12 on Linux x86-64 bit for bit on 300 random value
/// sets; the macOS arm64 build fuses the step into one rounding and differs
/// on 60). SBE's `aggStdDevImpl` takes the same steps as separate VM
/// operations.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Welford {
    pub(crate) count: i64,
    pub(crate) mean: f64,
    pub(crate) m2: f64,
}

impl Welford {
    pub(crate) fn take(&mut self, x: f64) {
        self.count += 1;
        let delta = x - self.mean;
        // mongod skips a zero step (`accumulator_std_dev.cpp`).
        if delta != 0.0 {
            self.mean += delta / self.count as f64;
            self.m2 += delta * (x - self.mean);
        }
    }

    /// Another's state added to this one. The engines add the same terms in
    /// different orders, which the last digits show (mongod 8.2.12 over 60
    /// groups of 60 random values spilled in two runs: this order gives all
    /// 60 slot-based answers, the classic order 58).
    pub(crate) fn merge(&mut self, other: Welford) {
        if other.count == 0 {
            return;
        }
        let delta = other.mean - self.mean;
        let count = other.count + self.count;
        let (held, came) = (self.count as f64, other.count as f64);
        if delta != 0.0 {
            self.mean = ((held * self.mean) + (came * other.mean)) / count as f64;
            let between = delta * delta * (held * came / count as f64);
            self.m2 = if crate::sbe::active() {
                self.m2 + (between + other.m2)
            } else {
                self.m2 + between + other.m2
            };
        } else {
            self.m2 += other.m2;
        }
        self.count = count;
    }

    /// `None` with no value, and for a sample (`pop == false`) with fewer
    /// than two.
    pub(crate) fn answer(&self, pop: bool) -> Option<f64> {
        let over = if pop { self.count } else { self.count - 1 };
        (over > 0).then(|| (self.m2 / over as f64).sqrt())
    }
}

/// [`Welford`] over `values`: the EXPRESSION forms in `expressions.rs`, so
/// the two cannot answer different numbers.
pub(crate) fn std_dev(values: &[f64], pop: bool) -> Option<f64> {
    let mut state = Welford::default();
    values.iter().for_each(|x| state.take(*x));
    state.answer(pop)
}

/// `$min` / `$max`: ignore null / missing and order every other value by BSON
/// cross-type order (`order::bson_lt`, the same relation `ordering._SortKey`
/// uses — bool > string > number > …). `None` defers only a genuinely
/// unorderable pair (DBPointer, an unclassifiable Decimal128).
pub(crate) fn update_extreme(cur: &mut Option<Bson>, v: Bson, want: Ordering) -> R<()> {
    // Null, missing and `undefined` alike: mongod's `nullish`.
    if is_null(&v) || matches!(v, Bson::Undefined) {
        return Ok(()); // null never updates and never "unsets"
    }
    match cur {
        None => *cur = Some(v),
        Some(existing) => {
            // On a tie SBE keeps the LATER value and the classic engine the
            // first: `$min` over int 1, double 1, long 1 in that order is the
            // long in SBE and the int in classic (measured 8.2.11, 2026-10-23;
            // the same for `$max`, and for two strings a collation calls
            // equal). So in SBE a value replaces unless it is strictly worse,
            // and in classic only when it is strictly better.
            let replace = if crate::sbe::active() {
                match want {
                    Ordering::Greater => crate::order::bson_lt(&v, existing).map(|worse| !worse),
                    _ => crate::order::bson_lt(existing, &v).map(|worse| !worse),
                }
            } else {
                match want {
                    Ordering::Greater => crate::order::bson_lt(existing, &v),
                    _ => crate::order::bson_lt(&v, existing),
                }
            };
            match replace {
                Some(true) => *cur = Some(v),
                Some(false) => {}
                None => return Err(Fallback::Defer),
            }
        }
    }
    Ok(())
}

pub(crate) fn finalize(id: Bson, accs: Vec<(&str, Acc)>) -> R<Document> {
    let mut out = Document::new();
    out.insert("_id".to_string(), id);
    for (field, acc) in accs {
        match acc {
            Acc::Sum(n) => {
                out.insert(field.to_string(), n.into_bson()?);
            }
            Acc::Count(n) => {
                out.insert(
                    field.to_string(),
                    int_to_bson(n as i128).ok_or(Fallback::Defer)?,
                );
            }
            Acc::Avg(state) => {
                // All-non-numeric group -> null (mongod), matching Python's
                // always-created avg state finalising to null.
                match state {
                    Some((total, count)) => {
                        let val = total.average(count)?;
                        out.insert(field.to_string(), val);
                    }
                    None => {
                        out.insert(field.to_string(), Bson::Null);
                    }
                }
            }
            Acc::Min(v) | Acc::Max(v) => {
                out.insert(field.to_string(), v.unwrap_or(Bson::Null));
            }
            Acc::First(v) | Acc::Last(v) => {
                out.insert(field.to_string(), v.flatten().unwrap_or(Bson::Null));
            }
            Acc::Push(list) | Acc::AddToSet(list) => {
                out.insert(field.to_string(), Bson::Array(list.items));
            }
            Acc::MergeObjects(merged) => {
                out.insert(field.to_string(), Bson::Document(merged));
            }
            Acc::ConcatArrays(items) | Acc::SetUnion(items) => {
                out.insert(field.to_string(), Bson::Array(items.items));
            }
            Acc::Script => return Err(no_script_engine()),
            Acc::StdDev { state, pop } => {
                // mongod always emits the field, answering `null` when the group
                // held no numeric value. Omitting it (which the pure code also
                // did) dropped a key mongod always sends.
                out.insert(
                    field.to_string(),
                    state.answer(pop).map_or(Bson::Null, Bson::Double),
                );
            }
            Acc::Percentile {
                is_median,
                ps,
                digest,
                ..
            } => {
                out.insert(field.to_string(), percentile_tdigest(is_median, ps, digest));
            }
            Acc::NElem { kind, n, vals, .. } => {
                out.insert(
                    field.to_string(),
                    Bson::Array(nelem_result(kind, n.unwrap_or(0), vals)?),
                );
            }
            Acc::TopN {
                kind,
                n,
                dirs,
                items,
                ..
            } => {
                out.insert(
                    field.to_string(),
                    topn_result(kind, n.unwrap_or(1), &dirs, items)?,
                );
            }
        }
    }
    Ok(out)
}

/// Finalize a single accumulator to its scalar value, for `$setWindowFields`
/// (one value per output field per row, not a whole group doc). Differs from
/// `finalize` only in that `$avg` over no non-null value yields `Null` rather
/// than an absent field — mongod's `$setWindowFields` writes the window's
/// empty/degenerate value (`_empty_window_value`) into every row. Because a
/// fresh accumulator applied over zero window docs already lands on those
/// defaults (`$sum`/`$count` -> 0, `$push`/`$addToSet` -> [], everything else
/// -> Null), the empty-window case needs no special path.
pub(crate) fn finalize_window_value(acc: Acc) -> R<Bson> {
    Ok(match acc {
        Acc::Sum(n) => n.into_bson()?,
        Acc::Count(n) => int_to_bson(n as i128).ok_or(Fallback::Defer)?,
        Acc::Avg(state) => match state {
            Some((total, count)) => total.average(count)?,
            None => Bson::Null,
        },
        Acc::Min(v) | Acc::Max(v) => v.unwrap_or(Bson::Null),
        Acc::First(v) | Acc::Last(v) => v.flatten().unwrap_or(Bson::Null),
        Acc::Push(list) | Acc::AddToSet(list) => Bson::Array(list.items),
        // Empty window -> {} (a fresh accumulator over zero docs), matching
        // `_empty_window_value("$mergeObjects")`.
        Acc::MergeObjects(merged) => Bson::Document(merged),
        Acc::ConcatArrays(items) | Acc::SetUnion(items) => Bson::Array(items.items),
        Acc::Script => return Err(no_script_engine()),
        // A window writes a value into every row: empty / degenerate -> null.
        Acc::StdDev { state, pop } => state.answer(pop).map_or(Bson::Null, Bson::Double),
        Acc::Percentile {
            is_median,
            ps,
            values,
            ..
        } => percentile_finalize(is_median, ps, values.unwrap_or_default()),
        Acc::NElem { kind, n, vals, .. } => Bson::Array(nelem_result(kind, n.unwrap_or(0), vals)?),
        Acc::TopN {
            kind,
            n,
            dirs,
            items,
            ..
        } => topn_result(kind, n.unwrap_or(1), &dirs, items)?,
    })
}

/// Accumulator ops that take a **single expression argument** and reach no
/// document field except through `$path` strings inside that argument. For
/// these, walking the argument with [`collect_fields`] yields a complete set of
/// the top-level fields the accumulator reads. Deliberately excludes
/// `$top`/`$topN`/`$bottom`/`$bottomN` — those carry a `sortBy: {field: 1}`
/// whose field is a bare *key*, not a `$field` string, so a field walk would
/// miss it. Anything not listed defers to a full decode (correct, just no raw
/// speedup); new accumulators default to that safe path.
const SIMPLE_ACCUMULATORS: &[&str] = &[
    "$sum",
    "$avg",
    "$min",
    "$max",
    "$first",
    "$last",
    "$push",
    "$addToSet",
    "$mergeObjects",
    "$stdDevPop",
    "$stdDevSamp",
    "$count",
];

/// The set of top-level document fields a `$group` spec reads — or `None` when
/// an expression references the whole document (`$$ROOT`/`$$CURRENT`), accesses
/// a field by computed/implicit name (`$getField`/`$setField`/`$unsetField`),
/// or uses an accumulator outside [`SIMPLE_ACCUMULATORS`]. When `Some(fields)`,
/// decoding **only** `fields` from each input document and running the ordinary
/// [`group_stage`] on the result is byte-identical to running it on the fully
/// decoded documents, because every field path the evaluator can reach is
/// present with its original value (an absent field decodes to the same
/// "missing" either way). This is the pushdown that lets the command layer skip
/// materializing untouched fields of wide documents ahead of a `$group`.
pub fn referenced_top_level_fields(spec: &Bson) -> Option<std::collections::BTreeSet<String>> {
    let Bson::Document(s) = spec else {
        return None;
    };
    // No `_id` → `group_stage` errors and defers anyway; don't special-case it.
    s.get("_id")?;
    let mut fields = std::collections::BTreeSet::new();
    for (k, v) in s {
        if k == "_id" {
            if !collect_fields(v, &mut fields) {
                return None;
            }
        } else {
            // Accumulator: must be a single-op doc `{$op: arg}`.
            let Bson::Document(acc) = v else {
                return None;
            };
            if acc.len() != 1 {
                return None;
            }
            let (op, arg) = acc.iter().next().unwrap();
            if !SIMPLE_ACCUMULATORS.contains(&op.as_str()) {
                return None;
            }
            if !collect_fields(arg, &mut fields) {
                return None;
            }
        }
    }
    Some(fields)
}

/// The set of top-level document fields the LEADING stages of a pipeline read,
/// up to and including the first stage whose output no longer carries the
/// input documents (`$group`, `$sortByCount`, `$count`) -- or `None` when no
/// such stage is reached through stages this walk understands.
///
/// When `Some(fields)`, decoding only `fields` from each input document and
/// running the pipeline is byte-identical to running it on the fully decoded
/// documents: the pass-through stages in front (`$unwind`, `$sort`, `$match`,
/// `$skip`, `$limit`) read only the fields collected here, they carry every
/// other field along untouched, and the terminal stage reads nothing else.
/// So `[{$unwind: "$tags"}, {$group: {_id: "$tags", n: {$sum: "$v"}}}]` needs
/// `tags` and `v`, and `[{$unwind: "$tags"}, {$count: "n"}]` needs `tags`.
///
/// Anything else in the prefix -- a stage that reshapes documents, reads
/// storage, or is simply not listed -- gives `None`, and the caller decodes
/// whole documents as before.
pub fn pipeline_prefix_fields(stages: &[Bson]) -> Option<std::collections::BTreeSet<String>> {
    let mut fields = std::collections::BTreeSet::new();
    let top = |path: &str, out: &mut std::collections::BTreeSet<String>| {
        out.insert(path.split('.').next().unwrap_or(path).to_string());
    };
    for stage in stages {
        let Bson::Document(stage) = stage else {
            return None;
        };
        if stage.len() != 1 {
            return None;
        }
        let (name, spec) = stage.iter().next().unwrap();
        match name.as_str() {
            "$group" => {
                fields.extend(referenced_top_level_fields(spec)?);
                return Some(fields);
            }
            "$sortByCount" => {
                return collect_fields(spec, &mut fields).then_some(fields);
            }
            "$count" => return Some(fields),
            "$skip" | "$limit" | crate::sbe::ENGINE_STAGE => {}
            "$unwind" => {
                let (path, index) = match spec {
                    Bson::String(p) => (p.as_str(), None),
                    Bson::Document(d) => (
                        d.get_str("path").ok()?,
                        match d.get("includeArrayIndex") {
                            None => None,
                            Some(Bson::String(i)) => Some(i.as_str()),
                            Some(_) => return None,
                        },
                    ),
                    _ => return None,
                };
                // A malformed path is the stage's error to raise, on whole
                // documents.
                let path = path.strip_prefix('$').filter(|p| !p.is_empty())?;
                if path.starts_with('$') {
                    return None;
                }
                top(path, &mut fields);
                // The index is WRITTEN, possibly inside an existing embedded
                // document, so that document has to be there to write into.
                if let Some(index) = index {
                    top(index, &mut fields);
                }
            }
            "$sort" => {
                let Bson::Document(keys) = spec else {
                    return None;
                };
                for (key, dir) in keys {
                    // `{$meta: ...}` sorts by something that is not a field.
                    if matches!(dir, Bson::Document(_)) || key.starts_with('$') {
                        return None;
                    }
                    top(key, &mut fields);
                }
            }
            "$match" => {
                if !collect_match_fields(spec, &mut fields) {
                    return None;
                }
            }
            _ => return None,
        }
    }
    None
}

/// The top-level fields a `$group` right behind an SBE sort reads by name
/// when it also reads the whole document (`$$ROOT` / `$$CURRENT`): mongod's
/// row then holds the document's slot and one slot for each of these
/// (RM-615). `None` when the next stage is not such a `$group`.
pub fn fields_beside_root(stages: &[Bson]) -> Option<std::collections::BTreeSet<String>> {
    // The markers around the stages SBE runs are not stages.
    let (name, spec) = stages
        .iter()
        .filter_map(|st| st.as_document()?.iter().next())
        .find(|(name, _)| name.as_str() != crate::sbe::ENGINE_STAGE)?;
    if name != "$group" {
        return None;
    }
    let mut fields = std::collections::BTreeSet::new();
    let mut root = false;
    for (k, v) in spec.as_document()? {
        let arg = if k == "_id" {
            v
        } else {
            let acc = v.as_document().filter(|a| a.len() == 1)?;
            let (op, arg) = acc.iter().next()?;
            if !SIMPLE_ACCUMULATORS.contains(&op.as_str()) {
                return None;
            }
            arg
        };
        if !collect_fields_and_root(arg, &mut fields, &mut root) {
            return None;
        }
    }
    root.then_some(fields)
}

/// [`collect_fields`], with a bare `$$ROOT` / `$$CURRENT` noted in `root`
/// rather than refused.
fn collect_fields_and_root(
    expr: &Bson,
    out: &mut std::collections::BTreeSet<String>,
    root: &mut bool,
) -> bool {
    match expr {
        Bson::String(s) if s == "$$ROOT" || s == "$$CURRENT" => {
            *root = true;
            true
        }
        Bson::Array(a) => a.iter().all(|e| collect_fields_and_root(e, out, root)),
        Bson::Document(d) if !(d.len() == 1 && d.contains_key("$literal")) => {
            if d.len() == 1 {
                let k = d.keys().next().expect("one key");
                if matches!(
                    k.as_str(),
                    "$getField" | "$setField" | "$unsetField" | "$function" | "$accumulator"
                ) {
                    return false;
                }
            }
            d.values().all(|v| collect_fields_and_root(v, out, root))
        }
        _ => collect_fields(expr, out),
    }
}

/// The top-level fields of each document that `stages` read before a stage
/// that replaces the documents -- or `None` when they need whole documents
/// (a stage this walk does not know, or the end of the pipeline, where the
/// documents themselves are the answer). mongod's dependency analysis,
/// cut down: it decides what a blocking stage in front keeps of each
/// document (RM-211).
pub fn downstream_fields(stages: &[Bson]) -> Option<std::collections::BTreeSet<String>> {
    let mut fields = std::collections::BTreeSet::new();
    let top = |path: &str| path.split('.').next().unwrap_or(path).to_string();
    let falsy = |v: &Bson| matches!(v, Bson::Boolean(false)) || as_int_like(v) == Some(0);
    for stage in stages {
        let (name, spec) = stage.as_document()?.iter().next()?;
        match name.as_str() {
            "$project" => {
                let Bson::Document(p) = spec else {
                    return None;
                };
                // An exclusion keeps everything else: `{_id: 0}` alone and
                // the nested form `{e: {y: 0}}` too (RM-637).
                if crate::aggregate::exclusion_paths(p).is_some() {
                    return None;
                }
                let mut id = true;
                for (k, v) in p {
                    if falsy(v) {
                        if k == "_id" {
                            id = false;
                            continue;
                        }
                        // An exclusion keeps everything else.
                        return None;
                    }
                    fields.insert(top(k));
                    if !matches!(v, Bson::Boolean(true)) && as_int_like(v).is_none() {
                        let mut found = std::collections::BTreeSet::new();
                        if !collect_fields(v, &mut found) {
                            return None;
                        }
                        // A computed field reads its own paths; a nested
                        // inclusion names paths under `k`, already kept.
                        fields.extend(found);
                    }
                }
                if id {
                    fields.insert("_id".to_string());
                }
                return Some(fields);
            }
            "$group" => {
                fields.extend(referenced_top_level_fields(spec)?);
                return Some(fields);
            }
            "$sortByCount" | "$replaceRoot" | "$replaceWith" => {
                let expr = match (name.as_str(), spec) {
                    ("$replaceRoot", Bson::Document(d)) => d.get("newRoot")?,
                    _ => spec,
                };
                return collect_fields(expr, &mut fields).then_some(fields);
            }
            "$count" => return Some(fields),
            "$match" => {
                if !collect_match_fields(spec, &mut fields) {
                    return None;
                }
            }
            "$sort" => {
                let Bson::Document(keys) = spec else {
                    return None;
                };
                for (k, dir) in keys {
                    if matches!(dir, Bson::Document(_)) {
                        return None;
                    }
                    fields.insert(top(k));
                }
            }
            "$addFields" | "$set" => {
                let Bson::Document(d) = spec else {
                    return None;
                };
                for v in d.values() {
                    if !collect_fields(v, &mut fields) {
                        return None;
                    }
                }
            }
            "$unwind" => {
                let path = match spec {
                    Bson::String(p) => p.as_str(),
                    Bson::Document(d) => d.get_str("path").ok()?,
                    _ => return None,
                };
                let path = path.strip_prefix('$')?;
                fields.insert(top(path));
                if let Some(Bson::String(index)) =
                    spec.as_document().and_then(|d| d.get("includeArrayIndex"))
                {
                    fields.insert(top(index));
                }
            }
            "$unset" | "$skip" | "$limit" | crate::sbe::ENGINE_STAGE => {}
            // Its partition, its order and its functions' arguments; what it
            // writes is there for the stages after it to read.
            "$setWindowFields" | "$_internalSetWindowFields" => {
                let spec = spec.as_document()?;
                if let Some(by) = spec.get("partitionBy") {
                    collect_fields(by, &mut fields).then_some(())?;
                }
                if let Some(by) = spec.get("sortBy") {
                    fields.extend(by.as_document()?.keys().map(|k| top(k)));
                }
                for output in spec.get_document("output").ok()?.values() {
                    let functions = output.as_document()?.iter();
                    for (name, arg) in functions.filter(|(name, _)| *name != "window") {
                        // It ranks by the sort key, metadata that stays with
                        // a whole document alone.
                        if matches!(name.as_str(), "$rank" | "$denseRank" | "$documentNumber") {
                            return None;
                        }
                        // A `sortBy` in one names its fields bare.
                        if arg.as_document().is_some_and(|d| d.contains_key("sortBy")) {
                            return None;
                        }
                        collect_fields(arg, &mut fields).then_some(())?;
                    }
                }
            }
            "$bucketAuto" => {
                let spec = spec.as_document()?;
                collect_fields(spec.get("groupBy")?, &mut fields).then_some(())?;
                if let Some(output) = spec.get("output") {
                    for acc in output.as_document()?.values() {
                        let (op, arg) = acc.as_document()?.iter().next()?;
                        if !SIMPLE_ACCUMULATORS.contains(&op.as_str())
                            || !collect_fields(arg, &mut fields)
                        {
                            return None;
                        }
                    }
                }
                return Some(fields);
            }
            // What its pipelines read, together.
            "$facet" => {
                for facet in spec.as_document()?.values() {
                    fields.extend(downstream_fields(facet.as_array()?)?);
                }
                return Some(fields);
            }
            _ => return None,
        }
    }
    None
}

/// Insert the top-level component of every field a query filter reads.
/// Returns `false` for a filter that can read a field without naming it
/// (`$where`, `$jsonSchema`, `$text`, a whole-document `$expr`) or that is not
/// a document at all.
pub(crate) fn collect_match_fields(
    filter: &Bson,
    out: &mut std::collections::BTreeSet<String>,
) -> bool {
    let Bson::Document(filter) = filter else {
        return false;
    };
    for (key, value) in filter {
        match key.as_str() {
            "$and" | "$or" | "$nor" => {
                let Bson::Array(clauses) = value else {
                    return false;
                };
                if !clauses.iter().all(|c| collect_match_fields(c, out)) {
                    return false;
                }
            }
            "$expr" => {
                if !collect_fields(value, out) {
                    return false;
                }
            }
            "$comment" => {}
            k if k.starts_with('$') => return false,
            k => {
                out.insert(k.split('.').next().unwrap_or(k).to_string());
            }
        }
    }
    true
}

/// Walk an aggregation expression, inserting the top-level component of every
/// `$field.path` string into `out`. Returns `false` to signal the caller must
/// full-decode: a `$$ROOT`/`$$CURRENT`/`$$REMOVE` whole-document reference, or a
/// `$getField`/`$setField`/`$unsetField`/`$function`/`$accumulator` operator
/// that can read a field by a name not expressed as a `$path` string. Local
/// variables (`$$this`, `$$value`, `$let` bindings, `$map`/`$filter` `as`) are
/// ignored: they resolve to array elements or already-evaluated values, never
/// to a top-level document field, and the arrays/values they range over are
/// themselves reached through `$path` strings collected here.
pub fn collect_fields(expr: &Bson, out: &mut std::collections::BTreeSet<String>) -> bool {
    match expr {
        Bson::String(s) => {
            if let Some(var) = s.strip_prefix("$$") {
                let base = var.split('.').next().unwrap_or(var);
                // Whole-doc / field-removal system vars can't be bounded.
                !matches!(base, "ROOT" | "CURRENT" | "REMOVE")
            } else if let Some(path) = s.strip_prefix('$') {
                if !path.is_empty() {
                    let top = path.split('.').next().unwrap_or(path);
                    out.insert(top.to_string());
                }
                true
            } else {
                true // plain string constant
            }
        }
        Bson::Array(a) => a.iter().all(|e| collect_fields(e, out)),
        Bson::Document(d) => {
            if d.len() == 1 {
                let (k, v) = d.iter().next().unwrap();
                if k == "$literal" {
                    return true; // argument is opaque data, never a field path
                }
                if matches!(
                    k.as_str(),
                    "$getField" | "$setField" | "$unsetField" | "$function" | "$accumulator"
                ) {
                    return false; // computed / implicit-CURRENT field access
                }
                if k.starts_with('$') {
                    return collect_fields(v, out);
                }
            }
            d.values().all(|v| collect_fields(v, out))
        }
        _ => true,
    }
}

/// The accumulators `$group`, `$bucket` and `$bucketAuto` know.
const ACCUMULATORS: &[&str] = &[
    "$sum",
    "$count",
    "$avg",
    "$min",
    "$max",
    "$first",
    "$last",
    "$push",
    "$addToSet",
    "$mergeObjects",
    "$stdDevPop",
    "$stdDevSamp",
    "$firstN",
    "$lastN",
    "$maxN",
    "$minN",
    "$top",
    "$bottom",
    "$topN",
    "$bottomN",
    "$median",
    "$percentile",
    "$concatArrays",
    "$setUnion",
    "$accumulator",
];

/// Whether `op` is one of mongod's `$group` accumulators. `$setWindowFields`
/// asks, because a name that is not an accumulator at all is not a window
/// function either and mongod says so by name (measured 8.2.11, 2026-11-06).
pub(crate) fn is_accumulator(op: &str) -> bool {
    ACCUMULATORS.contains(&op)
}

/// A number's value as a double -- int, long, double or Decimal128, and never
/// a bool, which mongod's argument checks refuse (`buckets: true` is 40241;
/// measured 8.2.11, 2026-10-23). A Decimal128 that is not a whole long reads
/// as NaN, so it fails an integral check.
fn number_value(v: &Bson) -> Option<f64> {
    match v {
        Bson::Int32(n) => Some(f64::from(*n)),
        Bson::Int64(n) => Some(*n as f64),
        Bson::Double(d) => Some(*d),
        Bson::Decimal128(_) => Some(
            decimal::decimal_to_i64_exact(v)
                .map(|n| n as f64)
                .unwrap_or(f64::NAN),
        ),
        _ => None,
    }
}

fn parse_error(code: i32, msg: impl Into<String>) -> Fallback {
    Fallback::mongo(code, msg).bare()
}

/// `AccumulationStatement::parseAccumulationStatement`: one output field of a
/// `$group` (or of a `$bucket` / `$bucketAuto` `output`), checked as mongod
/// parses it -- an accumulator object (40234), a field name without `.`
/// (40235) or a leading `$` (40236), one operator (40238) whose argument is
/// not an array (40237), a known accumulator (15952) -- then the accumulator's
/// own argument. Every one is a parse error: an empty collection reports it.
fn parse_accumulator<'a>(field: &'a str, spec: &'a Bson) -> R<Compiled<'a>> {
    let op_doc = match spec {
        Bson::Document(d) if d.keys().next().is_some_and(|k| k.starts_with('$')) => d,
        _ => {
            return Err(parse_error(
                40234,
                format!("The field '{field}' must be an accumulator object"),
            ))
        }
    };
    if field.contains('.') {
        return Err(parse_error(
            40235,
            format!("The field name '{field}' cannot contain '.'"),
        ));
    }
    if field.starts_with('$') {
        return Err(parse_error(
            40236,
            format!("The field name '{field}' cannot be an operator name"),
        ));
    }
    if op_doc.len() != 1 {
        return Err(parse_error(
            40238,
            format!(
                "The field '{field}' must specify one accumulator: {field}: {}",
                crate::query::bson_value_repr(spec)
            ),
        ));
    }
    let (op, arg) = op_doc.iter().next().expect("one field");
    if matches!(arg, Bson::Array(_)) {
        return Err(parse_error(
            40237,
            format!("The {op} accumulator is a unary operator"),
        ));
    }
    if !ACCUMULATORS.contains(&op.as_str()) {
        return Err(parse_error(15952, format!("unknown group operator '{op}'")));
    }
    check_accumulator_argument(op, arg)?;
    Ok(Compiled { field, op, arg })
}

/// What parsing one output field of a `$group` refuses.
pub fn accumulator_refusal(field: &str, spec: &Bson) -> Option<(i32, String)> {
    let refused = parse_accumulator(field, spec).err()?;
    refused.as_mongo().map(|(code, m)| (code, m.to_string()))
}

/// mongod's optimizer rewrites a `$group`'s `$firstN` / `$lastN` whose `n` is
/// 1 into `$first` / `$last`, and that one reads a literal array as an
/// argument list: 40237 under "Failed to optimize pipeline" (measured 8.2.11,
/// 2026-12-27, RM-10048). A literal `n` (a number or `$literal`) rewrites
/// before the input is folded, so any array input fails; an `n` that only
/// folds to 1 (`{$add: [0, 1]}`) rewrites after, so an array of constants has
/// become a constant by then and passes, and only one that reads a field
/// (`["$x"]`) fails. `{$literal: [..]}` is not an array and passes either way.
fn first_last_n_of_one(op: &str, d: &bson::Document) -> R<()> {
    if !matches!(op, "$firstN" | "$lastN") {
        return Ok(());
    }
    let (Some(n), Some(Bson::Array(_))) = (d.get("n"), d.get("input")) else {
        return Ok(());
    };
    let is_one = |v: &Bson| match v {
        Bson::Int32(i) => *i == 1,
        Bson::Int64(i) => *i == 1,
        Bson::Double(f) => *f == 1.0,
        _ => false,
    };
    let literal = match n {
        Bson::Document(l) if l.len() == 1 => l.get("$literal").is_some_and(is_one),
        other => is_one(other),
    };
    let rewritten = literal
        || (matches!(n, Bson::Document(_))
            && crate::expr_rewrite::folded_value(n)
                .as_ref()
                .is_some_and(is_one)
            && !crate::expr_rewrite::folds_to_constant(&d["input"]));
    if !rewritten {
        return Ok(());
    }
    let first = if op == "$firstN" { "$first" } else { "$last" };
    Err(parse_error(
        40237,
        format!(
            "Failed to optimize pipeline :: caused by :: The {first} accumulator is a unary operator"
        ),
    ))
}

/// Each accumulator's own parser: what its argument must look like.
fn check_accumulator_argument(op: &str, arg: &Bson) -> R<()> {
    let spec = |code: i32| {
        parse_error(
            code,
            format!(
                "specification must be an object; found {op}: {}",
                crate::query::bson_value_repr(arg)
            ),
        )
    };
    match op {
        "$count" => {
            if !matches!(arg, Bson::Document(d) if d.is_empty()) {
                return Err(parse_error(14, "$count takes no arguments, i.e. $count:{}"));
            }
        }
        "$accumulator" => {
            if !matches!(arg, Bson::Document(_)) {
                return Err(parse_error(
                    4544703,
                    format!(
                        "$accumulator expects an object as an argument; found: {}",
                        crate::query::bson_type_name(arg)
                    ),
                ));
            }
        }
        // `AccumulatorN::parseArgs`.
        "$firstN" | "$lastN" | "$maxN" | "$minN" => {
            let Bson::Document(d) = arg else {
                return Err(spec(if matches!(op, "$firstN" | "$lastN") {
                    5787801
                } else {
                    5787900
                }));
            };
            for (name, value) in d {
                if name != "n" && name != "input" {
                    return Err(parse_error(
                        5787901,
                        format!("Unknown argument for 'n' operator: {name}"),
                    ));
                }
                expression_object_check(value)?;
            }
            if !d.contains_key("n") {
                return Err(parse_error(5787906, "Missing value for 'n'"));
            }
            if !d.contains_key("input") {
                return Err(parse_error(5787907, "Missing value for 'input'"));
            }
            first_last_n_of_one(op, d)?;
        }
        // `accumulatorNParseArgs` and the sort pattern it builds.
        "$top" | "$bottom" | "$topN" | "$bottomN" => {
            let Bson::Document(d) = arg else {
                return Err(spec(5788001));
            };
            let with_n = matches!(op, "$topN" | "$bottomN");
            let mut sort_by = None;
            for (name, value) in d {
                match name.as_str() {
                    "n" if with_n => expression_object_check(value)?,
                    "output" => expression_object_check(value)?,
                    "sortBy" => match value {
                        Bson::Document(sb) => sort_by = Some(sb),
                        _ => {
                            return Err(parse_error(
                                10065,
                                "invalid parameter: expected an object (sortBy)",
                            ))
                        }
                    },
                    _ => {
                        return Err(parse_error(
                            5788002,
                            format!("Unknown argument to {op} '{name}'"),
                        ))
                    }
                }
            }
            if with_n && !d.contains_key("n") {
                return Err(parse_error(5788003, "Missing value for 'n'"));
            }
            if !d.contains_key("output") {
                return Err(parse_error(5788004, "Missing value for 'output'"));
            }
            let Some(sort_by) = sort_by else {
                return Err(parse_error(5788005, "Missing value for 'sortBy'"));
            };
            for direction in sort_by.values() {
                match direction {
                    Bson::Document(m) if m.contains_key("$meta") => {
                        if m.get("$meta") == Some(&Bson::String("textScore".into())) {
                            return Err(parse_error(
                                40218,
                                "query requires text score metadata, but it is not available",
                            ));
                        }
                        return Err(Fallback::Defer);
                    }
                    d if number_value(d).is_some_and(|x| x == 1.0 || x == -1.0) => {}
                    d if number_value(d).is_some() => {
                        return Err(parse_error(
                            15975,
                            "$sort key ordering must be 1 (for ascending) or -1 (for descending)",
                        ))
                    }
                    other => {
                        let field = sort_by
                            .iter()
                            .find(|(_, v)| *v == other)
                            .map(|(k, _)| k.as_str())
                            .unwrap_or_default();
                        return Err(parse_error(
                            15974,
                            format!(
                                "Illegal key in $sort specification: {field}: {}",
                                crate::query::bson_value_repr(other)
                            ),
                        ));
                    }
                }
            }
        }
        _ => expression_object_check(arg)?,
    }
    Ok(())
}

/// mongod's expression parse of a `$group` argument
/// ([`crate::expr_parse::operand`]): one operator per object (15983), known
/// operators, valid object-literal field names. A `$literal` is a value and
/// is not looked into.
fn expression_object_check(expr: &Bson) -> R<()> {
    crate::expr_parse::operand(expr)
}

/// mongod's estimate of one accumulator's memory: the classic engine's
/// accumulator object and the values it holds, or SBE's values. Only what
/// mongod is known to keep is counted, so the estimate errs low, never
/// refusing a `$group` mongod runs.
/// [`acc_memory`] as the classic engine counts it, whatever engine is
/// running (`$setWindowFields` always runs in the classic engine).
pub(crate) fn acc_memory_classic(acc: &Acc) -> usize {
    let _classic = crate::sbe::enter(false);
    acc_memory(acc)
}

fn acc_memory(acc: &Acc) -> usize {
    let sbe = crate::sbe::active();
    let base = if sbe { 0 } else { classic_base(acc) };
    base + match acc {
        Acc::Push(c) | Acc::AddToSet(c) | Acc::ConcatArrays(c) | Acc::SetUnion(c) => c.mem,
        Acc::Min(Some(v)) | Acc::Max(Some(v)) => memlimit::engine_size(v),
        Acc::First(Some(v)) | Acc::Last(Some(v)) if sbe => {
            memlimit::sbe_size(v.as_ref().unwrap_or(&Bson::Null))
        }
        // The classic `$first` / `$last` count what the value they hold
        // keeps beyond its inline `Value` (`sizeof(*this) +
        // _first.getApproximateSize() - sizeof(Value)`; RM-409).
        Acc::First(Some(v)) | Acc::Last(Some(v)) => {
            memlimit::classic_size(v.as_ref().unwrap_or(&Bson::Null)) - memlimit::VALUE
        }
        // The values a classic N accumulator keeps (RM-502).
        Acc::NElem { mem, .. } | Acc::TopN { mem, .. } if !sbe => *mem,
        Acc::Percentile { digest, .. } => digest.mem_bytes(),
        Acc::MergeObjects(d) if sbe && !d.is_empty() => {
            memlimit::sbe_size(&Bson::Null) + memlimit::bson_len(d)
        }
        _ => 0,
    }
}

/// The accumulator was asked for its value, as a window function asks
/// after each document: a `$median` / `$percentile` merges its digest's
/// buffer into its centroids (`TDigest::computePercentiles` flushes it),
/// which keeps the buffer's capacity and grows the centroids that later
/// values are counted with (RM-10050).
pub(crate) fn answered(acc: &mut Acc) {
    if let Acc::Percentile { digest, .. } = acc {
        digest.flush();
    }
}

/// How many values a `$median` / `$percentile` has taken: it sets its
/// tracker only when it takes one (`AccumulatorPercentile::processInternal`
/// returns early for one that is not a number), so a window that read
/// another value since still counts it as it was before its last merge
/// (RM-10050). `None` for the other accumulators, whose size follows what
/// they hold.
pub(crate) fn values_taken(acc: &Acc) -> Option<u64> {
    match acc {
        Acc::Percentile { digest, .. } => Some(digest.taken()),
        _ => None,
    }
}

/// `sizeof(AccumulatorPercentile) + sizeof(TDigest)`, before its buffer.
const PERCENTILE_BASE: usize = memlimit::LAYOUT.percentile;

/// What mongod's classic accumulator object counts for itself (its
/// `sizeof`), read from 8.2.11's `explain` (`maxAccumulatorMemoryUsageBytes`
/// over five documents, 2026-10-26): the build's own ([`memlimit::LAYOUT`]). The values
/// a `$push`, `$addToSet`, `$min`, `$max`, N accumulator or `$median` holds
/// are counted on top.
fn classic_base(acc: &Acc) -> usize {
    match acc {
        Acc::Sum(_) | Acc::Count(_) => memlimit::LAYOUT.sum,
        Acc::Avg(_) => memlimit::LAYOUT.avg,
        Acc::Min(_) | Acc::Max(_) => memlimit::LAYOUT.min_max,
        Acc::First(_) => memlimit::LAYOUT.first,
        Acc::Last(_) | Acc::MergeObjects(_) => memlimit::LAYOUT.last,
        Acc::Push(_) | Acc::ConcatArrays(_) => memlimit::PUSH_BASE,
        Acc::AddToSet(_) | Acc::SetUnion(_) => memlimit::ACCUMULATOR_BASE,
        Acc::StdDev { .. } => memlimit::LAYOUT.std_dev,
        Acc::NElem { kind, .. } => match kind {
            NElemKind::First | NElemKind::Last => memlimit::LAYOUT.first_last_n,
            NElemKind::Max | NElemKind::Min => memlimit::LAYOUT.min_max_n,
        },
        Acc::TopN { .. } => memlimit::LAYOUT.top_bottom_n,
        Acc::Percentile { .. } => PERCENTILE_BASE,
        Acc::Script => 0,
    }
}

/// A `$group` over its budget that may not spill (292), in the words of
/// the engine running it (measured 8.2.11, 2026-10-26).
fn group_memory_error(sbe: bool) -> Fallback {
    let msg = if sbe {
        "Exceeded memory limit for $group, but didn't allow external spilling; pass \
         allowDiskUse:true to opt in"
    } else {
        "Exceeded memory limit for $group, but didn't allow external sort. Pass \
         allowDiskUse:true to opt in."
    };
    Fallback::mongo(292, msg)
}

/// A `$group` that takes its documents one at a time.
pub struct Grouping<'a> {
    id_expr: &'a Bson,
    compiled: Vec<Compiled<'a>>,
    vars: &'a Vars,
    index: HashMap<GKey, usize>,
    ids: Vec<Bson>,
    states: Vec<Vec<Acc>>,
    /// The paths the key and the accumulators read of each document: a read
    /// inside a document a field holds is made on the storage it shares.
    read_paths: Vec<&'a str>,
    /// The input document each group began with.
    first_of: Vec<usize>,
    taken: usize,
    sbe: bool,
    budgeted: bool,
    mem: usize,
    /// Each accumulator's memory over every group, and its largest
    /// (`maxAccumulatorMemoryUsageBytes`, RM-328).
    acc_mem: Vec<usize>,
    acc_max: Vec<usize>,
    spills: crate::group_spill::Spills,
    shape: crate::group_spill::IdShape,
    sbe_check: crate::sbe_hashagg::MemoryCheck,
    /// Its input may be of any size: it spills when the process is short of
    /// memory too ([`memlimit::spill_for_memory`]).
    large: bool,
    /// What the `$first` of each group shares with its document, kept while
    /// an explain takes what a large stage counts.
    shared: Option<Vec<Vec<SharedField>>>,
}

/// What an accumulator is to [`crate::sbe_hashagg`].
fn sbe_specs<'a>(compiled: &[Compiled<'a>]) -> Vec<crate::sbe_hashagg::AccSpec<'a>> {
    compiled
        .iter()
        .map(|c| crate::sbe_hashagg::AccSpec {
            op: c.op,
            arg: c.arg,
        })
        .collect()
}

/// A `$group` stage's `_id` and accumulators.
fn group_parts(spec: &Bson) -> R<(&Bson, Vec<(&str, &Bson)>)> {
    let Bson::Document(s) = spec else {
        return Err(Fallback::Defer);
    };
    let Some(id_expr) = s.get("_id") else {
        return Err(Fallback::Defer); // Python raises "requires an _id expression"
    };
    let accumulators = s
        .iter()
        .filter(|(k, _)| *k != "_id")
        .map(|(k, v)| (k.as_str(), v))
        .collect();
    Ok((id_expr, accumulators))
}

impl<'a> Grouping<'a> {
    /// The `$group` `spec` describes, over an input of any size: it holds no
    /// more than its budget, and no more than the process can give it.
    pub fn large(spec: &'a Bson, vars: &'a Vars) -> R<Self> {
        let (id_expr, accumulators) = group_parts(spec)?;
        let mut grouping = Self::new(id_expr, &accumulators, vars)?;
        grouping.large = true;
        grouping.shared = memlimit::capturing().then(Vec::new);
        Ok(grouping)
    }

    /// Compile the accumulator specs (each must be a single-op doc).
    fn new(id_expr: &'a Bson, accumulators: &[(&'a str, &'a Bson)], vars: &'a Vars) -> R<Self> {
        // Every accumulator is parsed before any document is read.
        expression_object_check(id_expr)?;
        let mut compiled: Vec<Compiled> = Vec::with_capacity(accumulators.len());
        for (field, spec) in accumulators {
            let c = parse_accumulator(field, spec)?;
            new_acc(c.op)?;
            compiled.push(c);
        }
        let mut read_paths = crate::docstore::paths_read(
            std::iter::once(id_expr).chain(compiled.iter().map(|c| c.arg)),
        );
        read_paths.retain(|p| p.contains('.'));
        OUTPUT_SHARED.with(|o| o.borrow_mut().clear());
        // mongod's estimate of the groups held in memory: each key and each
        // accumulator's state (RM-211). SBE never spills a group whose key is
        // a constant -- there is only ever the one -- and checks no budget
        // for it.
        let sbe = crate::sbe::active();
        let budgeted = !(sbe && crate::aggregate::is_constant_expression(id_expr, &[]));
        Ok(Grouping {
            id_expr,
            vars,
            index: HashMap::new(),
            ids: Vec::new(),
            states: Vec::new(),
            read_paths,
            first_of: Vec::new(),
            taken: 0,
            sbe,
            budgeted,
            mem: 0,
            acc_mem: vec![0; compiled.len()],
            acc_max: vec![0; compiled.len()],
            spills: crate::group_spill::Spills::default(),
            shape: crate::group_spill::IdShape::of(id_expr),
            // SBE checks its table as mongod's `HashAggStage` does (RM-612).
            sbe_check: crate::sbe_hashagg::MemoryCheck::default(),
            large: false,
            shared: None,
            compiled,
        })
    }

    /// What a spill of the groups held now counts: SBE the records it
    /// writes, the classic engine its memory estimate.
    fn held(&self) -> usize {
        if !self.sbe {
            return self.mem;
        }
        let specs = sbe_specs(&self.compiled);
        self.ids
            .iter()
            .zip(&self.states)
            .map(|(id, accs)| crate::sbe_hashagg::spilled_bytes(self.id_expr, id, &specs, accs))
            .sum()
    }

    fn spill(&mut self) -> R<()> {
        let held = self.held();
        crate::group_spill::spill(
            std::mem::take(&mut self.ids),
            std::mem::take(&mut self.states),
            &mut self.spills,
            held,
            &self.shape,
        )
    }

    /// Take the next document, stored as `store` says when the stages ahead
    /// kept that.
    pub fn add(&mut self, d: &Document, mut store: Option<&mut crate::docstore::Stored>) -> R<()> {
        crate::deadline::check()?;
        let (id_expr, vars, sbe) = (self.id_expr, self.vars, self.sbe);
        let at = self.taken;
        self.taken += 1;
        let before = self.mem;
        let key_val = group_key(id_expr, d, vars)?;
        if let Some(st) = store.as_deref_mut() {
            for path in &self.read_paths {
                st.read_path(d, path);
            }
        }
        let store = store.as_deref();
        let gk = gkey(&key_val)?;
        let mut began = false;
        let idx = match self.index.get(&gk) {
            Some(i) => *i,
            None => {
                began = true;
                let i = self.ids.len();
                self.index.insert(gk, i);
                self.mem += if sbe {
                    memlimit::sbe_size(&key_val)
                } else {
                    classic_key_size(id_expr, &key_val)
                };
                self.ids.push(key_val);
                self.first_of.push(at);
                let mut accs = Vec::with_capacity(self.compiled.len());
                for (j, c) in self.compiled.iter().enumerate() {
                    let acc = new_acc(c.op)?;
                    self.mem += acc_memory(&acc);
                    self.acc_mem[j] += acc_memory(&acc);
                    accs.push(acc);
                }
                self.states.push(accs);
                i
            }
        };
        ROW_STORE.with(|r| *r.borrow_mut() = store.cloned());
        for (j, (c, acc)) in self
            .compiled
            .iter()
            .zip(self.states[idx].iter_mut())
            .enumerate()
        {
            let before = acc_memory(acc);
            apply_acc(acc, c.arg, d, vars)?;
            check_n_memory(acc, NHost::Group)?;
            // The `$first` of a whole field holds the `Value` the document
            // kept it in, which shares its storage (RM-1100).
            let shared = match (store, began, c.op, c.arg.as_str()) {
                (Some(st), true, "$first", _) if crate::docstore::is_root(c.arg) => {
                    st.root_value().0
                }
                (Some(st), true, "$first", Some(f)) if !f.contains('.') => {
                    f.strip_prefix('$').map_or(0, |f| st.held_extra(f))
                }
                _ => 0,
            };
            self.mem = self.mem - before + acc_memory(acc) + shared;
            self.acc_mem[j] = self.acc_mem[j] - before + acc_memory(acc) + shared;
            self.acc_max[j] = self.acc_max[j].max(self.acc_mem[j]);
        }
        if let Some(shared) = self.shared.as_mut().filter(|_| began) {
            shared.push(store.map_or_else(Vec::new, |st| shared_by(st, &self.compiled)));
        }
        // SBE holds its hash table to its own budget
        // (`internalQuerySlotBasedExecutionHashAggApproxMemoryUseInBytesBeforeSpill`,
        // 100 MiB by default); the classic engine to
        // `internalDocumentSourceGroupMaxMemoryBytes` (measured 2026-10-26:
        // lowering that knob refuses or spills a classic `$group` and leaves
        // an SBE one alone).
        let limit = if sbe {
            memlimit::budgets().sbe_group
        } else {
            memlimit::budgets().group
        };
        // SBE estimates its table from the row the document went to, at
        // checkpoints it paces (`checkMemoryUsageAndSpillIfNecessary`), and
        // spills when the estimate reaches the budget.
        let over = if sbe {
            let (ids, states, compiled) = (&self.ids, &self.states, &self.compiled);
            self.budgeted
                && self.sbe_check.should_spill(
                    ids.len(),
                    || {
                        crate::sbe_hashagg::row_size(
                            id_expr,
                            &ids[idx],
                            &sbe_specs(compiled),
                            &states[idx],
                        )
                    },
                    limit,
                )
        } else {
            self.budgeted && self.mem > limit
        };
        if over && !memlimit::disk_allowed() {
            return Err(group_memory_error(sbe));
        }
        let short = || {
            self.large
                && self.budgeted
                && memlimit::spill_for_memory(self.mem, self.mem.saturating_sub(before))
        };
        if over || short() {
            self.index.clear();
            self.spill()?;
            self.mem = 0;
            self.acc_mem.iter_mut().for_each(|m| *m = 0);
            self.first_of.clear();
            if let Some(shared) = &mut self.shared {
                shared.clear();
            }
        }
        Ok(())
    }

    /// The end of the input: the groups come out of what this returns.
    pub fn finish(mut self) -> R<Groups> {
        ROW_STORE.with(|r| *r.borrow_mut() = None);
        let fields: Vec<String> = self.compiled.iter().map(|c| c.field.to_string()).collect();
        let tally = self.shared.take().map(|firsts| {
            let held = !self.sbe && self.spills.is_empty();
            let shared = firsts
                .into_iter()
                .zip(&self.states)
                .filter(|_| held)
                .map(|(fields, accs)| {
                    fields
                        .into_iter()
                        .map(|(name, held, ..)| (name, Share::Beside(held)))
                        .chain(
                            pushed_by(&self.compiled, accs)
                                .map(|(name, size)| (name, Share::Whole(size))),
                        )
                        .collect()
                })
                .collect();
            Tally {
                id_expr: self.id_expr.clone(),
                accs: self
                    .compiled
                    .iter()
                    .map(|c| (c.field.to_string(), c.op.to_string(), c.arg.clone()))
                    .collect(),
                most: std::mem::take(&mut self.acc_max),
                shared,
                spilled: !self.spills.is_empty(),
                given: 0,
                size: 0,
            }
        });
        if self.spills.is_empty() {
            return Ok(Groups {
                made: Made::Held {
                    groups: self.ids.into_iter().zip(self.states),
                    fields,
                },
                tally,
            });
        }
        // What is still in memory is spilled too, and every group comes out
        // of the merge, in key order.
        self.spill()?;
        let accs = self
            .compiled
            .iter()
            .map(|c| (c.field.to_string(), c.op.to_string(), c.arg.clone()))
            .collect();
        crate::group_spill::Merged::of(self.spills, accs, self.shape, self.vars).map(|m| Groups {
            made: Made::Merged(m),
            tally,
        })
    }
}

/// The groups a [`Grouping`] made, handed out one at a time.
pub struct Groups {
    made: Made,
    tally: Option<Tally>,
}

/// What a group's output field is counted at: the value's own size and what it
/// shares beside it, the whole, or what it is once a spill gave it back.
#[derive(Clone, Copy)]
enum Share {
    Beside(usize),
    Whole(usize),
    Restored,
}

/// What an explain is told of a large `$group` once it has given its last
/// group.
struct Tally {
    id_expr: Bson,
    /// Each accumulator's field, operator and argument.
    accs: Vec<(String, String, Bson)>,
    most: Vec<usize>,
    shared: Vec<Vec<(String, Share)>>,
    spilled: bool,
    given: usize,
    size: usize,
}

impl Tally {
    fn compiled(&self) -> Vec<Compiled<'_>> {
        let of = |(field, op, arg)| Compiled { field, op, arg };
        self.accs.iter().map(|(f, o, a)| of((f, o, a))).collect()
    }

    fn gave(&mut self, group: &Document) {
        let (fields, spilled) = (self.shared.get(self.given), self.spilled);
        let size = output_size(&self.id_expr, &self.compiled(), group, |name| {
            if spilled {
                return Some(Share::Restored);
            }
            let (_, share) = fields?.iter().find(|(field, _)| field == name)?;
            Some(*share)
        });
        self.size += size;
        self.given += 1;
    }

    fn record(self) {
        memlimit::record_group(|| group_stats(&self.compiled(), &self.most, self.size));
    }
}

enum Made {
    Held {
        groups: std::iter::Zip<std::vec::IntoIter<Bson>, std::vec::IntoIter<Vec<Acc>>>,
        fields: Vec<String>,
    },
    Merged(crate::group_spill::Merged),
}

impl Groups {
    /// The next group; `None` after the last. The engine the `$group` ran in
    /// is the one it is asked in.
    pub fn next_group(&mut self) -> R<Option<Document>> {
        let group = self.next_made()?;
        match (&group, &mut self.tally) {
            (_, None) => {}
            (Some(group), Some(tally)) => tally.gave(group),
            (None, tally) => {
                if let Some(tally) = tally.take() {
                    tally.record();
                }
            }
        }
        Ok(group)
    }

    fn next_made(&mut self) -> R<Option<Document>> {
        match &mut self.made {
            Made::Held { groups, fields } => groups
                .next()
                .map(|(id, accs)| {
                    finalize(id, fields.iter().map(String::as_str).zip(accs).collect())
                })
                .transpose(),
            Made::Merged(merged) => merged.next(),
        }
    }
}

/// Run a `$group` over documents that are all at hand. Shared by `$group`
/// and `$sortByCount`.
fn run_group(
    id_expr: &Bson,
    accumulators: &[(&str, &Bson)],
    docs: &[Document],
    vars: &Vars,
) -> R<Vec<Document>> {
    let mut grouping = Grouping::new(id_expr, accumulators, vars)?;
    let mut input_stores = INPUT_STORES
        .with(|s| s.borrow_mut().take())
        .filter(|st| st.len() == docs.len());
    for (at, d) in docs.iter().enumerate() {
        grouping.add(d, input_stores.as_mut().map(|st| &mut st[at]))?;
    }
    let spilled = !grouping.spills.is_empty();
    let first_of = std::mem::take(&mut grouping.first_of);
    let acc_max = std::mem::take(&mut grouping.acc_max);
    // What each group's `$push` counted its array at, with the input's
    // storage behind it.
    let mut pushed: Vec<Vec<(String, usize)>> = Vec::new();
    if !spilled && input_stores.is_some() && !grouping.sbe {
        pushed = grouping
            .states
            .iter()
            .map(|accs| pushed_by(&grouping.compiled, accs).collect())
            .collect();
    }
    let compiled = accumulators
        .iter()
        .map(|(field, spec)| parse_accumulator(field, spec))
        .collect::<R<Vec<Compiled>>>()?;
    let mut groups = grouping.finish()?;
    let mut out = Vec::new();
    while let Some(d) = groups.next_group()? {
        out.push(d);
    }
    let mut shared = match &input_stores {
        Some(st) if !spilled && first_of.len() == out.len() => {
            shared_metadata(st, &first_of, &compiled)
        }
        _ => Vec::new(),
    };
    if !spilled && pushed.len() == out.len() && shared.len() == out.len() {
        for (fields, sizes) in shared.iter_mut().zip(pushed) {
            for (name, size) in sizes {
                fields.push((name, 0, None, Some(size)));
            }
        }
    }
    memlimit::record_group(|| {
        let size = |(at, d): (usize, &Document)| {
            output_size(id_expr, &compiled, d, |name| {
                if spilled {
                    return Some(Share::Restored);
                }
                let (_, held, _, whole) = shared.get(at)?.iter().find(|(n, ..)| n == name)?;
                Some(whole.map_or(Share::Beside(*held), Share::Whole))
            })
        };
        group_stats(&compiled, &acc_max, out.iter().enumerate().map(size).sum())
    });
    OUTPUT_SHARED.with(|o| *o.borrow_mut() = shared);
    Ok(out)
}

thread_local! {
    /// The storage of the document a classic `$group` is accumulating, when
    /// the stages ahead kept it.
    static ROW_STORE: std::cell::RefCell<Option<crate::docstore::Stored>> =
        const { std::cell::RefCell::new(None) };
}

/// `Value::getApproximateSize` of `v`, an accumulator's input: a field of the
/// document it reads is the `Value` its storage holds.
fn counted_size(arg: &Bson, v: &Bson) -> usize {
    ROW_STORE.with(|r| match &*r.borrow() {
        Some(st) => st.produced_size_reading(arg, v),
        None => crate::docstore::produced_size(arg, v),
    })
}

thread_local! {
    /// The storage of each document the `$group` about to run takes, when
    /// the stages ahead kept it (RM-1100).
    static INPUT_STORES: std::cell::RefCell<Option<Vec<crate::docstore::Stored>>> =
        const { std::cell::RefCell::new(None) };
    /// What each document the last classic `$group` returned holds beyond
    /// its fields' own sizes: the metadata of a storage a `$first` took
    /// whole, by output field.
    static OUTPUT_SHARED: std::cell::RefCell<Vec<Vec<SharedField>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Hands the `$group` run next the storage of its input documents;
/// whatever it did not take is dropped with the guard.
pub struct InputStores;

impl InputStores {
    pub fn set(stores: Vec<crate::docstore::Stored>) -> Self {
        INPUT_STORES.with(|s| *s.borrow_mut() = Some(stores));
        InputStores
    }
}

impl Drop for InputStores {
    fn drop(&mut self) {
        INPUT_STORES.with(|s| *s.borrow_mut() = None);
    }
}

/// What a group's `$push` arrays were counted at, by field.
fn pushed_by<'a>(
    compiled: &'a [Compiled],
    accs: &'a [Acc],
) -> impl Iterator<Item = (String, usize)> + 'a {
    compiled.iter().zip(accs).filter_map(|(c, acc)| match acc {
        Acc::Push(list) => Some((c.field.to_string(), memlimit::RC_VECTOR + list.mem)),
        _ => None,
    })
}

/// The size of the document of a `group`, as `totalOutputDataSizeBytes` counts
/// it.
fn output_size(
    id_expr: &Bson,
    compiled: &[Compiled],
    group: &Document,
    share: impl Fn(&str) -> Option<Share>,
) -> usize {
    memlimit::built_document_size_with(group, |name, v| match share(name) {
        Some(Share::Whole(size)) => size,
        Some(Share::Restored) if restores(id_expr, compiled, name) => restored_held(v),
        Some(Share::Beside(held)) => output_held(id_expr, compiled, name, v) + held,
        _ => output_held(id_expr, compiled, name, v),
    })
}

/// A finished `$group`'s counts: each accumulator's `most`, and the `size` of
/// what it returned.
fn group_stats(compiled: &[Compiled], most: &[usize], size: usize) -> memlimit::GroupStats {
    let wide = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
    memlimit::GroupStats {
        max_accumulator_memory: compiled
            .iter()
            .zip(most)
            .map(|(c, m)| (c.field.to_string(), wide(*m)))
            .collect(),
        total_output_data_size: wide(size),
    }
}

/// A group's output field that is the first document's own `Value`: what
/// it holds beyond its BSON, and the `Value` itself.
type SharedField = (
    String,
    usize,
    Option<crate::docstore::SharedValue>,
    Option<usize>,
);

/// What each group's `$first` of a whole field holds: that value is the
/// first document's own `Value`, which shares the storage the document kept
/// the field in (`$group`'s `$first` copies the `Value`).
fn shared_metadata(
    stores: &[crate::docstore::Stored],
    first: &[usize],
    compiled: &[Compiled],
) -> Vec<Vec<SharedField>> {
    first
        .iter()
        .map(|&at| {
            stores
                .get(at)
                .map_or_else(Vec::new, |st| shared_by(st, compiled))
        })
        .collect()
}

/// [`shared_metadata`] of a group that began with the document `st` stores.
fn shared_by(st: &crate::docstore::Stored, compiled: &[Compiled]) -> Vec<SharedField> {
    compiled
        .iter()
        .filter(|c| c.op == "$first")
        .filter_map(|c| {
            if crate::docstore::is_root(c.arg) {
                let (held, root) = st.root_value();
                return Some((c.field.to_string(), held, Some(root), None));
            }
            let field = c.arg.as_str()?.strip_prefix('$')?;
            let held = st.held_extra(field);
            (!field.contains('.') && held > 0 && st.shared_value(field).is_some())
                .then(|| (c.field.to_string(), held, st.shared_value(field), None))
        })
        .collect()
}

/// The fields of an `_id` that is an expression object: mongod groups on
/// each one's value (`_idFieldNames`, `_idExpressions`).
pub(crate) fn id_fields(id_expr: &Bson) -> Option<Vec<(&str, &Bson)>> {
    match id_expr {
        Bson::Document(d) if d.keys().next().is_some_and(|k| !k.starts_with('$')) => {
            Some(d.iter().map(|(k, e)| (k.as_str(), e)).collect())
        }
        _ => None,
    }
}

/// What a classic `$group` counts for a new group's key
/// (`computeGroupKey`'s `Value`): the one `_id` expression's value, or an
/// array of each field's.
fn classic_key_size(id_expr: &Bson, key: &Bson) -> usize {
    match id_fields(id_expr).as_deref() {
        None => crate::docstore::produced_size(id_expr, key),
        Some([(name, expr)]) => match key {
            Bson::Document(d) => d
                .get(*name)
                .map_or(memlimit::VALUE, |v| crate::docstore::produced_size(expr, v)),
            _ => memlimit::classic_size(key),
        },
        Some(fields) => {
            let Bson::Document(d) = key else {
                return memlimit::classic_size(key);
            };
            memlimit::VALUE
                + memlimit::RC_VECTOR
                + fields
                    .iter()
                    .map(|(name, expr)| {
                        d.get(*name)
                            .map_or(memlimit::VALUE, |v| crate::docstore::produced_size(expr, v))
                    })
                    .sum::<usize>()
        }
    }
}

/// What a `$group` output field's value holds beyond its `Value`
/// (`makeDocument`): the `_id` as `expandId` builds it -- a document of one
/// field built as it comes, of more with room for them reserved -- and a
/// `$push` / `$addToSet` array of the values it took, each as its
/// expression built it.
fn output_held(id_expr: &Bson, compiled: &[Compiled], name: &str, v: &Bson) -> usize {
    use crate::docstore::{held, produced_held, produced_size, Stored};
    if name == "_id" {
        let Some(fields) = id_fields(id_expr) else {
            return produced_held(id_expr, v);
        };
        let Bson::Document(d) = v else {
            return held(v);
        };
        let mut s = if fields.len() == 1 {
            Stored::built()
        } else {
            Stored::reserved(fields.len())
        };
        for (f, expr) in fields {
            s.set_field(f, d.get(f).map_or(0, |fv| produced_held(expr, fv)));
        }
        return s.approximate();
    }
    match (compiled.iter().find(|c| c.field == name), v) {
        (Some(c), Bson::Array(items)) if matches!(c.op, "$push" | "$addToSet") => {
            memlimit::RC_VECTOR
                + items
                    .iter()
                    .map(|item| produced_size(c.arg, item))
                    .sum::<usize>()
        }
        // `$mergeObjects` merges its documents into a `MutableDocument`
        // (`AccumulatorMergeObjects`), a storage built a field at a time.
        (Some(c), Bson::Document(d)) if c.op == "$mergeObjects" => {
            let mut s = Stored::built();
            for (k, fv) in d {
                s.set_field(k, held(fv));
            }
            s.approximate()
        }
        _ => held(v),
    }
}

/// Whether the output field `name` is a value as a spill gave it back: an
/// `_id` of several fields, and a `$mergeObjects`, are made of what it did.
fn restores(id_expr: &Bson, compiled: &[Compiled], name: &str) -> bool {
    match name {
        "_id" => id_fields(id_expr).is_none(),
        name => compiled
            .iter()
            .all(|c| c.field != name || c.op != "$mergeObjects"),
    }
}

/// What a value that came back from a spill holds beyond its `Value`: a
/// document is built again field by field, not kept as the BSON it was read
/// in (measured 8.2.11, 2026-12-29).
fn restored_held(v: &Bson) -> usize {
    match v {
        Bson::Document(d) => {
            let mut s = crate::docstore::Stored::reserved(d.len());
            for (name, value) in d {
                s.add_field(name, restored_held(value));
            }
            s.approximate()
        }
        Bson::Array(items) => {
            let held = |v| memlimit::VALUE + restored_held(v);
            memlimit::RC_VECTOR + items.iter().map(held).sum::<usize>()
        }
        v => crate::docstore::held(v),
    }
}

/// The storage of each document a `$group` stage `spec` returned, as
/// `makeDocument` builds it: room for its fields reserved, then each added
/// ([`output_held`]).
pub(crate) fn output_stores(spec: &Bson, out: &[Document]) -> Vec<crate::docstore::Stored> {
    let Bson::Document(s) = spec else {
        return Vec::new();
    };
    let id_expr = s.get("_id").unwrap_or(&Bson::Null);
    let compiled: Vec<Compiled> = s
        .iter()
        .filter(|(k, _)| *k != "_id")
        .filter_map(|(field, v)| {
            let (op, arg) = v.as_document()?.iter().next()?;
            Some(Compiled { field, op, arg })
        })
        .collect();
    let shared = OUTPUT_SHARED.with(|o| std::mem::take(&mut *o.borrow_mut()));
    let shared = if shared.len() == out.len() {
        shared
    } else {
        vec![Vec::new(); out.len()]
    };
    out.iter()
        .zip(&shared)
        .map(|(d, shared)| {
            let mut st = crate::docstore::Stored::reserved(d.len());
            for (name, v) in d {
                match shared.iter().find(|(n, ..)| n == name) {
                    // The `Value` the group took whole, with its storage.
                    Some((_, _, Some(value), _)) => st.add_shared(name, value.clone()),
                    // An array the group pushed, as it counted it.
                    Some((_, _, _, Some(size))) => st.add_field(name, *size),
                    _ => st.add_field(name, output_held(id_expr, &compiled, name, v)),
                }
            }
            st
        })
        .collect()
}

/// `$group` stage entry point.
pub fn group_stage(spec: &Bson, docs: &[Document], vars: &Vars) -> R<Vec<Document>> {
    let (id_expr, accumulators) = group_parts(spec)?;
    run_group(id_expr, &accumulators, docs, vars)
}

/// `$sortByCount` — `group({_id: spec, count: {$sum: 1}})` then a stable sort by
/// `count` descending (ties keep group insertion order, matching Python's
/// `list.sort(reverse=True)` stability).
pub fn sort_by_count_stage(spec: &Bson, docs: &[Document], vars: &Vars) -> R<Vec<Document>> {
    // mongod: a $-prefixed path string, or a single-`$`-key expression object;
    // anything else (number/bool/array/null -> 40149, bare string -> 40148,
    // non-expression object -> 40147) defers so Python raises the exact code.
    match spec {
        Bson::String(s) if s.starts_with('$') => {}
        Bson::Document(d) if d.keys().next().is_some_and(|k| k.starts_with('$')) => {
            expression_object_check(spec)?
        }
        _ => return Err(Fallback::Defer),
    }
    let count_acc = Bson::Document(bson::doc! {"$sum": 1i32});
    let mut grouped = run_group(spec, &[("count", &count_acc)], docs, vars)?;
    grouped.sort_by(|a, b| {
        let ca = a.get("count").and_then(as_int_like).unwrap_or(0);
        let cb = b.get("count").and_then(as_int_like).unwrap_or(0);
        cb.cmp(&ca) // descending; stable -> ties keep order
    });
    Ok(grouped)
}

/// Accumulate `output_spec` over `docs` into a single bucket with a fixed
/// `_id` (shared by `$bucket`). Mirrors the per-bucket `_accumulate` /
/// `_finalize` loop in `_stage_bucket`. Caller guarantees `docs` is non-empty —
/// an empty bucket is not emitted at all.
fn accumulate_into(
    id: Bson,
    output_spec: &Document,
    docs: &[&Document],
    vars: &Vars,
) -> R<Document> {
    let mut compiled: Vec<(&str, &Bson, Acc)> = Vec::with_capacity(output_spec.len());
    for (field, spec) in output_spec {
        let c = parse_accumulator(field, spec)?;
        compiled.push((c.field, c.arg, new_acc(c.op)?));
    }
    for d in docs {
        for (_field, arg, acc) in compiled.iter_mut() {
            apply_acc(acc, arg, d, vars)?;
            check_n_memory(acc, NHost::Group)?;
        }
    }
    let paired: Vec<(&str, Acc)> = compiled.into_iter().map(|(f, _a, acc)| (f, acc)).collect();
    finalize(id, paired)
}

/// One document `$bucketAuto` sorted: its `groupBy` value, the document, and
/// its place in the stage's input (mongod's `_nDocPositions`).
struct BucketDoc<'a> {
    value: Bson,
    doc: std::borrow::Cow<'a, Document>,
    at: usize,
}

/// An output of `$bucketAuto`. mongod 8.2.11 sorts the documents by key and
/// feeds each bucket in that order, but answers the accumulators whose result
/// IS an order by the documents' places in the stage's input (measured on
/// its Windows and Linux builds, 2026-12-17, RM-10039). Arguments are still
/// evaluated, and refused, document by document in key order.
enum BucketAcc {
    /// Takes the documents as the key sort left them.
    Sorted(Acc),
    /// `$push` / `$concatArrays`, with the place of each element's document.
    Elements { acc: Acc, at: Vec<usize> },
    /// `$first` / `$last`: the value of the lowest or highest place so far.
    End {
        last: bool,
        best: Option<(usize, Option<Bson>)>,
    },
    /// `$firstN` / `$lastN`: the `n` lowest or highest places' values.
    Ends {
        last: bool,
        n: usize,
        kept: std::collections::BTreeMap<usize, Bson>,
        /// The kept values' sizes.
        mem: usize,
    },
    /// `$mergeObjects`, with the place of the document that FIRST set each
    /// field. A later one replaces the value only from a higher place than
    /// that, and the place kept does not move: places 0, 2, 1 in key order
    /// leave document 1's value, 2, 0, 1 leave document 2's.
    Merged {
        merged: Document,
        set_at: HashMap<String, usize>,
    },
}

impl BucketAcc {
    fn new(op: &str) -> R<Self> {
        Ok(match op {
            "$push" | "$concatArrays" => BucketAcc::Elements {
                acc: new_acc(op)?,
                at: Vec::new(),
            },
            "$first" | "$last" => BucketAcc::End {
                last: op == "$last",
                best: None,
            },
            "$firstN" | "$lastN" => BucketAcc::Ends {
                last: op == "$lastN",
                n: 0,
                kept: std::collections::BTreeMap::new(),
                mem: 0,
            },
            "$mergeObjects" => BucketAcc::Merged {
                merged: Document::new(),
                set_at: HashMap::new(),
            },
            _ => BucketAcc::Sorted(new_acc(op)?),
        })
    }

    fn apply(&mut self, arg: &Bson, from: &BucketDoc, vars: &Vars) -> R<()> {
        match self {
            BucketAcc::Sorted(acc) => {
                apply_acc(acc, arg, &from.doc, vars)?;
                check_n_memory(acc, NHost::AsWritten)?;
            }
            BucketAcc::Elements { acc, at } => {
                apply_acc(acc, arg, &from.doc, vars)?;
                if let Acc::Push(list) | Acc::ConcatArrays(list) = acc {
                    at.resize(list.items.len(), from.at);
                }
            }
            BucketAcc::End { last, best } => {
                let v = eval_or_missing(arg, &from.doc, vars)?;
                let better =
                    best.as_ref()
                        .is_none_or(|(at, _)| if *last { from.at > *at } else { from.at < *at });
                if better {
                    *best = Some((from.at, v));
                }
            }
            BucketAcc::Ends { last, n, kept, mem } => {
                let Bson::Document(d) = arg else {
                    return Err(Fallback::Defer);
                };
                *n = group_n(d.get("n").ok_or(Fallback::Defer)?, vars)?;
                let v = eval(d.get("input").ok_or(Fallback::Defer)?, &from.doc, vars)?;
                *mem += memlimit::classic_size(&v);
                kept.insert(from.at, v);
                if kept.len() > *n {
                    let out = if *last {
                        kept.pop_first()
                    } else {
                        kept.pop_last()
                    };
                    *mem -= out.map_or(0, |(_, v)| memlimit::classic_size(&v));
                }
                // Each value after the first counts 32 bytes more than a
                // `$group`'s does (measured 8.2.12, one to six kept).
                n_memory_refusal(
                    if *last { "$lastN" } else { "$firstN" },
                    memlimit::LAYOUT.first_last_n_by_place
                        + *mem
                        + 32 * kept.len().saturating_sub(1),
                )?;
            }
            BucketAcc::Merged { merged, set_at } => {
                match eval_or_missing(arg, &from.doc, vars)? {
                    None | Some(Bson::Null | Bson::Undefined) => {}
                    Some(Bson::Document(d)) => {
                        for (k, v) in d {
                            match set_at.get(&k) {
                                Some(&at) if from.at <= at => continue,
                                Some(_) => {}
                                None => {
                                    set_at.insert(k.clone(), from.at);
                                }
                            }
                            merged.insert(k, v);
                        }
                    }
                    // The code is this accumulator's own: a `$group`'s
                    // `$mergeObjects` answers 40400.
                    Some(other) => {
                        return Err(Fallback::mongo(
                            8745900,
                            format!(
                                "$mergeObjects requires object inputs, but input {} is of type {}",
                                crate::query::bson_value_repr(&other),
                                crate::query::bson_type_name(&other)
                            ),
                        ))
                    }
                }
            }
        }
        Ok(())
    }

    /// The accumulator [`finalize`] reads the answer from.
    fn into_acc(self) -> Acc {
        match self {
            BucketAcc::Sorted(acc) => acc,
            BucketAcc::Elements { mut acc, at } => {
                if let Acc::Push(list) | Acc::ConcatArrays(list) = &mut acc {
                    let mut placed: Vec<(usize, Bson)> = at
                        .into_iter()
                        .zip(std::mem::take(&mut list.items))
                        .collect();
                    // Stable: one document's elements keep their own order.
                    placed.sort_by_key(|(at, _)| *at);
                    list.items = placed.into_iter().map(|(_, v)| v).collect();
                }
                acc
            }
            BucketAcc::End { last, best } => {
                let v = best.map(|(_, v)| v);
                if last {
                    Acc::Last(v)
                } else {
                    Acc::First(v)
                }
            }
            BucketAcc::Ends { last, n, kept, .. } => Acc::NElem {
                kind: if last {
                    NElemKind::Last
                } else {
                    NElemKind::First
                },
                n: Some(n),
                vals: kept.into_values().collect(),
                mem: 0,
            },
            BucketAcc::Merged { merged, .. } => Acc::MergeObjects(merged),
        }
    }
}

/// Canonical type name for a `$bucket` boundary — the numeric BSON types collapse
/// to one bracket (mongod requires all boundaries the same type).
fn bucket_ctype(v: &Bson) -> &'static str {
    match v {
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_) => "number",
        other => crate::query::bson_type_name(other),
    }
}

/// `$bucket`, as mongod 8.2.11 parses and runs it (measured 2026-10-22,
/// RM-253). mongod rewrites it into a `$group` keyed by a `$switch` over the
/// boundaries, then a `$sort` on `_id`:
///
/// - the spec is checked as it is parsed, every error bare: `groupBy` a path
///   or an expression (40202); `boundaries` an array (40200) of CONSTANT
///   values (40191, a constant expression evaluated), at least two (40192),
///   of one type, the numeric types counting as one (40193), strictly
///   ascending in BSON order (40194, NaN lowest); `output` an object (40196);
///   and a `default` of the boundaries' type below the first or at or above
///   the last (40199) -- a default of another type is not checked, and an
///   explicit null is a default;
/// - each document lands in the bucket `boundaries[i] <= v < boundaries[i+1]`
///   by BSON comparison, any numeric types and Decimal128 included, or in
///   `default`; with no default an unplaced document is 7158303 in the
///   slot-based engine and 40066 in the classic one;
/// - the buckets come out sorted by `_id`, so a string `default` comes before
///   date buckets and a numeric one below the boundaries first.
pub fn bucket_stage(spec: &Bson, docs: &[Document], vars: &Vars) -> R<Vec<Document>> {
    let BucketParts {
        group_by,
        boundaries,
        default,
        output,
    } = BucketParts::parse(spec, vars)?;
    let (nb, output_spec) = (boundaries.len(), &output);
    // One bucket per lower boundary, then the default.
    let mut keys: Vec<Bson> = boundaries[..nb - 1].to_vec();
    if let Some(dv) = &default {
        keys.push(dv.clone());
    }
    let mut placed: Vec<Vec<&Document>> = vec![Vec::new(); keys.len()];
    for d in docs {
        let v = eval(&group_by, d, vars)?;
        let bucket = (0..nb - 1).find(|&i| {
            crate::order::cmp(&boundaries[i], &v) != Ordering::Greater
                && crate::order::cmp(&v, &boundaries[i + 1]) == Ordering::Less
        });
        match (bucket, default.is_some()) {
            (Some(i), _) => placed[i].push(d),
            (None, true) => placed[nb - 1].push(d),
            (None, false) => {
                return Err(Fallback::mongo(
                    crate::expressions::no_branch_code(),
                    "$switch could not find a matching branch for an input, and no default \
                     was specified.",
                )
                .with_folded(false))
            }
        }
    }

    // mongod emits a bucket only when something landed in it, sorted by `_id`.
    let mut filled: Vec<(Bson, Vec<&Document>)> = keys
        .into_iter()
        .zip(placed)
        .filter(|(_, bucket_docs)| !bucket_docs.is_empty())
        .collect();
    filled.sort_by(|a, b| crate::order::cmp(&a.0, &b.0));
    let mut out = Vec::with_capacity(filled.len());
    for (key, bucket_docs) in filled {
        out.push(accumulate_into(key, output_spec, &bucket_docs, vars)?);
    }
    Ok(out)
}

/// A `$bucket`'s arguments, its boundaries the values they come to.
struct BucketParts {
    group_by: Bson,
    boundaries: Vec<Bson>,
    default: Option<Bson>,
    output: Document,
}

impl BucketParts {
    fn parse(spec: &Bson, vars: &Vars) -> R<BucketParts> {
        let Bson::Document(s) = spec else {
            return Err(Fallback::Defer);
        };
        let parse_error = |code: i32, msg: String| Err(Fallback::mongo(code, msg).bare());
        let render = crate::aggregate::render_value_compact;
        let group_by = match s.get("groupBy") {
            Some(v @ Bson::String(p)) if p.starts_with('$') => v.clone(),
            Some(v @ Bson::Document(_)) => v.clone(),
            Some(other) => {
                return parse_error(
                    40202,
                    format!(
                        "The $bucket 'groupBy' field must be defined as a $-prefixed path or an \
                     expression, but found: {}.",
                        render(other)
                    ),
                )
            }
            None => return Err(Fallback::Defer), // 40198, raised by the command layer
        };
        let raw_boundaries = match s.get("boundaries") {
            Some(Bson::Array(a)) => a,
            Some(other) => {
                return parse_error(
                    40200,
                    format!(
                        "The $bucket 'boundaries' field must be an array, but found type: {}.",
                        crate::query::bson_type_name(other)
                    ),
                )
            }
            None => return Err(Fallback::Defer), // 40198
        };
        let mut boundaries = Vec::with_capacity(raw_boundaries.len());
        for b in raw_boundaries {
            if !crate::aggregate::is_constant_expression(b, &[]) {
                return parse_error(
                    40191,
                    format!(
                        "The $bucket 'boundaries' field must be an array of constant values, but \
                     found value: {}.",
                        render(b)
                    ),
                );
            }
            boundaries.push(eval(b, &Document::new(), vars)?);
        }
        let default_output = bson::doc! {"count": {"$sum": 1i32}};
        let output_spec: &Document = match s.get("output") {
            Some(Bson::Document(d)) if !d.is_empty() => d,
            None | Some(Bson::Document(_)) => &default_output,
            Some(other) => {
                return parse_error(
                    40196,
                    format!(
                        "The $bucket 'output' field must be an object, but found type: {}.",
                        crate::query::bson_type_name(other)
                    ),
                )
            }
        };
        if boundaries.len() < 2 {
            return parse_error(
                40192,
                format!(
                    "The $bucket 'boundaries' field must have at least 2 values, but found {} \
                 value(s).",
                    boundaries.len()
                ),
            );
        }
        for w in boundaries.windows(2) {
            if bucket_ctype(&w[0]) != bucket_ctype(&w[1]) {
                return parse_error(
                    40193,
                    format!(
                        "All values in the the 'boundaries' option to $bucket must have the same \
                     type. Found conflicting types {} and {}.",
                        crate::query::bson_type_name(&w[0]),
                        crate::query::bson_type_name(&w[1])
                    ),
                );
            }
        }
        for (i, w) in boundaries.windows(2).enumerate() {
            if crate::order::cmp(&w[0], &w[1]) != Ordering::Less {
                return parse_error(
                    40194,
                    format!(
                    "The 'boundaries' option to $bucket must be sorted, but elements {} and {} \
                     are not in ascending order ({} is not less than {}).",
                    i,
                    i + 1,
                    render(&w[0]),
                    render(&w[1])
                ),
                );
            }
        }
        let nb = boundaries.len();
        let default = s.get("default").cloned();
        if let Some(dv) = &default {
            if bucket_ctype(dv) == bucket_ctype(&boundaries[0])
                && crate::order::cmp(dv, &boundaries[0]) != Ordering::Less
                && crate::order::cmp(dv, &boundaries[nb - 1]) == Ordering::Less
            {
                return parse_error(
                    40199,
                    "The $bucket 'default' field must be less than the lowest boundary or greater \
                 than or equal to the highest boundary."
                        .to_string(),
                );
            }
        }

        // mongod rewrites `$bucket` into a `$group`, whose parse checks the
        // output accumulators -- before any document is read.
        expression_object_check(&group_by)?;
        for (field, spec) in output_spec {
            parse_accumulator(field, spec)?;
        }
        let output = output_spec.clone();
        Ok(BucketParts {
            group_by,
            boundaries,
            default,
            output,
        })
    }
}

/// The `$group` and the `$sort` mongod makes of a `$bucket`.
pub fn bucket_stages(spec: &Bson, vars: &Vars) -> R<[Bson; 2]> {
    let parts = BucketParts::parse(spec, vars)?;
    let literal = |v: &Bson| Bson::Document(bson::doc! {"$literal": v.clone()});
    let by = &parts.group_by;
    let branches: Vec<Bson> = (parts.boundaries.windows(2))
        .map(|w| {
            let inside = bson::doc! {"$and": [
                {"$gte": [by.clone(), literal(&w[0])]},
                {"$lt": [by.clone(), literal(&w[1])]},
            ]};
            Bson::Document(bson::doc! {"case": inside, "then": literal(&w[0])})
        })
        .collect();
    let mut switch = bson::doc! {"branches": branches};
    if let Some(default) = &parts.default {
        switch.insert("default", literal(default));
    }
    let mut group = bson::doc! {"_id": {"$switch": switch}};
    group.extend(parts.output);
    Ok([
        Bson::Document(bson::doc! {"$group": group}),
        Bson::Document(bson::doc! {"$sort": {"_id": 1}}),
    ])
}

// mongod's preferred-number rounding series for $bucketAuto `granularity`,
// stored exactly as mongod stores them (integer-valued doubles) so that
// `series_element * multiplier` reproduces mongod's f64 boundaries bit-for-bit.
// Mirrors `secantus.aggregate._BUCKET_AUTO_SERIES`; verified hex-exact against
// mongod 7.0.12. See `granularity_rounder_preferred_numbers.cpp`.
fn series_for(name: &str) -> Option<&'static [f64]> {
    Some(match name {
        "R5" => &[10.0, 16.0, 25.0, 40.0, 63.0],
        "R10" => &[
            100.0, 125.0, 160.0, 200.0, 250.0, 315.0, 400.0, 500.0, 630.0, 800.0,
        ],
        "R20" => &[
            100.0, 112.0, 125.0, 140.0, 160.0, 180.0, 200.0, 224.0, 250.0, 280.0, 315.0, 355.0,
            400.0, 450.0, 500.0, 560.0, 630.0, 710.0, 800.0, 900.0,
        ],
        "R40" => &[
            100.0, 106.0, 112.0, 118.0, 125.0, 132.0, 140.0, 150.0, 160.0, 170.0, 180.0, 190.0,
            200.0, 212.0, 224.0, 236.0, 250.0, 265.0, 280.0, 300.0, 315.0, 355.0, 375.0, 400.0,
            425.0, 450.0, 475.0, 500.0, 530.0, 560.0, 600.0, 630.0, 670.0, 710.0, 750.0, 800.0,
            850.0, 900.0, 950.0,
        ],
        "R80" => &[
            103.0, 109.0, 115.0, 122.0, 128.0, 136.0, 145.0, 155.0, 165.0, 175.0, 185.0, 195.0,
            206.0, 218.0, 230.0, 243.0, 258.0, 272.0, 290.0, 307.0, 325.0, 345.0, 365.0, 387.0,
            412.0, 437.0, 462.0, 487.0, 515.0, 545.0, 575.0, 615.0, 650.0, 690.0, 730.0, 775.0,
            825.0, 875.0, 925.0, 975.0,
        ],
        "1-2-5" => &[10.0, 20.0, 50.0],
        "E6" => &[10.0, 15.0, 22.0, 33.0, 47.0, 68.0],
        "E12" => &[
            10.0, 12.0, 15.0, 18.0, 22.0, 27.0, 33.0, 39.0, 47.0, 56.0, 68.0, 82.0,
        ],
        "E24" => &[
            10.0, 11.0, 12.0, 13.0, 15.0, 16.0, 18.0, 20.0, 22.0, 24.0, 27.0, 30.0, 33.0, 36.0,
            39.0, 43.0, 47.0, 51.0, 56.0, 62.0, 68.0, 75.0, 82.0, 91.0,
        ],
        "E48" => &[
            100.0, 105.0, 110.0, 115.0, 121.0, 127.0, 133.0, 140.0, 147.0, 154.0, 162.0, 169.0,
            178.0, 187.0, 196.0, 205.0, 215.0, 226.0, 237.0, 249.0, 261.0, 274.0, 287.0, 301.0,
            316.0, 332.0, 348.0, 365.0, 383.0, 402.0, 422.0, 442.0, 464.0, 487.0, 511.0, 536.0,
            562.0, 590.0, 619.0, 649.0, 681.0, 715.0, 750.0, 787.0, 825.0, 866.0, 909.0, 953.0,
        ],
        "E96" => &[
            100.0, 102.0, 105.0, 107.0, 110.0, 113.0, 115.0, 118.0, 121.0, 124.0, 127.0, 130.0,
            133.0, 137.0, 140.0, 143.0, 147.0, 150.0, 154.0, 158.0, 162.0, 165.0, 169.0, 174.0,
            178.0, 182.0, 187.0, 191.0, 196.0, 200.0, 205.0, 210.0, 215.0, 221.0, 226.0, 232.0,
            237.0, 243.0, 249.0, 255.0, 261.0, 267.0, 274.0, 280.0, 287.0, 294.0, 301.0, 309.0,
            316.0, 324.0, 332.0, 340.0, 348.0, 357.0, 365.0, 374.0, 383.0, 392.0, 402.0, 412.0,
            422.0, 432.0, 442.0, 453.0, 464.0, 475.0, 487.0, 499.0, 511.0, 523.0, 536.0, 549.0,
            562.0, 576.0, 590.0, 604.0, 619.0, 634.0, 649.0, 665.0, 681.0, 698.0, 715.0, 732.0,
            750.0, 768.0, 787.0, 806.0, 825.0, 845.0, 866.0, 887.0, 909.0, 931.0, 953.0, 976.0,
        ],
        "E192" => &[
            100.0, 101.0, 102.0, 104.0, 105.0, 106.0, 107.0, 109.0, 110.0, 111.0, 113.0, 114.0,
            115.0, 117.0, 118.0, 120.0, 121.0, 123.0, 124.0, 126.0, 127.0, 129.0, 130.0, 132.0,
            133.0, 135.0, 137.0, 138.0, 140.0, 142.0, 143.0, 145.0, 147.0, 149.0, 150.0, 152.0,
            154.0, 156.0, 158.0, 160.0, 162.0, 164.0, 165.0, 167.0, 169.0, 172.0, 174.0, 176.0,
            178.0, 180.0, 182.0, 184.0, 187.0, 189.0, 191.0, 193.0, 196.0, 198.0, 200.0, 203.0,
            205.0, 208.0, 210.0, 213.0, 215.0, 218.0, 221.0, 223.0, 226.0, 229.0, 232.0, 234.0,
            237.0, 240.0, 243.0, 246.0, 249.0, 252.0, 255.0, 258.0, 261.0, 264.0, 267.0, 271.0,
            274.0, 277.0, 280.0, 284.0, 287.0, 291.0, 294.0, 298.0, 301.0, 305.0, 309.0, 312.0,
            316.0, 320.0, 324.0, 328.0, 332.0, 336.0, 340.0, 344.0, 348.0, 352.0, 357.0, 361.0,
            365.0, 370.0, 374.0, 379.0, 383.0, 388.0, 392.0, 397.0, 402.0, 407.0, 412.0, 417.0,
            422.0, 427.0, 432.0, 437.0, 442.0, 448.0, 453.0, 459.0, 464.0, 470.0, 475.0, 481.0,
            487.0, 493.0, 499.0, 505.0, 511.0, 517.0, 523.0, 530.0, 536.0, 542.0, 549.0, 556.0,
            562.0, 569.0, 576.0, 583.0, 590.0, 597.0, 604.0, 612.0, 619.0, 626.0, 634.0, 642.0,
            649.0, 657.0, 665.0, 673.0, 681.0, 690.0, 698.0, 706.0, 715.0, 723.0, 732.0, 741.0,
            750.0, 759.0, 768.0, 777.0, 787.0, 796.0, 806.0, 816.0, 825.0, 835.0, 845.0, 856.0,
            866.0, 876.0, 887.0, 898.0, 909.0, 920.0, 931.0, 942.0, 953.0, 965.0, 976.0, 988.0,
        ],
        _ => return None,
    })
}

fn is_valid_granularity(name: &str) -> bool {
    name == "POWERSOF2" || series_for(name).is_some()
}

/// mongod `GranularityRounderPreferredNumbers::roundUp` (double path).
fn round_up_series(number: f64, series: &[f64]) -> f64 {
    if number == 0.0 || number == f64::INFINITY {
        return number;
    }
    let mut multiplier = 1.0;
    while number >= series[series.len() - 1] * multiplier {
        multiplier *= 10.0;
    }
    while number < series[0] * multiplier {
        let previous_min = series[0] * multiplier;
        multiplier /= 10.0;
        if number >= series[series.len() - 1] * multiplier {
            return previous_min;
        }
    }
    // smallest series element with number < series*multiplier (strict upper bound)
    for &s in series {
        if number < s * multiplier {
            return s * multiplier;
        }
    }
    series[series.len() - 1] * multiplier
}

/// mongod `GranularityRounderPreferredNumbers::roundDown` (double path).
fn round_down_series(number: f64, series: &[f64]) -> f64 {
    if number == 0.0 || number == f64::INFINITY {
        return number;
    }
    let mut multiplier = 1.0;
    while number <= series[0] * multiplier {
        multiplier /= 10.0;
    }
    if multiplier == 0.0 {
        return 0.0;
    }
    while number > series[series.len() - 1] * multiplier {
        let previous_max = series[series.len() - 1] * multiplier;
        multiplier *= 10.0;
        if number <= series[0] * multiplier {
            return previous_max;
        }
    }
    // largest series element with series*multiplier < number (strict)
    let mut prev = series[0] * multiplier;
    for &s in &series[1..] {
        let scaled = s * multiplier;
        if scaled >= number {
            return prev;
        }
        prev = scaled;
    }
    prev
}

/// mongod `GranularityRounderPowersOfTwo` (double path).
fn round_up_pow2(v: f64) -> f64 {
    if v == 0.0 || v == f64::INFINITY {
        return v;
    }
    2.0_f64.powf(v.log2().floor() + 1.0)
}

fn round_down_pow2(v: f64) -> f64 {
    if v == 0.0 || v == f64::INFINITY {
        return v;
    }
    2.0_f64.powf(v.log2().ceil() - 1.0)
}

/// mongod's refusal of a groupBy value (`None` = missing) that a `$bucketAuto`
/// `granularity` cannot place: 40258 for a non-number, 40259 for a NaN and
/// 40260 for a negative number, in mongod's words (measured 8.2.11,
/// 2026-10-16; `-0.0` is accepted). `None` when the value is fine.
pub fn granularity_value_error(v: Option<&Bson>) -> Option<Fallback> {
    const PREFIX: &str = "$bucketAuto can specify a 'granularity' with";
    let (nan, negative) = match v {
        Some(Bson::Int32(n)) => (false, *n < 0),
        Some(Bson::Int64(n)) => (false, *n < 0),
        Some(Bson::Double(d)) => (d.is_nan(), *d < 0.0),
        Some(d @ Bson::Decimal128(_)) => match decimal::from_bson(d) {
            Some(decimal::Dec::Nan) => (true, false),
            None => (false, false),
            Some(decimal::Dec::Inf(sign)) => (false, sign < 0),
            Some(x @ decimal::Dec::Fin { sign, .. }) => (false, sign < 0 && !x.is_zero()),
        },
        other => {
            let name = other.map(crate::query::bson_type_name).unwrap_or("missing");
            return Some(Fallback::mongo(
                40258,
                format!("{PREFIX} numeric boundaries only, but found a value with type: {name}"),
            ));
        }
    };
    if nan {
        return Some(Fallback::mongo(
            40259,
            format!("{PREFIX} numeric boundaries only, but found a NaN"),
        ));
    }
    if negative {
        return Some(Fallback::mongo(
            40260,
            format!("{PREFIX} non-negative numbers only, but found a negative number"),
        ));
    }
    None
}

/// Coerce a groupBy value to the double mongod's rounder works on, or
/// `Err(Fallback::Defer)` for a value [`granularity_value_error`] has already
/// refused (it runs before any rounding, so this is not reached with one).
fn granularity_coerce(v: &Bson) -> R<f64> {
    let f = match v {
        Bson::Int32(n) => *n as f64,
        Bson::Int64(n) => *n as f64,
        Bson::Double(d) => *d,
        // A decimal is rounded in decimal (see `granularity_round`); the f64 is
        // only its sign / NaN check here.
        Bson::Decimal128(d) => d.to_string().parse::<f64>().unwrap_or(f64::NAN),
        _ => return Err(Fallback::Defer),
    };
    if f.is_nan() || f < 0.0 {
        return Err(Fallback::Defer);
    }
    Ok(f)
}

/// One granularity rounding of a groupBy value, in its own type: a decimal is
/// rounded in decimal and answers a decimal (mongod's
/// `GranularityRounder*::round{Up,Down}` branch on `numberDecimal`); every
/// other number goes through the double path and answers a double. Measured
/// 8.2.11 (2026-09-30): `[2, NumberDecimal("20")]` bucket to
/// `(1.6, 2.5)` and `(2.5, NumberDecimal("25.0000000000000"))`. A decimal used
/// to refuse the whole stage.
fn granularity_round(v: &Bson, granularity: &str, series: &[f64], up: bool) -> R<Bson> {
    if let Bson::Decimal128(_) = v {
        let d = decimal::from_bson(v).ok_or(Fallback::Defer)?;
        if d.is_zero() || matches!(d, decimal::Dec::Inf(_)) {
            return Ok(v.clone());
        }
        let r = if granularity == "POWERSOF2" {
            decimal::granularity_round_pow2(&d, up)
        } else {
            decimal::granularity_round_series(&d, series, up)
        };
        return r.as_ref().and_then(decimal::to_bson).ok_or(Fallback::Defer);
    }
    if granularity == "POWERSOF2" {
        if let Some(n) = match v {
            Bson::Int32(n) => Some(i64::from(*n)),
            Bson::Int64(n) => Some(*n),
            _ => None,
        } {
            // mongod returns a zero unchanged, in its own type.
            return Ok(if n == 0 {
                v.clone()
            } else {
                pow2_round_integer(n, up)
            });
        }
    }
    let x = granularity_coerce(v)?;
    // Rounding a zero DOWN gives it back unchanged, in its own type, for
    // every series: `{x: 0}` under R5 is a bucket `min: 0`, not `0.0`
    // (measured 8.2.11, 2026-10-16). Rounding it up still answers the
    // series' first value (`max: 0.63`).
    if x == 0.0 && !up {
        return Ok(v.clone());
    }
    if granularity == "POWERSOF2" && x != 0.0 && x.is_finite() {
        // The double branch also ends in `$pow(2, <int exponent>)`, so a
        // non-negative exponent answers an INT (`1024.0` rounds up to `2048`,
        // not `2048.0`) and only a negative one a double.
        let e = if up {
            x.log2().floor() + 1.0
        } else {
            x.log2().ceil() - 1.0
        };
        return Ok(pow2_of_exponent(e as i64));
    }
    Ok(Bson::Double(match (granularity == "POWERSOF2", up) {
        (true, true) => round_up_pow2(x),
        (true, false) => round_down_pow2(x),
        (false, true) => round_up_series(x, series),
        (false, false) => round_down_series(x, series),
    }))
}

/// mongod's INTEGER branch of `GranularityRounderPowersOfTwo`: the exponent
/// by bit counting, then `$pow(2, exponent)` -- an int, widening to a long only
/// when it must. The double path answered `512.0` where mongod answers `512`
/// (measured 8.2.11, 2026-09-30).
fn pow2_round_integer(n: i64, up: bool) -> Bson {
    let lz = n.leading_zeros() as i64;
    let tz = n.trailing_zeros() as i64;
    let exp = if up {
        63 - lz + 1
    } else if lz + tz == 63 {
        // Already a power of two: round down to the one below it.
        63 - lz - 1
    } else {
        63 - lz
    };
    pow2_of_exponent(exp)
}

/// `$pow(2, exp)` for an integer exponent: int, widening to long, and a double
/// only for a negative (or too large) exponent.
fn pow2_of_exponent(exp: i64) -> Bson {
    match exp {
        0..=30 => Bson::Int32(1 << exp),
        31..=62 => Bson::Int64(1i64 << exp),
        _ => Bson::Double(2f64.powi(exp as i32)),
    }
}

/// Whether a rounded boundary is numerically zero.
fn is_numeric_zero(v: &Bson) -> bool {
    match v {
        Bson::Double(d) => *d == 0.0,
        // POWERSOF2 rounds an integer zero to itself, an int: it is a zero
        // boundary too (`[0, 1]` buckets to `max: 0.5`, measured 8.2.11).
        Bson::Int32(n) => *n == 0,
        Bson::Int64(n) => *n == 0,
        Bson::Decimal128(_) => decimal::from_bson(v).is_some_and(|d| d.is_zero()),
        _ => false,
    }
}

/// A `$bucketAuto`'s arguments.
pub struct BucketAuto<'a> {
    group_by: &'a Bson,
    buckets: usize,
    output: std::borrow::Cow<'a, Document>,
    granularity: Option<&'a str>,
    /// What the stage reads of each document; `None`: all of it.
    fields: Option<std::collections::BTreeSet<String>>,
}

/// The buckets as they are made.
#[derive(Default)]
pub struct Buckets {
    begun: bool,
    /// The first document of the next bucket.
    ahead: Option<BucketDoc<'static>>,
    made: usize,
    previous_max: Option<Bson>,
}

impl<'a> BucketAuto<'a> {
    pub fn parse(spec: &'a Bson) -> R<BucketAuto<'a>> {
        // `DocumentSourceBucketAuto::createFromBson`: the arguments are checked
        // in the order they are written, every error bare (measured 8.2.11,
        // 2026-10-22).
        let Bson::Document(s) = spec else {
            return Err(parse_error(
                40240,
                format!(
                    "The argument to $bucketAuto must be an object, but found type: {}",
                    crate::query::bson_type_name(spec)
                ),
            ));
        };
        let mut group_by = None;
        let mut n_buckets: Option<i64> = None;
        let mut output = None;
        let mut granularity: Option<&str> = None;
        for (name, value) in s {
            match name.as_str() {
                "groupBy" => {
                    let ok = match value {
                        Bson::Document(d) => d.keys().next().is_some_and(|k| k.starts_with('$')),
                        Bson::String(p) => p.len() > 1 && p.starts_with('$'),
                        _ => false,
                    };
                    if !ok {
                        return Err(parse_error(
                            40239,
                            format!(
                                "The $bucketAuto 'groupBy' field must be defined as a $-prefixed \
                             path or an expression object, but found: {}",
                                crate::aggregate::render_value_compact(value)
                            ),
                        ));
                    }
                    expression_object_check(value)?;
                    group_by = Some(value);
                }
                "buckets" => {
                    let Some(f) = number_value(value) else {
                        return Err(parse_error(
                            40241,
                            format!(
                            "The $bucketAuto 'buckets' field must be a numeric value, but found \
                             type: {}",
                            crate::query::bson_type_name(value)
                        ),
                        ));
                    };
                    if f.fract() != 0.0 || f < f64::from(i32::MIN) || f > f64::from(i32::MAX) {
                        return Err(parse_error(
                            40242,
                            format!(
                            "The $bucketAuto 'buckets' field must be representable as a 32-bit \
                             integer, but found {}",
                            crate::format_double_g(f)
                        ),
                        ));
                    }
                    n_buckets = Some(f as i64);
                }
                "output" => {
                    let Bson::Document(d) = value else {
                        return Err(parse_error(
                            40244,
                            format!(
                            "The $bucketAuto 'output' field must be an object, but found type: {}",
                            crate::query::bson_type_name(value)
                        ),
                        ));
                    };
                    for (field, acc) in d {
                        parse_accumulator(field, acc)?;
                    }
                    output = Some(d);
                }
                "granularity" => {
                    let Bson::String(g) = value else {
                        return Err(parse_error(
                            40261,
                            format!(
                                "The $bucketAuto 'granularity' field must be a string, but found \
                             type: {}",
                                crate::query::bson_type_name(value)
                            ),
                        ));
                    };
                    if !is_valid_granularity(g) {
                        return Err(parse_error(
                            40257,
                            format!("Unknown rounding granularity '{g}'"),
                        ));
                    }
                    granularity = Some(g.as_str());
                }
                other => {
                    return Err(parse_error(
                        40245,
                        format!("Unrecognized option to $bucketAuto: {other}"),
                    ))
                }
            }
        }
        let (Some(group_by), Some(n_buckets)) = (group_by, n_buckets) else {
            return Err(parse_error(
                40246,
                "$bucketAuto requires 'groupBy' and 'buckets' to be specified",
            ));
        };
        if n_buckets <= 0 {
            return Err(parse_error(
                40243,
                format!(
                "The $bucketAuto 'buckets' field must be greater than 0, but found: {n_buckets}"
            ),
            ));
        }
        let output = match output {
            Some(d) if !d.is_empty() => std::borrow::Cow::Borrowed(d),
            _ => std::borrow::Cow::Owned(bson::doc! {"count": {"$sum": 1i32}}),
        };
        let mut fields = std::collections::BTreeSet::new();
        let bounded = collect_fields(group_by, &mut fields)
            && output.values().all(|acc| collect_fields(acc, &mut fields));
        Ok(BucketAuto {
            group_by,
            buckets: n_buckets as usize,
            output,
            granularity,
            fields: bounded.then_some(fields),
        })
    }

    /// The value `doc` is sorted by.
    fn value(&self, doc: &Document, vars: &Vars) -> R<Bson> {
        let value = if self.granularity.is_some() {
            // mongod checks each value as it reads it, so the first bad one
            // in INPUT order is the one reported (measured 8.2.11: `["s", -1]`
            // answers 40258 and `[-1, "s"]` 40260).
            let v = eval_or_missing(self.group_by, doc, vars)?;
            if let Some(e) = granularity_value_error(v.as_ref()) {
                return Err(e);
            }
            v.unwrap_or(Bson::Null)
        } else {
            eval(self.group_by, doc, vars)?
        };
        match crate::order::is_sortable(&value) {
            true => Ok(value),
            false => Err(Fallback::Defer),
        }
    }

    /// mongod sorts the group keys with its external sorter, held to
    /// `internalDocumentSourceBucketAutoMaxMemoryBytes` (RM-315): spilled, or
    /// refused with 292. What it keeps of each document is what the stage
    /// reads. Documents whose keys tie stay where that sorter leaves them: the
    /// C++ library's `std::sort`, or the merge of its spilled runs (RM-10039).
    fn sizing(&self) -> crate::sorter::Sizing<'_> {
        crate::sorter::Sizing {
            made: Some(&crate::sorter::NOTHING_MADE),
            beside: None,
            sizes: None,
            source: crate::sorter::SortSource::BucketAuto,
            fields: self.fields.as_ref(),
            budget: memlimit::budgets().bucket_auto,
            added: None,
        }
    }

    /// The next bucket of `n` documents, which `read` gives in key order; `None`
    /// once there are no more.
    ///
    /// mongod's `approxBucketSize`: the document count over the bucket count,
    /// ROUNDED (half away from zero) once, at least 1. Each bucket takes that
    /// many and the last takes the rest: 10 values in 3 buckets are 3/3/4,
    /// 8 are 3/3/2 (measured 8.2.11, 2026-10-22). A ceiling recomputed per
    /// bucket gave 4/3/3 for the first. With a granularity rounder it is
    /// `DocumentSourceBucketAuto::populateNextBucket` (hex-exact vs mongod
    /// 7.0.12).
    fn next<'d>(
        &self,
        made: &mut usize,
        previous_max: &mut Option<Bson>,
        ahead: &mut Option<BucketDoc<'d>>,
        n: usize,
        read: &mut dyn FnMut() -> R<Option<BucketDoc<'d>>>,
        vars: &Vars,
    ) -> R<Option<Document>> {
        let Some(first) = ahead.take() else {
            return Ok(None);
        };
        let size = ((n as f64 / self.buckets as f64).round() as usize).max(1);
        *made += 1;
        let last = *made == self.buckets;
        let same = |a: &Bson, b: &Bson| crate::order::cmp(a, b) == Ordering::Equal;
        let rounder = match self.granularity {
            None => None,
            Some("POWERSOF2") => Some(("POWERSOF2", &[][..])),
            Some(name) => Some((name, series_for(name).ok_or(Fallback::Defer)?)),
        };
        let round = |v: &Bson, up: bool| match rounder {
            Some((name, series)) => granularity_round(v, name, series, up),
            None => Ok(v.clone()),
        };
        let min = match previous_max.take() {
            Some(max) => max,
            None => round(&first.value, false)?,
        };
        let mut outputs: Vec<(&str, &Bson, BucketAcc)> = Vec::with_capacity(self.output.len());
        for (field, spec) in self.output.iter() {
            let c = parse_accumulator(field, spec)?;
            outputs.push((c.field, c.arg, BucketAcc::new(c.op)?));
        }
        let mut take = |doc: &BucketDoc| {
            outputs
                .iter_mut()
                .try_for_each(|(_, arg, acc)| acc.apply(arg, doc, vars))
        };
        let mut max = first.value.clone();
        take(&first)?;
        *ahead = read()?;
        let mut taken = 1;
        while let Some(doc) = ahead.take_if(|_| taken < size || last) {
            take(&doc)?;
            max = doc.value;
            taken += 1;
            *ahead = read()?;
        }
        // Documents sharing a value NEVER straddle a bucket boundary, and the
        // comparison is the sort's own: `1.5` and `Decimal128("1.5")` are one
        // value to mongod, where Rust's `==` on the `Bson` would call them
        // different. With a granularity the bucket also absorbs the values
        // that now fall below its rounded boundary, which stays where it is:
        // `[0, 0, 0, 3]` in 2 buckets is 3 / 1 even though a zero rounds up
        // to zero (measured 8.2.11, 2026-10-16).
        let boundary = rounder.map(|_| round(&max, true)).transpose()?;
        while let Some(doc) = ahead.take_if(|doc| {
            same(&max, &doc.value)
                || boundary
                    .as_ref()
                    .is_some_and(|b| crate::order::cmp(b, &doc.value) == Ordering::Greater)
        }) {
            take(&doc)?;
            if boundary.is_none() {
                max = doc.value;
            }
            *ahead = read()?;
        }
        // Upper bound: the first value of the NEXT bucket, taken once equal
        // values are together.
        let upper = match (boundary, &*ahead) {
            (Some(b), Some(next)) if is_numeric_zero(&b) => round(&next.value, false)?,
            (Some(b), _) => b,
            (None, Some(next)) => next.value.clone(),
            (None, None) => max,
        };
        if rounder.is_some() {
            *previous_max = Some(upper.clone());
        }
        let id = Bson::Document(bson::doc! { "min": min, "max": upper });
        let outputs = outputs
            .into_iter()
            .map(|(field, _, acc)| (field, acc.into_acc()))
            .collect();
        finalize(id, outputs).map(Some)
    }

    /// The next bucket of what `sorted` ([`Bucketing::finish`]) holds.
    pub fn next_bucket(
        &self,
        (sorted, n): &mut (crate::sorter::Sorted, usize),
        so_far: &mut Buckets,
        vars: &Vars,
    ) -> R<Option<Document>> {
        let mut read = || -> R<Option<BucketDoc<'static>>> {
            Ok(sorted.next(&by_value)?.and_then(|(mut key, body, at)| {
                let crate::sorter::Body::Doc(doc) = body else {
                    return None;
                };
                Some(BucketDoc {
                    value: key.pop()?,
                    doc: std::borrow::Cow::Owned(doc),
                    at: at as usize,
                })
            }))
        };
        if !so_far.begun {
            so_far.begun = true;
            so_far.ahead = read()?;
        }
        self.next(
            &mut so_far.made,
            &mut so_far.previous_max,
            &mut so_far.ahead,
            *n,
            &mut read,
            vars,
        )
    }
}

fn by_value(a: &[Bson], b: &[Bson]) -> Ordering {
    crate::order::cmp(&a[0], &b[0])
}

/// A [`BucketAuto`] taking its input a document at a time.
pub struct Bucketing<'a> {
    stage: &'a BucketAuto<'a>,
    sorter: crate::sorter::Sorter<'a>,
    n: usize,
}

impl<'a> Bucketing<'a> {
    pub fn new(stage: &'a BucketAuto<'a>) -> Bucketing<'a> {
        Bucketing {
            stage,
            sorter: crate::sorter::Sorter::packing(&by_value, stage.sizing(), None),
            n: 0,
        }
    }

    pub fn add(&mut self, doc: Document, vars: &Vars) -> R<()> {
        self.n += 1;
        let key = vec![self.stage.value(&doc, vars)?];
        self.sorter.add(key, crate::sorter::Body::Doc(doc), None)
    }

    /// The documents sorted, and how many there are.
    pub fn finish(self) -> R<(crate::sorter::Sorted, usize)> {
        Ok((self.sorter.finish()?, self.n))
    }
}

/// `$bucketAuto` — sort docs by the `groupBy` value, as mongod's external
/// sorter does, and split them into at most `buckets` chunks of roughly equal
/// count, then run the `output` accumulators (default `{count: {$sum: 1}}`) per
/// chunk ([`BucketAcc`]) with `_id: {min, max}`. Documents that share a boundary value ARE
/// coalesced into one bucket -- mongod never splits equal values -- and the
/// remainder goes to the EARLIER buckets.
pub fn bucket_auto_stage(spec: &Bson, docs: &[Document], vars: &Vars) -> R<Vec<Document>> {
    let stage = BucketAuto::parse(spec)?;
    let mut values = docs
        .iter()
        .map(|d| stage.value(d, vars))
        .collect::<R<Vec<Bson>>>()?;
    let items = values
        .iter()
        .zip(docs)
        .map(|(v, d)| (vec![v.clone()], d.clone()))
        .collect();
    let order = crate::sorter::blocking_sort_order(items, &by_value, &stage.sizing())?;
    let mut order = order.into_iter();
    let mut read = || {
        Ok(order.next().map(|at| BucketDoc {
            value: std::mem::replace(&mut values[at], Bson::Null),
            doc: std::borrow::Cow::Borrowed(&docs[at]),
            at,
        }))
    };
    let (mut made, mut max, mut ahead) = (0, None, read()?);
    let mut out = Vec::new();
    while let Some(bucket) =
        stage.next(&mut made, &mut max, &mut ahead, docs.len(), &mut read, vars)?
    {
        out.push(bucket);
    }
    Ok(out)
}

/// Validate a `$median` / `$percentile` spec, returning `(input, ps)` where
/// `ps` is `None` for `$median`.
///
/// Both call sites used to `Fallback::Defer` on every one of these -- and a
/// defer on the Rust server is `2 aggregation pipeline uses a stage or operator
/// not supported`, which blames the operator for a bad argument. mongod's codes
/// are eight different numbers with no pattern between them, so this is a
/// transcription of a measurement (8.2.11, 2026-09-08), not a rule.
///
/// The ORDER is mongod's IDL parse: an unknown field, then a non-string
/// `method` (14), then a missing field in declaration order -- `input`, `p`
/// (for `$percentile`), `method` -- then `p`'s value, then `method`'s. Some
/// consequences that are not guessable: `{$median: {}}` names `input` and not
/// `method`, `{$percentile: {input, method: "exact", p: "x"}}` reports the
/// `p` shape rather than the bad method, and `method: 1` outranks a missing
/// `input`.
pub fn percentile_spec<'a>(
    arg: &'a Bson,
    op: &str,
) -> Result<(&'a Bson, Option<Vec<f64>>), Fallback> {
    let spec = match arg {
        Bson::Document(d) => d,
        Bson::Array(_) => {
            return Err(Fallback::mongo(
                40237,
                format!("The {op} accumulator is a unary operator"),
            ));
        }
        other => {
            let code = if op == "$median" { 7436100 } else { 7436200 };
            return Err(Fallback::mongo(
                code,
                format!(
                    "specification must be an object; found {op}: {}",
                    render(other)
                ),
            ));
        }
    };
    let known: &[&str] = if op == "$median" {
        &["input", "method"]
    } else {
        &["input", "p", "method"]
    };
    for key in spec.keys() {
        if !known.contains(&key.as_str()) {
            return Err(Fallback::mongo(
                40415,
                format!("BSON field '{op}.{key}' is an unknown field."),
            ));
        }
    }
    let missing = |field: &str| {
        Fallback::mongo(
            40414,
            format!("BSON field '{op}.{field}' is missing but a required field"),
        )
    };
    // `method` is typed by mongod's IDL parse, before any field is found
    // missing: a non-string is 14 whatever else is wrong; null counts as
    // missing (measured 8.2.11, 2026-10-22).
    let method = spec.get("method").filter(|m| !matches!(m, Bson::Null));
    if let Some(m) = method.filter(|m| !matches!(m, Bson::String(_))) {
        return Err(Fallback::mongo(
            14,
            format!(
                "BSON field '{op}.method' is the wrong type '{}', expected type 'string'",
                crate::query::bson_type_name(m)
            ),
        ));
    }
    let input = spec.get("input").ok_or_else(|| missing("input"))?;
    let raw_p = if op == "$median" {
        None
    } else {
        Some(spec.get("p").ok_or_else(|| missing("p"))?)
    };
    let method = method.ok_or_else(|| missing("method"))?;
    // `p` is checked before `method`'s VALUE, so a bad `p` outranks
    // `method: "exact"`.
    let ps = match raw_p {
        None => None,
        Some(raw) => Some(percentile_ps(raw)?),
    };
    if !matches!(method, Bson::String(m) if m == "approximate") {
        return Err(Fallback::mongo(
            2,
            "Currently only 'approximate' can be used as a percentile 'method'.",
        ));
    }
    Ok((input, ps))
}

/// `$percentile`'s `p`, as mongod 8.2.11 reads it (2026-10-22). It must be a
/// CONSTANT expression -- a field path anywhere in it is 7750300 -- and is
/// evaluated, so `{$literal: [0.25]}`, `{$concatArrays: [[0.5]]}` and
/// `[{$divide: [1, 4]}]` all count. The value must be a non-empty array
/// (7750301) of numbers (7750302) in [0, 1] (7750303); a Decimal128 counts as
/// its double, and NaN is accepted. With NaN, mongod 8.2.12 on Linux x86-64
/// SEGFAULTS (`ceil(NaN * n)` cast to an index reads out of bounds;
/// 2026-10-22, CI), while arm64's cast gives 0 and answers the lowest value.
/// This server answers the lowest value: there is no answer to match in a
/// crash.
fn percentile_ps(raw: &Bson) -> Result<Vec<f64>, Fallback> {
    const ARRAY_OF_NUMBERS: &str =
        "The $percentile 'p' field must be an array of numbers from [0.0, 1.0], but found: ";
    if !crate::aggregate::is_constant_expression(raw, &[]) {
        return Err(Fallback::mongo(
            7750300,
            format!(
                "The $percentile 'p' field must be an array of constant values, but found \
                 value: {}.",
                crate::update::render_shell(raw)
            ),
        ));
    }
    let value = crate::expressions::evaluate(&Document::new(), raw, &Vars::new())?;
    let items = match &value {
        Bson::Array(items) if !items.is_empty() => items,
        other => {
            return Err(Fallback::mongo(
                7750301,
                format!("{ARRAY_OF_NUMBERS}{}", render(other)),
            ))
        }
    };
    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let element = || crate::aggregate::render_value_compact(item);
        let f = match item {
            Bson::Int32(n) => f64::from(*n),
            Bson::Int64(n) => *n as f64,
            Bson::Double(d) => *d,
            Bson::Decimal128(d) => d.to_string().parse::<f64>().unwrap_or(f64::NAN),
            _ => {
                return Err(Fallback::mongo(
                    7750302,
                    format!("{ARRAY_OF_NUMBERS}{}", element()),
                ))
            }
        };
        if !f.is_nan() && !(0.0..=1.0).contains(&f) {
            return Err(Fallback::mongo(
                7750303,
                format!("{ARRAY_OF_NUMBERS}{}", element()),
            ));
        }
        parsed.push(f);
    }
    Ok(parsed)
}

/// mongod's rendering of a value inside these messages: a string is quoted,
/// `null` is `null`, and an empty container prints as itself.
fn render(v: &Bson) -> String {
    match v {
        Bson::String(s) => format!("\"{s}\""),
        Bson::Null => "null".into(),
        Bson::Array(a) if a.is_empty() => "[]".into(),
        Bson::Document(d) if d.is_empty() => "{}".into(),
        Bson::Double(d) => crate::format_double_g(*d),
        Bson::Int32(n) => n.to_string(),
        Bson::Int64(n) => n.to_string(),
        other => format!("{other}"),
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn what_a_spill_gave_back_is_built_again() {
        let doc = |n: usize, len: usize| {
            let mut d = bson::doc! { "_id": 1 };
            for i in 0..n {
                d.insert(format!("f{i}"), "x".repeat(len));
            }
            super::restored_held(&bson::Bson::Document(d))
        };
        // Each less the 237 of the group's own document.
        let sizes = [
            doc(0, 0),
            doc(1, 10),
            doc(1, 1000),
            doc(3, 100),
            doc(6, 100),
        ];
        assert_eq!(sizes, [205, 237, 1261, 673, 1141]);
    }

    #[test]
    fn a_group_reading_the_root_names_the_fields_read_beside_it() {
        let stages = [
            Bson::Document(doc! { crate::sbe::ENGINE_STAGE: false }),
            Bson::Document(doc! { "$group": { "_id": "$k", "f": { "$first": "$$ROOT" } } }),
        ];
        let got = super::fields_beside_root(&stages).expect("a $$ROOT row");
        assert_eq!(got.into_iter().collect::<Vec<_>>(), vec!["k".to_string()]);
        let named = [Bson::Document(
            doc! { "$group": { "_id": "$k", "f": { "$first": "$t" } } },
        )];
        assert_eq!(super::fields_beside_root(&named), None);
    }
    use super::*;
    use bson::doc;

    /// Keys 3, 2, 1: the key sort reverses the documents, and the bucket
    /// still answers by their places in the input (mongod 8.2.11, RM-10039).
    #[test]
    fn bucket_auto_answers_positional_accumulators_in_input_order() {
        let docs: Vec<Document> = (0..3)
            .map(|i| doc! { "_id": i, "k": 3 - i, "a": [i, 10 + i], "o": { "same": i } })
            .collect();
        let spec = Bson::Document(doc! {
            "groupBy": "$k",
            "buckets": 1,
            "output": {
                "push": { "$push": "$_id" },
                "concat": { "$concatArrays": "$a" },
                "first": { "$first": "$_id" },
                "last": { "$last": "$_id" },
                "firstN": { "$firstN": { "n": 2, "input": "$_id" } },
                "lastN": { "$lastN": { "n": 2, "input": "$_id" } },
                "merged": { "$mergeObjects": "$o" },
            },
        });
        let got = bucket_auto_stage(&spec, &docs, &Vars::new()).expect("buckets");
        assert_eq!(
            got,
            vec![doc! {
                "_id": { "min": 1, "max": 3 },
                "push": [0, 1, 2],
                "concat": [0, 10, 1, 11, 2, 12],
                "first": 0,
                "last": 2,
                "firstN": [0, 1],
                "lastN": [1, 2],
                "merged": { "same": 2 },
            }]
        );
    }

    /// The place `$mergeObjects` compares with is the one that FIRST set the
    /// field: in key order 0, 2, 1 the last to come wins, being after 0.
    #[test]
    fn bucket_auto_merge_objects_compares_with_the_first_place() {
        let merged = |keys: &[i32]| {
            let docs: Vec<Document> = keys
                .iter()
                .enumerate()
                .map(|(i, k)| doc! { "k": *k, "o": { "same": i as i32 } })
                .collect();
            let spec = Bson::Document(doc! {
                "groupBy": "$k",
                "buckets": 1,
                "output": { "m": { "$mergeObjects": "$o" } },
            });
            let got = bucket_auto_stage(&spec, &docs, &Vars::new()).expect("buckets");
            got[0]
                .get_document("m")
                .expect("m")
                .get_i32("same")
                .expect("same")
        };
        assert_eq!(merged(&[1, 3, 2]), 1);
        assert_eq!(merged(&[2, 3, 1]), 2);
        assert_eq!(merged(&[1, 0, 1, 0]), 2);
    }

    fn g(spec: bson::Bson, docs: Vec<Document>) -> Vec<Document> {
        group_stage(&spec, &docs, &Vars::new()).expect("should not defer")
    }

    #[test]
    fn sum_and_count_collide_numeric_keys() {
        // The NUMERIC keys 1 (int) and 1.0 (double) bucket together; `true`
        // does NOT join them. This asserted that it did -- "keys 1 (int) and
        // 1.0 (double) and true bucket together" -- which pinned the bug it
        // described: six documents collapsed into two buckets keyed by
        // truthiness. mongod keeps `true` separate (measured 8.2.11,
        // 2026-09-09); a bool is not a number to it.
        let docs = vec![
            doc! {"k": 1i32, "v": 10i32},
            doc! {"k": 1.0f64, "v": 5i32},
            doc! {"k": true, "v": 2i32},
            doc! {"k": 2i32, "v": 7i32},
        ];
        let out = g(
            bson::bson!({"_id": "$k", "total": {"$sum": "$v"}, "n": {"$sum": 1}}),
            docs,
        );
        // First bucket: _id == 1 (first-seen), total 15, n 2 -- the two numerics.
        assert_eq!(out[0].get("_id"), Some(&Bson::Int32(1)));
        assert_eq!(out[0].get("total"), Some(&Bson::Int32(15)));
        assert_eq!(out[0].get("n"), Some(&Bson::Int32(2)));
        // ...then `true` on its own, then 2.
        assert_eq!(out[1].get("_id"), Some(&Bson::Boolean(true)));
        assert_eq!(out[1].get("total"), Some(&Bson::Int32(2)));
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn avg_is_double_and_null_when_no_numeric() {
        let out = g(
            bson::bson!({"_id": Bson::Null, "a": {"$avg": "$v"}}),
            vec![doc! {"v": 2i32}, doc! {"v": 4i32}],
        );
        assert_eq!(out[0].get("a"), Some(&Bson::Double(3.0)));
        let out2 = g(
            bson::bson!({"_id": Bson::Null, "a": {"$avg": "$missing"}}),
            vec![doc! {"v": 2i32}],
        );
        assert_eq!(out2[0].get("a"), Some(&Bson::Null)); // mongod: null, not absent
    }

    #[test]
    fn min_max_first_last_push() {
        let docs = vec![doc! {"v": 3i32}, doc! {"v": 1i32}, doc! {"v": 2i32}];
        let out = g(
            bson::bson!({
                "_id": Bson::Null,
                "mn": {"$min": "$v"}, "mx": {"$max": "$v"},
                "f": {"$first": "$v"}, "l": {"$last": "$v"},
                "p": {"$push": "$v"},
            }),
            docs,
        );
        assert_eq!(out[0].get("mn"), Some(&Bson::Int32(1)));
        assert_eq!(out[0].get("mx"), Some(&Bson::Int32(3)));
        assert_eq!(out[0].get("f"), Some(&Bson::Int32(3)));
        assert_eq!(out[0].get("l"), Some(&Bson::Int32(2)));
        assert_eq!(
            out[0].get("p"),
            Some(&Bson::Array(vec![
                Bson::Int32(3),
                Bson::Int32(1),
                Bson::Int32(2)
            ]))
        );
    }

    #[test]
    fn topn_bottomn_accumulators() {
        // docs: (s, score) — sort by score desc: x2(9), x1(3), x3(1).
        let docs = vec![
            doc! {"s": "x1", "score": 3i32},
            doc! {"s": "x2", "score": 9i32},
            doc! {"s": "x3", "score": 1i32},
        ];
        let out = g(
            bson::bson!({
                "_id": Bson::Null,
                "tn": {"$topN": {"n": 2, "sortBy": {"score": -1}, "output": "$s"}},
                "bn": {"$bottomN": {"n": 2, "sortBy": {"score": 1}, "output": "$s"}},
                "t": {"$top": {"sortBy": {"score": -1}, "output": "$s"}},
                "b": {"$bottom": {"sortBy": {"score": -1}, "output": "$s"}},
            }),
            docs,
        );
        let s = |v: &str| Bson::String(v.into());
        // topN score desc: top 2 = x2, x1.
        assert_eq!(out[0].get("tn"), Some(&Bson::Array(vec![s("x2"), s("x1")])));
        // bottomN score asc [x3,x1,x2] -> last 2 = x1, x2.
        assert_eq!(out[0].get("bn"), Some(&Bson::Array(vec![s("x1"), s("x2")])));
        // $top / $bottom are single values.
        assert_eq!(out[0].get("t"), Some(&s("x2")));
        assert_eq!(out[0].get("b"), Some(&s("x3")));
        // Validation: $top with n, missing sortBy/output, n<=0 -> defer (Python raises).
        let d = vec![doc! {"s": "a", "score": 1i32}];
        for bad in [
            bson::bson!({"$top": {"n": 2, "sortBy": {"score": -1}, "output": "$s"}}),
            bson::bson!({"$topN": {"n": 2, "output": "$s"}}),
            bson::bson!({"$topN": {"n": 2, "sortBy": {"score": -1}}}),
            bson::bson!({"$topN": {"n": 0, "sortBy": {"score": -1}, "output": "$s"}}),
        ] {
            let spec = bson::bson!({"_id": Bson::Null, "r": bad});
            assert!(group_stage(&spec, &d, &Vars::new()).is_err());
        }
    }

    #[test]
    fn nelem_accumulators() {
        // Group values in doc order: 3, 1, null, 5, 2.
        let docs = vec![
            doc! {"v": 3i32},
            doc! {"v": 1i32},
            doc! {"v": Bson::Null},
            doc! {"v": 5i32},
            doc! {"v": 2i32},
        ];
        let out = g(
            bson::bson!({
                "_id": Bson::Null,
                "f": {"$firstN": {"n": 2, "input": "$v"}},
                "l": {"$lastN": {"n": 2, "input": "$v"}},
                "mx": {"$maxN": {"n": 2, "input": "$v"}},
                "mn": {"$minN": {"n": 2, "input": "$v"}},
                "f3": {"$firstN": {"n": 3, "input": "$v"}},
                "mx3": {"$maxN": {"n": 3, "input": "$v"}},
            }),
            docs,
        );
        let arr = |xs: &[i32]| Bson::Array(xs.iter().map(|x| Bson::Int32(*x)).collect());
        assert_eq!(out[0].get("f"), Some(&arr(&[3, 1])));
        assert_eq!(out[0].get("l"), Some(&arr(&[5, 2])));
        assert_eq!(out[0].get("mx"), Some(&arr(&[5, 3])));
        assert_eq!(out[0].get("mn"), Some(&arr(&[1, 2])));
        // firstN keeps null; maxN drops it.
        assert_eq!(
            out[0].get("f3"),
            Some(&Bson::Array(vec![
                Bson::Int32(3),
                Bson::Int32(1),
                Bson::Null
            ]))
        );
        assert_eq!(out[0].get("mx3"), Some(&arr(&[5, 3, 2])));
    }

    #[test]
    fn std_dev_pop_and_samp() {
        // Values 2, 4, 6: mean 4, pop var (4+0+4)/3 = 8/3 -> sqrt ~1.63299;
        // sample var 8/2 = 4 -> 2.0.
        let docs = vec![doc! {"v": 2i32}, doc! {"v": 4i32}, doc! {"v": 6i32}];
        let out = g(
            bson::bson!({"_id": Bson::Null, "p": {"$stdDevPop": "$v"}, "s": {"$stdDevSamp": "$v"}}),
            docs,
        );
        assert_eq!(out[0].get("p"), Some(&Bson::Double((8.0f64 / 3.0).sqrt())));
        assert_eq!(out[0].get("s"), Some(&Bson::Double(2.0)));
        // Single value: pop -> 0.0, samp -> null. All-missing -> field present
        // and null: mongod always emits the key (probed 6.0.16). This assertion
        // used to require the field be *absent*, pinning the bug it was meant to
        // guard.
        let out2 = g(
            bson::bson!({
                "_id": Bson::Null,
                "p": {"$stdDevPop": "$v"}, "s": {"$stdDevSamp": "$v"},
                "m": {"$stdDevPop": "$missing"},
            }),
            vec![doc! {"v": 5i32}],
        );
        assert_eq!(out2[0].get("p"), Some(&Bson::Double(0.0)));
        assert_eq!(out2[0].get("s"), Some(&Bson::Null));
        assert_eq!(out2[0].get("m"), Some(&Bson::Null));
    }

    #[test]
    fn min_max_cross_type_bson_order() {
        // mongod orders every non-null value by BSON cross-type order
        // (number < string < bool), no longer deferring a mixed group.
        let docs = [
            doc! {"v": 10i32},
            doc! {"v": "x"},
            doc! {"v": true},
            doc! {"v": Bson::Null},
        ];
        let out = group_stage(
            &bson::bson!({"_id": Bson::Null, "mn": {"$min": "$v"}, "mx": {"$max": "$v"}}),
            &docs,
            &Vars::new(),
        )
        .unwrap();
        assert_eq!(out[0].get("mn"), Some(&Bson::Int32(10))); // smallest = number
        assert_eq!(out[0].get("mx"), Some(&Bson::Boolean(true))); // largest = bool
    }

    #[test]
    fn sum_avg_ignore_non_numeric() {
        let docs = [
            doc! {"v": 10i32},
            doc! {"v": "hi"},
            doc! {"v": true},
            doc! {"v": Bson::Null},
            doc! {"v": 2.5f64},
        ];
        let out = group_stage(
            &bson::bson!({"_id": Bson::Null, "s": {"$sum": "$v"}, "a": {"$avg": "$v"}}),
            &docs,
            &Vars::new(),
        )
        .unwrap();
        assert_eq!(out[0].get("s"), Some(&Bson::Double(12.5))); // 10 + 2.5
        assert_eq!(out[0].get("a"), Some(&Bson::Double(6.25))); // (10 + 2.5) / 2
                                                                // An all-non-numeric group: $sum -> 0, $avg -> null.
        let out2 = group_stage(
            &bson::bson!({"_id": Bson::Null, "s": {"$sum": "$v"}, "a": {"$avg": "$v"}}),
            &[doc! {"v": "x"}, doc! {"v": true}],
            &Vars::new(),
        )
        .unwrap();
        assert_eq!(out2[0].get("s"), Some(&Bson::Int32(0)));
        assert_eq!(out2[0].get("a"), Some(&Bson::Null));
    }

    #[test]
    fn add_to_set_dedups_by_equality() {
        let out = g(
            bson::bson!({"_id": Bson::Null, "s": {"$addToSet": "$v"}}),
            vec![doc! {"v": 1i32}, doc! {"v": 1.0f64}, doc! {"v": 2i32}],
        );
        // 1 and 1.0 are `==` in Python -> deduped, first wins.
        assert_eq!(
            out[0].get("s"),
            Some(&Bson::Array(vec![Bson::Int32(1), Bson::Int32(2)]))
        );
    }

    #[test]
    fn a_stored_undefined_is_a_key_of_its_own() {
        // RM-635, mongod 8.2.11: undefined is neither null nor missing as a
        // key, a key's array of one groups, and `$addToSet` keeps it apart
        // from null.
        let docs = vec![
            doc! {"k": Bson::Undefined, "b": [Bson::Undefined]},
            doc! {"k": Bson::Null, "b": [Bson::Null]},
            doc! {},
            doc! {"k": Bson::Undefined, "b": [Bson::Undefined]},
        ];
        let by_k = g(bson::bson!({"_id": "$k", "n": {"$sum": 1}}), docs.clone());
        let n = |id: &Bson| {
            by_k.iter()
                .find(|d| d.get("_id") == Some(id))
                .map(|d| d.get_i32("n").unwrap())
        };
        assert_eq!(by_k.len(), 2);
        assert_eq!(n(&Bson::Undefined), Some(2));
        assert_eq!(n(&Bson::Null), Some(2));
        let by_b = g(bson::bson!({"_id": "$b"}), docs.clone());
        assert_eq!(by_b.len(), 3); // [undefined], [null], missing (null)
        let set = g(
            bson::bson!({"_id": Bson::Null, "s": {"$addToSet": "$k"}}),
            docs,
        );
        assert_eq!(
            set[0].get("s"),
            Some(&Bson::Array(vec![Bson::Undefined, Bson::Null]))
        );
    }

    #[test]
    fn sort_by_count_desc_stable() {
        let docs = vec![
            doc! {"k": "a"},
            doc! {"k": "b"},
            doc! {"k": "a"},
            doc! {"k": "c"},
            doc! {"k": "b"},
        ];
        let out = sort_by_count_stage(&bson::bson!("$k"), &docs, &Vars::new()).unwrap();
        // a:2, b:2, c:1 -> a, b (insertion-order tie), c
        assert_eq!(out[0].get("_id"), Some(&Bson::String("a".into())));
        assert_eq!(out[1].get("_id"), Some(&Bson::String("b".into())));
        assert_eq!(out[2].get("_id"), Some(&Bson::String("c".into())));
    }
}

#[cfg(test)]
mod held_value_memory_tests {
    //! RM-502: a classic N accumulator keeps -- and counts -- what mongod's
    //! keeps, and its kept values finalize to the answer every value gives.
    use super::*;
    use bson::doc;

    fn values() -> Vec<Bson> {
        // Ties (1, 1.0, 1L), nulls, and values that displace kept ones.
        let mut v = vec![
            Bson::Int32(1),
            Bson::Null,
            Bson::Double(1.0),
            Bson::Int64(1),
            Bson::String("b".repeat(30)),
            Bson::Int32(7),
        ];
        for i in 0..40 {
            v.push(Bson::Int32((i * 37) % 11));
            v.push(Bson::String(format!("s{}", (i * 13) % 7)));
        }
        v
    }

    #[test]
    fn kept_values_finalize_as_every_value_does() {
        let _classic = crate::sbe::enter(false);
        for kind in [
            NElemKind::First,
            NElemKind::Last,
            NElemKind::Max,
            NElemKind::Min,
        ] {
            for n in [1, 2, 3, 5, 200] {
                let (mut kept, mut mem) = (Vec::new(), 0);
                for v in values() {
                    nelem_take(kind, n, &mut kept, &mut mem, v).unwrap();
                }
                let held = nelem_result(kind, n, kept).unwrap();
                assert_eq!(held, nelem_result(kind, n, values()).unwrap());
                // What it counts is exactly the values it answers with.
                let sizes: usize = held.iter().map(memlimit::classic_size).sum();
                assert_eq!(mem, sizes, "n = {n}");
            }
        }
    }

    #[test]
    fn kept_items_finalize_as_every_item_does() {
        let _classic = crate::sbe::enter(false);
        let items: Vec<Keyed> = values()
            .into_iter()
            .enumerate()
            .map(|(i, v)| (vec![Bson::Int32((i as i32 * 7) % 5)], v))
            .collect();
        let dirs = [true];
        for kind in [
            TopNKind::Top,
            TopNKind::Bottom,
            TopNKind::TopN,
            TopNKind::BottomN,
        ] {
            for n in [1, 3, 200] {
                let n = if matches!(kind, TopNKind::Top | TopNKind::Bottom) {
                    1
                } else {
                    n
                };
                let (mut kept, mut mem) = (Vec::new(), 0);
                for item in items.clone() {
                    topn_take(kind, n, &dirs, &mut kept, &mut mem, item).unwrap();
                }
                let sizes: usize = kept.iter().map(|k| topn_item_size(k, &dirs)).sum();
                assert_eq!(mem, sizes);
                assert_eq!(
                    topn_result(kind, n, &dirs, kept).unwrap(),
                    topn_result(kind, n, &dirs, items.clone()).unwrap()
                );
            }
        }
    }

    #[test]
    fn an_item_counts_its_key_output_and_pair() {
        // An int key (16) and a 1000-byte string (1040), and the pair's two
        // `Value`s: macOS 8.2.11's `$topN` grows by 1088 an item.
        let item = (vec![Bson::Int32(1)], Bson::String("x".repeat(1000)));
        assert_eq!(topn_item_size(&item, &[true]), 1088);
        // Two sort fields make the key an array of them.
        let item = (vec![Bson::Int32(1), Bson::Int32(2)], Bson::Null);
        let key = Bson::Array(vec![Bson::Int32(1), Bson::Int32(2)]);
        assert_eq!(
            topn_item_size(&item, &[true, false]),
            memlimit::classic_size(&key) + 16 + 32
        );
    }

    #[test]
    fn the_tdigest_buffer_grows_as_the_builds_vector_does() {
        let mem = |n: usize| {
            let mut d = crate::tdigest::TDigest::new();
            for i in 0..n {
                d.incorporate(i as f64);
            }
            PERCENTILE_BASE + d.mem_bytes()
        };
        // macOS 8.2.11: 256 over no value, 264 over one, 288 over three, 320
        // over five, 768 over forty. Windows 8.2.11: 288, 296, 312, 336,
        // 624 (RM-10036).
        let sizes: Vec<usize> = [0, 1, 3, 5, 40].into_iter().map(mem).collect();
        let measured = if crate::stl::MSVC {
            [288, 296, 312, 336, 624]
        } else {
            [256, 264, 288, 320, 768]
        };
        assert_eq!(sizes, measured);
        // The flush at 6000 keeps the 8192 doubles the buffer grew to, and
        // adds 16 bytes for each centroid it leaves (`memUsageBytes`); on
        // Windows the buffer has grown to 8092 by then (RM-10036).
        let mut d = crate::tdigest::TDigest::new();
        for i in 0..6000 {
            d.incorporate(i as f64);
        }
        let centroids = d.serialize().len() / 2 - 2;
        assert!(centroids > 0 && centroids < 6000);
        let buffer = if crate::stl::MSVC { 8092 } else { 8192 };
        assert_eq!(d.mem_bytes(), buffer * 8 + 16 * centroids);
    }

    #[test]
    fn a_classic_group_counts_what_its_n_accumulators_keep() {
        let _classic = crate::sbe::enter(false);
        let mut acc = new_acc("$lastN").unwrap();
        let arg = Bson::Document(doc! {"n": 2, "input": "$s"});
        for i in 0..50 {
            let d = doc! {"s": "x".repeat(i)};
            apply_acc(&mut acc, &arg, &d, &Vars::new()).unwrap();
        }
        // The last two strings, 48 and 49 bytes: n + 40 each.
        assert_eq!(acc_memory(&acc), memlimit::LAYOUT.first_last_n + 88 + 89);
    }
}

/// `$bucketAuto` granularity rounds each boundary in the rounded value's own
/// type (mongod 8.2.11, 2026-09-30).
#[cfg(test)]
mod bucket_auto_granularity_type_tests {
    use super::*;
    use bson::{bson, doc, Decimal128};
    use std::str::FromStr;

    fn bounds(values: Vec<Bson>, gran: &str, buckets: i32) -> Vec<(Bson, Bson)> {
        let docs: Vec<Document> = values.into_iter().map(|v| doc! {"x": v}).collect();
        let spec = bson!({"groupBy": "$x", "buckets": buckets, "granularity": gran});
        bucket_auto_stage(&spec, &docs, &Vars::new())
            .unwrap()
            .into_iter()
            .map(|d| {
                let id = d.get_document("_id").unwrap();
                (
                    id.get("min").unwrap().clone(),
                    id.get("max").unwrap().clone(),
                )
            })
            .collect()
    }

    fn dec(s: &str) -> Bson {
        Bson::Decimal128(Decimal128::from_str(s).unwrap())
    }

    #[test]
    fn a_decimal_rounds_in_decimal_with_mongods_quantum() {
        assert_eq!(
            bounds(
                vec![dec("1.5"), dec("20"), dec("300"), dec("4000")],
                "R5",
                2
            ),
            vec![
                (dec("1.00000000000000"), dec("25.0000000000000")),
                (dec("25.0000000000000"), dec("6300.0000000000000")),
            ]
        );
        assert_eq!(
            bounds(vec![dec("3")], "POWERSOF2", 1),
            vec![(
                dec("2.000000000000000000000000000000000"),
                dec("4.000000000000000000000000000000000")
            )]
        );
    }

    #[test]
    fn powers_of_two_answer_an_int_for_a_whole_power() {
        assert_eq!(
            bounds(
                vec![Bson::Int32(2), dec("20"), Bson::Int32(300)],
                "POWERSOF2",
                1
            ),
            vec![(Bson::Int32(1), Bson::Int32(512))]
        );
        assert_eq!(
            bounds(
                vec![Bson::Double(0.3), Bson::Double(1024.0)],
                "POWERSOF2",
                1
            ),
            vec![(Bson::Double(0.25), Bson::Int32(2048))]
        );
    }

    fn refusal(values: Vec<Bson>) -> Option<(i32, String)> {
        let docs: Vec<Document> = values.into_iter().map(|v| doc! {"x": v}).collect();
        let spec = bson!({"groupBy": "$x", "buckets": 2, "granularity": "R5"});
        bucket_auto_stage(&spec, &docs, &Vars::new())
            .err()
            .and_then(|e| e.as_mongo().map(|(c, m)| (c, m.to_string())))
    }

    /// mongod 8.2.11 (2026-10-16): 40258 / 40259 / 40260, for the first bad
    /// value in INPUT order.
    #[test]
    fn a_value_granularity_cannot_place_is_refused_in_mongods_words() {
        let p = "$bucketAuto can specify a 'granularity' with";
        let typed = |t: &str| {
            Some((
                40258,
                format!("{p} numeric boundaries only, but found a value with type: {t}"),
            ))
        };
        let nan = Some((
            40259,
            format!("{p} numeric boundaries only, but found a NaN"),
        ));
        let neg = Some((
            40260,
            format!("{p} non-negative numbers only, but found a negative number"),
        ));
        assert_eq!(
            refusal(vec![Bson::String("s".into()), Bson::Int32(1)]),
            typed("string")
        );
        assert_eq!(refusal(vec![Bson::Null, Bson::Int32(1)]), typed("null"));
        assert_eq!(refusal(vec![Bson::Boolean(true)]), typed("bool"));
        assert_eq!(refusal(vec![Bson::Double(f64::NAN)]), nan);
        assert_eq!(refusal(vec![dec("NaN")]), nan);
        assert_eq!(refusal(vec![Bson::Int32(-1)]), neg);
        assert_eq!(refusal(vec![dec("-2")]), neg);
        assert_eq!(refusal(vec![Bson::Double(f64::NEG_INFINITY)]), neg);
        // Input order, not sort order.
        assert_eq!(
            refusal(vec![Bson::String("s".into()), Bson::Int32(-1)]),
            typed("string")
        );
        assert_eq!(
            refusal(vec![Bson::Int32(-1), Bson::String("s".into())]),
            neg
        );
        // A missing field is named as such.
        let docs = vec![doc! {"y": 1}, doc! {"x": 1}];
        let spec = bson!({"groupBy": "$x", "buckets": 2, "granularity": "R5"});
        let err = bucket_auto_stage(&spec, &docs, &Vars::new()).unwrap_err();
        assert_eq!(
            err.as_mongo().map(|(c, m)| (c, m.to_string())),
            typed("missing")
        );
        // A negative zero is not negative.
        assert_eq!(refusal(vec![Bson::Double(-0.0), Bson::Int32(1)]), None);
    }

    /// mongod 8.2.11 (2026-10-16): a zero rounds down to itself in its own
    /// type, an integer zero is a zero boundary, and equal values stay in one
    /// bucket even when they round up to zero.
    #[test]
    fn zeros_bucket_as_on_mongod() {
        assert_eq!(
            bounds(vec![Bson::Int32(0), Bson::Int32(1)], "R5", 2),
            vec![
                (Bson::Int32(0), Bson::Double(0.63)),
                (Bson::Double(0.63), Bson::Double(1.6)),
            ]
        );
        assert_eq!(
            bounds(vec![Bson::Int32(0), Bson::Int32(1)], "POWERSOF2", 2),
            vec![
                (Bson::Int32(0), Bson::Double(0.5)),
                (Bson::Double(0.5), Bson::Int32(2)),
            ]
        );
        let zeros = vec![
            Bson::Int32(0),
            Bson::Int32(0),
            Bson::Int32(0),
            Bson::Int32(3),
        ];
        assert_eq!(
            bounds(zeros, "R5", 2),
            vec![
                (Bson::Int32(0), Bson::Double(2.5)),
                (Bson::Double(2.5), Bson::Double(4.0)),
            ]
        );
    }
}

#[cfg(test)]
mod prefix_field_tests {
    use super::pipeline_prefix_fields;
    use bson::{bson, Bson};

    fn fields(pipeline: Bson) -> Option<Vec<String>> {
        let Bson::Array(stages) = pipeline else {
            panic!("pipeline must be an array")
        };
        pipeline_prefix_fields(&stages).map(|f| f.into_iter().collect())
    }

    fn some(names: &[&str]) -> Option<Vec<String>> {
        Some(names.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn a_group_behind_pass_through_stages_needs_their_fields_too() {
        let group = bson!({"$group": {"_id": "$tags", "total": {"$sum": "$v"}}});
        assert_eq!(fields(bson!([group.clone()])), some(&["tags", "v"]));
        assert_eq!(
            fields(bson!([{"$unwind": "$tags"}, group.clone(), {"$sort": {"total": -1}}])),
            some(&["tags", "v"])
        );
        assert_eq!(
            fields(bson!([
                {"$sort": {"when.at": 1, "k": -1}},
                {"$skip": 1},
                {"$limit": 5},
                {"$match": {"a.b": 1, "$or": [{"c": 2}, {"$expr": {"$gt": ["$d", "$e.f"]}}]}},
                group
            ])),
            some(&["a", "c", "d", "e", "k", "tags", "v", "when"])
        );
    }

    #[test]
    fn a_count_needs_only_what_the_stages_before_it_read() {
        assert_eq!(fields(bson!([{"$count": "n"}])), some(&[]));
        assert_eq!(
            fields(bson!([
                {"$unwind": {"path": "$tags.x", "includeArrayIndex": "pos.i",
                             "preserveNullAndEmptyArrays": true}},
                {"$count": "n"}
            ])),
            some(&["pos", "tags"])
        );
        assert_eq!(
            fields(bson!([{"$unwind": "$t"}, {"$sortByCount": "$t.kind"}])),
            some(&["t"])
        );
    }

    #[test]
    fn a_prefix_the_walk_cannot_bound_decodes_whole_documents() {
        for pipeline in [
            // Nothing in the pipeline stops carrying the documents.
            bson!([{"$unwind": "$tags"}, {"$sort": {"a": 1}}]),
            bson!([]),
            // A stage that reshapes documents, or one not listed.
            bson!([{"$project": {"a": 1}}, {"$count": "n"}]),
            bson!([{"$addFields": {"a": 1}}, {"$group": {"_id": "$a"}}]),
            bson!([{"$lookup": {"from": "o", "localField": "a", "foreignField": "b", "as": "j"}},
                   {"$count": "n"}]),
            // A whole-document reference anywhere in the prefix.
            bson!([{"$unwind": "$tags"}, {"$group": {"_id": null, "all": {"$push": "$$ROOT"}}}]),
            bson!([{"$match": {"$expr": {"$eq": ["$$ROOT", 1]}}}, {"$count": "n"}]),
            bson!([{"$match": {"$where": "this.a"}}, {"$count": "n"}]),
            bson!([{"$sortByCount": "$$CURRENT"}]),
            // Specs the stage itself has to reject, on whole documents.
            bson!([{"$unwind": "tags"}, {"$count": "n"}]),
            bson!([{"$unwind": "$$tags"}, {"$count": "n"}]),
            bson!([{"$unwind": {"path": "$tags", "includeArrayIndex": 1}}, {"$count": "n"}]),
            bson!([{"$unwind": 7}, {"$count": "n"}]),
            bson!([{"$sort": {"score": {"$meta": "textScore"}}}, {"$count": "n"}]),
            bson!([{"$sort": 1}, {"$count": "n"}]),
            bson!([{"$match": 1}, {"$count": "n"}]),
            bson!([{"$match": {"$or": 1}}, {"$count": "n"}]),
            bson!([{"$unwind": "$a", "$count": "n"}]),
            bson!(["$count"]),
        ] {
            assert_eq!(fields(pipeline.clone()), None, "{pipeline}");
        }
    }
}
