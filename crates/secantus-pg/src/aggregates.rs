//! The aggregates beyond the basic family: the transition steps of variance
//! and standard deviation, the float8 regression family and `bit_and` /
//! `bit_or` / `bit_xor` (held by `agg_state`), and, computed from a group's
//! values, `json[b]_agg` / `json[b]_object_agg` and the ordered-set (`percentile_cont`,
//! `percentile_disc`, `mode`) and hypothetical-set (`rank`, `dense_rank`,
//! `percent_rank`, `cume_dist` `WITHIN GROUP`) aggregates.
//!
//! Each transcribes PostgreSQL 14's accumulator and final function rather
//! than a textbook formula, because the digits are the answer a client
//! compares: `float8_accum` / `float8_regr_accum` are the Youngs-Cramer
//! update (not the naive sum of squares, which rounds differently), and an
//! integer or numeric `variance` is EXACT numeric at `select_div_scale`.

use std::cmp::Ordering;

use bson::{Bson, Document};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};
use secantus_pgplan::json::Json;
use secantus_pgplan::{AggFunc, AggItem, OrderKey};

fn user_error(code: &str, msg: String) -> PgWireError {
    PgWireError::UserError(Box::new(ErrorInfo::new("ERROR".into(), code.into(), msg)))
}

pub(crate) fn as_f64(v: &Bson) -> Option<f64> {
    match v {
        Bson::Int32(i) => Some(f64::from(*i)),
        Bson::Int64(i) => Some(*i as f64),
        Bson::Double(d) => Some(*d),
        Bson::Boolean(_) | Bson::Null => None,
        other => secantus_pgplan::numeric::numeric_text(other)
            .or_else(|| match other {
                Bson::String(s) => Some(s.clone()),
                _ => None,
            })
            .and_then(|t| t.trim().parse::<f64>().ok()),
    }
}

fn float_bson(v: f64) -> Bson {
    Bson::Double(v)
}

pub(crate) fn numeric_bson(text: &str) -> Bson {
    secantus_pgplan::numeric::numeric_bson(text)
}

/// Is this one of the aggregates computed here?
pub(crate) fn is_extended(f: AggFunc) -> bool {
    !matches!(
        f,
        AggFunc::CountStar
            | AggFunc::Count
            | AggFunc::Sum
            | AggFunc::Min
            | AggFunc::Max
            | AggFunc::ArrayAgg
            | AggFunc::BoolAnd
            | AggFunc::BoolOr
            | AggFunc::Avg
            | AggFunc::StringAgg
    )
}

/// Compute one of the extended aggregates over the group's rows, FILTER
/// and ordering already applied by the caller.
pub(crate) fn compute(item: &AggItem, rows: &[Document]) -> PgWireResult<Bson> {
    let field = item.field.as_deref().unwrap_or("");
    let get = |d: &Document, f: &str| d.get(f).cloned().unwrap_or(Bson::Null);
    let non_null: Vec<Bson> = rows
        .iter()
        .map(|d| get(d, field))
        .filter(|v| *v != Bson::Null)
        .collect();
    match item.func {
        AggFunc::JsonAgg | AggFunc::JsonbAgg => {
            if rows.is_empty() {
                return Ok(Bson::Null);
            }
            let ty = item.source_type.as_deref().unwrap_or("text");
            let items: Vec<Json> = rows.iter().map(|d| to_json(&get(d, field), ty)).collect();
            Ok(Bson::String(if item.func == AggFunc::JsonbAgg {
                secantus_pgplan::json::render_jsonb(&Json::Array(items))
            } else {
                let parts: Vec<String> =
                    rows.iter().map(|d| json_text(&get(d, field), ty)).collect();
                format!("[{}]", parts.join(", "))
            }))
        }
        AggFunc::JsonObjectAgg | AggFunc::JsonbObjectAgg => {
            if rows.is_empty() {
                return Ok(Bson::Null);
            }
            let field2 = item.field2.as_deref().unwrap_or("");
            let vty = item.source_type2.as_deref().unwrap_or("text");
            let mut pairs: Vec<(String, Bson)> = Vec::new();
            for d in rows {
                let k = get(d, field);
                if k == Bson::Null {
                    return Err(user_error("22023", "field name must not be null".into()));
                }
                pairs.push((secantus_pgplan::value_text(&k), get(d, field2)));
            }
            Ok(Bson::String(if item.func == AggFunc::JsonbObjectAgg {
                let obj = Json::Object(
                    pairs
                        .iter()
                        .map(|(k, v)| (k.clone(), to_json(v, vty)))
                        .collect(),
                );
                secantus_pgplan::json::render_jsonb(&obj)
            } else {
                let parts: Vec<String> = pairs
                    .iter()
                    .map(|(k, v)| {
                        format!(
                            "{} : {}",
                            secantus_pgplan::json::render_jsonb(&Json::Str(k.clone())),
                            json_text(v, vty)
                        )
                    })
                    .collect();
                format!("{{ {} }}", parts.join(", "))
            }))
        }
        AggFunc::RangeAgg => {
            let ty = item.source_type.as_deref().unwrap_or_default();
            secantus_pgplan::range_ops::range_agg(&non_null, ty)
                .map_err(|e| crate::PgHandler::err(&e))
        }
        // Every other aggregate has a transition state (`agg_state`).
        f => Err(crate::PgHandler::err(&secantus_pgplan::Error::Internal(
            format!("{f:?} is not computed from its rows"),
        ))),
    }
}

/// An ordered-set or hypothetical-set aggregate's final function: `next`
/// hands over its `n` WITHIN GROUP rows in order (for the former, those
/// whose value is not NULL), which are read once and not held.
pub(crate) fn ordered_set(
    item: &AggItem,
    n: usize,
    next: &mut dyn FnMut() -> PgWireResult<Option<Document>>,
) -> PgWireResult<Bson> {
    let field = item.field.as_deref().unwrap_or("");
    let get = |d: &Document| d.get(field).cloned().unwrap_or(Bson::Null);
    match item.func {
        AggFunc::Mode => {
            // `mode_final`: the most frequent value, the first such in
            // sort order.
            // Two values are one under the sort's equality: under a
            // collation, where their sort keys are equal (a key and a
            // compared text are each equal exactly when the collation
            // calls the texts equal).
            let key_field = collation_key_field(item);
            let mut best: Option<(Bson, usize)> = None;
            let mut run: Option<(Bson, Bson, usize)> = None;
            loop {
                let value = next()?.map(|d| {
                    let v = get(&d);
                    let key = match key_field {
                        Some(f) => d.get(f).cloned().unwrap_or(Bson::Null),
                        None => v.clone(),
                    };
                    (v, key)
                });
                if let (Some((_, held, count)), Some((_, key))) = (run.as_mut(), &value) {
                    let same = match key_field {
                        Some(_) => held == key,
                        None => secantus_pgplan::compare_values(held, key) == Some(Ordering::Equal),
                    };
                    if same {
                        *count += 1;
                        continue;
                    }
                }
                if let Some((v, _, count)) = run.take() {
                    if best.as_ref().is_none_or(|(_, most)| count > *most) {
                        best = Some((v, count));
                    }
                }
                match value {
                    Some((v, key)) => run = Some((v, key, 1)),
                    None => return Ok(best.map_or(Bson::Null, |(v, _)| v)),
                }
            }
        }
        AggFunc::PercentileCont | AggFunc::PercentileDisc => {
            let Some(direct) = item.direct.first() else {
                return Ok(Bson::Null);
            };
            let fraction = |p: &Bson| -> PgWireResult<Option<f64>> {
                match as_f64(p) {
                    Some(f) if !(0.0..=1.0).contains(&f) => Err(user_error(
                        "22003",
                        format!("percentile value {} is not between 0 and 1", g_format(f)),
                    )),
                    f => Ok(f),
                }
            };
            let fractions = match direct {
                Bson::Null => return Ok(Bson::Null),
                // No rows is NULL before an array's fractions are looked at.
                Bson::Array(_) if n == 0 => return Ok(Bson::Null),
                Bson::Array(fracs) => fracs
                    .iter()
                    .map(fraction)
                    .collect::<PgWireResult<Vec<_>>>()?,
                p => vec![fraction(p)?],
            };
            if n == 0 {
                return Ok(Bson::Null);
            }
            let cont = item.func == AggFunc::PercentileCont;
            // The rows a fraction reads, by position.
            let reads = |frac: f64| -> (usize, usize) {
                if cont {
                    let pos = frac * (n - 1) as f64;
                    (pos.floor() as usize, pos.ceil() as usize)
                } else {
                    let row = ((frac * n as f64).ceil() as usize).max(1) - 1;
                    (row, row)
                }
            };
            let mut values: std::collections::BTreeMap<usize, Bson> = fractions
                .iter()
                .flatten()
                .flat_map(|f| {
                    let (a, b) = reads(*f);
                    [a, b]
                })
                .map(|at| (at, Bson::Null))
                .collect();
            if let Some(last) = values.keys().next_back().copied() {
                for at in 0..=last {
                    let Some(d) = next()? else { break };
                    if let Some(slot) = values.get_mut(&at) {
                        *slot = get(&d);
                    }
                }
            }
            let at = |i: usize| values.get(&i).cloned().unwrap_or(Bson::Null);
            let mut out = fractions.iter().map(|frac| match frac {
                None => Bson::Null,
                Some(frac) => {
                    let (first, second) = reads(*frac);
                    if cont {
                        percentile_cont(n, *frac, &at(first), &at(second))
                    } else {
                        at(first)
                    }
                }
            });
            Ok(match direct {
                Bson::Array(_) => Bson::Array(out.collect()),
                _ => out.next().unwrap_or(Bson::Null),
            })
        }
        _ => hypothetical_set(item, n, next),
    }
}

/// The field holding the sort key of an ordered-set aggregate's argument,
/// where it is ordered under a collation: the planner keeps the key beside
/// the argument, which is what the aggregate answers from.
fn collation_key_field(item: &AggItem) -> Option<&str> {
    let key = item.order.first()?;
    secantus_pgplan::collation::key_collation(key.expr.as_ref()?).map(|_| key.field.as_str())
}

/// `rank`, `dense_rank`, `percent_rank` and `cume_dist` `WITHIN GROUP`.
fn hypothetical_set(
    item: &AggItem,
    n: usize,
    next: &mut dyn FnMut() -> PgWireResult<Option<Document>>,
) -> PgWireResult<Bson> {
    // The hypothetical row has one value per ordering column, and a row
    // compares with it column by column (RP-283).
    // A column ordered under a collation is read as its sort key (the
    // first one's is beside the argument), and the hypothetical value
    // compares as the key the same expression makes of it.
    let collations: Vec<Option<&str>> = item
        .order
        .iter()
        .map(|k| {
            k.expr
                .as_ref()
                .and_then(secantus_pgplan::collation::key_collation)
        })
        .collect();
    let fields: Vec<&str> = item
        .order
        .iter()
        .enumerate()
        .map(|(i, k)| match i {
            0 if collations[0].is_none() => item.field.as_deref().unwrap_or(""),
            _ => k.field.as_str(),
        })
        .collect();
    let cmp_tuples = |a: &[Bson], b: &[Bson]| -> Ordering {
        a.iter()
            .zip(b)
            .zip(&item.order)
            .map(|((x, y), k)| compare_with_key(x, y, Some(k)))
            .find(|o| *o != Ordering::Equal)
            .unwrap_or(Ordering::Equal)
    };
    let hypo: Vec<Bson> = (0..fields.len())
        .map(|i| {
            let direct = item.direct.get(i).cloned().unwrap_or(Bson::Null);
            match (collations[i], &direct) {
                (Some(c), Bson::String(text)) => secantus_pgplan::collation::order_key(c, text)
                    .map_err(|e| crate::PgHandler::err(&e)),
                _ => Ok(direct),
            }
        })
        .collect::<PgWireResult<_>>()?;
    // The rows before the hypothetical one, those up to and including its
    // peers, and the distinct rows before it.
    let (mut before, mut upto, mut distinct) = (0usize, 0usize, 0i64);
    let mut last: Option<Vec<Bson>> = None;
    while let Some(d) = next()? {
        let row: Vec<Bson> = fields
            .iter()
            .map(|f| d.get(*f).cloned().unwrap_or(Bson::Null))
            .collect();
        match cmp_tuples(&row, &hypo) {
            Ordering::Less => {
                before += 1;
                upto += 1;
                if last
                    .as_ref()
                    .is_none_or(|l| cmp_tuples(l, &row) != Ordering::Equal)
                {
                    distinct += 1;
                }
                last = Some(row);
            }
            Ordering::Equal => upto += 1,
            Ordering::Greater => {}
        }
    }
    // A comparator's error, from the comparisons with the hypothetical row.
    crate::take_compare_error().map_err(|m| user_error("XX000", m))?;
    Ok(match item.func {
        AggFunc::HypRank => Bson::Int64(before as i64 + 1),
        AggFunc::HypDenseRank => Bson::Int64(distinct + 1),
        AggFunc::HypPercentRank if n == 0 => float_bson(0.0),
        AggFunc::HypPercentRank => float_bson(before as f64 / n as f64),
        _ => float_bson((upto + 1) as f64 / (n + 1) as f64),
    })
}

/// Whether `f` is computed from its sorted WITHIN GROUP rows.
pub(crate) fn is_ordered_set(f: AggFunc) -> bool {
    matches!(
        f,
        AggFunc::PercentileCont
            | AggFunc::PercentileDisc
            | AggFunc::Mode
            | AggFunc::HypRank
            | AggFunc::HypDenseRank
            | AggFunc::HypPercentRank
            | AggFunc::HypCumeDist
    )
}

/// `%g`, as the percentile error message prints the fraction.
fn g_format(v: f64) -> String {
    let s = format!("{v}");
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s
    }
}

/// A value against the hypothetical one, in the WITHIN GROUP key's order.
fn compare_with_key(a: &Bson, b: &Bson, key: Option<&OrderKey>) -> Ordering {
    let (asc, nulls_first) = match key {
        Some(k) => (k.ascending, k.nulls == secantus_pgplan::Nulls::First),
        None => (true, false),
    };
    match (*a == Bson::Null, *b == Bson::Null) {
        (true, true) => Ordering::Equal,
        (true, false) => {
            if nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (false, true) => {
            if nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (false, false) => {
            // Two texts a collation compares (RP-2116), by its comparator.
            let c = match (
                secantus_pgplan::collation::compared_text(a),
                secantus_pgplan::collation::compared_text(b),
            ) {
                (Some((collation, x)), Some((_, y))) => crate::compare_texts(collation, x, y),
                _ => secantus_pgplan::compare_values(a, b).unwrap_or(Ordering::Equal),
            };
            if asc {
                c
            } else {
                c.reverse()
            }
        }
    }
}

/// `percentile_cont`: linear interpolation between the values of the two
/// rows around `frac * (n - 1)` (`float8_lerp`).
fn percentile_cont(n: usize, frac: f64, first: &Bson, second: &Bson) -> Bson {
    let pos = frac * (n - 1) as f64;
    let lo = as_f64(first).unwrap_or(0.0);
    if pos.floor() == pos.ceil() {
        return float_bson(lo);
    }
    let hi = as_f64(second).unwrap_or(0.0);
    // `proportion = percentile * (n - 1) - first_row` and `float8_lerp`'s
    // `lo + pct * (hi - lo)`, each a FUSED multiply-add: the reference
    // server is an arm64 clang build, which contracts both, and only the
    // fused form reproduces its last digit (0.9 over 4 rows gives
    // -3.5000000000000004, not -3.500000000000001). An x86 build without FMA
    // rounds each step separately.
    let proportion = frac.mul_add((n - 1) as f64, -pos.floor());
    float_bson(proportion.mul_add(hi - lo, lo))
}

fn float_overflow() -> PgWireError {
    user_error("22003", "value out of range: overflow".into())
}

/// `float8_accum`'s state, `(N, Sx, Sxx)`, by the Youngs-Cramer update.
#[derive(Default)]
pub(crate) struct Variance {
    n: f64,
    sx: f64,
    sxx: f64,
}

impl Variance {
    pub(crate) fn add(&mut self, v: f64) -> PgWireResult<()> {
        let (prev_n, prev_sx) = (self.n, self.sx);
        self.n += 1.0;
        self.sx += v;
        if prev_n > 0.0 {
            // `newval * N - Sx` is a fused multiply-add in the reference
            // (arm64 clang) build; the division that follows is not.
            let tmp = v.mul_add(self.n, -self.sx);
            self.sxx += tmp * tmp / (self.n * prev_n);
            // An overflow only where finite values made an infinite
            // result; Sxx is NaN, never infinite, once one was not finite.
            if self.sx.is_infinite() || self.sxx.is_infinite() {
                if !prev_sx.is_infinite() && !v.is_infinite() {
                    return Err(float_overflow());
                }
                self.sxx = f64::NAN;
            }
        } else if v.is_nan() || v.is_infinite() {
            self.sxx = f64::NAN;
        }
        Ok(())
    }

    /// `float8_var_samp` and its three siblings.
    pub(crate) fn result(&self, func: AggFunc) -> Bson {
        let (sample, stddev) = variance_kind(func);
        if self.n == 0.0 || (sample && self.n <= 1.0) {
            return Bson::Null;
        }
        let var = self.sxx / if sample { self.n - 1.0 } else { self.n };
        float_bson(if stddev { var.sqrt() } else { var })
    }
}

/// Whether a variance aggregate is over a sample, and whether it is the
/// standard deviation.
pub(crate) fn variance_kind(func: AggFunc) -> (bool, bool) {
    (
        matches!(func, AggFunc::VarSamp | AggFunc::StddevSamp),
        matches!(func, AggFunc::StddevSamp | AggFunc::StddevPop),
    )
}

/// `float8_regr_accum`'s state: N, Sx, Sxx, Sy, Syy, Sxy.
#[derive(Default)]
pub(crate) struct Regr {
    n: f64,
    sx: f64,
    sxx: f64,
    sy: f64,
    syy: f64,
    sxy: f64,
}

impl Regr {
    /// Add a pair, neither NULL: `corr(y, x)`'s FIRST argument is the
    /// dependent variable.
    pub(crate) fn add(&mut self, y: f64, x: f64) -> PgWireResult<()> {
        let (prev_n, prev_sx, prev_sy) = (self.n, self.sx, self.sy);
        self.n += 1.0;
        self.sx += x;
        self.sy += y;
        if prev_n > 0.0 {
            // Each update as the reference build computes it: the
            // multiply-adds fused (arm64 clang contracts them).
            let tmp_x = x.mul_add(self.n, -self.sx);
            let tmp_y = y.mul_add(self.n, -self.sy);
            let scale = 1.0 / (self.n * prev_n);
            self.sxx = (tmp_x * tmp_x).mul_add(scale, self.sxx);
            self.syy = (tmp_y * tmp_y).mul_add(scale, self.syy);
            self.sxy = (tmp_x * tmp_y).mul_add(scale, self.sxy);
            // As `Variance::add`, for each sum by the values it is made of.
            let x_finite = !prev_sx.is_infinite() && !x.is_infinite();
            let y_finite = !prev_sy.is_infinite() && !y.is_infinite();
            let x_over = self.sx.is_infinite() || self.sxx.is_infinite();
            let y_over = self.sy.is_infinite() || self.syy.is_infinite();
            if (x_over && x_finite)
                || (y_over && y_finite)
                || (self.sxy.is_infinite() && x_finite && y_finite)
            {
                return Err(float_overflow());
            }
            for sum in [&mut self.sxx, &mut self.syy, &mut self.sxy] {
                if sum.is_infinite() {
                    *sum = f64::NAN;
                }
            }
        } else {
            if x.is_nan() || x.is_infinite() {
                self.sxx = f64::NAN;
                self.sxy = f64::NAN;
            }
            if y.is_nan() || y.is_infinite() {
                self.syy = f64::NAN;
                self.sxy = f64::NAN;
            }
        }
        Ok(())
    }
}

/// `bit_and` / `bit_or` / `bit_xor` of the state and one more value, which
/// is the state itself for the first (their transition functions are
/// strict). Bit strings are of one length, or 22026 as the operators say.
pub(crate) fn bit_step(func: AggFunc, state: Option<&Bson>, v: &Bson) -> PgWireResult<Bson> {
    let Some(state) = state else {
        return Ok(v.clone());
    };
    let symbol = match func {
        AggFunc::BitAnd => "&",
        AggFunc::BitOr => "|",
        _ => "#",
    };
    if let Some(out) = secantus_pgplan::bit_string_aggregate(&[state.clone(), v.clone()], symbol) {
        return out.map_err(|e| crate::PgHandler::err(&e));
    }
    let int = |v: &Bson| match v {
        Bson::Int32(i) => Some(i64::from(*i)),
        Bson::Int64(i) => Some(*i),
        _ => None,
    };
    let (Some(a), Some(b)) = (int(state), int(v)) else {
        return Err(crate::PgHandler::err(&secantus_pgplan::Error::Internal(
            format!("{func:?} over {state:?} and {v:?}"),
        )));
    };
    let r = match func {
        AggFunc::BitAnd => a & b,
        AggFunc::BitOr => a | b,
        _ => a ^ b,
    };
    Ok(match state {
        Bson::Int32(_) => Bson::Int32(r as i32),
        _ => Bson::Int64(r),
    })
}

/// The regression family's final functions.
pub(crate) fn regr_final(f: AggFunc, a: &Regr) -> Bson {
    if f == AggFunc::RegrCount {
        return Bson::Int64(a.n as i64);
    }
    if a.n < 1.0 {
        return Bson::Null;
    }
    let v = match f {
        AggFunc::RegrSxx => a.sxx,
        AggFunc::RegrSyy => a.syy,
        AggFunc::RegrSxy => a.sxy,
        AggFunc::RegrAvgX => a.sx / a.n,
        AggFunc::RegrAvgY => a.sy / a.n,
        AggFunc::CovarPop => a.sxy / a.n,
        AggFunc::CovarSamp => {
            if a.n < 2.0 {
                return Bson::Null;
            }
            a.sxy / (a.n - 1.0)
        }
        AggFunc::Corr => {
            if a.sxx == 0.0 || a.syy == 0.0 {
                return Bson::Null;
            }
            a.sxy / (a.sxx * a.syy).sqrt()
        }
        AggFunc::RegrR2 => {
            if a.sxx == 0.0 {
                return Bson::Null;
            }
            if a.syy == 0.0 {
                return float_bson(1.0);
            }
            (a.sxy * a.sxy) / (a.sxx * a.syy)
        }
        AggFunc::RegrSlope => {
            if a.sxx == 0.0 {
                return Bson::Null;
            }
            a.sxy / a.sxx
        }
        AggFunc::RegrIntercept => {
            if a.sxx == 0.0 {
                return Bson::Null;
            }
            (a.sy - a.sx * a.sxy / a.sxx) / a.n
        }
        _ => return Bson::Null,
    };
    float_bson(v)
}

/// A SQL value of type `ty` as a JSON value.
pub(crate) fn to_json(v: &Bson, ty: &str) -> Json {
    secantus_pgplan::jsonfn::to_json_value(v, ty)
}

/// A value's text inside a `json` aggregate.
fn json_text(v: &Bson, ty: &str) -> String {
    secantus_pgplan::jsonfn::datum_json_text(v, ty)
}
