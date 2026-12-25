//! What ANALYZE stores of a column beyond its distinct count -- the most
//! common values, the histogram and the correlation (`compute_scalar_stats`)
//! -- and the selectivity PostgreSQL 15's planner reads from them for a
//! WHERE (`var_eq_const`, `scalarineqsel`, `clauselist_selectivity`), for
//! the grouping order (RP-028).
//!
//! Values are compared as byte keys whose order is the type's (`int_key`
//! for the integers); a text key is its bytes, which is the C locale's
//! order and not every locale's, so a range or a pattern is read from a
//! text column's statistics only in a collation that compares by bytes
//! (`Column::ordered`), and only equality in any other.

use crate::hashagg::{ColumnStats, Sampled};

/// `DEFAULT_INEQ_SEL`, the selectivity of a range with no statistics.
pub const DEFAULT_INEQ_SEL: f64 = 0.333_333_333_333_333_3;

/// `DEFAULT_MATCHING_SEL` (`selfuncs.h`): `matchingsel`'s estimate where
/// statistics do not settle it.
pub const DEFAULT_MATCHING_SEL: f64 = 0.010;

/// `selfuncs.h`'s `DEFAULT_NUM_DISTINCT`: the distinct values
/// `get_variable_numdistinct` assumes for an operand with no statistics
/// and no relation size to bound it.
pub const DEFAULT_NUM_DISTINCT: f64 = 200.0;

/// `eqsel`'s answer where it finds no variable compared with a constant
/// (`selfuncs.h`).
pub const DEFAULT_EQ_SEL: f64 = 0.005;
/// `DEFAULT_RANGE_INEQ_SEL`, a range bounded on both sides.
const DEFAULT_RANGE_INEQ_SEL: f64 = 0.005;
/// `DEFAULT_UNK_SEL`, `IS NULL` with no statistics (`IS NOT NULL` is its
/// complement, `DEFAULT_NOT_UNK_SEL`).
const DEFAULT_UNK_SEL: f64 = 0.005;

/// An integer's key: big-endian with the sign bit flipped, so the bytes
/// sort as the numbers do.
pub fn int_key(n: i64) -> Vec<u8> {
    ((n as u64) ^ (1 << 63)).to_be_bytes().to_vec()
}

/// The integer an `int_key` holds.
pub fn int_of_key(key: &[u8]) -> Option<i64> {
    let bytes: [u8; 8] = key.try_into().ok()?;
    Some((u64::from_be_bytes(bytes) ^ (1 << 63)) as i64)
}

/// A float's key: `float8eq`'s classes (-0 is 0, every NaN one NaN),
/// big-endian with the sign bit flipped for a positive value and every bit
/// for a negative one, so the bytes sort as `float8_cmp_internal` orders
/// the numbers, NaN above `Infinity`.
pub fn float_key(x: f64) -> Vec<u8> {
    let x = if x == 0.0 {
        0.0
    } else if x.is_nan() {
        f64::NAN
    } else {
        x
    };
    let bits = x.to_bits();
    let bits = if bits >> 63 == 1 {
        !bits
    } else {
        bits ^ (1 << 63)
    };
    bits.to_be_bytes().to_vec()
}

/// The float a `float_key` holds.
pub fn float_of_key(key: &[u8]) -> Option<f64> {
    let bits = u64::from_be_bytes(key.try_into().ok()?);
    let bits = if bits >> 63 == 1 {
        bits ^ (1 << 63)
    } else {
        !bits
    };
    Some(f64::from_bits(bits))
}

/// The slots `compute_scalar_stats` fills besides the scalars: the most
/// common values with their frequencies (`STATISTIC_KIND_MCV`, most common
/// first), the histogram's bounds (`STATISTIC_KIND_HISTOGRAM`) and the
/// correlation of the column's order with the heap's
/// (`STATISTIC_KIND_CORRELATION`, `None` under two values).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Slots {
    pub mcv: Vec<(Vec<u8>, f32)>,
    pub histogram: Vec<Vec<u8>>,
    pub correlation: Option<f32>,
    /// Every value that repeats is in the MCV list: then which values it
    /// holds does not depend on how ties in count are ordered.
    pub mcv_complete: bool,
    /// The sample was sorted as the column compares, by an order its keys
    /// do not have (`scalar_slots_ordered`): the values tied in count that
    /// the MCV list keeps are then PostgreSQL's.
    pub sorted: bool,
}

/// `compute_scalar_stats`' slots from a sample that is the whole table,
/// in heap order, with `target` the column's statistics target (the MCV
/// list's and the histogram's size). The values are sorted by key, ties in
/// sample order; a value that repeats competes for the MCV list by its
/// count, an equal count leaving the earlier value ahead; the whole list is
/// kept (`analyze_mcv_list` keeps all of a full sample). The histogram is
/// the remaining values at even steps, first and last included, when at
/// least two distinct values remain.
pub fn scalar_slots(values: &[Sampled], target: usize) -> Slots {
    scalar_slots_of(values, target, None)
}

/// What `analyze_mcv_list` needs of a sample smaller than its table: the
/// column's estimated distinct count (`stadistinct`), its null fraction,
/// and the table's rows.
#[derive(Debug, Clone, Copy)]
pub struct Sample {
    pub stadistinct: f64,
    pub null_frac: f64,
    pub totalrows: f64,
}

/// `analyze_mcv_list` (PostgreSQL 15.19's `analyze.c`): how many of the
/// `counts` (most common first) stay most common values. The least common
/// is dropped while it is not significantly more common than the values
/// left out of the list would be: its count must pass the selectivity
/// they would share plus two standard deviations of the hypergeometric
/// sampling, plus a half for continuity.
fn analyze_mcv_list(counts: &[usize], samplerows: f64, s: Sample) -> usize {
    let mut num_mcv = counts.len();
    if samplerows == s.totalrows || s.totalrows <= 1.0 {
        return num_mcv;
    }
    let ndistinct_table = if s.stadistinct < 0.0 {
        -s.stadistinct * s.totalrows
    } else {
        s.stadistinct
    };
    let mut sumcount: f64 = counts
        .iter()
        .take(num_mcv.saturating_sub(1))
        .map(|&c| c as f64)
        .sum();
    while num_mcv > 0 {
        let mut selec = (1.0 - sumcount / samplerows - s.null_frac).clamp(0.0, 1.0);
        let otherdistinct = ndistinct_table - (num_mcv - 1) as f64;
        if otherdistinct > 1.0 {
            selec /= otherdistinct;
        }
        let (big_n, n) = (s.totalrows, samplerows);
        let count = counts[num_mcv - 1] as f64;
        let k = big_n * count / n;
        let variance = n * k * (big_n - k) * (big_n - n) / (big_n * big_n * (big_n - 1.0));
        let stddev = variance.sqrt();
        if count > selec * samplerows + 2.0 * stddev + 0.5 {
            break;
        }
        num_mcv -= 1;
        if num_mcv == 0 {
            break;
        }
        sumcount -= counts[num_mcv - 1] as f64;
    }
    num_mcv
}

/// `compute_distinct_stats` (PostgreSQL 15.19's `analyze.c`), for a type
/// with `=` but no `<` (`aclitem[]`): the values are counted in its track
/// list of at most `2 * target` entries, in sample order -- a match moves
/// up past every entry it now outnumbers, a new value goes in at the head
/// of the count-1 entries (pushing the last one out of a full list). The
/// returned `stadistinct` is the one this function sets; the slots hold
/// only the most common values, as `compute_distinct_stats` has no `<` for
/// a histogram or a correlation. `values` holds every `None`-free key in
/// heap order, and `samplerows` / `totalrows` are the sample and the table.
pub fn distinct_slots_of(
    values: &[Sampled],
    target: usize,
    null_frac: f64,
    totalrows: f64,
) -> (Slots, f32) {
    let samplerows = values.len() as f64;
    let track_max = 2 * target;
    let mut track: Vec<(&[u8], usize)> = Vec::new();
    let mut nonnull_cnt = 0usize;
    for (key, _) in values.iter().flatten() {
        nonnull_cnt += 1;
        let mut firstcount1 = track.len();
        let mut found = None;
        for (j, (k, count)) in track.iter().enumerate() {
            if *k == key.as_slice() {
                found = Some(j);
                break;
            }
            if j < firstcount1 && *count == 1 {
                firstcount1 = j;
            }
        }
        match found {
            Some(mut j) => {
                track[j].1 += 1;
                while j > 0 && track[j].1 > track[j - 1].1 {
                    track.swap(j, j - 1);
                    j -= 1;
                }
            }
            None => {
                if track.len() < track_max {
                    track.push((key.as_slice(), 1));
                }
                let last = track.len() - 1;
                if firstcount1 < track.len() {
                    for j in (firstcount1 + 1..=last).rev() {
                        track[j] = track[j - 1];
                    }
                    track[firstcount1] = (key.as_slice(), 1);
                }
            }
        }
    }
    if nonnull_cnt == 0 {
        return (Slots::default(), 0.0);
    }
    let nmultiple = track.iter().filter(|t| t.1 > 1).count();
    let summultiple: usize = track.iter().filter(|t| t.1 > 1).map(|t| t.1).sum();
    let mut stadistinct: f64 = if nmultiple == 0 {
        -(1.0 - null_frac)
    } else if track.len() < track_max && nmultiple == track.len() {
        track.len() as f64
    } else {
        // Haas and Stokes' Duj1, clamped to [d, N].
        let f1 = (nonnull_cnt - summultiple) as f64;
        let d = f1 + nmultiple as f64;
        let n = nonnull_cnt as f64;
        let big_n = totalrows * (1.0 - null_frac);
        let mut x = if big_n > 0.0 {
            (n * d) / ((n - f1) + f1 * n / big_n)
        } else {
            0.0
        };
        x = x.max(d).min(big_n);
        (x + 0.5).floor()
    };
    if stadistinct > 0.1 * totalrows {
        stadistinct = -(stadistinct / totalrows);
    }
    // float4 as pg_statistic stores it.
    let stadistinct = stadistinct as f32;
    let mut num_mcv = target;
    if track.len() < track_max && stadistinct > 0.0 && track.len() <= num_mcv {
        num_mcv = track.len();
    } else {
        num_mcv = num_mcv.min(track.len());
        if num_mcv > 0 {
            let counts: Vec<usize> = track[..num_mcv].iter().map(|t| t.1).collect();
            num_mcv = analyze_mcv_list(
                &counts,
                samplerows,
                Sample {
                    stadistinct: f64::from(stadistinct),
                    null_frac,
                    totalrows,
                },
            );
        }
    }
    let mcv = track[..num_mcv]
        .iter()
        .map(|(k, c)| (k.to_vec(), (*c as f64 / samplerows) as f32))
        .collect();
    (
        Slots {
            mcv,
            histogram: Vec::new(),
            correlation: None,
            mcv_complete: nmultiple <= num_mcv,
            sorted: false,
        },
        stadistinct,
    )
}

/// `scalar_slots` over a sample smaller than its table (`sample`): the
/// most common values are those `analyze_mcv_list` keeps, unless every
/// distinct value was seen more than once and fits the list.
pub fn scalar_slots_of(values: &[Sampled], target: usize, sample: Option<Sample>) -> Slots {
    scalar_slots_ordered(values, target, sample, None)
}

/// A key's order under a column's collation ([`scalar_slots_ordered`]).
pub type KeyOrder<'a> = &'a dyn Fn(&[u8]) -> Vec<u8>;

/// [`scalar_slots_of`] over keys that do not order as the column compares:
/// `order` maps a key to one that does (a string's sort key under its
/// column's collation, which `compute_scalar_stats` sorts the sample by,
/// `varstr_cmp`), equal only where the keys are -- a deterministic
/// collation's, which breaks a tie by the bytes. The slots hold the keys
/// themselves, in that order.
pub fn scalar_slots_ordered(
    values: &[Sampled],
    target: usize,
    sample: Option<Sample>,
    order: Option<KeyOrder<'_>>,
) -> Slots {
    let samplerows = values.len() as f64;
    let mut items: Vec<(&[u8], usize)> = values
        .iter()
        .flatten()
        .enumerate()
        .map(|(tupno, (key, _))| (key.as_slice(), tupno))
        .collect();
    // Each item's order key: the key itself, or its order under the
    // column's collation, whose equality is the collation's -- a
    // nondeterministic one's runs hold the values it calls equal, the
    // first by tuple standing for them (`compare_scalars` ties on
    // `tupno`, RP-1838).
    let mut ranked: Vec<(Vec<u8>, &[u8], usize)> = match order {
        None => {
            items.sort();
            Vec::new()
        }
        Some(order) => items
            .iter()
            .map(|&(key, tupno)| (order(key), key, tupno))
            .collect(),
    };
    if order.is_some() {
        ranked.sort_by(|a, b| (&a.0, a.2).cmp(&(&b.0, b.2)));
        items = ranked.iter().map(|&(_, key, tupno)| (key, tupno)).collect();
    }
    let same = |a: usize, b: usize| match order {
        None => items[a].0 == items[b].0,
        Some(_) => ranked[a].0 == ranked[b].0,
    };
    let n = items.len();
    let mut slots = Slots::default();
    if n == 0 {
        return slots;
    }
    // (count, first position) of the values kept, most common first.
    let mut track: Vec<(usize, usize)> = Vec::new();
    let (mut ndistinct, mut nmultiple, mut xysum) = (0usize, 0usize, 0f64);
    let mut i = 0;
    while i < n {
        let mut j = i;
        while j < n && same(j, i) {
            xysum += j as f64 * items[j].1 as f64;
            j += 1;
        }
        let dups = j - i;
        ndistinct += 1;
        if dups > 1 {
            nmultiple += 1;
            if track.len() < target || track.last().is_some_and(|t| dups > t.0) {
                if track.len() < target {
                    track.push((0, 0));
                }
                let mut pos = track.len() - 1;
                while pos > 0 && dups > track[pos - 1].0 {
                    track[pos] = track[pos - 1];
                    pos -= 1;
                }
                track[pos] = (dups, i);
            }
        }
        i = j;
    }
    slots.mcv_complete = nmultiple <= target;
    slots.sorted = order.is_some();
    // `compute_scalar_stats`: every value kept when all were seen twice or
    // more and fit; otherwise those `analyze_mcv_list` keeps.
    if let Some(sample) = sample {
        let keep_all =
            track.len() == ndistinct && sample.stadistinct > 0.0 && track.len() <= target;
        if !keep_all {
            let counts: Vec<usize> = track.iter().map(|t| t.0).collect();
            track.truncate(analyze_mcv_list(&counts, samplerows, sample));
        }
    }
    slots.mcv = track
        .iter()
        .map(|&(count, first)| (items[first].0.to_vec(), (count as f64 / samplerows) as f32))
        .collect();
    let mut num_hist = ndistinct - track.len();
    if num_hist > target {
        num_hist = target + 1;
    }
    if num_hist >= 2 {
        let mut kept = track.clone();
        kept.sort_by_key(|t| t.1);
        let mut rest: Vec<&[u8]> = Vec::with_capacity(n);
        let mut next = kept.iter().peekable();
        let mut src = 0;
        while src < n {
            if let Some(&&(count, first)) = next.peek() {
                if src >= first {
                    src = first + count;
                    next.next();
                    continue;
                }
            }
            rest.push(items[src].0);
            src += 1;
        }
        let nvals = rest.len();
        let (delta, deltafrac) = ((nvals - 1) / (num_hist - 1), (nvals - 1) % (num_hist - 1));
        let (mut pos, mut posfrac) = (0, 0);
        for _ in 0..num_hist {
            slots.histogram.push(rest[pos].to_vec());
            pos += delta;
            posfrac += deltafrac;
            if posfrac >= num_hist - 1 {
                pos += 1;
                posfrac -= num_hist - 1;
            }
        }
    }
    if n > 1 {
        let nf = n as f64;
        let xsum = (nf - 1.0) * nf / 2.0;
        let x2sum = (nf - 1.0) * nf * (2.0 * nf - 1.0) / 6.0;
        slots.correlation = Some(((nf * xysum - xsum * xsum) / (nf * x2sum - xsum * xsum)) as f32);
    }
    slots
}

/// A comparison of a column with a constant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// A `BooleanTest`'s kind: `IS [NOT] TRUE | FALSE | UNKNOWN`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoolTest {
    IsTrue,
    IsNotTrue,
    IsFalse,
    IsNotFalse,
    IsUnknown,
    IsNotUnknown,
}

/// The [`KeyScalar`] of a type whose keys order as it compares but which
/// `convert_to_scalar` does not convert (`jsonb`): a constant falls in the
/// middle of its histogram bin.
pub fn unconverted_key(_: &[u8]) -> Option<f64> {
    None
}

/// A statistic key read as the number `convert_to_scalar` places in a
/// histogram bin.
pub type KeyScalar = fn(&[u8]) -> Option<f64>;

/// One column as the selectivity functions see it.
#[derive(Debug, Clone)]
pub struct Column<'a> {
    /// Its `pg_statistic` row, `None` when ANALYZE stored none.
    pub stats: Option<(ColumnStats, &'a Slots)>,
    /// A unique index covers it alone (`vardata->isunique`).
    pub unique: bool,
    /// A boolean (`get_variable_numdistinct` without statistics: 2).
    pub boolean: bool,
    /// Its keys order as the histogram does and convert to numbers
    /// (`convert_to_scalar`): the integers.
    pub numeric: bool,
    /// Its keys order as the histogram does and convert to numbers by this
    /// (`convert_to_scalar`'s `float8` and `numeric` cases), where they
    /// are not integers.
    pub scalar: Option<KeyScalar>,
    /// Its keys are not numbers but order bytewise as the column's
    /// comparison does: a string in a collation that compares by bytes
    /// (`C`, `POSIX`, `C.UTF-8`), whose most common values a range is
    /// compared with.
    pub ordered: bool,
    /// Its keys are a string's bytes (`text`, `varchar`, `name`,
    /// `"char"`), which `convert_string_to_scalar` places inside a
    /// histogram bin when the column is `ordered`.
    pub string: bool,
    /// Its collation is `C` or `POSIX` (`lc_collate_is_c`; `C.UTF-8` is
    /// not): `make_greater_string` then needs no suffix, and ILIKE's fixed
    /// prefix stops only at an ASCII letter.
    pub c_collation: bool,
    /// The column's current least and greatest value, when a B-tree index
    /// leads with it (`get_actual_variable_range`).
    pub actual: Option<(Vec<u8>, Vec<u8>)>,
    /// A `char(n)`'s declared length `n`, 0 for any other column. Its keys
    /// are trimmed, as `bpcharcmp` compares, but `convert_string_datum`
    /// reads a histogram bound's (and an index end's) datum, padded to `n`
    /// with blanks; a constant is read as written.
    pub pad: usize,
    /// `rel->tuples`.
    pub tuples: f64,
    /// A clause reads it under a collation other than the one ANALYZE
    /// sorted its histogram by (`stacoll`, RP-1971):
    /// `ineq_histogram_selectivity` then counts the bounds the operator
    /// holds for.
    pub foreign_collation: bool,
    /// The deterministic locale collation it compares under, its declared
    /// one, where its keys (the text's bytes) do not order as it compares
    /// (RP-1806): ANALYZE sorted its histogram in that collation's order
    /// (RP-1500), and `scalarineqsel` compares a constant with its most
    /// common values, its histogram's bounds and its index's ends under
    /// it. `convert_string_datum` still places the constant inside its bin
    /// by `strxfrm` of the DATABASE's `LC_COLLATE`, here `C`: the bytes.
    pub collation: Option<&'a str>,
}

impl Column<'_> {
    /// The column as a clause reads it under the collation `name`, not its
    /// own (RP-1971): its keys order bytewise, as a collation the planner
    /// marks does, and `C` or `POSIX` is `lc_collate_is_c`.
    pub fn collated(&self, name: &str) -> Self {
        Self {
            ordered: self.ordered || self.string,
            c_collation: crate::collation::is_c(name),
            foreign_collation: true,
            // Not its own collation's order: the bounds compare bytewise.
            collation: None,
            ..self.clone()
        }
    }

    /// A stored key as its datum reads: blanks added up to `pad` characters.
    fn padded(&self, key: &[u8]) -> Vec<u8> {
        let mut out = key.to_vec();
        let chars = String::from_utf8_lossy(key).chars().count();
        out.resize(key.len() + self.pad.saturating_sub(chars), b' ');
        out
    }

    fn numdistinct(&self) -> f64 {
        match &self.stats {
            Some((s, _)) => crate::hashagg::analyzed_numdistinct(s, self.unique, self.tuples),
            None if self.boolean => 2.0,
            None if self.unique || self.tuples < 200.0 => {
                crate::costsize::clamp_row_est(self.tuples)
            }
            None => 200.0,
        }
    }

    fn null_frac(&self) -> f64 {
        self.stats.map_or(0.0, |(s, _)| f64::from(s.null_frac))
    }

    /// `var_eq_const` (negated for `<>`). `None` where the MCV list's
    /// contents depend on an order this module does not reproduce: more
    /// values repeat than the list holds, and its keys do not order as the
    /// column compares (neither `numeric` nor `ordered`) nor was its sample
    /// sorted so (`Slots::sorted`), so which of the values tied in count
    /// `compute_scalar_stats` kept is unknown.
    pub fn eq_sel(&self, key: &[u8], negate: bool) -> Option<f64> {
        let nullfrac = self.null_frac();
        let mut selec = if self.unique && self.tuples >= 1.0 {
            1.0 / self.tuples
        } else if let Some((_, slots)) = self.stats {
            if !self.numeric && !self.ordered && !slots.sorted && !slots.mcv_complete {
                return None;
            }
            // `var_eq_const`: the first MCV the operator calls equal, under
            // a nondeterministic collation its equality (RP-1838).
            let found = match self.collation {
                Some(collation) => {
                    let mut found = None;
                    for mcv in &slots.mcv {
                        if collated_order(collation, &mcv.0, key)? == std::cmp::Ordering::Equal {
                            found = Some(mcv);
                            break;
                        }
                    }
                    found
                }
                None => slots.mcv.iter().find(|(v, _)| v.as_slice() == key),
            };
            match found {
                Some((_, freq)) => f64::from(*freq),
                None => {
                    let sumcommon: f64 = slots.mcv.iter().map(|(_, f)| f64::from(*f)).sum();
                    let mut selec = (1.0 - sumcommon - nullfrac).clamp(0.0, 1.0);
                    let otherdistinct = self.numdistinct() - slots.mcv.len() as f64;
                    if otherdistinct > 1.0 {
                        selec /= otherdistinct;
                    }
                    if let Some((_, least)) = slots.mcv.last() {
                        selec = selec.min(f64::from(*least));
                    }
                    selec
                }
            }
        } else {
            1.0 / self.numdistinct()
        };
        if negate {
            selec = 1.0 - selec - nullfrac;
        }
        Some(selec.clamp(0.0, 1.0))
    }

    /// A comparison with a value unknown at plan time, an InitPlan's
    /// output (RP-440): `var_eq_non_const` for `=` (negated for `<>`),
    /// `DEFAULT_INEQ_SEL` for an inequality (`scalarineqsel` given no
    /// constant).
    pub fn non_const_sel(&self, op: Op) -> f64 {
        if !matches!(op, Op::Eq | Op::Ne) {
            return DEFAULT_INEQ_SEL;
        }
        let nullfrac = self.null_frac();
        let mut selec = if self.unique && self.tuples >= 1.0 {
            1.0 / self.tuples
        } else if let Some((_, slots)) = self.stats {
            let mut selec = 1.0 - nullfrac;
            let ndistinct = self.numdistinct();
            if ndistinct > 1.0 {
                selec /= ndistinct;
            }
            // No more common than the most common value.
            if let Some(top) = slots
                .mcv
                .iter()
                .map(|(_, f)| f64::from(*f))
                .reduce(f64::max)
            {
                selec = selec.min(top);
            }
            selec
        } else {
            1.0 / self.numdistinct()
        };
        if op == Op::Ne {
            selec = 1.0 - selec - nullfrac;
        }
        selec.clamp(0.0, 1.0)
    }

    /// `scalarineqsel`: the MCVs that satisfy the comparison, plus the
    /// histogram's share (`ineq_histogram_selectivity`) of the rest; a third
    /// with no statistics. `None` for a column whose values are not
    /// `numeric`.
    pub fn ineq_sel(&self, key: &[u8], isgt: bool, iseq: bool) -> Option<f64> {
        self.ineq_sel_written(key, key, isgt, iseq)
    }

    /// [`Self::ineq_sel`] of a constant whose datum, `written`, is not its
    /// `key`: a `char(n)`'s keeps the trailing blanks its key drops. The
    /// key is what the operator compares; the datum places the constant
    /// in its histogram bin (`convert_string_datum`).
    fn ineq_sel_written(&self, key: &[u8], written: &[u8], isgt: bool, iseq: bool) -> Option<f64> {
        let Some((stats, slots)) = self.stats else {
            return Some(DEFAULT_INEQ_SEL);
        };
        // A position inside a histogram bin is read from a number or, in a
        // bytewise collation, a string (`convert_to_scalar`); any other
        // ordered column only compares its most common values, which needs
        // no histogram.
        let ordered = self.ordered || self.collation.is_some();
        if !self.numeric
            && self.scalar.is_none()
            && !(ordered && (self.string || slots.histogram.len() < 2))
        {
            return None;
        }
        // Under a locale collation the operator compares as it does
        // (`varstr_cmp`); one the collation cannot compare is not modelled.
        if let Some(collation) = self.collation {
            for v in slots.mcv.iter().map(|(v, _)| v).chain(&slots.histogram) {
                collated_holds(collation, v, key, isgt, iseq)?;
            }
            if let Some((lo, hi)) = &self.actual {
                collated_holds(collation, lo, key, isgt, iseq)?;
                collated_holds(collation, hi, key, isgt, iseq)?;
            }
        }
        let holds = |v: &[u8]| match self.collation {
            Some(collation) => collated_holds(collation, v, key, isgt, iseq).unwrap_or(false),
            None => holds(v, key, isgt, iseq),
        };
        let mut mcv_selec = 0.0;
        let mut sumcommon = 0.0;
        for (v, f) in &slots.mcv {
            if holds(v) {
                mcv_selec += f64::from(*f);
            }
            sumcommon += f64::from(*f);
        }
        let hist_selec = self.histogram_selectivity(slots, (key, written), isgt, iseq, &holds)?;
        let mut selec = 1.0 - f64::from(stats.null_frac) - sumcommon;
        selec *= if hist_selec >= 0.0 { hist_selec } else { 0.5 };
        selec += mcv_selec;
        Some(selec.clamp(0.0, 1.0))
    }

    /// `generic_restriction_selectivity` of an operator over this column
    /// and a constant, `holds` running it on a slot's value: the most
    /// common values it holds for, then the share of the histogram's
    /// inner values it holds for (`histogram_selectivity`, at least ten
    /// values, one skipped at each end) standing for the rest of the
    /// non-NULL rows -- blended with `default` under a hundred values,
    /// `default` alone with no histogram, and kept within 0.0001 and
    /// 0.9999. `default` alone with no statistics. `None` where `holds`
    /// cannot run.
    pub fn matching_sel(&self, holds: &dyn Fn(&[u8]) -> Option<bool>, default: f64) -> Option<f64> {
        let Some((stats, slots)) = self.stats else {
            return Some(default);
        };
        let (mut mcv_selec, mut mcv_sum) = (0.0, 0.0);
        for (v, f) in &slots.mcv {
            if holds(v)? {
                mcv_selec += f64::from(*f);
            }
            mcv_sum += f64::from(*f);
        }
        let hist_size = slots.histogram.len();
        let mut selec = if hist_size >= 10 {
            let inner = &slots.histogram[1..hist_size - 1];
            let mut matched = 0usize;
            for v in inner {
                if holds(v)? {
                    matched += 1;
                }
            }
            let selec = matched as f64 / inner.len() as f64;
            if hist_size < 100 {
                let weight = hist_size as f64 / 100.0;
                selec * weight + default * (1.0 - weight)
            } else {
                selec
            }
        } else {
            default
        };
        selec = selec.clamp(0.0001, 0.9999);
        selec *= 1.0 - f64::from(stats.null_frac) - mcv_sum;
        selec += mcv_selec;
        Some(selec.clamp(0.0, 1.0))
    }

    fn histogram_selectivity(
        &self,
        slots: &Slots,
        (key, written): (&[u8], &[u8]),
        isgt: bool,
        iseq: bool,
        holds: &dyn Fn(&[u8]) -> bool,
    ) -> Option<f64> {
        let nvalues = slots.histogram.len();
        if nvalues < 2 {
            return Some(-1.0);
        }
        // A histogram not sorted as the operator compares: the share of
        // its bounds the operator holds for, kept a hundredth of a bin
        // from 0 and 1.
        if self.foreign_collation {
            let matched = slots.histogram.iter().filter(|v| holds(v)).count();
            let cutoff = 0.01 / (nvalues - 1) as f64;
            return Some((matched as f64 / nvalues as f64).clamp(cutoff, 1.0 - cutoff));
        }
        let mut hv = slots.histogram.clone();
        let mut have_end = false;
        if nvalues == 2 {
            if let Some((lo, hi)) = &self.actual {
                hv[0] = lo.clone();
                hv[1] = hi.clone();
                have_end = true;
            }
        }
        let (mut lobound, mut hibound) = (0usize, nvalues);
        while lobound < hibound {
            let probe = (lobound + hibound) / 2;
            if nvalues > 2 && (probe == 0 || probe == nvalues - 1) {
                have_end = self.actual.is_some();
                if let Some((lo, hi)) = &self.actual {
                    hv[probe] = if probe == 0 { lo.clone() } else { hi.clone() };
                }
            }
            let mut ltcmp = holds(&hv[probe]);
            if isgt {
                ltcmp = !ltcmp;
            }
            if ltcmp {
                lobound = probe + 1;
            } else {
                hibound = probe;
            }
        }
        let histfrac = if lobound == 0 {
            0.0
        } else if lobound >= nvalues {
            1.0
        } else {
            let i = lobound;
            let mut eq_selec = 0.0;
            if i == 1 || isgt == iseq {
                let otherdistinct = self.numdistinct() - slots.mcv.len() as f64;
                if otherdistinct > 1.0 {
                    eq_selec = 1.0 / otherdistinct;
                }
            }
            let (val, low, high) = if self.numeric {
                (
                    int_of_key(key)? as f64,
                    int_of_key(&hv[i - 1])? as f64,
                    int_of_key(&hv[i])? as f64,
                )
            } else if let Some(scalar) = self.scalar {
                match (scalar(key), scalar(&hv[i - 1]), scalar(&hv[i])) {
                    (Some(v), Some(lo), Some(hi)) => (v, lo, hi),
                    // `convert_to_scalar` cannot place the constant (a
                    // `jsonb`'s, `unconverted_key`): `binfrac = 0.5`.
                    _ => (0.5, 0.0, 1.0),
                }
            } else if (self.ordered || self.collation.is_some()) && self.string {
                // `convert_string_datum`: a bytewise collation's
                // `strxfrm` is the string itself, a bound's padded to a
                // `char(n)`'s length.
                convert_string_to_scalar(written, &self.padded(&hv[i - 1]), &self.padded(&hv[i]))
            } else {
                return None;
            };
            let binfrac = if high <= low {
                0.5
            } else if val <= low {
                0.0
            } else if val >= high {
                1.0
            } else {
                let binfrac = (val - low) / (high - low);
                if binfrac.is_nan() || !(0.0..=1.0).contains(&binfrac) {
                    0.5
                } else {
                    binfrac
                }
            };
            let mut histfrac = ((i - 1) as f64 + binfrac) / (nvalues - 1) as f64;
            if i == 1 {
                histfrac += eq_selec * (1.0 - binfrac);
            }
            if isgt == iseq {
                histfrac -= eq_selec;
            }
            histfrac
        };
        let mut hist_selec = if isgt { 1.0 - histfrac } else { histfrac };
        if have_end {
            hist_selec = hist_selec.clamp(0.0, 1.0);
        } else {
            let cutoff = 0.01 / (nvalues - 1) as f64;
            hist_selec = hist_selec.clamp(cutoff, 1.0 - cutoff);
        }
        Some(hist_selec)
    }

    /// `scalararraysel` for `col = ANY (keys)` (an `IN` list of constants):
    /// each element's `var_eq_const`, summed as disjoint when the sum is a
    /// probability, else combined as independent (`s1 + s2 - s1 * s2`).
    pub fn in_sel(&self, keys: &[Vec<u8>]) -> Option<f64> {
        let (mut s1, mut disjoint) = (0.0f64, 0.0f64);
        for key in keys {
            let s2 = self.eq_sel(key, false)?;
            s1 = s1 + s2 - s1 * s2;
            disjoint += s2;
        }
        Some(if (0.0..=1.0).contains(&disjoint) {
            disjoint
        } else {
            s1
        })
    }

    /// `scalararraysel` for `col <> ALL (keys)` (a `NOT IN` list): each
    /// element's negated `var_eq_const`, taken as disjoint exclusions
    /// (`1 + sum(s2 - 1)`) when that is a probability, else multiplied.
    pub fn not_in_sel(&self, keys: &[Vec<u8>]) -> Option<f64> {
        let (mut s1, mut disjoint) = (1.0f64, 1.0f64);
        for key in keys {
            let s2 = self.eq_sel(key, true)?;
            s1 *= s2;
            disjoint += s2 - 1.0;
        }
        Some(if (0.0..=1.0).contains(&disjoint) {
            disjoint
        } else {
            s1
        })
    }

    /// `nulltestsel`: the null fraction for `IS NULL`, its complement for
    /// `IS NOT NULL`; `DEFAULT_UNK_SEL` with no statistics.
    pub fn null_sel(&self, is_null: bool) -> f64 {
        let freq_null = match self.stats {
            Some((s, _)) => f64::from(s.null_frac),
            None => DEFAULT_UNK_SEL,
        };
        if is_null {
            freq_null
        } else {
            1.0 - freq_null
        }
    }

    /// `boolvarsel`: a boolean column alone is the clause `col = true`
    /// (`var_eq_const`) where ANALYZE measured it, else 0.5. `true_key` is
    /// `true`'s statistics key.
    pub fn bool_var_sel(&self, true_key: &[u8]) -> Option<f64> {
        if self.stats.is_none() {
            return Some(0.5);
        }
        self.eq_sel(true_key, false)
    }

    /// `booltestsel` over a boolean column: from the null fraction and the
    /// first most common value, whose frequency is TRUE's or else, with the
    /// NULLs, the complement of TRUE's; without an MCV list half the
    /// non-NULL rows are taken as TRUE; without statistics the default for
    /// `UNKNOWN` and [`Self::bool_var_sel`] (or its complement) otherwise.
    pub fn bool_test_sel(&self, test: BoolTest, true_key: &[u8]) -> Option<f64> {
        let selec = match self.stats {
            Some((s, slots)) => {
                let freq_null = f64::from(s.null_frac);
                match slots.mcv.first() {
                    Some((value, freq)) => {
                        let freq_true = if value.as_slice() == true_key {
                            f64::from(*freq)
                        } else {
                            1.0 - f64::from(*freq) - freq_null
                        };
                        let freq_false = 1.0 - freq_true - freq_null;
                        match test {
                            BoolTest::IsUnknown => freq_null,
                            BoolTest::IsNotUnknown => 1.0 - freq_null,
                            BoolTest::IsTrue => freq_true,
                            BoolTest::IsNotTrue => 1.0 - freq_true,
                            BoolTest::IsFalse => freq_false,
                            BoolTest::IsNotFalse => 1.0 - freq_false,
                        }
                    }
                    None => match test {
                        BoolTest::IsUnknown => freq_null,
                        BoolTest::IsNotUnknown => 1.0 - freq_null,
                        BoolTest::IsTrue | BoolTest::IsFalse => (1.0 - freq_null) / 2.0,
                        BoolTest::IsNotTrue | BoolTest::IsNotFalse => (freq_null + 1.0) / 2.0,
                    },
                }
            }
            None => match test {
                BoolTest::IsUnknown => DEFAULT_UNK_SEL,
                BoolTest::IsNotUnknown => 1.0 - DEFAULT_UNK_SEL,
                BoolTest::IsTrue | BoolTest::IsNotFalse => self.bool_var_sel(true_key)?,
                BoolTest::IsFalse | BoolTest::IsNotTrue => 1.0 - self.bool_var_sel(true_key)?,
            },
        };
        Some(selec.clamp(0.0, 1.0))
    }

    /// One clause's selectivity (`clause_selectivity`).
    pub fn clause_sel(&self, op: Op, key: &[u8]) -> Option<f64> {
        self.clause_sel_written(op, key, key)
    }

    /// [`Self::clause_sel`] of a constant whose datum is `written`, where
    /// that is not its `key` (a `char(n)`'s trailing blanks).
    pub fn clause_sel_written(&self, op: Op, key: &[u8], written: &[u8]) -> Option<f64> {
        match op {
            Op::Eq => self.eq_sel(key, false),
            Op::Ne => self.eq_sel(key, true),
            Op::Lt => self.ineq_sel_written(key, written, false, false),
            Op::Le => self.ineq_sel_written(key, written, false, true),
            Op::Gt => self.ineq_sel_written(key, written, true, false),
            Op::Ge => self.ineq_sel_written(key, written, true, true),
        }
    }

    /// `patternsel_common` (PostgreSQL 15.19's `like_support.c`) for a
    /// LIKE or ILIKE, or their negations, of this column against a
    /// constant pattern with the default escape (RP-404), or with `regex`
    /// a regex match (`~`, `~*`, `!~`, `!~*`), whose fixed prefix and rest
    /// are `regex_fixed_prefix`'s ([`regex_fixed_prefix`]). A pattern that
    /// is its own fixed prefix is `var_eq_const` of it. Otherwise the
    /// histogram's inner entries the pattern matches
    /// (`histogram_selectivity`, at least 10 of them), blended under 100
    /// with the fixed prefix's range (`prefix_selectivity`) times the rest
    /// of the pattern's guess (`like_selectivity`), clamped to
    /// `[0.0001, 0.9999]`, scaled to the rows the MCVs and NULLs leave,
    /// plus the MCVs the pattern matches. A negation is the complement
    /// less the NULLs. The caller passes only a string column, whose
    /// LIKE operator `patternsel` knows (`text`, `varchar`, `name`).
    /// `None` where the statistics are not modelled: a string not in a
    /// bytewise collation, an MCV list whose contents depend on an order
    /// not reproduced, a value not UTF-8, a regex whose prefix is not
    /// modelled.
    pub fn pattern_sel(
        &self,
        pattern: &str,
        insensitive: bool,
        negated: bool,
        regex: bool,
    ) -> Option<f64> {
        if self.stats.is_some() && !self.ordered {
            return None;
        }
        let nullfrac = self.null_frac();
        let (prefix, rest_selec, status) = if regex {
            regex_fixed_prefix(pattern, insensitive, self.c_collation)?
        } else {
            like_fixed_prefix(pattern.as_bytes(), insensitive, self.c_collation)
        };
        // The regex a regex match runs as (`eval_pattern_match_const`): the
        // linear engine, or for a back reference, which it refuses, the
        // backtracking one.
        enum Compiled {
            Linear(regex::Regex),
            Backtracking(fancy_regex::Regex),
        }
        let compiled = if regex {
            // The flags and ARE text `regcomp` compiles (RP-423): `.`
            // matches a newline unless `REG_NLSTOP`, `^` and `$` match at
            // one under `REG_NLANCH`.
            let re = crate::regex_flavour::are_text(pattern, insensitive, self.c_collation)?;
            let mut source = String::new();
            if !re.nlstop {
                source.push_str("(?s)");
            }
            if re.nlanch {
                source.push_str("(?m)");
            }
            source.push_str(&crate::scalar::pg_regex_source_nl(&re.text, re.nlstop));
            Some(
                match regex::RegexBuilder::new(&source)
                    .case_insensitive(re.icase)
                    .build()
                {
                    Ok(re) => Compiled::Linear(re),
                    Err(_) => Compiled::Backtracking(
                        fancy_regex::RegexBuilder::new(&source)
                            .case_insensitive(re.icase)
                            .build()
                            .ok()?,
                    ),
                },
            )
        } else {
            None
        };
        let matches = |v: &[u8]| -> Option<bool> {
            let v = std::str::from_utf8(v).ok()?;
            match &compiled {
                Some(Compiled::Linear(re)) => Some(re.is_match(v)),
                // A backtracking limit reached is not modelled.
                Some(Compiled::Backtracking(re)) => re.is_match(v).ok(),
                None => crate::like_match::like_match(v, pattern, Some('\\'), insensitive).ok(),
            }
        };
        let result = if status == PrefixStatus::Exact {
            self.eq_sel(&prefix, false)?
        } else {
            let slots = self.stats.map(|(_, slots)| slots);
            // `histogram_selectivity(..., 10, 1, ...)`.
            let hist_size = slots.map_or(0, |s| s.histogram.len());
            let mut selec = match slots {
                Some(s) if hist_size >= 10 => {
                    let mut nmatch = 0usize;
                    for v in &s.histogram[1..hist_size - 1] {
                        if matches(v)? {
                            nmatch += 1;
                        }
                    }
                    nmatch as f64 / (hist_size - 2) as f64
                }
                _ => -1.0,
            };
            if hist_size < 100 {
                let prefixsel = if status == PrefixStatus::Partial {
                    self.prefix_sel(&prefix)?
                } else {
                    1.0
                };
                let heursel = prefixsel * rest_selec;
                selec = if selec < 0.0 {
                    heursel
                } else {
                    let hist_weight = hist_size as f64 / 100.0;
                    selec * hist_weight + heursel * (1.0 - hist_weight)
                };
            }
            // Neither tiny nor near-certain is believed.
            selec = selec.clamp(0.0001, 0.9999);
            // `mcv_selectivity`.
            let (mut mcv_selec, mut sumcommon) = (0.0, 0.0);
            if let Some(s) = slots {
                if !self.numeric && !s.mcv_complete {
                    return None;
                }
                for (v, f) in &s.mcv {
                    if matches(v)? {
                        mcv_selec += f64::from(*f);
                    }
                    sumcommon += f64::from(*f);
                }
            }
            selec *= 1.0 - nullfrac - sumcommon;
            selec + mcv_selec
        };
        let result = if negated {
            1.0 - result - nullfrac
        } else {
            result
        };
        Some(result.clamp(0.0, 1.0))
    }

    /// `prefix_selectivity`: the histogram's share of `col >= prefix AND
    /// col < greater`, `greater` the least string `make_greater_string`
    /// finds above every string starting with the prefix, paired as a range
    /// is (`hi + lo - 1`), and never less than `col = prefix`.
    /// `DEFAULT_MATCH_SEL` with no histogram.
    fn prefix_sel(&self, prefix: &[u8]) -> Option<f64> {
        let Some((_, slots)) = self.stats else {
            return Some(DEFAULT_MATCH_SEL);
        };
        let ge = |v: &[u8]| holds(v, prefix, true, true);
        let mut prefixsel = self.histogram_selectivity(slots, (prefix, prefix), true, true, &ge)?;
        if prefixsel < 0.0 {
            return Some(DEFAULT_MATCH_SEL);
        }
        if let Some(greater) = make_greater_string(prefix, self.c_collation) {
            let lt = |v: &[u8]| holds(v, &greater, false, false);
            let topsel =
                self.histogram_selectivity(slots, (&greater, &greater), false, false, &lt)?;
            prefixsel = topsel + prefixsel - 1.0;
        }
        Some(prefixsel.max(self.eq_sel(prefix, false)?))
    }
}

/// Whether the comparison `v OP key` holds, `OP` being `>` / `>=` (`isgt`)
/// or `<` / `<=`, with equality when `iseq`, over keys that order as their
/// type does.
/// [`holds`] under the locale collation `collation`, `v` and `key` the
/// texts' bytes: `None` where they are not text the collation compares.
fn collated_holds(collation: &str, v: &[u8], key: &[u8], isgt: bool, iseq: bool) -> Option<bool> {
    use std::cmp::Ordering;
    let order = collated_order(collation, v, key)?;
    Some(match (isgt, iseq) {
        (true, true) => order != Ordering::Less,
        (true, false) => order == Ordering::Greater,
        (false, true) => order != Ordering::Greater,
        (false, false) => order == Ordering::Less,
    })
}

/// `varstr_cmp` of two texts' bytes under the locale collation
/// `collation`: a deterministic one breaks a tie by the bytes, a
/// nondeterministic one does not (RP-1838). `None` where they are not text
/// the collation compares.
fn collated_order(collation: &str, a: &[u8], b: &[u8]) -> Option<std::cmp::Ordering> {
    let (a, b) = (std::str::from_utf8(a).ok()?, std::str::from_utf8(b).ok()?);
    let resolved = crate::collation::resolve(collation).ok()?;
    if resolved.deterministic() {
        return crate::collation::compare(collation, a, b).ok();
    }
    let (ka, kb) = (
        crate::collation::sort_key(collation, a).ok()?,
        crate::collation::sort_key(collation, b).ok()?,
    );
    Some(ka.cmp(&kb))
}

fn holds(v: &[u8], key: &[u8], isgt: bool, iseq: bool) -> bool {
    match (isgt, iseq) {
        (true, true) => v >= key,
        (true, false) => v > key,
        (false, true) => v <= key,
        (false, false) => v < key,
    }
}

/// `DEFAULT_MATCH_SEL`, a pattern match with no statistics to read.
const DEFAULT_MATCH_SEL: f64 = 0.005;
/// `like_selectivity`'s guesses: a fixed character, `_`, `%`.
const FIXED_CHAR_SEL: f64 = 0.20;
const ANY_CHAR_SEL: f64 = 0.9;
const FULL_WILDCARD_SEL: f64 = 5.0;

/// `Pattern_Prefix_Status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrefixStatus {
    None,
    Partial,
    Exact,
}

/// `like_fixed_prefix` over a pattern's bytes, with the default escape
/// (`\`): the literal prefix before the first wildcard -- for ILIKE before
/// the first character whose case can vary too (`pattern_char_isalpha`:
/// an ASCII letter, and in a collation that is not `C` any byte of a
/// multibyte character) -- the selectivity of the rest
/// (`like_selectivity`), and whether the prefix is the whole pattern.
fn like_fixed_prefix(
    patt: &[u8],
    insensitive: bool,
    c_ctype: bool,
) -> (Vec<u8>, f64, PrefixStatus) {
    let isalpha = |c: u8| c.is_ascii_alphabetic() || (!c_ctype && c >= 0x80);
    let mut prefix = Vec::with_capacity(patt.len());
    let mut pos = 0;
    while pos < patt.len() {
        if patt[pos] == b'%' || patt[pos] == b'_' {
            break;
        }
        if patt[pos] == b'\\' {
            pos += 1;
            if pos >= patt.len() {
                break;
            }
        }
        if insensitive && isalpha(patt[pos]) {
            break;
        }
        prefix.push(patt[pos]);
        pos += 1;
    }
    let rest = like_selectivity(&patt[pos.min(patt.len())..]);
    let status = if pos >= patt.len() {
        PrefixStatus::Exact
    } else if !prefix.is_empty() {
        PrefixStatus::Partial
    } else {
        PrefixStatus::None
    };
    (prefix, rest, status)
}

/// `like_selectivity`: a leading run of wildcards counts nothing, then each
/// fixed character `FIXED_CHAR_SEL`, each `_` `ANY_CHAR_SEL` and each `%`
/// `FULL_WILDCARD_SEL`, the product capped at 1.
fn like_selectivity(patt: &[u8]) -> f64 {
    let mut sel = 1.0f64;
    let mut pos = patt
        .iter()
        .position(|&c| c != b'%' && c != b'_')
        .unwrap_or(patt.len());
    while pos < patt.len() {
        match patt[pos] {
            b'%' => sel *= FULL_WILDCARD_SEL,
            b'_' => sel *= ANY_CHAR_SEL,
            b'\\' => {
                pos += 1;
                if pos >= patt.len() {
                    break;
                }
                sel *= FIXED_CHAR_SEL;
            }
            _ => sel *= FIXED_CHAR_SEL,
        }
        pos += 1;
    }
    sel.min(1.0)
}

/// `regex_selectivity`'s guesses beyond `like_selectivity`'s: a bracket
/// expression, and a quantifier.
const CHAR_RANGE_SEL: f64 = 0.25;
const PARTIAL_WILDCARD_SEL: f64 = 2.0;

/// `regex_fixed_prefix` over a regex (an ARE) with the case sensitivity
/// its operator gives it: the fixed prefix `pg_regprefix` reads from the
/// compiled regex ([`regex_prefix`]), the selectivity of the rest
/// (`regex_selectivity` of the whole pattern, the prefix's characters
/// discounted), and whether the prefix is the whole match. `None` where
/// the regex's prefix is not modelled.
fn regex_fixed_prefix(
    patt: &str,
    insensitive: bool,
    c_ctype: bool,
) -> Option<(Vec<u8>, f64, PrefixStatus)> {
    let (prefix, status) = regex_prefix(patt, insensitive, c_ctype)?;
    let rest = match status {
        PrefixStatus::Exact => 1.0,
        PrefixStatus::Partial => regex_selectivity(patt.as_bytes(), prefix.len()),
        PrefixStatus::None => regex_selectivity(patt.as_bytes(), 0),
    };
    Some((prefix.into_bytes(), rest, status))
}

/// `pg_regprefix` (`findprefix` in PostgreSQL 15.20's `regprefix.c`):
/// the fixed prefix of the regex's NFA as `regcomp` builds and optimises
/// it ([`crate::regcomp::regprefix`]), compiled as `regexp_fixed_prefix`
/// compiles it, an ARE with the operator's case sensitivity. The prefix
/// is exact when the regex matches only it, and status `None`
/// (`REG_NOMATCH`) when the regex is not anchored or fixes no first
/// character. `None` for a regex `regcomp` refuses or whose NFA the model
/// does not build (RP-423).
fn regex_prefix(patt: &str, insensitive: bool, c_ctype: bool) -> Option<(String, PrefixStatus)> {
    use crate::regnfa::Prefix;
    Some(
        match crate::regcomp::regprefix(patt, insensitive, c_ctype)? {
            Prefix::NoMatch => (String::new(), PrefixStatus::None),
            Prefix::Partial(p) => (p, PrefixStatus::Partial),
            Prefix::Exact(p) => (p, PrefixStatus::Exact),
        },
    )
}

/// `regex_selectivity_sub`: each fixed character `FIXED_CHAR_SEL`, each
/// bracket expression `CHAR_RANGE_SEL` (its complement when negated),
/// each `.` `ANY_CHAR_SEL`, each quantifier `PARTIAL_WILDCARD_SEL`, a
/// parenthesized item its own contents' selectivity, and the alternatives
/// of a `|` summed, the result capped at 1. Read over the pattern's bytes.
fn regex_selectivity_sub(patt: &[u8]) -> f64 {
    let mut sel = 1.0f64;
    let mut paren_depth = 0usize;
    let mut paren_pos = 0usize;
    let mut pos = 0usize;
    let len = patt.len();
    while pos < len {
        match patt[pos] {
            b'(' => {
                if paren_depth == 0 {
                    paren_pos = pos;
                }
                paren_depth += 1;
            }
            b')' if paren_depth > 0 => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    sel *= regex_selectivity_sub(&patt[paren_pos + 1..pos]);
                }
            }
            b'|' if paren_depth == 0 => {
                sel += regex_selectivity_sub(&patt[pos + 1..]);
                break;
            }
            b'[' => {
                let mut negclass = false;
                pos += 1;
                if patt.get(pos) == Some(&b'^') {
                    negclass = true;
                    pos += 1;
                }
                if patt.get(pos) == Some(&b']') {
                    pos += 1;
                }
                while pos < len && patt[pos] != b']' {
                    pos += 1;
                }
                if paren_depth == 0 {
                    sel *= if negclass {
                        1.0 - CHAR_RANGE_SEL
                    } else {
                        CHAR_RANGE_SEL
                    };
                }
            }
            b'.' => {
                if paren_depth == 0 {
                    sel *= ANY_CHAR_SEL;
                }
            }
            b'*' | b'?' | b'+' => {
                if paren_depth == 0 {
                    sel *= PARTIAL_WILDCARD_SEL;
                }
            }
            b'{' => {
                while pos < len && patt[pos] != b'}' {
                    pos += 1;
                }
                if paren_depth == 0 {
                    sel *= PARTIAL_WILDCARD_SEL;
                }
            }
            b'\\' => {
                pos += 1;
                if pos >= len {
                    break;
                }
                if paren_depth == 0 {
                    sel *= FIXED_CHAR_SEL;
                }
            }
            _ => {
                if paren_depth == 0 {
                    sel *= FIXED_CHAR_SEL;
                }
            }
        }
        pos += 1;
    }
    sel.min(1.0)
}

/// `regex_selectivity`: [`regex_selectivity_sub`] of the pattern less a
/// trailing unescaped `$`, or, with none, times `FULL_WILDCARD_SEL` for the
/// implied trailing wildcard; a fixed prefix of `fixed_prefix_len` bytes
/// discounted (`FIXED_CHAR_SEL` each), and clamped to `[0, 1]`.
fn regex_selectivity(patt: &[u8], fixed_prefix_len: usize) -> f64 {
    let len = patt.len();
    let mut sel = if len > 0 && patt[len - 1] == b'$' && (len == 1 || patt[len - 2] != b'\\') {
        regex_selectivity_sub(&patt[..len - 1])
    } else {
        regex_selectivity_sub(patt) * FULL_WILDCARD_SEL
    };
    if fixed_prefix_len > 0 {
        let prefixsel = FIXED_CHAR_SEL.powi(i32::try_from(fixed_prefix_len).unwrap_or(i32::MAX));
        if prefixsel > 0.0 {
            sel /= prefixsel;
        }
    }
    sel.clamp(0.0, 1.0)
}

/// `make_greater_string` for a string in a bytewise collation: the
/// prefix with its last character incremented (`pg_utf8_increment`), or,
/// when that character has no successor, the last character dropped and
/// the one before incremented, until the result sorts after the prefix --
/// after the prefix with the collation's greatest of `Z`, `z`, `y` and `9`
/// appended (`z` by bytes), outside the `C` collation. `None` when no
/// character can be incremented.
fn make_greater_string(prefix: &[u8], c_collation: bool) -> Option<Vec<u8>> {
    let mut work = prefix.to_vec();
    let mut len = work.len();
    let cmp: Vec<u8> = if c_collation || len == 0 {
        prefix.to_vec()
    } else {
        let mut c = prefix.to_vec();
        c.push(b'z');
        c
    };
    while len > 0 {
        // `pg_mbcliplen`: the last character's bytes.
        let start = (0..len)
            .rev()
            .find(|&i| work[i] & 0xC0 != 0x80)
            .unwrap_or(0);
        let charlen = len - start;
        while utf8_increment(&mut work[start..len]) {
            if cmp.as_slice() < &work[..len] {
                work.truncate(len);
                return Some(work);
            }
        }
        len -= charlen;
    }
    None
}

/// `pg_utf8_increment`: the next character's bytes, in place, the last
/// byte first (left at its limit when it overflows into the one before);
/// `false` when none follows.
fn utf8_increment(ch: &mut [u8]) -> bool {
    let n = ch.len();
    if !(1..=4).contains(&n) {
        return false;
    }
    if n == 4 && ch[3] < 0xBF {
        ch[3] += 1;
        return true;
    }
    if n >= 3 && ch[2] < 0xBF {
        ch[2] += 1;
        return true;
    }
    if n >= 2 {
        let limit = match ch[0] {
            0xED => 0x9F,
            0xF4 => 0x8F,
            _ => 0xBF,
        };
        if ch[1] < limit {
            ch[1] += 1;
            return true;
        }
    }
    if matches!(ch[0], 0x7F | 0xDF | 0xEF | 0xF4) {
        return false;
    }
    ch[0] += 1;
    true
}

/// `convert_string_to_scalar`: a value and its histogram bin's bounds as
/// fractions in one base. The base spans the bytes the bounds use, widened
/// to all of `A`-`Z`, `a`-`z` or `0`-`9` where it reaches into one, and to
/// printable ASCII when under ten; the prefix all three share is dropped
/// first.
fn convert_string_to_scalar(value: &[u8], lobound: &[u8], hibound: &[u8]) -> (f64, f64, f64) {
    let at = |s: &[u8], i: usize| s.get(i).copied().unwrap_or(0);
    let mut rangelo = i32::from(at(hibound, 0));
    let mut rangehi = rangelo;
    for &c in lobound.iter().chain(hibound) {
        rangelo = rangelo.min(i32::from(c));
        rangehi = rangehi.max(i32::from(c));
    }
    for (lo, hi) in [(b'A', b'Z'), (b'a', b'z'), (b'0', b'9')] {
        let (lo, hi) = (i32::from(lo), i32::from(hi));
        if rangelo <= hi && rangehi >= lo {
            rangelo = rangelo.min(lo);
            rangehi = rangehi.max(hi);
        }
    }
    if rangehi - rangelo < 9 {
        rangelo = i32::from(b' ');
        rangehi = 127;
    }
    let mut skip = 0;
    while at(lobound, skip) != 0
        && at(lobound, skip) == at(hibound, skip)
        && at(lobound, skip) == at(value, skip)
    {
        skip += 1;
    }
    let tail = |s: &[u8]| s.get(skip..).unwrap_or(&[]).to_vec();
    (
        convert_one_string_to_scalar(&tail(value), rangelo, rangehi),
        convert_one_string_to_scalar(&tail(lobound), rangelo, rangehi),
        convert_one_string_to_scalar(&tail(hibound), rangelo, rangehi),
    )
}

/// `convert_one_string_to_scalar`: the first twelve bytes as digits of a
/// fraction in base `rangehi - rangelo + 1`, a byte outside the range
/// counting as one step beyond it.
fn convert_one_string_to_scalar(value: &[u8], rangelo: i32, rangehi: i32) -> f64 {
    let base = f64::from(rangehi - rangelo + 1);
    let (mut num, mut denom) = (0.0f64, base);
    for &c in value.iter().take(12) {
        let ch = i32::from(c).clamp(rangelo - 1, rangehi + 1);
        num += f64::from(ch - rangelo) / denom;
        denom *= base;
    }
    num
}

/// `clauselist_selectivity_or`: the arms' selectivities combined as
/// independent events, `s1 + s2 - s1 * s2`.
pub fn or_sel(arms: &[f64]) -> f64 {
    arms.iter().fold(0.0, |s1, s2| s1 + s2 - s1 * s2)
}

/// `clauselist_selectivity` over a conjunction of `(column, op, key)`
/// clauses: each clause's selectivity multiplied in, except that a column's
/// lower and upper bounds pair into `hi + lo - 1` (plus its null fraction,
/// which both exclude), a tiny or negative pair being clamped as
/// PostgreSQL clamps it, and a bound with no statistics making the pair
/// `DEFAULT_RANGE_INEQ_SEL`; of two bounds on one side the smaller counts.
/// `None` when a clause's selectivity is not modelled.
pub fn clauselist(clauses: &[(&Column, Op, Vec<u8>)]) -> Option<f64> {
    clauselist_with(clauses, &[])
}

/// `clauselist`, with `others` -- the selectivities of clauses that are not
/// comparisons with a constant (an `IN` list, a null test, an `OR`) --
/// multiplied in as they are.
pub fn clauselist_with(clauses: &[(&Column, Op, Vec<u8>)], others: &[f64]) -> Option<f64> {
    let sels = clauses
        .iter()
        .map(|(col, op, key)| Some((*col, *op, col.clause_sel(*op, key)?)))
        .collect::<Option<Vec<_>>>()?;
    Some(clauselist_of(&sels, others))
}

/// `clauselist_with` over comparisons whose own selectivities are known:
/// a comparison with a value unknown at plan time (`non_const_sel`) pairs
/// with a column's other bounds as one with a constant does, its operand
/// being pseudoconstant (RP-440).
pub fn clauselist_of(clauses: &[(&Column, Op, f64)], others: &[f64]) -> f64 {
    match (clauses, others) {
        ([(_, _, s)], []) => return *s,
        ([], [only]) => return *only,
        _ => {}
    }
    let mut s1: f64 = others.iter().product();
    // (column, lobound, hibound), newest first as `addRangeClause` links
    // them.
    let mut ranges: Vec<(&Column, Option<f64>, Option<f64>)> = Vec::new();
    for (col, op, s2) in clauses {
        let s2 = *s2;
        let lower = match op {
            Op::Gt | Op::Ge => true,
            Op::Lt | Op::Le => false,
            _ => {
                s1 *= s2;
                continue;
            }
        };
        let slot = match ranges.iter_mut().find(|r| std::ptr::eq(r.0, *col)) {
            Some(r) => r,
            None => {
                ranges.insert(0, (col, None, None));
                &mut ranges[0]
            }
        };
        let bound = if lower { &mut slot.1 } else { &mut slot.2 };
        *bound = Some(bound.map_or(s2, |b| b.min(s2)));
    }
    for (col, lo, hi) in ranges {
        s1 *= match (lo, hi) {
            (Some(lo), Some(hi)) if lo == DEFAULT_INEQ_SEL || hi == DEFAULT_INEQ_SEL => {
                DEFAULT_RANGE_INEQ_SEL
            }
            (Some(lo), Some(hi)) => {
                let s2 = hi + lo - 1.0 + col.null_frac();
                if s2 > 0.0 {
                    s2
                } else if s2 < -0.01 {
                    DEFAULT_RANGE_INEQ_SEL
                } else {
                    1.0e-10
                }
            }
            (Some(s), None) | (None, Some(s)) => s,
            (None, None) => 1.0,
        };
    }
    s1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_keys_order_as_the_numbers_with_nan_last() {
        let xs = [
            f64::NEG_INFINITY,
            -2.5,
            -0.0,
            0.0,
            1e-300,
            3.0,
            f64::INFINITY,
            f64::NAN,
        ];
        let keys: Vec<Vec<u8>> = xs.iter().map(|x| float_key(*x)).collect();
        assert!(keys.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(float_key(-0.0), float_key(0.0));
        assert_eq!(float_of_key(&float_key(-2.5)), Some(-2.5));
        assert!(float_of_key(&float_key(f64::NAN)).is_some_and(f64::is_nan));
    }

    /// A bound whose value is unknown at plan time pairs with the column's
    /// other bound: `a > $0 and a < 100` selects `DEFAULT_RANGE_INEQ_SEL`,
    /// 5 of 1000 rows on PostgreSQL 15.20, not a product (RP-440).
    #[test]
    fn an_unknown_bound_pairs_into_a_range() {
        let col = Column {
            stats: None,
            unique: false,
            boolean: false,
            numeric: true,
            scalar: None,
            ordered: true,
            string: false,
            c_collation: false,
            foreign_collation: false,
            collation: None,
            actual: None,
            pad: 0,
            tuples: 1000.0,
        };
        let unknown = col.non_const_sel(Op::Gt);
        assert_eq!(unknown, DEFAULT_INEQ_SEL);
        let pair = [(&col, Op::Gt, unknown), (&col, Op::Lt, 0.099)];
        assert_eq!(clauselist_of(&pair, &[]), DEFAULT_RANGE_INEQ_SEL);
        assert_eq!(clauselist_of(&pair[..1], &[0.5]), 0.5 * unknown);
    }

    /// `booltestsel` and `boolvarsel` over `dn`'s column: a quarter TRUE,
    /// half FALSE, a quarter NULL, FALSE the first MCV (PostgreSQL 15.20:
    /// 250, 750, 500, 500, 250 and 750 rows of 1000).
    #[test]
    fn boolean_tests_follow_the_first_mcv_and_the_null_fraction() {
        let (t, f) = (vec![1u8], vec![0u8]);
        let slots = Slots {
            mcv: vec![(f.clone(), 0.5), (t.clone(), 0.25)],
            histogram: vec![],
            correlation: None,
            mcv_complete: true,
            sorted: true,
        };
        let stats = crate::hashagg::ColumnStats {
            null_frac: 0.25,
            distinct: 2.0,
            width: 1,
        };
        let col = Column {
            stats: Some((stats, &slots)),
            unique: false,
            boolean: true,
            numeric: false,
            scalar: None,
            ordered: false,
            string: false,
            c_collation: false,
            foreign_collation: false,
            collation: None,
            actual: None,
            pad: 0,
            tuples: 1000.0,
        };
        let sel = |test| col.bool_test_sel(test, &t).unwrap();
        assert_eq!(sel(BoolTest::IsTrue), 0.25);
        assert_eq!(sel(BoolTest::IsNotTrue), 0.75);
        assert_eq!(sel(BoolTest::IsFalse), 0.5);
        assert_eq!(sel(BoolTest::IsNotFalse), 0.5);
        assert_eq!(sel(BoolTest::IsUnknown), 0.25);
        assert_eq!(sel(BoolTest::IsNotUnknown), 0.75);
        assert_eq!(col.bool_var_sel(&t), Some(0.25));
        // Without an MCV list half the non-NULL rows are taken as TRUE.
        let bare = Slots {
            mcv: vec![],
            ..slots.clone()
        };
        let col = Column {
            stats: Some((stats, &bare)),
            ..col
        };
        assert_eq!(col.bool_test_sel(BoolTest::IsTrue, &t), Some(0.375));
        assert_eq!(col.bool_test_sel(BoolTest::IsNotFalse, &t), Some(0.625));
        // Without statistics: the defaults, and 0.5 for the column alone.
        let col = Column { stats: None, ..col };
        assert_eq!(col.bool_var_sel(&t), Some(0.5));
        assert_eq!(col.bool_test_sel(BoolTest::IsFalse, &t), Some(0.5));
        assert_eq!(col.bool_test_sel(BoolTest::IsUnknown, &t), Some(0.005));
    }

    #[test]
    fn distinct_stats_follow_the_track_list() {
        // A new value goes in at the head of the count-1 entries, so 6
        // overtakes 5 and an equal count does not move 5 back up.
        let (slots, distinct) = distinct_slots_of(&ints([5, 6, 6, 5].into_iter()), 10, 0.0, 4.0);
        assert_eq!(distinct, -0.5);
        assert_eq!(slots.mcv, vec![(int_key(6), 0.5), (int_key(5), 0.5)]);
        // One singleton: Duj1 gives 3, over a tenth of the rows.
        let mut values = ints([1, 2, 2, 3, 3, 3].into_iter());
        values.push(None);
        let (slots, distinct) = distinct_slots_of(&values, 10, 1.0 / 7.0, 7.0);
        assert_eq!(distinct, (-3.0f64 / 7.0) as f32);
        assert_eq!(
            slots.mcv.iter().map(|m| m.0.clone()).collect::<Vec<_>>(),
            keys(&[3, 2, 1])
        );
        assert!(slots.histogram.is_empty() && slots.correlation.is_none());
    }

    /// PostgreSQL 15.19's row estimates (`EXPLAIN`, C locale) over 30
    /// analysed rows of `repeat('x', g)`, g from 1 to 30: thirty distinct
    /// strings, so no MCVs and a histogram of all thirty, under the 100
    /// entries past which `patternsel` reads the histogram alone (RP-404).
    #[test]
    fn patterns_and_text_ranges_match_postgres() {
        let values: Vec<Sampled> = (1..=30)
            .map(|g| Some(("x".repeat(g).into_bytes(), g + 1)))
            .collect();
        let stats = crate::hashagg::analyze_column(&values, -1);
        let slots = scalar_slots(&values, 100);
        let col = Column {
            stats: Some((stats, &slots)),
            unique: false,
            boolean: false,
            numeric: false,
            scalar: None,
            ordered: true,
            string: true,
            c_collation: true,
            foreign_collation: false,
            collation: None,
            actual: None,
            pad: 0,
            tuples: 30.0,
        };
        let rows = |sel: f64| crate::costsize::clamp_row_est(sel * 30.0);
        for (pattern, insensitive, negated, expected) in [
            ("x%", false, false, 30.0),
            ("xxx%", false, false, 29.0),
            ("%x", false, false, 13.0),
            ("xx_x%", false, false, 29.0),
            ("x%", false, true, 1.0),
            ("xxxxx", false, false, 1.0),
            ("X%", true, false, 30.0),
            ("y%", false, false, 1.0),
        ] {
            let sel = col
                .pattern_sel(pattern, insensitive, negated, false)
                .unwrap();
            assert_eq!(rows(sel), expected, "{pattern} {insensitive} {negated}");
        }
        let gt = col.clause_sel(Op::Gt, b"xxxx").unwrap();
        assert_eq!(rows(gt), 27.0);
        let lt = col.clause_sel(Op::Lt, b"xxx").unwrap();
        assert_eq!(rows(lt), 1.0);
    }

    /// `regex_fixed_prefix`'s prefixes, each measured on PostgreSQL 15.19
    /// as the index condition a `~` (or `~*`) over a `C`-collated indexed
    /// column takes (`c >= prefix AND c < greater`, or `c = prefix` when
    /// exact); `None` where the walk is not modelled.
    #[test]
    fn regex_prefixes_match_postgres() {
        use PrefixStatus::{Exact, None as NoMatch, Partial};
        for (pattern, insensitive, expected) in [
            ("^abc", false, Some(("abc", Partial))),
            ("^abc", true, Some(("", NoMatch))),
            ("^abc$", false, Some(("abc", Exact))),
            ("^ab*c", false, Some(("a", Partial))),
            ("^ab+c", false, Some(("ab", Partial))),
            ("^ab{2}c", false, Some(("abbc", Partial))),
            ("^ab{2,3}c", false, Some(("a", Partial))),
            ("^ab{1,2}c", false, Some(("a", Partial))),
            ("^ab{0,1}c", false, Some(("a", Partial))),
            ("^ab{1,}c", false, Some(("ab", Partial))),
            ("^ab{3,}c", false, Some(("ab", Partial))),
            ("^ab{3,3}c", false, Some(("abbbc", Partial))),
            ("^ab{1,1}c", false, Some(("abc", Partial))),
            ("^a(bc){2}d", false, Some(("abcbcd", Partial))),
            ("^a(b){2}", false, Some(("abb", Partial))),
            ("^a(b)c+", false, Some(("abc", Partial))),
            ("^ab{0}c", false, Some(("ac", Partial))),
            ("^a{1}b", false, Some(("ab", Partial))),
            ("^a(bc)d", false, Some(("abcd", Partial))),
            ("^a(?:bc)d", false, Some(("abcd", Partial))),
            ("^(a)", false, Some(("a", Partial))),
            ("^a(bc)*d", false, Some(("a", Partial))),
            ("^a(b|c)", false, Some(("a", Partial))),
            ("^a(bc|bd)", false, Some(("ab", Partial))),
            ("^a(b|bd)", false, Some(("ab", Partial))),
            ("^a((b)c|bd)", false, Some(("ab", Partial))),
            ("^a(bc|d)", false, Some(("a", Partial))),
            ("^a(|b)", false, Some(("a", Partial))),
            ("^a(b?c|bd)", false, Some(("a", Partial))),
            ("^a(b|c)$", false, Some(("a", Partial))),
            ("^a[b]c", false, Some(("abc", Partial))),
            ("^[a-a]b", false, Some(("ab", Partial))),
            ("^[]]x", false, Some(("]x", Partial))),
            ("^[.]x", false, Some((".x", Partial))),
            ("^a[bc]", false, Some(("a", Partial))),
            ("^a[[:digit:]]", false, Some(("a", Partial))),
            ("^a.c", false, Some(("a", Partial))),
            (r"^a\.c", false, Some(("a.c", Partial))),
            (r"^a\dc", false, Some(("a", Partial))),
            (r"^a\tb", false, Some(("a\tb", Partial))),
            (r"^a\Bb", false, Some(("a\\b", Partial))),
            ("^ab*?c", false, Some(("a", Partial))),
            ("^ab?", false, Some(("a", Partial))),
            ("^a?b", false, Some(("", NoMatch))),
            ("^aB", false, Some(("aB", Partial))),
            ("^1x2", false, Some(("1x2", Partial))),
            ("^1x2", true, Some(("1", Partial))),
            ("^1[x]", true, Some(("1", Partial))),
            ("^12$", true, Some(("12", Exact))),
            (r"^1\$", false, Some(("1$", Partial))),
            ("^$", false, Some(("", Exact))),
            ("^(?:ab|ac)", false, Some(("a", Partial))),
            ("^(?:w|^x)0", false, Some(("", NoMatch))),
            ("(?:^w|^x)0", false, Some(("", NoMatch))),
            ("^(?:^ab|^ab)", false, Some(("", NoMatch))),
            ("^(?:w|^x)?0", false, Some(("", NoMatch))),
            // A branch whose `^` follows a character is pruned as dead
            // (RP-423).
            ("^x(?:^w|y)0", false, Some(("xy0", Partial))),
            ("^w(?:^x|0)0", false, Some(("w00", Partial))),
            ("^w(?:^x|^y)0", false, Some(("", NoMatch))),
            ("^w(?:^x|0)?1", false, Some(("w", Partial))),
            ("^w(x|^y|z)1", false, Some(("w", Partial))),
            ("^", false, Some(("", NoMatch))),
            ("abc", false, Some(("", NoMatch))),
            ("^ab|^ac", false, Some(("", NoMatch))),
            ("^a|b", false, Some(("", NoMatch))),
            ("a|^b", false, Some(("", NoMatch))),
            ("^a$|^b$", false, Some(("", NoMatch))),
            // A group repeated at least once: its first character's arc
            // goes to two states (RP-423).
            ("^(ab)+c", false, Some(("a", Partial))),
            ("^a(b)+", false, Some(("ab", Partial))),
            ("^(w0)+1", false, Some(("w", Partial))),
            ("^x(ab)+", false, Some(("xa", Partial))),
            ("^(ab)+$", false, Some(("a", Partial))),
            ("^(a|b)+c", false, Some(("", NoMatch))),
            ("^((ab))+c", false, Some(("a", Partial))),
            ("^(a(b))+c", false, Some(("a", Partial))),
            ("^(ab)+?c", false, Some(("a", Partial))),
            // A group repeated `{m,}`, m >= 2: one whole copy, then the
            // loop's choice (RP-423).
            ("^(ab){2,}c", false, Some(("ab", Partial))),
            ("^(ab){3,}c", false, Some(("ab", Partial))),
            ("^(w0){2,}1", false, Some(("w0", Partial))),
            ("^(?:ab){2,}c", false, Some(("ab", Partial))),
            ("^(a|b){2,}c", false, Some(("", NoMatch))),
            ("^(a(b)*){2,}", false, Some(("a", Partial))),
            ("^x(abc){2,}", false, Some(("xabc", Partial))),
            ("^(ab){2,}$", false, Some(("ab", Partial))),
            ("^(ab*c){2,}", false, Some(("a", Partial))),
            // A non-capturing one is not rewritten: one copy, then the
            // loop's choice.
            ("^(?:ab)+c", false, Some(("ab", Partial))),
            ("^x(?:ab)+y", false, Some(("xab", Partial))),
            // A group repeated within a bounded range fixes nothing of
            // itself (PostgreSQL 15.19, a "C" column's Index Cond).
            ("^(ab){1,3}", false, Some(("", NoMatch))),
            ("^(w0){1,2}1", false, Some(("", NoMatch))),
            ("^(?:ab){1,2}c", false, Some(("", NoMatch))),
            ("^(ab){0,2}c", false, Some(("", NoMatch))),
            ("^x(ab){1,2}", false, Some(("x", Partial))),
            ("^xy(?:ab){2,4}c", false, Some(("xy", Partial))),
            ("^x(a){2,5}", false, Some(("x", Partial))),
            ("^(ab|ac){1,2}", false, Some(("", NoMatch))),
            // A `^` no character precedes is the match's anchor
            // (PostgreSQL 15.19, a "C" column's Index Cond: `w01` for
            // each of the first four).
            ("^(?:^w0)1", false, Some(("w01", Partial))),
            ("^(^w0)1", false, Some(("w01", Partial))),
            ("(?:^w0)1", false, Some(("w01", Partial))),
            ("^(?:^w0)+1", false, Some(("w01", Partial))),
            ("(^a)", false, Some(("a", Partial))),
            // A `^` every path meets after a character: the regex cannot
            // match (`REG_UIMPOSSIBLE`), and `pg_regprefix` finds none.
            ("^w(?:^0)1", false, Some(("", PrefixStatus::None))),
            ("^(?:^w)(?:^0)1", false, Some(("", PrefixStatus::None))),
            // A `^` nothing precedes in an optional group: `pre`'s BOS arcs
            // reach two states (RP-423).
            ("^(?:^w0)?1", false, Some(("", NoMatch))),
            ("(?:^w)?0", false, Some(("", NoMatch))),
            ("^(^w)*0", false, Some(("", NoMatch))),
            // A back reference to an unclosed group: refused.
            ("^a\\1", false, None),
            // A back reference is a copy of the group it names, as
            // PostgreSQL 15.19's index conditions show.
            (r"^(w)\1", false, Some(("ww", Partial))),
            (r"^a(b)\1c", false, Some(("abbc", Partial))),
            (r"^a(b)c\1d", false, Some(("abcbd", Partial))),
            (r"^(ab)\1x", false, Some(("ababx", Partial))),
            (r"^(a)\1$", false, Some(("aa", Exact))),
            (r"^a(b*)\1c", false, Some(("a", Partial))),
            (r"^a(b|c)\1d", false, Some(("a", Partial))),
            (r"^a(b)x(c)\2\1", false, Some(("abxccb", Partial))),
            (r"^a(?:b)(c)\1", false, Some(("abcc", Partial))),
            (r"^a(b)?\1", false, Some(("a", Partial))),
            // A director and embedded options, and the flavour they
            // leave (RP-423): each a "C" column's Index Cond on
            // PostgreSQL 15.20, or its absence.
            ("(?x)^w 0 0", false, Some(("w00", Partial))),
            ("(?x)^w0 # c", false, Some(("w0", Partial))),
            ("(?x)^w0 * 1", false, Some(("w", Partial))),
            (r"(?x)^w\ 0", false, Some(("w 0", Partial))),
            ("(?x)^w[ ]0", false, Some(("w 0", Partial))),
            ("(?x) ^ (?:w 0) 1", false, Some(("w01", Partial))),
            ("^w(?#c)00", false, Some(("w00", Partial))),
            ("(?i)^w00", false, Some(("", NoMatch))),
            ("(?i)^00", false, Some(("00", Partial))),
            ("(?ic)^w00", false, Some(("w00", Partial))),
            ("(?ci)^w00", false, Some(("", NoMatch))),
            ("(?c)^w00", true, Some(("w00", Partial))),
            ("(?q)^w00", false, Some(("", NoMatch))),
            ("***=^w00", false, Some(("", NoMatch))),
            ("***:^w00", false, Some(("w00", Partial))),
            ("***:(?x)^w 0", false, Some(("w0", Partial))),
            ("(?n)^w00", false, Some(("", NoMatch))),
            ("(?m)^w00", false, Some(("", NoMatch))),
            ("(?w)^w00", false, Some(("", NoMatch))),
            ("(?p)^w00", false, Some(("w00", Partial))),
            ("(?s)^w00", false, Some(("w00", Partial))),
            ("(?t)^w00", false, Some(("w00", Partial))),
            ("(?e)^w00", false, Some(("w00", Partial))),
            (r"(?e)^w\d", false, Some(("wd", Partial))),
            (r"(?e)^w(0)\1", false, Some(("w01", Partial))),
            ("(?b)^w0+", false, Some(("w0+", Partial))),
            (r"(?b)^w0\{2\}", false, Some(("w00", Partial))),
            (r"(?b)\(^w\)0", false, Some(("w0", Partial))),
            (r"(?b)^w\(0\)\1", false, Some(("w00", Partial))),
            ("(?b)^*w", false, Some(("*w", Partial))),
            ("(?b)^w0$", false, Some(("w0", Exact))),
            ("(?b)^w0$x", false, Some(("w0$x", Partial))),
            ("(?bx)^w 0 0", false, Some(("w00", Partial))),
            (r"(?e)^w[\]0", false, Some(("w\\0", Partial))),
            (r"^w[\\]0", false, Some(("w\\0", Partial))),
            (r"^w[\]]0", false, Some(("w]0", Partial))),
            (r"^w[a\-]0", false, Some(("w", Partial))),
            (r"^w[\d]0", false, Some(("w", Partial))),
            // Refused by `regcomp`.
            ("(?z)^w00", false, None),
            ("***?", false, None),
        ] {
            let got = regex_prefix(pattern, insensitive, true);
            let got = got.as_ref().map(|(p, s)| (p.as_str(), *s));
            assert_eq!(got, expected, "{pattern} {insensitive}");
        }
    }

    /// `regex_selectivity`, transcribed from PostgreSQL 15.19's
    /// `like_support.c`: an implied trailing wildcard without a `$`, the
    /// fixed prefix discounted, the result clamped to 1.
    #[test]
    fn regex_selectivity_follows_postgres() {
        let close = |a: f64, b: f64| (a - b).abs() < 1e-12;
        // `w01`: three fixed characters and the trailing wildcard.
        assert!(close(regex_selectivity(b"w01", 0), 0.2f64.powi(3) * 5.0));
        // A trailing `$` drops the wildcard; an escaped one does not.
        assert!(close(regex_selectivity(b"ab$", 0), 0.04));
        assert!(close(regex_selectivity(br"a\$", 0), 0.04 * 5.0));
        // Brackets, `.`, quantifiers, groups and alternatives.
        assert!(close(
            regex_selectivity(b"a[bc].x*$", 0),
            0.2 * 0.25 * 0.9 * 0.2 * 2.0
        ));
        assert!(close(regex_selectivity(b"[^a]$", 0), 0.75));
        assert!(close(regex_selectivity(b"(ab)c$", 0), 0.04 * 0.2));
        assert!(close(regex_selectivity(b"ab|c$", 0), 0.04 + 0.2));
        // `^abcd` with its prefix `abcd` discounted: the `^`, a fixed
        // character, and the wildcard.
        assert!(close(regex_selectivity(b"^abcd", 4), 1.0));
        assert!(close(regex_selectivity(b"^abcd.x$", 4), 0.2 * 0.9 * 0.2));
    }

    /// `like_fixed_prefix` and `like_selectivity`: the prefix stops at the
    /// first wildcard (for ILIKE at a letter too), a leading wildcard
    /// counts nothing, and a pattern with no wildcard is exact.
    #[test]
    fn like_prefixes_are_postgres() {
        let (p, rest, status) = like_fixed_prefix(b"ab%c", false, true);
        assert_eq!((p.as_slice(), status), (&b"ab"[..], PrefixStatus::Partial));
        assert!((rest - FIXED_CHAR_SEL).abs() < 1e-12);
        let (p, rest, status) = like_fixed_prefix(b"%x_", false, true);
        assert_eq!((p.as_slice(), status), (&b""[..], PrefixStatus::None));
        assert!((rest - FIXED_CHAR_SEL * ANY_CHAR_SEL).abs() < 1e-12);
        let (p, _, status) = like_fixed_prefix(br"a\%b", false, true);
        assert_eq!((p.as_slice(), status), (&b"a%b"[..], PrefixStatus::Exact));
        let (p, rest, status) = like_fixed_prefix(b"1a%", true, true);
        assert_eq!((p.as_slice(), status), (&b"1"[..], PrefixStatus::Partial));
        assert_eq!(rest, 1.0);
        // Outside the C collation a multibyte character's case may vary.
        let (p, _, _) = like_fixed_prefix("1é%".as_bytes(), true, false);
        assert_eq!(p, b"1");
        let (p, _, _) = like_fixed_prefix("1é%".as_bytes(), true, true);
        assert_eq!(p, "1é".as_bytes());
    }

    /// `make_greater_string` increments the last character
    /// (`pg_utf8_increment`), dropping one that has no successor.
    #[test]
    fn greater_strings_are_postgres() {
        assert_eq!(make_greater_string(b"x", true).unwrap(), b"y");
        assert_eq!(make_greater_string(b"x", false).unwrap(), b"y");
        assert_eq!(make_greater_string(b"az", false).unwrap(), b"a{");
        assert_eq!(make_greater_string(b"a\x7f", true).unwrap(), b"b");
        assert_eq!(make_greater_string(b"\x7f", true), None);
        assert_eq!(
            make_greater_string("é".as_bytes(), true).unwrap(),
            "ê".as_bytes()
        );
    }

    /// `convert_string_to_scalar`: `b` between `a` and `c` in base 26, the
    /// range widened to the lower-case letters.
    #[test]
    fn strings_convert_in_the_letters_base() {
        let (v, lo, hi) = convert_string_to_scalar(b"b", b"a", b"c");
        assert_eq!((v, lo, hi), (1.0 / 26.0, 0.0, 2.0 / 26.0));
        // The prefix all three share is dropped first.
        let (v, lo, hi) = convert_string_to_scalar(b"w0500", b"w0491", b"w0501");
        assert!(lo < v && v < hi);
    }

    fn ints(vals: impl Iterator<Item = i64>) -> Vec<Sampled> {
        vals.map(|n| Some((int_key(n), 0))).collect()
    }

    fn keys(vals: &[i64]) -> Vec<Vec<u8>> {
        vals.iter().map(|&n| int_key(n)).collect()
    }

    /// PostgreSQL 15.19, `analyze` over 3,000 rows, then `pg_stats`:
    /// `(i * 7) % 11` keeps all 11 values as MCVs, the more common first
    /// and equal counts in value order, correlation 0.08999909; `i % 150`
    /// keeps the first 100 of its 150 equally common values, the histogram
    /// holding the other 50 (correlation 0.054661117); `i` has no MCVs and
    /// a histogram of every 30th value, correlation 1; and 2,996 rows of
    /// 100 with 1 to 4 once each keep 100 (0.99866664) and 1 2 3 4.
    #[test]
    fn slots_are_what_postgres_stores() {
        let g = scalar_slots(&ints((1..=3000).map(|i| (i * 7) % 11)), 100);
        let order: Vec<i64> = g.mcv.iter().map(|(k, _)| int_of_key(k).unwrap()).collect();
        assert_eq!(order, [1, 2, 3, 5, 6, 7, 9, 10, 0, 4, 8]);
        assert_eq!(g.mcv[0].1, 0.091);
        assert_eq!(g.mcv[10].1, 0.090_666_67);
        assert!(g.histogram.is_empty());
        assert_eq!(g.correlation, Some(0.089_999_09));

        let h = scalar_slots(&ints((1..=3000).map(|i| i % 150)), 100);
        assert_eq!(
            h.mcv.iter().map(|m| m.0.clone()).collect::<Vec<_>>(),
            keys(&(0..100).collect::<Vec<_>>())
        );
        assert_eq!(h.mcv[0].1, 0.006_666_667);
        assert_eq!(h.histogram, keys(&(100..150).collect::<Vec<_>>()));
        assert_eq!(h.correlation, Some(0.054_661_117));
        assert!(!h.mcv_complete);

        let k = scalar_slots(&ints(1..=3000), 100);
        assert!(k.mcv.is_empty());
        let bounds: Vec<i64> = std::iter::once(1)
            .chain((1..=100).map(|b| b * 30))
            .collect();
        assert_eq!(k.histogram, keys(&bounds));
        assert_eq!(k.correlation, Some(1.0));

        let m = scalar_slots(&ints((1..=3000).map(|i| if i < 5 { i } else { 100 })), 100);
        assert_eq!(m.mcv, vec![(int_key(100), 0.998_666_64)]);
        assert_eq!(m.histogram, keys(&[1, 2, 3, 4]));
        assert_eq!(m.correlation, Some(1.0));
    }

    /// PostgreSQL 15.19's row estimates (`EXPLAIN`) over analysed tables
    /// (k int primary key, g int), g = (i * 7) % 11: over 300 rows `k > 5`
    /// keeps 295, `k > 5 and k < 30` 24 and `g = 3` 28; over 3,000 rows
    /// `k < 10` keeps 9. k's histogram ends are read from its index.
    #[test]
    fn estimates_match_postgres() {
        let column = |n: i64, f: &dyn Fn(i64) -> i64| {
            let values = ints((1..=n).map(f));
            (
                crate::hashagg::analyze_column(&values, 4),
                scalar_slots(&values, 100),
            )
        };
        let (k300, k300_slots) = column(300, &|i| i);
        let k = |stats, slots, tuples: f64| Column {
            stats: Some((stats, slots)),
            unique: true,
            boolean: false,
            numeric: true,
            scalar: None,
            ordered: false,
            string: false,
            c_collation: false,
            foreign_collation: false,
            collation: None,
            actual: Some((int_key(1), int_key(tuples as i64))),
            pad: 0,
            tuples,
        };
        let k300 = k(k300, &k300_slots, 300.0);
        let rows = |sel: f64, tuples: f64| crate::costsize::clamp_row_est(sel * tuples);
        assert_eq!(
            rows(k300.clause_sel(Op::Gt, &int_key(5)).unwrap(), 300.0),
            295.0
        );
        let pair = clauselist(&[(&k300, Op::Gt, int_key(5)), (&k300, Op::Lt, int_key(30))]);
        assert_eq!(rows(pair.unwrap(), 300.0), 24.0);
        let (k3000, k3000_slots) = column(3000, &|i| i);
        let k3000 = k(k3000, &k3000_slots, 3000.0);
        assert_eq!(
            rows(k3000.clause_sel(Op::Lt, &int_key(10)).unwrap(), 3000.0),
            9.0
        );
        let (g, g_slots) = column(300, &|i| (i * 7) % 11);
        let g = Column {
            stats: Some((g, &g_slots)),
            unique: false,
            boolean: false,
            numeric: true,
            scalar: None,
            ordered: false,
            string: false,
            c_collation: false,
            foreign_collation: false,
            collation: None,
            actual: None,
            pad: 0,
            tuples: 300.0,
        };
        assert_eq!(
            rows(g.clause_sel(Op::Eq, &int_key(3)).unwrap(), 300.0),
            28.0
        );
    }

    /// PostgreSQL 15.20's estimate of `n = 'n1'` over 2,000 analysed rows
    /// `'n'||(i%200)` of a `name` (or a `text` in `C.UTF-8`): 10 rows. Two
    /// hundred values repeat, more than the MCV list holds, but a bytewise
    /// column's keys order as `compute_scalar_stats` sorts them, so which
    /// of the tied values it kept is known (RP-1499); in an order not
    /// reproduced it is not.
    #[test]
    fn an_ordered_string_equality_reads_an_incomplete_mcv_list() {
        let values: Vec<Sampled> = (1..=2000)
            .map(|i| Some((format!("n{}", i % 200).into_bytes(), 0)))
            .collect();
        let stats = crate::hashagg::analyze_column(&values, -1);
        let slots = scalar_slots(&values, 100);
        assert!(!slots.mcv_complete);
        let column = |ordered: bool| Column {
            stats: Some((stats, &slots)),
            unique: false,
            boolean: false,
            numeric: false,
            scalar: None,
            ordered,
            string: true,
            c_collation: false,
            foreign_collation: false,
            collation: None,
            actual: None,
            pad: 0,
            tuples: 2000.0,
        };
        let rows = |sel: f64| crate::costsize::clamp_row_est(sel * 2000.0);
        assert_eq!(rows(column(true).clause_sel(Op::Eq, b"n1").unwrap()), 10.0);
        assert_eq!(
            rows(column(true).clause_sel(Op::Ne, b"n1").unwrap()),
            1990.0
        );
        assert_eq!(column(false).clause_sel(Op::Eq, b"n1"), None);
    }

    /// A sample sorted in an order its keys do not have (a collation's,
    /// RP-1500): the histogram and the MCV list's ties follow that order,
    /// the correlation is measured in it, and an equality may read an
    /// incomplete MCV list, whose tied values are then PostgreSQL's.
    #[test]
    fn a_sample_sorted_by_a_collation_orders_its_slots() {
        // Case-insensitive first, lower case before upper on a tie, as
        // `en-x-icu` orders `a, A, b, B`.
        let order = |k: &[u8]| -> Vec<u8> {
            let mut key = k.to_ascii_lowercase();
            key.push(0);
            key.extend(k.iter().map(|b| u8::from(b.is_ascii_uppercase())));
            key
        };
        let words = ["B", "a", "b", "A"];
        let values: Vec<Sampled> = words
            .iter()
            .map(|w| Some((w.as_bytes().to_vec(), 2)))
            .collect();
        let slots = scalar_slots_ordered(&values, 100, None, Some(&order));
        assert!(slots.sorted);
        let hist: Vec<&[u8]> = slots.histogram.iter().map(Vec::as_slice).collect();
        assert_eq!(hist, [&b"a"[..], b"A", b"b", b"B"]);
        // Heap order B a b A is collation positions 3 0 2 1.
        let bytewise = scalar_slots(&values, 100);
        assert!(!bytewise.sorted);
        assert_ne!(slots.correlation, bytewise.correlation);
        assert_eq!(slots.correlation, Some(-0.4));
        // Ties in count: the earlier value in the collation's order leads.
        let mut values: Vec<Sampled> = Vec::new();
        for _ in 0..3 {
            for w in ["B", "c", "a"] {
                values.push(Some((w.as_bytes().to_vec(), 2)));
            }
        }
        let slots = scalar_slots_ordered(&values, 2, None, Some(&order));
        assert!(!slots.mcv_complete);
        let mcv: Vec<&[u8]> = slots.mcv.iter().map(|(k, _)| k.as_slice()).collect();
        assert_eq!(mcv, [&b"a"[..], b"B"]);
        let stats = crate::hashagg::analyze_column(&values, -1);
        let column = Column {
            stats: Some((stats, &slots)),
            unique: false,
            boolean: false,
            numeric: false,
            scalar: None,
            ordered: false,
            string: true,
            c_collation: false,
            foreign_collation: false,
            collation: None,
            actual: None,
            pad: 0,
            tuples: 9.0,
        };
        assert!(column.clause_sel(Op::Eq, b"a").is_some());
    }

    /// PostgreSQL 15.19's row estimates over 300 analysed rows: `g in (1, 2,
    /// 3)` with g = (i * 7) % 11 keeps 82 (the three MCV frequencies summed);
    /// over (g a fifth NULL, else (i * 3) % 7; h = i % 4), `g = 3 or h = 1`
    /// keeps 101, `g is null` 60 and `g is not null` 240.
    #[test]
    fn in_or_and_null_tests_match_postgres() {
        let column = |values: Vec<Sampled>| {
            let stats = crate::hashagg::analyze_column(&values, 4);
            (stats, scalar_slots(&values, 100))
        };
        fn model((stats, slots): &(ColumnStats, Slots)) -> Column<'_> {
            Column {
                stats: Some((*stats, slots)),
                unique: false,
                boolean: false,
                numeric: true,
                scalar: None,
                ordered: false,
                string: false,
                c_collation: false,
                foreign_collation: false,
                collation: None,
                actual: None,
                pad: 0,
                tuples: 300.0,
            }
        }
        let rows = |sel: f64| crate::costsize::clamp_row_est(sel * 300.0);
        let g = column(ints((1..=300).map(|i| (i * 7) % 11)));
        let keys: Vec<Vec<u8>> = [1, 2, 3].iter().map(|&n| int_key(n)).collect();
        assert_eq!(rows(model(&g).in_sel(&keys).unwrap()), 82.0);
        let gn: Vec<Sampled> = (1..=300)
            .map(|i| (i % 5 != 0).then(|| (int_key((i * 3) % 7), 0)))
            .collect();
        let gn = column(gn);
        let h = column(ints((1..=300).map(|i| i % 4)));
        let arms = [
            model(&gn).clause_sel(Op::Eq, &int_key(3)).unwrap(),
            model(&h).clause_sel(Op::Eq, &int_key(1)).unwrap(),
        ];
        assert_eq!(rows(or_sel(&arms)), 101.0);
        assert_eq!(rows(model(&gn).null_sel(true)), 60.0);
        assert_eq!(rows(model(&gn).null_sel(false)), 240.0);
    }
}

#[cfg(test)]
mod collated_range_tests {
    use super::*;

    /// A range under a locale collation compares as the collation orders
    /// (RP-1806): `'B' < 'b'` by the bytes, after it in `en-x-icu`.
    #[test]
    fn a_range_under_a_locale_collation_compares_as_it_orders() {
        assert!(holds(b"B", b"b", false, false));
        assert_eq!(
            collated_holds("en-x-icu", b"B", b"b", false, false),
            Some(false)
        );
        assert_eq!(
            collated_holds("en-x-icu", "ä".as_bytes(), b"b", false, false),
            Some(true)
        );
        assert_eq!(
            collated_holds("en-x-icu", b"b", b"b", false, true),
            Some(true)
        );
        assert_eq!(
            collated_holds("en-x-icu", b"b", b"b", true, false),
            Some(false)
        );
        // Not text: not modelled.
        assert_eq!(
            collated_holds("en-x-icu", &[0xff], b"b", false, false),
            None
        );
    }
}
