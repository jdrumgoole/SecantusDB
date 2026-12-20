//! `$densify`. Fills gaps between consecutive values of a numeric or date
//! field, per partition, at every `step` strictly between the bounds.
//!
//! A numeric densify has no `range.unit`; a date densify has one, and steps
//! as mongod's `DensifyValue::increment` does: `$dateAdd` of `step` units to
//! the PREVIOUS value, so a month step from 31 October gives 30 November,
//! 30 December, 30 January, 28 February (measured 8.2.11, 2026-12-20; date
//! densify was refused before then). A value of the other kind is 6053600 and
//! one that is neither a number nor a date 5733201. A partition key we
//! cannot canonicalise defers, as does an explicit `bounds` range that would
//! emit > 1M fillers.
//!
//! The arithmetic mirrors Python exactly: the cursor is an int while `lo`/`step`
//! are ints (so `int + int` stays int) and widens to f64 once a float enters,
//! and `_densify_canon` collapses an integer-valued float filler back to an int.
//! Partitions are keyed by the shared `group::GKey`. Every bounds mode runs
//! mongod's own `$_internalDensify` state machine over the input in mongod's
//! order (`full_partitioned` / `range_partitioned`).

use std::cmp::Ordering;

use bson::{Bson, Document};

use crate::fallback::Fallback;
use crate::group::{gkey, GKey};
use crate::numeric::{self, int_to_bson, NumVal};
use crate::paths;

/// Carries `Fallback` rather than `()` so an error the expression engine NAMED
/// survives to the client instead of being flattened into the generic
/// "not supported by the Rust server". `Fallback::Defer` is the same
/// "cannot reproduce this" signal the unit `()` used to be.
type R<T> = Result<T, Fallback>;

/// Defensive cap so a pathological "full"-bounds range can't OOM / hang the
/// extension; we defer to Python rather than emit more than this.
const MAX_FILLERS: usize = 1_000_000;

#[derive(Clone, Copy)]
enum Num {
    Int(i128),
    Float(f64),
    /// A date, as milliseconds since the epoch.
    Date(i64),
}

/// `range.step`, with its `range.unit` when the densify is over dates.
#[derive(Clone, Copy)]
enum Step<'a> {
    Num(Num),
    Date(&'a str, i128),
}

impl Step<'_> {
    /// The value one step on. A date past what a date holds stops at the
    /// last one, which ends every loop that compares against a bound.
    fn fwd(self, v: Num) -> Num {
        match (self, v) {
            (Step::Num(step), v) => add(v, step),
            (Step::Date(unit, n), Num::Date(at)) => {
                Num::Date(crate::expressions::shift_date(at, unit, n).unwrap_or(i64::MAX))
            }
            (Step::Date(..), v) => v,
        }
    }

    /// The value one step back.
    fn back(self, v: Num) -> Num {
        match (self, v) {
            (Step::Num(Num::Int(y)), Num::Int(x)) => Num::Int(x - y),
            (Step::Num(step), v) => Num::Float(to_f64(v) - to_f64(step)),
            (Step::Date(unit, n), Num::Date(at)) => {
                Num::Date(crate::expressions::shift_date(at, unit, -n).unwrap_or(i64::MIN))
            }
            (Step::Date(..), v) => v,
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
    match (v, step) {
        (Bson::DateTime(at), Step::Date(..)) => Ok(Num::Date(at.timestamp_millis())),
        (Bson::DateTime(_), Step::Num(_)) => Err(mixed("date", "does not have")),
        (v, Step::Num(_)) => num_of(v).ok_or_else(not_densifiable),
        (v, Step::Date(..)) => match num_of(v) {
            Some(_) => Err(mixed("numeric", "has")),
            None => Err(not_densifiable()),
        },
    }
}

fn not_densifiable() -> Fallback {
    Fallback::mongo(5733201, "Densify field type must be numeric or a date").exec()
}

/// Numeric view of a BSON value (bool as 0/1, matching Python's `int`
/// hierarchy). `None` for non-numbers and NaN (which defers).
fn num_of(v: &Bson) -> Option<Num> {
    match v {
        Bson::Int32(n) => Some(Num::Int(*n as i128)),
        Bson::Int64(n) => Some(Num::Int(*n as i128)),
        Bson::Boolean(b) => Some(Num::Int(i128::from(*b))),
        Bson::Double(d) if !d.is_nan() => Some(Num::Float(*d)),
        _ => None,
    }
}

/// Python `a + b` preserving the int-vs-float distinction.
fn add(a: Num, b: Num) -> Num {
    match (a, b) {
        (Num::Int(x), Num::Int(y)) => Num::Int(x + y),
        (Num::Int(x), Num::Float(y)) => Num::Float(x as f64 + y),
        (Num::Float(x), Num::Int(y)) => Num::Float(x + y as f64),
        (Num::Float(x), Num::Float(y)) => Num::Float(x + y),
        // A date takes its step through `Step::fwd`.
        (a, _) => a,
    }
}

fn numval(n: Num) -> NumVal {
    match n {
        Num::Int(i) => numeric::from_int(i),
        Num::Float(f) => numeric::from_f64(f),
        Num::Date(at) => numeric::from_int(i128::from(at)),
    }
}

fn to_f64(n: Num) -> f64 {
    match n {
        Num::Int(i) => i as f64,
        Num::Float(f) => f,
        Num::Date(at) => at as f64,
    }
}

/// Dates compare with dates and numbers with numbers; a densify holds one
/// kind only (`value_of`).
fn cmp(a: Num, b: Num) -> Option<Ordering> {
    match (a, b) {
        (Num::Date(x), Num::Date(y)) => Some(x.cmp(&y)),
        (Num::Date(_), _) | (_, Num::Date(_)) => None,
        _ => numeric::cmp(&numval(a), &numval(b)),
    }
}

/// `_densify_canon` + BSON encoding: an integer-valued float collapses to an
/// int (`2.0 -> 2`); width chosen by magnitude (int32/int64, else defer).
fn canon_to_bson(n: Num) -> R<Bson> {
    let n = match n {
        Num::Float(f) if f.is_finite() && f.fract() == 0.0 => Num::Int(f as i128),
        other => other,
    };
    match n {
        Num::Int(i) => int_to_bson(i).ok_or(Fallback::Defer),
        Num::Float(f) => Ok(Bson::Double(f)),
        Num::Date(at) => Ok(Bson::DateTime(bson::DateTime::from_millis(at))),
    }
}

pub fn densify_stage(spec: &Bson, docs: &[Document]) -> R<Vec<Document>> {
    let Bson::Document(s) = spec else {
        return Err(Fallback::Defer);
    };
    let Some(Bson::String(field)) = s.get("field") else {
        return Err(Fallback::Defer);
    };
    let Some(Bson::Document(range_spec)) = s.get("range") else {
        return Err(Fallback::Defer);
    };
    // `unit` present (and not null) makes it a date densify. The command
    // layer has refused an unknown unit and a fractional step by name.
    let unit: Option<&str> = match range_spec.get("unit") {
        None | Some(Bson::Null) => None,
        Some(Bson::String(u)) => Some(u.as_str()),
        Some(_) => return Err(Fallback::Defer),
    };
    // A bool step is "wrong type" (Python raises 14) — don't let num_of coerce it.
    if matches!(range_spec.get("step"), Some(Bson::Boolean(_))) {
        return Err(Fallback::Defer);
    }
    let step = match unit {
        None => {
            let Some(step) = range_spec.get("step").and_then(num_of) else {
                return Err(Fallback::Defer);
            };
            if cmp(step, Num::Int(0)) != Some(Ordering::Greater) {
                return Err(Fallback::Defer); // step must be > 0 (5733401)
            }
            Step::Num(step)
        }
        Some(unit) => {
            let whole = match range_spec.get("step") {
                Some(Bson::Int32(n)) => Some(i128::from(*n)),
                Some(Bson::Int64(n)) => Some(i128::from(*n)),
                Some(Bson::Double(d)) if d.fract() == 0.0 && d.abs() < 9.0e18 => Some(*d as i128),
                Some(Bson::Decimal128(d)) => d.to_string().parse::<i128>().ok(),
                _ => None,
            };
            match whole {
                Some(n) if n > 0 => Step::Date(unit, n),
                _ => return Err(Fallback::Defer),
            }
        }
    };

    // bounds: the string "full"/"partition", or an ascending two-element
    // array of numbers (no unit) or dates (a unit); the command layer names
    // the other shapes (5733402 / 5733409 / 5733410).
    let bounds_pair: Option<(Num, Num)> = match range_spec.get("bounds") {
        None | Some(Bson::Null) => None,
        Some(Bson::String(s)) if s == "full" || s == "partition" => None,
        Some(Bson::Array(a)) if a.len() == 2 => match (&a[0], &a[1], step) {
            (Bson::DateTime(lo), Bson::DateTime(hi), Step::Date(..)) => {
                let (lo, hi) = (lo.timestamp_millis(), hi.timestamp_millis());
                if lo > hi {
                    return Err(Fallback::Defer);
                }
                Some((Num::Date(lo), Num::Date(hi)))
            }
            (_, _, Step::Date(..)) => return Err(Fallback::Defer),
            (lo, hi, Step::Num(_)) => {
                if matches!(lo, Bson::Boolean(_)) || matches!(hi, Bson::Boolean(_)) {
                    return Err(Fallback::Defer); // bool bounds element -> 5733402
                }
                match (num_of(lo), num_of(hi)) {
                    (Some(lo), Some(hi)) => {
                        if cmp(lo, hi) == Some(Ordering::Greater) {
                            return Err(Fallback::Defer); // not strictly ascending
                        }
                        Some((lo, hi))
                    }
                    _ => return Err(Fallback::Defer),
                }
            }
        },
        _ => return Err(Fallback::Defer), // bad string / wrong-length array / other type
    };

    // 1M filler cap on explicit numeric bounds (the loops count a date's).
    if let (Some((lo, hi)), Step::Num(step)) = (bounds_pair, step) {
        let stepf = to_f64(step);
        if stepf != 0.0 && (to_f64(hi) - to_f64(lo)) / stepf > MAX_FILLERS as f64 {
            return Err(Fallback::Defer);
        }
    }

    let partition_fields: Vec<&str> = match s.get("partitionByFields") {
        None | Some(Bson::Null) => Vec::new(),
        Some(Bson::Array(a)) => {
            let mut v = Vec::with_capacity(a.len());
            for x in a {
                match x {
                    Bson::String(f) => v.push(f.as_str()),
                    _ => return Err(Fallback::Defer),
                }
            }
            v
        }
        Some(_) => return Err(Fallback::Defer),
    };

    if matches!(range_spec.get("bounds"), Some(Bson::String(b)) if b == "full") {
        return full_partitioned(field, docs, step, &partition_fields);
    }

    // mongod runs the other two modes as `{$sort: {<partition fields>: 1,
    // <field>: 1}}` followed by `$_internalDensify` (its explain shows the
    // SORT, measured 8.2.11, 2026-10-16), so the partitions come out in the
    // order of their key and each one in the order of its field.
    let mut sort_spec = Document::new();
    for f in &partition_fields {
        sort_spec.insert((*f).to_string(), 1);
    }
    sort_spec.insert(field.clone(), 1);
    let sorted = crate::aggregate::sort_stage(docs.to_vec(), &Bson::Document(sort_spec))?;
    range_partitioned(field, &sorted, step, bounds_pair, &partition_fields)
}

/// `bounds: "partition"` or explicit `[lo, hi]` bounds, over documents already
/// sorted by the partition fields and then the field. A transcription of
/// mongod 8.2's `DocumentSourceInternalDensify` for those cases
/// (`src/mongo/db/pipeline/document_source_densify.cpp`): each partition
/// remembers the last value on its step grid; a document above the next grid
/// value has the grid values below it generated first; a document with the
/// field missing or null passes through. With explicit bounds a partition's
/// first document above `lo` starts the grid at `lo`, nothing is generated at
/// or above `hi`, and when the input is exhausted every partition is filled on
/// to `hi` -- in the order the partitions were first seen, where mongod's is a
/// hash table's and varies between runs. Without partition fields an explicit
/// range is filled even over no documents.
fn range_partitioned(
    field: &str,
    sorted: &[Document],
    step: Step,
    range: Option<(Num, Num)>,
    partition_fields: &[&str],
) -> R<Vec<Document>> {
    let less = |a: Num, b: Num| cmp(a, b) == Some(Ordering::Less);
    let equal = |a: Num, b: Num| cmp(a, b) == Some(Ordering::Equal);
    let sub = |a: Num| step.back(a);
    let mut generated = 0usize;
    let mut filler = |carry: &Document, v: Num| -> R<Document> {
        generated += 1;
        if generated > MAX_FILLERS {
            return Err(Fallback::Defer);
        }
        let mut d = carry.clone();
        d.insert(field.to_string(), canon_to_bson(v)?);
        Ok(d)
    };
    // Per partition, in the order first seen: its key, the partition values
    // a filler carries, and the last value on its grid.
    let mut table: Vec<(Vec<Option<GKey>>, Document, Num)> = Vec::new();
    if let (Some((lo, _)), true) = (range, partition_fields.is_empty()) {
        table.push((Vec::new(), Document::new(), sub(lo)));
    }
    let mut out: Vec<Document> = Vec::new();
    for d in sorted {
        let x = match paths::get_path(d, field) {
            None | Some(Bson::Null) => {
                out.push(d.clone());
                continue;
            }
            Some(v) => value_of(v, step)?,
        };
        let key = partition_key(d, partition_fields)?;
        let carry = carry_of(d, partition_fields)?;
        let (at, last) = match table.iter().position(|(k, _, _)| *k == key) {
            // `checkFirstDocAgainstRangeStart`.
            None => match range {
                Some((lo, _)) if less(lo, x) => {
                    table.push((key, carry.clone(), lo));
                    (table.len() - 1, sub(lo))
                }
                _ => {
                    table.push((key, carry, x));
                    out.push(d.clone());
                    continue;
                }
            },
            Some(at) => {
                let mut last = table[at].2;
                if let Some((lo, hi)) = range {
                    if !less(last, hi) {
                        out.push(d.clone());
                        continue;
                    }
                    if less(last, lo) {
                        last = sub(lo);
                    }
                }
                if less(x, last) {
                    out.push(d.clone());
                    continue;
                }
                (at, last)
            }
        };
        // `handleNeedGen`.
        let mut next = step.fwd(last);
        if let Some((lo, _)) = range {
            if less(next, lo) {
                next = lo;
            }
        }
        let past_end = range.is_some_and(|(_, hi)| !less(next, hi));
        if !less(next, x) || past_end {
            if equal(x, next) {
                table[at].2 = x;
            }
            out.push(d.clone());
            continue;
        }
        let max = match range {
            Some((_, hi)) if !less(x, hi) => hi,
            _ => x,
        };
        let mut v = next;
        while less(v, max) {
            out.push(filler(&carry, v)?);
            table[at].2 = v;
            v = step.fwd(v);
        }
        if equal(x, step.fwd(table[at].2)) {
            table[at].2 = x;
        }
        out.push(d.clone());
    }
    // `finishDensifyingPartitionedInputHelper`, explicit bounds only: each
    // partition on to `hi`, exclusive.
    if let Some((lo, hi)) = range {
        for (_, carry, last) in &table {
            let mut v = step.fwd(*last);
            if less(*last, lo) {
                v = lo;
            }
            while less(v, hi) {
                out.push(filler(carry, v)?);
                v = step.fwd(v);
            }
        }
    }
    Ok(out)
}

/// `bounds: "full"` with `partitionByFields`: every partition is filled
/// across the whole collection's range. A transcription of mongod 8.2's
/// `DocumentSourceInternalDensify` for that case
/// (`src/mongo/db/pipeline/document_source_densify.cpp`): the documents are
/// read in order of the field (stably; a missing or null field passes
/// through first), the first value read is the global minimum and the last
/// the maximum, and each partition remembers the last value on its step
/// grid. A partition's first document between the minimum and one step
/// above it records the step BELOW the minimum, so the partition is filled
/// from the minimum again at the end -- repeating that document's value
/// when it is on the grid, as mongod does. The partitions are finished in
/// the order they were first seen (mongod's order is a hash table's, and
/// varies between runs).
fn full_partitioned(
    field: &str,
    docs: &[Document],
    step: Step,
    partition_fields: &[&str],
) -> R<Vec<Document>> {
    let mut sorted: Vec<(Option<Num>, &Document)> = Vec::with_capacity(docs.len());
    for d in docs {
        let v = match paths::get_path(d, field) {
            None | Some(Bson::Null) => None,
            Some(v) => Some(value_of(v, step)?),
        };
        sorted.push((v, d));
    }
    sorted.sort_by(|(a, _), (b, _)| match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(x), Some(y)) => cmp(*x, *y).unwrap_or(Ordering::Equal),
    });
    let less = |a: Num, b: Num| cmp(a, b) == Some(Ordering::Less);
    let sub = |a: Num| step.back(a);
    let filler = |carry: &Document, v: Num| -> R<Document> {
        let mut d = carry.clone();
        d.insert(field.to_string(), canon_to_bson(v)?);
        Ok(d)
    };
    // Per partition, in the order first seen: its key, the partition values
    // a filler carries, and the last value on its grid.
    let mut table: Vec<(Vec<Option<GKey>>, Document, Num)> = Vec::new();
    let mut out: Vec<Document> = Vec::new();
    let mut global: Option<(Num, Num)> = None;
    for (v, d) in sorted {
        let Some(x) = v else {
            out.push(d.clone());
            continue;
        };
        let (min, max) = match global {
            Some((min, _)) => (min, x),
            None => (x, x),
        };
        global = Some((min, max));
        let key = partition_key(d, partition_fields)?;
        let carry = carry_of(d, partition_fields)?;
        // `handleNeedGen`: fill from the step after `from` up to (not
        // including) `x`, then the document. Returns the partition's grid
        // value: the last one generated, or `x` when it is on the grid.
        let need_gen = |from: Num, mut grid: Num, out: &mut Vec<Document>| -> R<Num> {
            let mut next = step.fwd(from);
            let mut generated = 0usize;
            while less(next, x) {
                generated += 1;
                if generated > MAX_FILLERS {
                    return Err(Fallback::Defer);
                }
                out.push(filler(&carry, next)?);
                grid = next;
                next = step.fwd(next);
            }
            if cmp(next, x) == Some(Ordering::Equal) {
                grid = x;
            }
            out.push(d.clone());
            Ok(grid)
        };
        match table.iter().position(|(k, _, _)| *k == key) {
            Some(at) => {
                let l = table[at].2;
                if less(x, l) {
                    out.push(d.clone());
                } else {
                    table[at].2 = need_gen(l, l, &mut out)?;
                }
            }
            None => {
                // `checkFirstDocAgainstRangeStart`, the full case.
                let grid = if less(min, x) && less(step.fwd(min), x) {
                    need_gen(sub(min), sub(min), &mut out)?
                } else if less(min, x) {
                    out.push(d.clone());
                    sub(min)
                } else {
                    out.push(d.clone());
                    x
                };
                table.push((key, carry.clone(), grid));
            }
        }
    }
    // `finishDensifyingPartitionedInputHelper`: each partition up to the
    // maximum, inclusive.
    if let Some((min, max)) = global {
        for (_, carry, last) in &table {
            let mut v = step.fwd(*last);
            if less(v, min) {
                v = min;
            }
            let mut generated = 0usize;
            while !less(max, v) {
                generated += 1;
                if generated > MAX_FILLERS {
                    return Err(Fallback::Defer);
                }
                out.push(filler(carry, v)?);
                v = step.fwd(v);
            }
        }
    }
    Ok(out)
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
        densify_stage(&spec, &docs).expect("should not defer")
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
        assert_eq!(out[2].get("v"), Some(&Bson::Int32(2)));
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

    #[test]
    fn date_unit_defers() {
        assert!(densify_stage(
            &bson::bson!({"field": "t", "range": {"step": 1, "unit": "day", "bounds": "full"}}),
            &[doc! {"t": "x"}]
        )
        .is_err());
    }

    #[test]
    fn huge_explicit_bounds_defers() {
        assert!(densify_stage(
            &bson::bson!({"field": "v", "range": {"step": 1, "bounds": [0i64, 5_000_000i64]}}),
            &[doc! {"v": 0i32}]
        )
        .is_err());
    }
}
