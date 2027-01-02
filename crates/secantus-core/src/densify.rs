//! `$densify`. Fills gaps between consecutive values of a numeric or date
//! field, per partition, at every `step` strictly between the bounds.
//!
//! The stage is a `$sort` and then the fill over what it sorted
//! (`$_internalDensify`, [`internal_densify_stage`]). The sort is on the
//! partition's fields and then the field, or with `bounds: "full"` on the
//! field alone.
//!
//! A numeric densify has no `range.unit`; a date densify has one, and steps
//! by `$dateAdd` of `step` units to the PREVIOUS value, so a month step from
//! 31 October gives 30 November, 30 December, 30 January, 28 February
//! (measured 8.2.11, 2026-12-20). A value of the other kind is 6053600 and
//! one that is neither a number nor a date 5733201.
//!
//! A filler is the previous value on the grid plus the step, as `$add` adds
//! them, and keeps the type that gives: `1` and a step of `NumberLong(1)`
//! make `NumberLong(2)`, `1.0` and `1` make `2.0`, and a decimal anywhere
//! makes a decimal. NaN sorts below every number and is a number here
//! (measured 8.2.11, 2027-01-02).

use std::cmp::Ordering;
use std::collections::HashMap;

use bson::{doc, Bson, Document};

use crate::fallback::Fallback;
use crate::group::{gkey, GKey};
use crate::{memlimit, order, paths};

/// Carries `Fallback` rather than `()` so an error the expression engine NAMED
/// survives to the client instead of being flattened into the generic
/// "not supported by the Rust server". `Fallback::Defer` is the same
/// "cannot reproduce this" signal the unit `()` used to be.
type R<T> = Result<T, Fallback>;

/// A value on a grid: a number of one of BSON's four types, or a date.
#[derive(Clone, Copy)]
enum Num {
    Int(i32),
    Long(i64),
    Double(f64),
    Decimal(bson::Decimal128),
    /// A date, as milliseconds since the epoch.
    Date(i64),
}

impl Num {
    /// The number `v` is, if it is one.
    fn number(v: &Bson) -> Option<Num> {
        Some(match v {
            Bson::Int32(n) => Num::Int(*n),
            Bson::Int64(n) => Num::Long(*n),
            Bson::Double(d) => Num::Double(*d),
            Bson::Decimal128(d) => Num::Decimal(*d),
            _ => return None,
        })
    }

    fn whole(self) -> Option<i64> {
        match self {
            Num::Int(n) => Some(i64::from(n)),
            Num::Long(n) | Num::Date(n) => Some(n),
            Num::Double(_) | Num::Decimal(_) => None,
        }
    }

    fn bson(self) -> Bson {
        match self {
            Num::Int(n) => Bson::Int32(n),
            Num::Long(n) => Bson::Int64(n),
            Num::Double(d) => Bson::Double(d),
            Num::Decimal(d) => Bson::Decimal128(d),
            Num::Date(at) => Bson::DateTime(bson::DateTime::from_millis(at)),
        }
    }

    /// The number of the same type with the other sign.
    fn negated(self) -> R<Num> {
        Ok(match self {
            Num::Int(n) => n.checked_neg().map_or(Num::Long(-i64::from(n)), Num::Int),
            Num::Long(n) => Num::Long(n.checked_neg().ok_or(Fallback::Defer)?),
            Num::Double(d) => Num::Double(-d),
            Num::Decimal(d) => {
                let text = d.to_string();
                let text = match text.strip_prefix('-') {
                    Some(rest) => rest.to_string(),
                    None => format!("-{text}"),
                };
                Num::Decimal(text.parse().map_err(|_| Fallback::Defer)?)
            }
            Num::Date(at) => Num::Date(at),
        })
    }
}

/// How two values of a densify order: dates with dates, numbers with
/// numbers whatever their types (a densify holds one kind only,
/// [`value_of`]).
fn cmp(a: Num, b: Num) -> Ordering {
    match (a.whole(), b.whole()) {
        (Some(a), Some(b)) => a.cmp(&b),
        _ => order::cmp(&a.bson(), &b.bson()),
    }
}

fn less(a: Num, b: Num) -> bool {
    cmp(a, b) == Ordering::Less
}

fn equal(a: Num, b: Num) -> bool {
    cmp(a, b) == Ordering::Equal
}

/// `range.step`, with its `range.unit` when the densify is over dates.
#[derive(Clone, Copy)]
enum Step<'a> {
    /// The step, and the one back.
    Number(Num, Num),
    Date(&'a str, i128),
}

impl Step<'_> {
    /// `v` and `by`, added as `$add` adds them.
    fn add(v: Num, by: Num) -> R<Num> {
        if let (Num::Int(a), Num::Int(b)) = (v, by) {
            if let Some(sum) = a.checked_add(b) {
                return Ok(Num::Int(sum));
            }
        }
        let sum = crate::expressions::add_numbers(&v.bson(), &by.bson())?;
        Num::number(&sum).ok_or(Fallback::Defer)
    }

    /// The value one step on. A date past what a date holds stops at the
    /// last one, which ends every loop that compares against a bound.
    fn fwd(self, v: Num) -> R<Num> {
        match (self, v) {
            (Step::Number(step, _), v) => Self::add(v, step),
            (Step::Date(unit, n), Num::Date(at)) => Ok(Num::Date(
                crate::expressions::shift_date(at, unit, n).unwrap_or(i64::MAX),
            )),
            (Step::Date(..), v) => Ok(v),
        }
    }

    /// The value one step back.
    fn back(self, v: Num) -> R<Num> {
        match (self, v) {
            (Step::Number(_, back), v) => Self::add(v, back),
            (Step::Date(unit, n), Num::Date(at)) => Ok(Num::Date(
                crate::expressions::shift_date(at, unit, -n).unwrap_or(i64::MIN),
            )),
            (Step::Date(..), v) => Ok(v),
        }
    }
}

/// The field's value in a document, as the step's kind: mongod refuses a
/// number under a date step and a date under a numeric one (6053600), and
/// anything else (5733201), under the executor's wrapper.
fn value_of(v: &Bson, step: Step) -> R<Num> {
    let mixed = |what: &str, has: &str| {
        Fallback::mongo(
            6053600,
            format!("Encountered {what} densify value in collection when step {has} a date unit."),
        )
        .exec()
    };
    let neither =
        || Fallback::mongo(5733201, "Densify field type must be numeric or a date").exec();
    match (v, step) {
        (Bson::DateTime(at), Step::Date(..)) => Ok(Num::Date(at.timestamp_millis())),
        (Bson::DateTime(_), Step::Number(..)) => Err(mixed("date", "does not have")),
        (v, Step::Number(..)) => Num::number(v).ok_or_else(neither),
        (v, Step::Date(..)) => match Num::number(v) {
            Some(_) => Err(mixed("numeric", "has")),
            None => Err(neither()),
        },
    }
}

/// What a `$densify`'s `range` may not say, as mongod checks it once the
/// fields have their types: `partitioned`, whether `partitionByFields` names
/// any (measured 8.2.11, 2027-01-02).
pub fn range_refusal(range: &Document, partitioned: bool) -> Option<(i32, String)> {
    let step = range.get("step").unwrap_or(&Bson::Null);
    let positive =
        Num::number(step).is_some() && order::cmp(step, &Bson::Int32(0)) == Ordering::Greater;
    match range.get("unit") {
        Some(Bson::String(unit))
            if positive && whole_step(step).is_some() && !UNITS.contains(&unit.as_str()) =>
        {
            Some((9, format!("unknown time unit value: {unit}")))
        }
        _ => range_shape_refusal(range, partitioned).map(|(code, why)| (code, why.into())),
    }
}

/// The units a range may step by.
const UNITS: [&str; 9] = [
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

fn range_shape_refusal(range: &Document, partitioned: bool) -> Option<(i32, &'static str)> {
    let unit = matches!(range.get("unit"), Some(Bson::String(_)));
    let step = range.get("step").unwrap_or(&Bson::Null);
    let zero = Bson::Int32(0);
    if Num::number(step).is_none() || order::cmp(step, &zero) != Ordering::Greater {
        return Some((
            5733401,
            "The step parameter in a range statement must be a strictly positive numeric value",
        ));
    }
    if unit && whole_step(step).is_none() {
        return Some((
            6586400,
            "The step parameter in a range statement must be a whole number when densifying a \
             date range",
        ));
    }
    let bounds =
        match range.get("bounds") {
            Some(Bson::Array(bounds)) => bounds,
            Some(Bson::String(mode)) => return match mode.as_str() {
                "full" => None,
                "partition" if partitioned => None,
                "partition" => Some((
                    5733408,
                    "One cannot specify the bounds as 'partition' without specifying a non-empty \
                     array of partitionByFields. You may have meant to specify 'full' bounds.",
                )),
                _ => Some((
                    5946802,
                    "Bounds string must either be 'full' or 'partition'",
                )),
            },
            _ => return Some((
                5733404,
                "The bounds in a range statement must be the string 'full', 'partition', or an \
                 ascending array of two numbers or two dates",
            )),
        };
    let [lo, hi] = bounds.as_slice() else {
        return Some((
            5733403,
            "A bounding array in a range statement must have exactly two elements",
        ));
    };
    if order::cmp(lo, hi) == Ordering::Greater {
        return Some((
            5733402,
            "A bounding array must be an ascending array of either two dates or two numbers",
        ));
    }
    let both_kinds = (
        5733406,
        "A bounding array must contain either both dates or both numeric types",
    );
    match (lo, hi) {
        (Bson::DateTime(_), Bson::DateTime(_)) if unit => None,
        (Bson::DateTime(_), Bson::DateTime(_)) => {
            Some((5733410, "A bounding array of dates must specify a unit"))
        }
        (Bson::DateTime(_), _) => Some(both_kinds),
        (lo, _) if Num::number(lo).is_none() => {
            Some((5946800, "Explicit bounds must be numeric or dates"))
        }
        _ if unit => Some((5733409, "Numeric bounds may not have unit parameter")),
        (_, hi) if Num::number(hi).is_none() => Some(both_kinds),
        (lo, hi)
            if lo.element_type() != hi.element_type()
                || lo.element_type() != step.element_type() =>
        {
            Some((
                5876900,
                "Upper bound, lower bound, and step must all have the same type",
            ))
        }
        _ => None,
    }
}

/// A date densify's step, when it is a whole number.
fn whole_step(step: &Bson) -> Option<i128> {
    match step {
        Bson::Int32(n) => Some(i128::from(*n)),
        Bson::Int64(n) => Some(i128::from(*n)),
        Bson::Double(d) if d.fract() == 0.0 && d.abs() < 9.0e18 => Some(*d as i128),
        Bson::Decimal128(d) => d
            .to_string()
            .parse::<f64>()
            .ok()
            .filter(|d| d.fract() == 0.0 && d.abs() < 9.0e18)
            .map(|d| d as i128),
        _ => None,
    }
}

/// The `$sort` a `$densify` fills behind, and the `$_internalDensify` that
/// fills over what it sorted (measured 8.2.11). The partition's fields are
/// sorted on first, unless the bounds are `"full"`. `None` for a spec that
/// is not one.
pub fn densify_stages(spec: &Document) -> Option<(Document, Document)> {
    let none = Vec::new();
    let partition = spec.get_array("partitionByFields").unwrap_or(&none);
    let field = spec.get_str("field").ok()?;
    let range = spec.get_document("range").ok()?;
    let mut sort = Document::new();
    if range.get_str("bounds") != Ok("full") {
        for by in partition.iter().filter_map(Bson::as_str) {
            sort.insert(by, 1);
        }
    }
    sort.insert(field, 1);
    Some((
        sort,
        doc! {
            "field": field,
            "partitionByFields": partition.clone(),
            "range": range.clone(),
        },
    ))
}

/// A `$densify`: its sort, then its fill.
pub fn densify_stage(spec: &Bson, docs: Vec<Document>) -> R<Vec<Document>> {
    let (sort, fill) = spec
        .as_document()
        .and_then(densify_stages)
        .ok_or(Fallback::Defer)?;
    let sorted = crate::aggregate::sort_stage(docs, &Bson::Document(sort))?;
    internal_densify_stage(&Bson::Document(fill), sorted)
}

/// Where a fill starts and stops.
enum Mode {
    /// Every partition across the whole input's range.
    Full,
    /// Each partition across its own.
    Partition,
    /// Every partition from the first value up to the second.
    Range(Num, Num),
}

/// `$_internalDensify`: the fill of a `$densify` over documents its `$sort`
/// has put in order.
pub fn internal_densify_stage(spec: &Bson, sorted: Vec<Document>) -> R<Vec<Document>> {
    internal_densify_each(spec, sorted).map(|(out, _)| out)
}

/// The documents a fill gives, and for each how many of its input it had read
/// by then: one past it, for those made once it found the end.
type Filled = (Vec<Document>, Vec<usize>);

/// [`internal_densify_stage`], with what it read for each document it gave.
pub(crate) fn internal_densify_each(spec: &Bson, sorted: Vec<Document>) -> R<Filled> {
    let s = spec.as_document().ok_or(Fallback::Defer)?;
    let field = s.get_str("field").map_err(|_| Fallback::Defer)?;
    let range = s.get_document("range").map_err(|_| Fallback::Defer)?;
    let by: Vec<&str> = match s.get("partitionByFields") {
        None | Some(Bson::Null) => Vec::new(),
        Some(Bson::Array(a)) => a
            .iter()
            .map(|f| f.as_str().ok_or(Fallback::Defer))
            .collect::<R<_>>()?,
        Some(_) => return Err(Fallback::Defer),
    };
    if let Some((code, message)) = range_refusal(range, !by.is_empty()) {
        return Err(Fallback::mongo(code, message));
    }
    let given = range.get("step").ok_or(Fallback::Defer)?;
    let step = match range.get("unit") {
        Some(Bson::String(unit)) => {
            Step::Date(unit.as_str(), whole_step(given).ok_or(Fallback::Defer)?)
        }
        _ => {
            let step = Num::number(given).ok_or(Fallback::Defer)?;
            Step::Number(step, step.negated()?)
        }
    };
    let mode = match range.get("bounds") {
        Some(Bson::Array(a)) => Mode::Range(value_of(&a[0], step)?, value_of(&a[1], step)?),
        Some(Bson::String(mode)) if mode == "partition" => Mode::Partition,
        _ => Mode::Full,
    };
    let budgets = memlimit::budgets();
    let filling = Filling {
        field: field.split('.').collect(),
        by,
        step,
        out: Vec::with_capacity(sorted.len()),
        reads: Vec::with_capacity(sorted.len()),
        seen: 0,
        table: Vec::new(),
        places: HashMap::new(),
        generated: 0,
        most: budgets.densify_docs,
        held: 0,
        budget: budgets.densify,
    };
    match mode {
        Mode::Full => filling.full(field, sorted),
        Mode::Partition => filling.ranged(field, sorted, None),
        Mode::Range(lo, hi) => filling.ranged(field, sorted, Some((lo, hi))),
    }
}

/// A partition seen: what its fillers carry, and the last value on its grid.
struct Partition {
    carry: Document,
    last: Num,
}

/// The size of a `Value` beside what it holds.
const VALUE_BYTES: usize = 16;

/// A fill under way.
struct Filling<'a> {
    field: Vec<&'a str>,
    by: Vec<&'a str>,
    step: Step<'a>,
    out: Vec<Document>,
    /// How many documents had been read when each of `out` was given.
    reads: Vec<usize>,
    seen: usize,
    /// In the order first seen.
    table: Vec<Partition>,
    places: HashMap<Vec<Option<GKey>>, usize>,
    /// The documents made, of the most that may be.
    generated: usize,
    most: usize,
    /// The bytes the partitions hold, of the most that they may.
    held: usize,
    budget: usize,
}

/// What a partition's key holds: each document the dotted paths `by` made is
/// a built one, and a value is as it was read.
fn built_held(key: &Document, by: &[&str]) -> usize {
    let mut built = Document::new();
    for path in by {
        let mut at = &mut built;
        let mut parts = path.split('.').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                at.insert(part, Bson::Null);
                break;
            }
            if !matches!(at.get(part), Some(Bson::Document(_))) {
                at.insert(part, Document::new());
            }
            let Some(Bson::Document(inner)) = at.get_mut(part) else {
                break;
            };
            at = inner;
        }
    }
    crate::docstore::produced_held(&Bson::Document(built), &Bson::Document(key.clone()))
}

impl Filling<'_> {
    fn give(&mut self, d: Document) {
        self.out.push(d);
        self.reads.push(self.seen);
    }

    /// A document made for a partition: what it carries, and the field. A
    /// dotted field is nested, beside what the partition carries there.
    fn filler(&mut self, carry: &Document, v: Num) -> R<()> {
        self.generated += 1;
        if self.generated > self.most {
            return Err(Fallback::mongo(
                5897900,
                format!(
                    "Generated {} documents in $densify, which is over the limit of {}. Increase \
                     the 'internalQueryMaxAllowedDensifyDocs' parameter to allow more generated \
                     documents",
                    self.generated, self.most
                ),
            )
            .exec());
        }
        if self.generated.is_multiple_of(1024) {
            crate::deadline::check()?;
        }
        let mut d = carry.clone();
        put(&mut d, &self.field, v.bson());
        self.give(d);
        Ok(())
    }

    /// The bytes a partition's row holds: its key and its value. The key is
    /// a document built a path at a time.
    fn row_bytes(&self, carry: &Document, last: Num) -> usize {
        let key = if self.by.is_empty() {
            0
        } else {
            built_held(carry, &self.by)
        };
        key + crate::docstore::held(&last.bson()) + 2 * VALUE_BYTES
    }

    fn within_budget(&self) -> R<()> {
        if self.held > self.budget {
            return Err(Fallback::mongo(
                6007200,
                format!("$densify exceeded memory limit of {}", self.budget),
            )
            .exec());
        }
        Ok(())
    }

    fn remember(&mut self, key: Vec<Option<GKey>>, carry: Document, last: Num) -> R<usize> {
        let at = self.table.len();
        self.held += self.row_bytes(&carry, last);
        self.table.push(Partition { carry, last });
        self.places.insert(key, at);
        self.within_budget()?;
        Ok(at)
    }

    fn set_last(&mut self, at: usize, last: Num) -> R<()> {
        let held = |v: Num| crate::docstore::held(&v.bson());
        self.held = self.held + held(last) - held(self.table[at].last);
        self.table[at].last = last;
        self.within_budget()
    }

    /// `bounds: "partition"` or explicit `[lo, hi]` bounds, over documents
    /// sorted by the partition fields and then the field. Each partition
    /// remembers the last value on its step grid; a document above the next
    /// grid value has the grid values below it made first; a document with
    /// the field missing or null passes through. With explicit bounds a
    /// partition's first document above `lo` starts the grid at `lo`,
    /// nothing is made at or above `hi`, and when the input is exhausted
    /// every partition is filled on to `hi` -- in the order the partitions
    /// were first seen, where mongod's is a hash table's and varies between
    /// runs. Without partition fields an explicit range is filled even over
    /// no documents.
    fn ranged(
        mut self,
        field: &str,
        sorted: Vec<Document>,
        range: Option<(Num, Num)>,
    ) -> R<Filled> {
        let step = self.step;
        if let (Some((lo, _)), true) = (range, self.by.is_empty()) {
            self.remember(Vec::new(), Document::new(), step.back(lo)?)?;
        }
        for d in sorted {
            self.seen += 1;
            let x = match paths::get_path(&d, field) {
                None | Some(Bson::Null) => {
                    self.give(d);
                    continue;
                }
                Some(v) => value_of(v, step)?,
            };
            let key = partition_key(&d, &self.by)?;
            let (at, last) = match self.places.get(&key).copied() {
                None => {
                    let carry = carry_of(&d, &self.by)?;
                    match range {
                        Some((lo, _)) if less(lo, x) => {
                            (self.remember(key, carry, lo)?, step.back(lo)?)
                        }
                        _ => {
                            self.remember(key, carry, x)?;
                            self.give(d);
                            continue;
                        }
                    }
                }
                Some(at) => {
                    let mut last = self.table[at].last;
                    if let Some((lo, hi)) = range {
                        if !less(last, hi) {
                            self.give(d);
                            continue;
                        }
                        if less(last, lo) {
                            last = step.back(lo)?;
                        }
                    }
                    if less(x, last) {
                        self.give(d);
                        continue;
                    }
                    (at, last)
                }
            };
            let mut next = step.fwd(last)?;
            if let Some((lo, _)) = range {
                if less(next, lo) {
                    next = lo;
                }
            }
            let past_end = range.is_some_and(|(_, hi)| !less(next, hi));
            if !less(next, x) || past_end {
                if equal(x, next) {
                    self.set_last(at, x)?;
                }
                self.give(d);
                continue;
            }
            let max = match range {
                Some((_, hi)) if !less(x, hi) => hi,
                _ => x,
            };
            let carry = self.table[at].carry.clone();
            let mut v = next;
            while less(v, max) {
                self.filler(&carry, v)?;
                self.set_last(at, v)?;
                v = step.fwd(v)?;
            }
            if equal(x, step.fwd(self.table[at].last)?) {
                self.set_last(at, x)?;
            }
            self.give(d);
        }
        self.seen += 1;
        // Explicit bounds only: each partition on to `hi`, exclusive.
        if let Some((lo, hi)) = range {
            for Partition { carry, last } in std::mem::take(&mut self.table) {
                let mut v = step.fwd(last)?;
                if less(last, lo) {
                    v = lo;
                }
                while less(v, hi) {
                    self.filler(&carry, v)?;
                    v = step.fwd(v)?;
                }
            }
        }
        Ok((self.out, self.reads))
    }

    /// `bounds: "full"`: every partition is filled across the whole input's
    /// range. The documents come in order of the field (a missing or null
    /// one passes through first), so the first value read is the minimum and
    /// the last the maximum, and each partition remembers the last value on
    /// its step grid. A partition's first document between the minimum and
    /// one step above it records the step BELOW the minimum, so the
    /// partition is filled from the minimum again at the end -- repeating
    /// that document's value when it is on the grid, as mongod does. The
    /// partitions are finished in the order they were first seen (mongod's
    /// order is a hash table's, and varies between runs).
    fn full(mut self, field: &str, sorted: Vec<Document>) -> R<Filled> {
        let step = self.step;
        let mut global: Option<(Num, Num)> = None;
        for d in sorted {
            self.seen += 1;
            let x = match paths::get_path(&d, field) {
                None | Some(Bson::Null) => {
                    self.give(d);
                    continue;
                }
                Some(v) => value_of(v, step)?,
            };
            let min = global.map_or(x, |(min, _)| min);
            global = Some((min, x));
            let key = partition_key(&d, &self.by)?;
            match self.places.get(&key).copied() {
                Some(at) => {
                    let last = self.table[at].last;
                    if !less(x, last) {
                        let carry = self.table[at].carry.clone();
                        let last = self.fill_up_to(&carry, last, x)?;
                        self.set_last(at, last)?;
                    }
                }
                None => {
                    let carry = carry_of(&d, &self.by)?;
                    let last = if !less(min, x) {
                        x
                    } else if less(step.fwd(min)?, x) {
                        let below = step.back(min)?;
                        self.fill_up_to(&carry, below, x)?
                    } else {
                        step.back(min)?
                    };
                    self.remember(key, carry, last)?;
                }
            }
            self.give(d);
        }
        self.seen += 1;
        // Each partition up to the maximum, inclusive.
        if let Some((min, max)) = global {
            for Partition { carry, last } in std::mem::take(&mut self.table) {
                let mut v = step.fwd(last)?;
                if less(v, min) {
                    v = min;
                }
                while !less(max, v) {
                    self.filler(&carry, v)?;
                    v = step.fwd(v)?;
                }
            }
        }
        Ok((self.out, self.reads))
    }

    /// Fills from the step after `last` up to `x`, not included, and returns
    /// the last value on the grid: `x` itself when it is on it.
    fn fill_up_to(&mut self, carry: &Document, last: Num, x: Num) -> R<Num> {
        let mut grid = last;
        let mut next = self.step.fwd(last)?;
        while less(next, x) {
            self.filler(carry, next)?;
            grid = next;
            next = self.step.fwd(next)?;
        }
        Ok(if equal(next, x) { x } else { grid })
    }
}

/// `v` at the path `at` of `d`, in the documents on the way to it.
fn put(d: &mut Document, at: &[&str], v: Bson) {
    match at {
        [] => {}
        [name] => {
            d.insert(*name, v);
        }
        [head, rest @ ..] => {
            if !matches!(d.get(*head), Some(Bson::Document(_))) {
                d.insert(*head, Document::new());
            }
            if let Some(Bson::Document(inner)) = d.get_mut(*head) {
                put(inner, rest, v);
            }
        }
    }
}

/// The partition fields of `doc`, as a filler carries them. mongod's
/// partition key is an object expression built from the paths
/// (`{a: {b: "$a.b"}}` for `a.b`), so a dotted field is nested, a missing
/// one is left out, and the objects around it stay (`{a: {}}`). Measured
/// 8.2.11, 2026-10-16; this wrote a literal `"a.b"` key, and a `null` for a
/// missing field.
fn carry_of(doc: &Document, fields: &[&str]) -> R<Document> {
    let mut carry = Document::new();
    for f in fields {
        let parts: Vec<&str> = f.split('.').collect();
        let mut at = &mut carry;
        for part in &parts[..parts.len() - 1] {
            if !matches!(at.get(*part), Some(Bson::Document(_))) {
                at.insert((*part).to_string(), Document::new());
            }
            let Some(Bson::Document(inner)) = at.get_mut(*part) else {
                return Err(Fallback::Defer);
            };
            at = inner;
        }
        if let Some(v) = paths::get_path(doc, f) {
            at.insert(parts[parts.len() - 1].to_string(), v.clone());
        }
    }
    Ok(carry)
}

/// The partition a document is in. A missing field and a null one are two
/// partitions, as the documents mongod keys them by differ.
fn partition_key(doc: &Document, fields: &[&str]) -> R<Vec<Option<GKey>>> {
    let mut key = Vec::with_capacity(fields.len());
    for f in fields {
        key.push(match paths::get_path(doc, f) {
            Some(v) => Some(gkey(v).map_err(|_| Fallback::Defer)?),
            None => None,
        });
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn run(spec: bson::Bson, docs: Vec<Document>) -> Vec<Document> {
        densify_stage(&spec, docs).expect("should not defer")
    }

    #[test]
    fn numeric_full_bounds() {
        let out = run(
            bson::bson!({"field": "v", "range": {"step": 2, "bounds": "full"}}),
            vec![doc! {"v": 0i32}, doc! {"v": 6i32}],
        );
        // fillers at 2, 4 between 0 and 6; originals kept.
        let vals: Vec<i32> = out.iter().map(|d| d.get_i32("v").unwrap()).collect();
        assert_eq!(vals, vec![0, 2, 4, 6]);
    }

    #[test]
    fn explicit_bounds_and_canon() {
        let out = run(
            bson::bson!({"field": "v", "range": {"step": 1, "bounds": [0, 3]}}),
            vec![doc! {"v": 1.0f64}],
        );
        // 0 (filler), 1.0 (original at cursor==1.0), 2 (filler); 3 excluded (< hi).
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].get("v"), Some(&Bson::Int32(0)));
        assert_eq!(out[1].get("v"), Some(&Bson::Double(1.0))); // original untouched
                                                               // A filler has the type of the sum it is: `1.0 + 1`.
        assert_eq!(out[2].get("v"), Some(&Bson::Double(2.0)));
    }

    #[test]
    fn partitioned() {
        let out = run(
            bson::bson!({
                "field": "v",
                "partitionByFields": ["g"],
                "range": {"step": 1, "bounds": "full"},
            }),
            vec![
                doc! {"_id": 1, "g": "a", "v": 0i32},
                doc! {"_id": 2, "g": "a", "v": 2i32},
                doc! {"_id": 3, "g": "b", "v": 5i32},
            ],
        );
        // Every partition is filled across the collection's range, 0..=5,
        // in mongod 8.2.11's order: `a` up to its 2, `b` from 0 up to its 5,
        // then `a` on to 5. A filler carries its partition's `g`.
        let got: Vec<(String, i32, bool)> = out
            .iter()
            .map(|d| {
                (
                    d.get_str("g").unwrap().to_string(),
                    d.get_i32("v").unwrap(),
                    d.contains_key("_id"),
                )
            })
            .collect();
        let want: Vec<(String, i32, bool)> = [
            ("a", 0, true),
            ("a", 1, false),
            ("a", 2, true),
            ("b", 0, false),
            ("b", 1, false),
            ("b", 2, false),
            ("b", 3, false),
            ("b", 4, false),
            ("b", 5, true),
            ("a", 3, false),
            ("a", 4, false),
            ("a", 5, false),
        ]
        .iter()
        .map(|(g, v, s)| (g.to_string(), *v, *s))
        .collect();
        assert_eq!(got, want);
    }

    /// mongod 8.2.11: a missing partition field and a null one are two
    /// partitions, and a filler leaves a missing field out.
    #[test]
    fn missing_and_null_partition_apart() {
        let out = run(
            bson::bson!({
                "field": "v",
                "partitionByFields": ["g"],
                "range": {"step": 1, "bounds": "full"},
            }),
            vec![
                doc! {"_id": 0, "v": 0},
                doc! {"_id": 1, "v": 3, "g": Bson::Null},
                doc! {"_id": 2, "v": 1, "g": Bson::Null},
            ],
        );
        assert_eq!(
            out,
            vec![
                doc! {"_id": 0, "v": 0},
                doc! {"_id": 2, "v": 1, "g": Bson::Null},
                doc! {"g": Bson::Null, "v": 0},
                doc! {"g": Bson::Null, "v": 1},
                doc! {"g": Bson::Null, "v": 2},
                doc! {"_id": 1, "v": 3, "g": Bson::Null},
                doc! {"v": 1},
                doc! {"v": 2},
                doc! {"v": 3},
            ]
        );
    }

    /// mongod 8.2.11: a dotted partition field is nested in a filler.
    #[test]
    fn a_dotted_partition_field_is_nested() {
        for bounds in ["full", "partition"] {
            let out = run(
                bson::bson!({
                    "field": "v",
                    "partitionByFields": ["a.b"],
                    "range": {"step": 1, "bounds": bounds},
                }),
                vec![
                    doc! {"_id": 0, "v": 0, "a": {"b": 1}},
                    doc! {"_id": 1, "v": 2, "a": {"b": 1}},
                ],
            );
            assert_eq!(out[1], doc! {"a": {"b": 1}, "v": 1}, "{bounds}");
        }
    }

    fn pv(out: &[Document]) -> Vec<(String, i32)> {
        out.iter()
            .map(|d| (d.get_str("p").unwrap().to_string(), d.get_i32("v").unwrap()))
            .collect()
    }

    fn pv_docs(rows: &[(&str, i32)]) -> Vec<Document> {
        rows.iter().map(|(p, v)| doc! {"p": *p, "v": *v}).collect()
    }

    /// mongod 8.2.11 (2026-10-16): partitions in key order, each by value.
    #[test]
    fn partition_bounds_emit_in_partition_order() {
        let out = run(
            bson::bson!({"field": "v", "partitionByFields": ["p"],
                         "range": {"step": 1, "bounds": "partition"}}),
            pv_docs(&[("c", 0), ("a", 3), ("c", 2), ("b", 1), ("a", 0)]),
        );
        let want = [
            ("a", 0),
            ("a", 1),
            ("a", 2),
            ("a", 3),
            ("b", 1),
            ("c", 0),
            ("c", 1),
            ("c", 2),
        ];
        assert_eq!(
            pv(&out),
            want.iter()
                .map(|(p, v)| (p.to_string(), *v))
                .collect::<Vec<_>>()
        );
    }

    /// mongod 8.2.11 (2026-10-16), `bounds: [-3, 4]`, step 2: off-grid
    /// documents keep their place, the grid starts at `lo`, and the tail up
    /// to `hi` comes after every document (mongod's tail order is a hash
    /// table's; this one is the partitions' first-seen order).
    #[test]
    fn explicit_bounds_follow_mongods_state_machine() {
        let out = run(
            bson::bson!({"field": "v", "partitionByFields": ["p"],
                         "range": {"step": 2, "bounds": [-3, 4]}}),
            pv_docs(&[("c", 0), ("a", 3), ("c", 2), ("a", 0), ("a", 7)]),
        );
        let want = [
            ("a", -3),
            ("a", -1),
            ("a", 0),
            ("a", 1),
            ("a", 3),
            ("a", 7),
            ("c", -3),
            ("c", -1),
            ("c", 0),
            ("c", 1),
            ("c", 2),
            ("c", 3),
        ];
        assert_eq!(
            pv(&out),
            want.iter()
                .map(|(p, v)| (p.to_string(), *v))
                .collect::<Vec<_>>()
        );
    }

    /// No partitions, an off-grid value: it is emitted in its place.
    #[test]
    fn an_off_grid_value_keeps_its_place() {
        let out = run(
            bson::bson!({"field": "v", "range": {"step": 1, "bounds": "full"}}),
            vec![doc! {"v": 0}, doc! {"v": 2.5}, doc! {"v": 4}],
        );
        let vals: Vec<f64> = out
            .iter()
            .map(|d| match d.get("v").unwrap() {
                Bson::Int32(i) => *i as f64,
                Bson::Double(f) => *f,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(vals, vec![0.0, 1.0, 2.0, 2.5, 3.0, 4.0]);
    }

    fn refused(spec: bson::Bson, docs: Vec<Document>) -> (i32, String) {
        let refused = densify_stage(&spec, docs).expect_err("should be refused");
        let (code, message) = refused.as_mongo().expect("a named refusal");
        (code, message.to_string())
    }

    #[test]
    fn a_value_that_is_neither_is_refused() {
        let spec =
            bson::bson!({"field": "t", "range": {"step": 1, "unit": "day", "bounds": "full"}});
        for v in [Bson::String("x".into()), Bson::Boolean(true)] {
            assert_eq!(refused(spec.clone(), vec![doc! {"t": v}]).0, 5733201);
        }
    }

    /// mongod 8.2.11 (2027-01-02): a filler has the type `$add` gives.
    #[test]
    fn a_filler_has_the_type_its_sum_has() {
        let dec = |s: &str| Bson::Decimal128(s.parse().unwrap());
        // A value past the filler, so that one is made.
        let sum = |v: &Bson, by: f64| match v {
            Bson::Int32(n) => f64::from(*n) + by,
            Bson::Int64(n) => *n as f64 + by,
            Bson::Double(n) => n + by,
            other => {
                other
                    .to_string()
                    .trim_matches('"')
                    .parse::<f64>()
                    .unwrap_or(7.0)
                    + by
            }
        };
        for (from, step, want) in [
            (Bson::Int32(1), Bson::Int32(1), Bson::Int32(2)),
            (Bson::Int32(1), Bson::Int64(1), Bson::Int64(2)),
            (Bson::Int32(1), Bson::Double(1.0), Bson::Double(2.0)),
            (Bson::Int32(1), dec("1"), dec("2")),
            (Bson::Double(1.0), Bson::Int32(1), Bson::Double(2.0)),
            (Bson::Double(5.0), dec("1"), dec("6.00000000000000")),
            (dec("1.0"), Bson::Int32(1), dec("2.0")),
            (Bson::Int32(i32::MAX), Bson::Int32(1), Bson::Int64(1 << 31)),
        ] {
            let out = run(
                bson::bson!({"field": "v", "range": {"step": step, "bounds": "full"}}),
                vec![doc! {"v": from.clone()}, doc! {"v": sum(&want, 1.0)}],
            );
            assert_eq!(out[1].get("v"), Some(&want));
        }
    }

    #[test]
    fn a_dotted_field_is_nested_beside_its_partition() {
        let out = run(
            bson::bson!({"field": "x.y", "partitionByFields": ["x.q"],
                         "range": {"step": 1, "bounds": "partition"}}),
            vec![doc! {"x": {"q": 3, "y": 0}}, doc! {"x": {"q": 3, "y": 2}}],
        );
        assert_eq!(out[1], doc! {"x": {"q": 3, "y": 1}});
    }

    /// What may be made, and held (mongod 8.2.11, 2027-01-02).
    #[test]
    fn the_limits_are_mongods() {
        let spec = bson::bson!({"field": "v", "range": {"step": 1, "bounds": "full"}});
        let docs = || vec![doc! {"v": 0}, doc! {"v": 5}];
        let mut budgets = memlimit::budgets();
        budgets.densify_docs = 3;
        {
            let _scope = memlimit::with_budgets(budgets);
            assert_eq!(
                refused(spec.clone(), docs()),
                (
                    5897900,
                    "Generated 4 documents in $densify, which is over the limit of 3. Increase \
                     the 'internalQueryMaxAllowedDensifyDocs' parameter to allow more generated \
                     documents"
                        .to_string()
                )
            );
        }
        budgets.densify_docs = 500_000;
        let most = |spec: &Bson, docs: Vec<Document>| {
            (1..4000)
                .find(|n| {
                    let mut b = budgets;
                    b.densify = *n;
                    let _scope = memlimit::with_budgets(b);
                    densify_stage(spec, docs.clone()).is_ok()
                })
                .unwrap()
        };
        assert_eq!(most(&spec, docs()), 32);
        assert_eq!(
            most(
                &spec,
                vec![doc! {"v": Bson::Decimal128("1".parse().unwrap())}]
            ),
            64
        );
        let by = |fields: &[&str]| {
            bson::bson!({"field": "v", "partitionByFields": fields.to_vec(),
                         "range": {"step": 1, "bounds": "partition"}})
        };
        assert_eq!(most(&by(&["g"]), vec![doc! {"v": 1, "g": 1}]), 269);
        assert_eq!(
            most(
                &by(&["g"]),
                vec![doc! {"v": 1, "g": 1}, doc! {"v": 1, "g": 2}]
            ),
            538
        );
        assert_eq!(
            most(
                &by(&["g", "h", "i"]),
                vec![doc! {"v": 1, "g": 1, "h": 1, "i": 1}]
            ),
            269
        );
        assert_eq!(
            most(&by(&["g"]), vec![doc! {"v": 1, "g": "x".repeat(100)}]),
            393
        );
        assert_eq!(most(&by(&["a.b"]), vec![doc! {"v": 1, "a": {"b": 1}}]), 506);
        assert_eq!(most(&by(&["g"]), vec![doc! {"v": 1}]), 269);
    }

    #[test]
    fn a_range_is_refused_in_mongods_order() {
        let code = |range: Document| range_refusal(&range, false).map(|(code, _)| code);
        let at = bson::DateTime::from_millis(0);
        for (range, want) in [
            (doc! {"step": -1, "bounds": [1, 2, 3]}, Some(5733401)),
            (
                doc! {"step": 1.5, "unit": "day", "bounds": "x"},
                Some(6586400),
            ),
            (doc! {"step": 1, "bounds": 5}, Some(5733404)),
            (doc! {"step": 1, "bounds": "x"}, Some(5946802)),
            (doc! {"step": 1, "bounds": "partition"}, Some(5733408)),
            (doc! {"step": 1, "bounds": [1]}, Some(5733403)),
            (doc! {"step": 1, "bounds": [3, 1]}, Some(5733402)),
            (doc! {"step": 1, "bounds": [1, "a"]}, Some(5733406)),
            (doc! {"step": 1, "bounds": [Bson::Null, 1]}, Some(5946800)),
            (doc! {"step": 1, "bounds": [1, 3.0]}, Some(5876900)),
            (doc! {"step": 1_i64, "bounds": [1, 3]}, Some(5876900)),
            (doc! {"step": 1, "bounds": [at, at]}, Some(5733410)),
            (
                doc! {"step": 1, "unit": "day", "bounds": [1, "a"]},
                Some(5733409),
            ),
            (doc! {"step": 1, "unit": "day", "bounds": [at, at]}, None),
            (doc! {"step": 1, "bounds": [1, 3]}, None),
            (doc! {"step": 1, "bounds": "full"}, None),
        ] {
            assert_eq!(code(range.clone()), want, "{range}");
        }
    }
}
