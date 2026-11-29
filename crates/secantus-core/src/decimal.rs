//! Exact decimal128 arithmetic — the numeric domain `$inc` / `$mul` / `$sum` /
//! `$avg` need when any operand is a `Decimal128`.
//!
//! Why this exists rather than a crate: `rust_decimal` tops out at 28
//! significant digits and decimal128 carries **34**, so it would reintroduce
//! exactly the truncation bug this module was written to fix. `NumVal` in
//! [`crate::numeric`] can't be reused either — it *normalizes* (strips trailing
//! zeros), and decimal128 is a non-normalized format whose **quantum** is
//! observable: mongod answers `2.50 + 0.10` with `2.60` and `2.50 * 2` with
//! `5.00`, not `2.6` / `5`. Arithmetic therefore has to preserve the exponent
//! the IEEE 754-2008 rules prescribe (`min(e1,e2)` for add, `e1+e2` for
//! multiply, `e1-e2` for an exact divide).
//!
//! Strategy: operands are aligned **exactly**, with no guard/round/sticky
//! bookkeeping — the working width is generous ([`WORK_DIGITS`]) and anything
//! wider defers to Python. That leaves exactly one place where rounding can
//! happen (a final round-half-even of an *exact* coefficient down to 34
//! digits), which is the property that makes this tractable to get right.
//!
//! Strings are the boundary in both directions: `bson::Decimal128` implements
//! `FromStr`/`Display`, and rendering through the decimal spec's
//! to-scientific-string form round-trips the coefficient and exponent — and so
//! the quantum — intact.

use bson::Bson;

/// decimal128's coefficient width.
const MAX_DIGITS: usize = 34;

/// How wide an exactly-aligned intermediate may get before we give up.
///
/// Sized to span decimal128's *entire* exponent range (`-6176 ..= 6111`) plus a
/// full 34-digit coefficient, so no pair of representable values can exceed it
/// and the exact-alignment strategy never has to fall back. That matters more
/// than the memory: a deferral is fatal on the standalone Rust server, which
/// has no Python to defer to. The generative parity fuzz caught the previous
/// 400-digit bound doing exactly that — a denormal double (`5e-324`, which
/// converts to roughly `E-357`) summed against an `E+25` decimal needs 401
/// digits to align, one past the old limit.
///
/// The wide buffers are only allocated for genuinely extreme spreads; ordinary
/// magnitudes touch a few dozen digits.
const WORK_DIGITS: usize = 12_400;

/// mongod converts a double to decimal128 at a fixed 15 significant digits.
const DOUBLE_SIG_DIGITS: usize = 15;

/// Significant digits sufficient to write any f64's exact decimal value.
const EXACT_EXPANSION_DIGITS: usize = 767;

/// A decimal128 value as sign / coefficient / exponent, **not** normalized:
/// trailing zeros in `coeff` are significant and are preserved by arithmetic.
/// Value is `sign * coeff * 10^exp`, `coeff` most-significant-digit first.
#[derive(Clone, Debug, PartialEq)]
pub enum Dec {
    Nan,
    /// `+1` / `-1`.
    Inf(i8),
    Fin {
        sign: i8,
        coeff: Vec<u8>,
        exp: i32,
    },
}

impl Dec {
    /// A FINITE zero of either sign. `Dec::Fin` in the pattern is the finite
    /// check -- a NaN or an infinity never matches. Public because `$mul`'s
    /// stored-zero rule needs it (see `update::is_zero_number`).
    pub fn is_zero(&self) -> bool {
        matches!(self, Dec::Fin { coeff, .. } if coeff.iter().all(|d| *d == 0))
    }
}

/// `-a`, preserving the coefficient and exponent (and so the quantum).
///
/// `$subtract` is `add` with the right operand negated -- mongod's own
/// identity, and the reason this needs no separate subtraction routine.
pub fn neg(a: &Dec) -> Dec {
    match a {
        Dec::Fin { sign, coeff, exp } => Dec::Fin {
            sign: -sign,
            coeff: coeff.clone(),
            exp: *exp,
        },
        other => other.clone(),
    }
}

/// Parse a decimal string, preserving trailing zeros and the exponent (and so
/// the quantum). Accepts the forms `Decimal128`'s `Display` emits plus plain
/// integers, `NaN`, and `Infinity`.
pub fn parse(s: &str) -> Option<Dec> {
    let t = s.trim();
    let low = t.to_ascii_lowercase();
    if low.contains("nan") {
        return Some(Dec::Nan);
    }
    if low.contains("inf") {
        return Some(Dec::Inf(if t.starts_with('-') { -1 } else { 1 }));
    }
    let (sign, rest) = match t.strip_prefix('-') {
        Some(r) => (-1i8, r),
        None => (1i8, t.strip_prefix('+').unwrap_or(t)),
    };
    let (mantissa, exp_extra) = match rest.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().ok()?),
        None => (rest, 0),
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }
    let mut coeff: Vec<u8> = Vec::with_capacity(int_part.len() + frac_part.len());
    for c in int_part.chars().chain(frac_part.chars()) {
        coeff.push(c.to_digit(10)? as u8);
    }
    // Leading zeros carry no information (unlike trailing ones); keep one digit
    // so zero still has a coefficient.
    while coeff.len() > 1 && coeff[0] == 0 {
        coeff.remove(0);
    }
    let exp = exp_extra.checked_sub(frac_part.len() as i32)?;
    Some(Dec::Fin { sign, coeff, exp })
}

/// Render in the decimal spec's to-scientific-string form — the same rendering
/// Python's `str(Decimal)` produces, and one `Decimal128::from_str` parses back
/// to an identical coefficient/exponent pair.
pub fn to_string(d: &Dec) -> String {
    match d {
        Dec::Nan => "NaN".to_string(),
        Dec::Inf(s) => {
            if *s < 0 {
                "-Infinity".into()
            } else {
                "Infinity".into()
            }
        }
        Dec::Fin { sign, coeff, exp } => {
            let digits: String = coeff.iter().map(|d| (b'0' + d) as char).collect();
            let adjusted = *exp as i64 + coeff.len() as i64 - 1;
            let neg = if *sign < 0 { "-" } else { "" };
            if *exp <= 0 && adjusted >= -6 {
                // Plain (non-exponential) notation.
                let body = if *exp == 0 {
                    digits
                } else if adjusted >= 0 {
                    let point = (adjusted + 1) as usize;
                    format!("{}.{}", &digits[..point], &digits[point..])
                } else {
                    format!("0.{}{}", "0".repeat((-adjusted - 1) as usize), digits)
                };
                format!("{neg}{body}")
            } else {
                let body = if digits.len() > 1 {
                    format!("{}.{}", &digits[..1], &digits[1..])
                } else {
                    digits
                };
                let esign = if adjusted < 0 { "-" } else { "+" };
                format!("{neg}{body}E{esign}{}", adjusted.abs())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// coefficient helpers (plain base-10 bignum over MSD-first digit vectors)
// ---------------------------------------------------------------------------

fn cmp_mag(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    let (a, b) = (strip_leading(a), strip_leading(b));
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

fn strip_leading(a: &[u8]) -> &[u8] {
    let mut i = 0;
    while i + 1 < a.len() && a[i] == 0 {
        i += 1;
    }
    &a[i..]
}

fn add_mag(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(a.len().max(b.len()) + 1);
    let mut carry = 0u8;
    let (mut i, mut j) = (a.len(), b.len());
    while i > 0 || j > 0 || carry > 0 {
        let mut s = carry;
        if i > 0 {
            i -= 1;
            s += a[i];
        }
        if j > 0 {
            j -= 1;
            s += b[j];
        }
        out.push(s % 10);
        carry = s / 10;
    }
    out.reverse();
    out
}

/// `a - b`, requiring `a >= b` by magnitude.
fn sub_mag(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(a.len());
    let mut borrow = 0i8;
    let (mut i, mut j) = (a.len(), b.len());
    while i > 0 {
        i -= 1;
        let mut d = a[i] as i8 - borrow;
        if j > 0 {
            j -= 1;
            d -= b[j] as i8;
        }
        if d < 0 {
            d += 10;
            borrow = 1;
        } else {
            borrow = 0;
        }
        out.push(d as u8);
    }
    out.reverse();
    let stripped = strip_leading(&out).to_vec();
    stripped
}

fn mul_mag(a: &[u8], b: &[u8]) -> Vec<u8> {
    if a.iter().all(|d| *d == 0) || b.iter().all(|d| *d == 0) {
        return vec![0];
    }
    let mut acc = vec![0u32; a.len() + b.len()];
    for (i, &x) in a.iter().enumerate().rev() {
        for (j, &y) in b.iter().enumerate().rev() {
            acc[i + j + 1] += x as u32 * y as u32;
        }
    }
    for k in (1..acc.len()).rev() {
        let carry = acc[k] / 10;
        acc[k] %= 10;
        acc[k - 1] += carry;
    }
    let out: Vec<u8> = acc.into_iter().map(|d| d as u8).collect();
    strip_leading(&out).to_vec()
}

/// `coeff / n` and the remainder, for a divisor that fits in `u64`.
fn divmod_small(a: &[u8], n: u64) -> (Vec<u8>, u64) {
    let mut out = Vec::with_capacity(a.len());
    let mut rem: u128 = 0;
    for &d in a {
        rem = rem * 10 + d as u128;
        out.push((rem / n as u128) as u8);
        rem %= n as u128;
    }
    (strip_leading(&out).to_vec(), rem as u64)
}

/// Round an **exact** coefficient down to `keep` digits, half-even, returning
/// the new coefficient and the exponent increase it cost.
fn round_half_even(coeff: &[u8], keep: usize) -> (Vec<u8>, i32) {
    if coeff.len() <= keep {
        return (coeff.to_vec(), 0);
    }
    let dropped = coeff.len() - keep;
    let mut kept = coeff[..keep].to_vec();
    let first = coeff[keep];
    let rest_nonzero = coeff[keep + 1..].iter().any(|d| *d != 0);
    let last_odd = kept.last().is_some_and(|d| d % 2 == 1);
    let round_up = first > 5 || (first == 5 && (rest_nonzero || last_odd));
    let mut bump = dropped as i32;
    if round_up {
        kept = add_mag(&kept, &[1]);
        if kept.len() > keep {
            // 999… → 1000…: one more digit falls off the right.
            kept.truncate(keep);
            bump += 1;
        }
    }
    (kept, bump)
}

/// Round to decimal128's 34 digits and hand back a `Dec`.
fn finish(sign: i8, coeff: Vec<u8>, exp: i32) -> Option<Dec> {
    // Leading zeros aren't significant, and rounding counts digits from the
    // left — so an unstripped coefficient (aligning `0E+10` against `1E-28`
    // yields 38 leading zeros) would "round" by keeping the zeros and throwing
    // the real digits away.
    let coeff = strip_leading(&coeff).to_vec();
    let (coeff, bump) = round_half_even(&coeff, MAX_DIGITS);
    let exp = exp.checked_add(bump)?;
    Some(Dec::Fin { sign, coeff, exp })
}

/// Widen `coeff` so it reads at exponent `target` (`target <= exp`).
fn scale_to(coeff: &[u8], exp: i32, target: i32) -> Vec<u8> {
    let pad = (exp - target) as usize;
    let mut out = Vec::with_capacity(coeff.len() + pad);
    out.extend_from_slice(coeff);
    out.extend(std::iter::repeat_n(0u8, pad));
    out
}

/// Which way a value that falls between two representable ones is moved.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RoundMode {
    /// Toward +infinity (`$ceil`).
    Ceil,
    /// Toward -infinity (`$floor`).
    Floor,
    /// Toward zero (`$trunc`).
    Trunc,
    /// Nearest, ties to even (`$round`). 2.5 -> 2 and 3.5 -> 4.
    HalfEven,
}

/// Round `d` so its exponent is at least `target_exp`, in `mode`.
///
/// The RESULT keeps `target_exp` as its quantum, which is what makes
/// `{$round: [Decimal128("2.567"), 2]}` answer `2.57` rather than `2.5700…`
/// and `{$round: [Decimal128("25"), -1]}` answer `2E+1`. A value already
/// coarser than the target is returned unchanged -- `{$ceil:
/// Decimal128("2.00")}` is `2`, not `2.00`, because ceil targets exponent 0
/// and 2.00 rounds up into it. Probed 8.2.11 (2026-09-03).
pub fn round_to_exp(d: &Dec, target_exp: i32, mode: RoundMode) -> Option<Dec> {
    let Dec::Fin { sign, coeff, exp } = d else {
        // NaN and the infinities pass through every rounding operator.
        return Some(d.clone());
    };
    if *exp >= target_exp {
        // Already at or COARSER than the target: nothing to drop, but the
        // result still carries the requested quantum, so pad it out.
        // `{$round: [Decimal128("2.5"), 2]}` is `2.50`, not `2.5` -- the place
        // sets the quantum whether or not it changed the value (probed 8.2.11,
        // 2026-09-03; returning it unchanged was wrong on 40 of 210 shapes).
        return finish(*sign, scale_to(coeff, *exp, target_exp), target_exp);
    }
    let drop = (target_exp - *exp) as usize;
    let keep = coeff.len().saturating_sub(drop);
    let dropped_nonzero = coeff[keep.min(coeff.len())..].iter().any(|x| *x != 0);
    let mut kept: Vec<u8> = coeff[..keep].to_vec();
    if kept.is_empty() {
        kept.push(0);
    }
    // The digit that decides the rounding sits at index `len - drop`. When
    // `drop` EXCEEDS the coefficient's length that position is a leading
    // implicit zero, not `coeff[0]` -- the whole value lies below the target
    // place. Reading `coeff[0]` there rounded `9.995` to the nearest thousand
    // as `1E+3` where mongod answers `0E+3`.
    let deciding = if drop < coeff.len() {
        coeff[keep]
    } else if drop == coeff.len() {
        coeff[0]
    } else {
        0
    };
    let after_deciding_nonzero = if drop <= coeff.len() {
        coeff[(keep + 1).min(coeff.len())..].iter().any(|x| *x != 0)
    } else {
        // Everything the coefficient holds sits strictly below the deciding
        // position.
        coeff.iter().any(|x| *x != 0)
    };
    let round_away = match mode {
        RoundMode::Trunc => false,
        // Ceil moves away from zero only for a POSITIVE value, floor only for
        // a negative one -- they are directional, not magnitude-based.
        RoundMode::Ceil => dropped_nonzero && *sign > 0,
        RoundMode::Floor => dropped_nonzero && *sign < 0,
        RoundMode::HalfEven => {
            let last_odd = kept.last().is_some_and(|x| x % 2 == 1);
            deciding > 5 || (deciding == 5 && (after_deciding_nonzero || last_odd))
        }
    };
    if round_away {
        kept = add_mag(&kept, &[1]);
    }
    finish(*sign, kept, target_exp)
}

// ---------------------------------------------------------------------------
// arithmetic
// ---------------------------------------------------------------------------

/// `a + b`. `None` when the exact form is too wide to align (defer to Python).
pub fn add(a: &Dec, b: &Dec) -> Option<Dec> {
    use Dec::*;
    match (a, b) {
        (Nan, _) | (_, Nan) => Some(Nan),
        // Opposite infinities are NaN; like ones absorb.
        (Inf(x), Inf(y)) => Some(if x == y { Inf(*x) } else { Nan }),
        (Inf(x), _) => Some(Inf(*x)),
        (_, Inf(y)) => Some(Inf(*y)),
        (
            Fin {
                sign: s1,
                coeff: c1,
                exp: e1,
            },
            Fin {
                sign: s2,
                coeff: c2,
                exp: e2,
            },
        ) => {
            // IEEE: the preferred exponent of a sum is min(e1, e2).
            let target = (*e1).min(*e2);
            let width = c1.len().max(c2.len()) + (e1 - target).max(e2 - target) as usize;
            if width > WORK_DIGITS {
                return None;
            }
            let x = scale_to(c1, *e1, target);
            let y = scale_to(c2, *e2, target);
            let (sign, mag) = if s1 == s2 {
                (*s1, add_mag(&x, &y))
            } else {
                match cmp_mag(&x, &y) {
                    std::cmp::Ordering::Equal => {
                        // Exact cancellation still keeps the preferred exponent
                        // (mongod: 2.50 - 2.50 is 0.00, not 0).
                        return finish(1, vec![0], target);
                    }
                    std::cmp::Ordering::Greater => (*s1, sub_mag(&x, &y)),
                    std::cmp::Ordering::Less => (*s2, sub_mag(&y, &x)),
                }
            };
            finish(sign, mag, target)
        }
    }
}

/// `a * b`.
pub fn mul(a: &Dec, b: &Dec) -> Option<Dec> {
    use Dec::*;
    match (a, b) {
        (Nan, _) | (_, Nan) => Some(Nan),
        // 0 * Infinity is NaN; otherwise the sign carries.
        (Inf(x), other) | (other, Inf(x)) => {
            if other.is_zero() {
                return Some(Nan);
            }
            let s = match other {
                Fin { sign, .. } => *sign,
                Inf(y) => *y,
                Nan => return Some(Nan),
            };
            Some(Inf(x * s))
        }
        (
            Fin {
                sign: s1,
                coeff: c1,
                exp: e1,
            },
            Fin {
                sign: s2,
                coeff: c2,
                exp: e2,
            },
        ) => {
            // IEEE: the preferred exponent of a product is e1 + e2.
            let exp = e1.checked_add(*e2)?;
            finish(s1 * s2, mul_mag(c1, c2), exp)
        }
    }
}

/// `a / n` for a positive integer count — the shape `$avg` needs. Mirrors
/// CPython's `Decimal.__truediv__`: divide to one digit past the working
/// precision, nudge a truncated quotient so the final half-even round lands the
/// way the exact value would, and on an exact quotient walk the exponent back
/// toward the ideal `e1 - 0`.
pub fn div_int(a: &Dec, n: i64) -> Option<Dec> {
    use Dec::*;
    if n == 0 {
        return None;
    }
    let (nsign, nmag) = if n < 0 {
        (-1i8, n.unsigned_abs())
    } else {
        (1i8, n as u64)
    };
    match a {
        Nan => Some(Nan),
        Inf(x) => Some(Inf(x * nsign)),
        Fin {
            sign: s1,
            coeff: c1,
            exp: e1,
        } => {
            if c1.iter().all(|d| *d == 0) {
                return Some(Fin {
                    sign: s1 * nsign,
                    coeff: vec![0],
                    exp: *e1,
                });
            }
            let ndigits = nmag.to_string().len();
            let shift = ndigits as i64 - c1.len() as i64 + MAX_DIGITS as i64 + 1;
            // `shift` is positive for every decimal128 coefficient (c1 has at
            // most 34 digits), so only the widening branch can be taken.
            if shift <= 0 || shift > WORK_DIGITS as i64 {
                return None;
            }
            let mut wide = c1.clone();
            wide.extend(std::iter::repeat_n(0u8, shift as usize));
            let (mut q, rem) = divmod_small(&wide, nmag);
            let mut exp = (*e1 as i64).checked_sub(shift)?;
            if rem != 0 {
                // Inexact: make the truncated quotient round like the exact one
                // (a quotient ending in 0 or 5 is the only case where the
                // dropped remainder can change a half-even decision).
                if q.last().is_some_and(|d| d % 5 == 0) {
                    q = add_mag(&q, &[1]);
                }
            } else {
                let ideal = *e1 as i64;
                while exp < ideal && q.len() > 1 && q.last() == Some(&0) {
                    q.pop();
                    exp += 1;
                }
            }
            let exp: i32 = exp.try_into().ok()?;
            finish(s1 * nsign, q, exp)
        }
    }
}

// ---------------------------------------------------------------------------
// BSON boundary
// ---------------------------------------------------------------------------

/// A BSON number as an exact decimal. Doubles go through their shortest
/// round-trip form (`0.1` → `0.1`, not `0.1000000000000000055…`), matching
/// `secantus.numerics._as_decimal`'s `Decimal(str(float))`.
pub fn from_bson(b: &Bson) -> Option<Dec> {
    match b {
        Bson::Int32(i) => parse(&i.to_string()),
        Bson::Int64(i) => parse(&i.to_string()),
        Bson::Double(d) => {
            if d.is_nan() {
                Some(Dec::Nan)
            } else if d.is_infinite() {
                Some(Dec::Inf(if *d > 0.0 { 1 } else { -1 }))
            } else if *d == 0.0 {
                // mongod renders a zero double as plain `0` / `-0`, unpadded.
                Some(Dec::Fin {
                    sign: if d.is_sign_negative() { -1 } else { 1 },
                    coeff: vec![0],
                    exp: 0,
                })
            } else {
                // mongod converts a double at a fixed 15 significant digits,
                // rounding the **exact** binary value (not the shortest repr —
                // they part company at the denormal edge, where `5e-324`
                // converts to 4.94065645841247E-324). `{:.14e}` is exactly
                // that: 1 + 14 digits, correctly rounded from the true value.
                parse(&format!("{:.*e}", DOUBLE_SIG_DIGITS - 1, d))
            }
        }
        Bson::Decimal128(d) => parse(&d.to_string()),
        _ => None,
    }
}

/// A BSON number as an exact decimal for the **accumulator** rule.
///
/// `$sum` / `$avg` do not use [`from_bson`]'s 15-digit conversion: they take a
/// double's exact binary value, capped at decimal128's 34 digits (probed
/// 6.0.16). `$inc` by `0.1` moves a decimal by `0.100000000000000`; `$sum` of
/// `0.1` contributes `0.1000000000000000055511151231257827`. A double that is
/// already exact keeps its short form, so `$sum` of `3.0` is `3`.
pub fn from_bson_accumulator(b: &Bson) -> Option<Dec> {
    let Bson::Double(d) = b else {
        return from_bson(b);
    };
    if d.is_nan() {
        return Some(Dec::Nan);
    }
    if d.is_infinite() {
        return Some(Dec::Inf(if *d > 0.0 { 1 } else { -1 }));
    }
    if *d == 0.0 {
        return Some(Dec::Fin {
            sign: if d.is_sign_negative() { -1 } else { 1 },
            coeff: vec![0],
            exp: 0,
        });
    }
    // 767 significant digits is enough to write any f64 exactly; the trailing
    // zeros are then dropped so an exactly-representable double (3.0) keeps its
    // short form, and `finish` applies decimal128's 34-digit cap the way mongod
    // does on the way in.
    let s = format!("{d:.*e}", EXACT_EXPANSION_DIGITS - 1);
    match parse(&s)? {
        Dec::Fin {
            sign,
            mut coeff,
            mut exp,
        } => {
            // Strip only down to exponent 0, never past it: an integral double
            // converts with the zeros *in the coefficient* (mongod and
            // CPython's `Decimal(float)` both answer 1e10 with `10000000000`,
            // not `1E+10`), and the two spellings differ in quantum.
            while coeff.len() > 1 && coeff.last() == Some(&0) && exp < 0 {
                coeff.pop();
                exp += 1;
            }
            finish(sign, coeff, exp)
        }
        other => Some(other),
    }
}

/// Back to BSON. `None` when the value falls outside what decimal128 can hold
/// (extreme exponents) — the caller defers rather than inventing a result.
pub fn to_bson(d: &Dec) -> Option<Bson> {
    to_string(&clamp(d))
        .parse::<bson::Decimal128>()
        .ok()
        .map(Bson::Decimal128)
}

/// `|a|` against `|b|`, exactly and at any width.
///
/// Neither operand is rounded, so this separates values that a 34-digit
/// subtraction would collapse -- which is what the `f64` normal-range boundary
/// needs. `None` when either side is NaN.
pub fn cmp_abs(a: &Dec, b: &Dec) -> Option<std::cmp::Ordering> {
    use std::cmp::Ordering;
    let rank = |d: &Dec| match d {
        Dec::Nan => 2,
        Dec::Inf(_) => 1,
        Dec::Fin { .. } => 0,
    };
    if rank(a) == 2 || rank(b) == 2 {
        return None;
    }
    match rank(a).cmp(&rank(b)) {
        Ordering::Equal => {}
        other => return Some(other),
    }
    let (
        Dec::Fin {
            coeff: ca, exp: ea, ..
        },
        Dec::Fin {
            coeff: cb, exp: eb, ..
        },
    ) = (a, b)
    else {
        return Some(Ordering::Equal); // both infinite
    };
    let (ma, mb) = (strip_leading(ca), strip_leading(cb));
    let (za, zb) = (ma.iter().all(|d| *d == 0), mb.iter().all(|d| *d == 0));
    if za || zb {
        return Some(match (za, zb) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Less,
            _ => Ordering::Greater,
        });
    }
    // Compare the exponent of the LEADING digit first; only equal magnitudes
    // need the digits aligned.
    let (adj_a, adj_b) = (ea + ma.len() as i32 - 1, eb + mb.len() as i32 - 1);
    match adj_a.cmp(&adj_b) {
        Ordering::Equal => {}
        other => return Some(other),
    }
    let width = ma.len().max(mb.len());
    let pad = |m: &[u8]| {
        let mut v = m.to_vec();
        v.resize(width, 0);
        v
    };
    Some(cmp_mag(&pad(ma), &pad(mb)))
}

/// decimal128's smallest exponent -- the quantum of a subnormal.
const MIN_EXP: i32 = -6176;
/// decimal128's largest exponent, for a single-digit coefficient.
const MAX_EXP: i32 = 6111;
/// The exponent of the LEADING digit above which the value overflows.
const MAX_ADJUSTED: i32 = 6144;

/// A `Dec` brought inside decimal128's exponent range.
///
/// The arbitrary-precision `Dec` can hold values the format cannot, and
/// `bson::Decimal128`'s parser REFUSES those rather than clamping -- so
/// `$radiansToDegrees(Decimal128("1E-6176"))`, whose exact product is
/// `5.729577951308232087679815481410517E-6175`, came back as `None` and the
/// Rust server answered a `BadValue` where mongod answers `5.7E-6175`. The two
/// rules are the format's own:
///
/// - past the top, the result is `+-Infinity` (mongod: `1E+6144` radians in
///   degrees is `Infinity`);
/// - past the bottom, the coefficient is ROUNDED to the minimum quantum, which
///   is where subnormals come from -- `5.7E-6175` keeps two digits of the 34,
///   and a value small enough rounds all the way to `0E-6176`.
///
/// Measured against 8.2.11, 2026-09-07.
fn clamp(d: &Dec) -> Dec {
    let Dec::Fin { sign, coeff, exp } = d else {
        return d.clone();
    };
    let mag = strip_leading(coeff);
    if mag.iter().all(|x| *x == 0) {
        // A zero carries no digits to trade, so only its quantum is clamped.
        return Dec::Fin {
            sign: *sign,
            coeff: vec![0],
            exp: (*exp).clamp(MIN_EXP, MAX_EXP),
        };
    }
    if *exp + mag.len() as i32 - 1 > MAX_ADJUSTED {
        return Dec::Inf(*sign);
    }
    if *exp > MAX_EXP {
        // Room to spare below: shift digits out of the exponent into the
        // coefficient. The overflow test above bounds the result at 34 digits.
        let mut c = mag.to_vec();
        c.extend(std::iter::repeat_n(0u8, (*exp - MAX_EXP) as usize));
        return Dec::Fin {
            sign: *sign,
            coeff: c,
            exp: MAX_EXP,
        };
    }
    if *exp < MIN_EXP {
        return round_to_exp(d, MIN_EXP, RoundMode::HalfEven).unwrap_or(Dec::Fin {
            sign: *sign,
            coeff: vec![0],
            exp: MIN_EXP,
        });
    }
    d.clone()
}

/// The integer part of a finite decimal, truncated TOWARD ZERO, when it fits in
/// an `i64`. `$mod` needs exactly this and nothing more: mongod truncates an
/// int / long / double / Decimal128 operand toward zero before taking the
/// remainder (probed 7.0.12).
///
/// Deliberately not routed through `f64`: a Decimal128 carries 34 significant
/// digits and a double 17, so `"12345678901234567890.5"` would round before the
/// modulo and answer a remainder mongod does not report. Working on the
/// coefficient digits keeps it exact.
pub fn trunc_to_i64(d: &Dec) -> Option<i64> {
    let Dec::Fin { sign, coeff, exp } = d else {
        return None; // NaN / Infinity contribute nothing to $mod
    };
    // 19 digits is i64's width; past that the accumulate below would overflow
    // anyway, and this keeps a huge positive exponent from allocating.
    if *exp > 19 {
        return None;
    }
    let mut digits: Vec<u8> = coeff.clone();
    if *exp < 0 {
        let drop = exp.unsigned_abs() as usize;
        if drop >= digits.len() {
            return Some(0); // everything was fractional
        }
        digits.truncate(digits.len() - drop);
    } else {
        digits.resize(digits.len() + *exp as usize, 0);
    }
    let mut acc: i64 = 0;
    for digit in digits {
        acc = acc.checked_mul(10)?.checked_add(digit as i64)?;
    }
    Some(acc * *sign as i64)
}

/// mongod's `safeNumberLong` of a Decimal128: rounded half to even and
/// saturated at the int64 range, NaN as 0. `None` for a non-decimal.
pub fn decimal_to_i64_saturating(b: &Bson) -> Option<i64> {
    let saturate = |sign: i8| if sign < 0 { i64::MIN } else { i64::MAX };
    Some(match from_bson(b)? {
        Dec::Nan => 0,
        Dec::Inf(sign) => saturate(sign),
        d if d.is_zero() => 0,
        d @ Dec::Fin { sign, .. } => round_to_exp(&d, 0, RoundMode::HalfEven)
            .as_ref()
            .and_then(trunc_to_i64)
            .unwrap_or_else(|| saturate(sign)),
    })
}

/// A Decimal128 that is a whole number in the int64 range, as that integer;
/// `None` for anything else.
/// The double a `Decimal128` equals exactly, if one does: a NaN, an
/// infinity, a zero (`-0` as `0.0`), or a finite value whose exact binary
/// expansion is the decimal's value (`1.50` is `1.5`; `0.1` is `None`).
/// mongod's KeyString writes such a decimal as that double
/// (`kDCMEqualToDouble`, `_appendNumberDecimal`).
pub fn decimal_as_exact_double(b: &Bson) -> Option<f64> {
    let d = from_bson(b)?;
    match &d {
        Dec::Nan => Some(f64::NAN),
        Dec::Inf(s) => Some(if *s < 0 {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        }),
        _ if d.is_zero() => Some(0.0),
        Dec::Fin { sign, coeff, exp } => {
            let bin: f64 = to_string(&d).parse().ok()?;
            if !bin.is_finite() || bin == 0.0 || (bin < 0.0) != (*sign < 0) {
                return None;
            }
            let exact = parse(&format!("{:.800e}", bin.abs()))?;
            let abs = Dec::Fin {
                sign: 1,
                coeff: coeff.clone(),
                exp: *exp,
            };
            (cmp_abs(&abs, &exact)? == std::cmp::Ordering::Equal).then_some(bin)
        }
    }
}

pub fn decimal_to_i64_exact(b: &Bson) -> Option<i64> {
    let d = from_bson(b)?;
    if d.is_zero() {
        return Some(0);
    }
    if !matches!(d, Dec::Fin { .. }) || !is_integral(&d) {
        return None;
    }
    trunc_to_i64(&d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> Dec {
        parse(s).unwrap()
    }
    fn add_s(a: &str, b: &str) -> String {
        to_string(&add(&d(a), &d(b)).unwrap())
    }
    fn mul_s(a: &str, b: &str) -> String {
        to_string(&mul(&d(a), &d(b)).unwrap())
    }
    fn div_s(a: &str, n: i64) -> String {
        to_string(&div_int(&d(a), n).unwrap())
    }

    #[test]
    fn parse_render_roundtrip_preserves_quantum() {
        for s in [
            "2.50", "0", "0.00", "-3", "1E+10", "1.5E-8", "100", "0.001", "-0.0",
        ] {
            assert_eq!(to_string(&d(s)), s, "roundtrip {s}");
        }
    }

    #[test]
    fn add_keeps_the_full_34_digits() {
        // The bug this module exists for: a 28-digit context truncated this.
        assert_eq!(
            add_s("1.000000000000000000000000000000001", "1"),
            "2.000000000000000000000000000000001"
        );
    }

    #[test]
    fn add_uses_the_min_exponent_as_mongod_does() {
        assert_eq!(add_s("2.50", "0.10"), "2.60");
        assert_eq!(add_s("2.50", "0"), "2.50");
        assert_eq!(add_s("1", "2"), "3");
        assert_eq!(add_s("0.1", "0.2"), "0.3");
    }

    #[test]
    fn add_with_opposite_signs() {
        assert_eq!(add_s("5", "-3"), "2");
        assert_eq!(add_s("-5", "3"), "-2");
        assert_eq!(add_s("2.50", "-2.50"), "0.00");
        assert_eq!(add_s("1.5", "-3.5"), "-2.0");
    }

    #[test]
    fn mul_sums_the_exponents() {
        assert_eq!(mul_s("2.50", "2"), "5.00");
        assert_eq!(mul_s("0.1", "0.1"), "0.01");
        assert_eq!(mul_s("-3", "4"), "-12");
        assert_eq!(mul_s("2.5", "0"), "0.0");
    }

    #[test]
    fn mul_rounds_half_even_past_34_digits() {
        // mongod-probed (6.0.16).
        assert_eq!(
            mul_s("1.234567890123456789012345678901234", "9.999"),
            "12.34444433334444443333444444333344"
        );
    }

    #[test]
    fn div_matches_cpython_decimal() {
        assert_eq!(div_s("10", 2), "5");
        assert_eq!(div_s("2.50", 2), "1.25");
        assert_eq!(div_s("1", 3), "0.3333333333333333333333333333333333");
        // mongod-probed: $avg of [1.000…001, 1] keeps 34 digits.
        assert_eq!(
            div_s("2.000000000000000000000000000000001", 2),
            "1.000000000000000000000000000000000"
        );
        assert_eq!(div_s("-9", 3), "-3");
    }

    #[test]
    fn specials_propagate() {
        assert_eq!(to_string(&add(&Dec::Nan, &d("1")).unwrap()), "NaN");
        assert_eq!(to_string(&add(&Dec::Inf(1), &d("1")).unwrap()), "Infinity");
        assert_eq!(to_string(&add(&Dec::Inf(1), &Dec::Inf(-1)).unwrap()), "NaN");
        assert_eq!(
            to_string(&mul(&Dec::Inf(1), &d("-2")).unwrap()),
            "-Infinity"
        );
        assert_eq!(to_string(&mul(&Dec::Inf(1), &d("0")).unwrap()), "NaN");
    }

    #[test]
    fn double_converts_at_15_significant_digits() {
        // mongod-probed (6.0.16): the conversion is fixed-width, and rounds the
        // exact binary value — hence 5e-324, where the shortest repr disagrees.
        for (f, want) in [
            (3.0, "3.00000000000000"),
            (0.1, "0.100000000000000"),
            (-2.5, "-2.50000000000000"),
            (123.456, "123.456000000000"),
            (1e10, "10000000000.0000"),
            (1e16, "1.00000000000000E+16"),
            (1e-5, "0.0000100000000000000"),
            (1.0 / 3.0, "0.333333333333333"),
            (5e-324, "4.94065645841247E-324"),
            (0.0, "0"),
            (-0.0, "-0"),
        ] {
            let got = to_string(&from_bson(&Bson::Double(f)).unwrap());
            assert_eq!(got, want, "double {f:e}");
        }
    }

    #[test]
    fn accumulators_convert_doubles_exactly_not_at_15_digits() {
        // mongod-probed (6.0.16): $sum/$avg and $inc/$mul genuinely disagree on
        // how a double enters the decimal domain.
        let acc = |f: f64| to_string(&from_bson_accumulator(&Bson::Double(f)).unwrap());
        let upd = |f: f64| to_string(&from_bson(&Bson::Double(f)).unwrap());

        assert_eq!(acc(0.1), "0.1000000000000000055511151231257827");
        assert_eq!(upd(0.1), "0.100000000000000");
        // An exactly-representable double keeps its short form either way.
        assert_eq!(acc(3.0), "3");
        assert_eq!(upd(3.0), "3.00000000000000");
        assert_eq!(acc(1.5), "1.5");
        assert_eq!(acc(0.0), "0");
        assert_eq!(acc(-0.0), "-0");
        // An integral double keeps its zeros in the coefficient (exponent 0),
        // rather than collapsing to a positive exponent — mongod-probed.
        assert_eq!(acc(1e10), "10000000000");
        assert_eq!(acc(1e16), "10000000000000000");
        assert_eq!(acc(2500.0), "2500");
    }

    #[test]
    fn bson_roundtrip() {
        let v = from_bson(&Bson::Double(0.1)).unwrap();
        assert_eq!(to_string(&v), "0.100000000000000");
        assert_eq!(to_string(&from_bson(&Bson::Int32(-7)).unwrap()), "-7");
        assert!(matches!(to_bson(&d("2.50")), Some(Bson::Decimal128(_))));
    }

    #[test]
    fn zero_with_a_wide_exponent_keeps_the_other_operand() {
        // Regression: aligning a zero coefficient against a far-away exponent
        // produced leading zeros that rounding then mistook for significant
        // digits, truncating the real answer.
        assert_eq!(add_s("-0E+10", "-7.56E-26"), "-7.56E-26");
        assert_eq!(add_s("0E+10", "0E-28"), "0E-28");
        assert_eq!(
            add_s("1.128797342904130E-13", "0E+10"),
            "1.128797342904130E-13"
        );
    }

    #[test]
    fn enormous_exponent_spread_still_computes() {
        // Nothing representable as decimal128 may defer — the Rust server has
        // no Python to fall back to. The tiny addend survives only as a
        // rounding influence, which is exactly CPython's answer at prec 34.
        assert_eq!(
            add_s("1E+500", "1E-500"),
            "1.000000000000000000000000000000000E+500"
        );
        // The denormal-vs-large pairing the parity fuzz found.
        let tiny = from_bson_accumulator(&Bson::Double(5e-324)).unwrap();
        assert!(add(&tiny, &d("9.949442263900951E+25")).is_some());
        // Both ends of decimal128's exponent range at once.
        assert!(add(&d("1E+6111"), &d("1E-6176")).is_some());
    }
}

// --- square root ---------------------------------------------------------

/// `floor(sqrt(n))` and its remainder, both exact, by the digit-by-digit
/// ("long division") square-root algorithm.
///
/// At each step the next root digit `d` is the largest with
/// `(20*root + d) * d <= remainder`, which needs only comparison, subtraction
/// and multiplication by a single digit -- so it works directly on the
/// most-significant-first digit vectors this module uses, with no big-integer
/// division. `n` is padded to an even length so it can be consumed in pairs.
fn isqrt_mag(n: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut digits = Vec::with_capacity(n.len() + 1);
    if n.len() % 2 == 1 {
        digits.push(0);
    }
    digits.extend_from_slice(n);

    let mut root: Vec<u8> = Vec::with_capacity(digits.len() / 2);
    let mut rem: Vec<u8> = Vec::new();
    for pair in digits.chunks(2) {
        // rem = rem * 100 + pair
        rem.push(pair[0]);
        rem.push(pair[1]);
        let r = strip_leading(&rem).to_vec();
        rem = r;

        // twenty_root = root * 20
        let twenty_root = mul_mag(&root, &[2, 0]);
        let mut best = 0u8;
        let mut best_prod: Vec<u8> = vec![0];
        for d in 1..=9u8 {
            let cand = add_mag(&twenty_root, &[d]);
            let prod = mul_mag(&cand, &[d]);
            if cmp_mag(&prod, &rem) == std::cmp::Ordering::Greater {
                break;
            }
            best = d;
            best_prod = prod;
        }
        rem = strip_leading(&sub_mag(&rem, &best_prod)).to_vec();
        root.push(best);
    }
    (strip_leading(&root).to_vec(), strip_leading(&rem).to_vec())
}

/// The decimal square root, correctly rounded to 34 significant digits.
///
/// `None` for a NEGATIVE operand (including `-Infinity`), which mongod rejects
/// with `28714 $sqrt's argument must be greater than or equal to 0` -- the
/// caller raises it, so this stays free of error text.
///
/// Two rules, both measured against mongod 8.2.11 (2026-09-08):
///
/// * **Correct rounding.** IEEE 754 requires it for square root (unlike the
///   transcendentals, where mongod's own answer is 1-2 ULP off the true value --
///   see `tools/probes/decimal_transcendental_rule.py`). The digit-by-digit
///   root is EXACT, so a single guard digit plus the "is the remainder zero"
///   sticky bit decides the rounding with no error analysis.
/// * **The IDEAL EXPONENT.** `$sqrt` is not always 34 digits: an exact result is
///   expressed at exponent `floor(e/2)`, which is why `sqrt(4)` is `2`,
///   `sqrt(0.25)` is `0.5`, `sqrt(100)` is `10` and `sqrt(0.00)` is `0.0` rather
///   than any of them padded out. An inexact result keeps the full 34.
pub fn sqrt(a: &Dec) -> Option<Dec> {
    match a {
        Dec::Nan => Some(Dec::Nan),
        Dec::Inf(1) => Some(Dec::Inf(1)),
        Dec::Inf(_) => None, // -Infinity is out of domain
        Dec::Fin { sign, coeff, exp } => {
            let mag = strip_leading(coeff);
            let is_zero = mag.iter().all(|d| *d == 0);
            if *sign < 0 && !is_zero {
                return None;
            }
            let ideal = exp.div_euclid(2);
            if is_zero {
                // sqrt(±0) is ±0 at the ideal exponent, sign preserved.
                return Some(Dec::Fin {
                    sign: *sign,
                    coeff: vec![0],
                    exp: ideal,
                });
            }

            // Scale so the exact integer root lands on 35 digits: one guard
            // digit past decimal128's 34. `n = coeff * 10^k` must have 69 or 70
            // digits, and `e - k` must be EVEN so the result exponent
            // `f = (e - k) / 2` is an integer -- both `k` candidates are
            // available, so parity is always satisfiable.
            let nc = mag.len();
            let mut k = 69usize.saturating_sub(nc);
            if (exp - k as i32) % 2 != 0 {
                k += 1;
            }
            let mut n = mag.to_vec();
            n.extend(std::iter::repeat_n(0u8, k));
            let f = (exp - k as i32) / 2;

            let (root, rem) = isqrt_mag(&n);
            // "Exact" means representable: the integer root is exact AND the
            // guard digits about to be dropped are zeros. The root is 35 digits
            // by construction, so a 35-significant-digit root is inexact for
            // decimal128 even when the remainder is zero.
            let exact = (rem.is_empty() || rem.iter().all(|d| *d == 0))
                && root[MAX_DIGITS.min(root.len())..].iter().all(|d| *d == 0);

            // Round the 35-digit root to 34: the dropped digit is the guard and
            // a non-zero remainder is the sticky bit, so a tie only stays a tie
            // when the root is exact.
            let (coeff, exp2) = if root.len() > MAX_DIGITS {
                let keep = MAX_DIGITS;
                let dropped = root.len() - keep;
                let mut kept = root[..keep].to_vec();
                let guard = root[keep];
                let rem_nonzero = !(rem.is_empty() || rem.iter().all(|d| *d == 0));
                let sticky = root[keep + 1..].iter().any(|d| *d != 0) || rem_nonzero;
                let last_odd = kept.last().is_some_and(|d| d % 2 == 1);
                let mut bump = dropped as i32;
                if guard > 5 || (guard == 5 && (sticky || last_odd)) {
                    kept = add_mag(&kept, &[1]);
                    if kept.len() > keep {
                        kept.truncate(keep);
                        bump += 1;
                    }
                }
                (kept, f + bump)
            } else {
                (root.clone(), f)
            };

            // An EXACT result is expressed at the ideal exponent: strip trailing
            // zeros up to it, and pad back down to it when there is room.
            let (coeff, exp2) = if exact {
                let mut c = coeff;
                let mut e = exp2;
                while e < ideal && c.len() > 1 && *c.last().unwrap() == 0 {
                    c.pop();
                    e += 1;
                }
                while e > ideal && c.len() < MAX_DIGITS {
                    c.push(0);
                    e -= 1;
                }
                (c, e)
            } else {
                (coeff, exp2)
            };

            Some(Dec::Fin {
                sign: 1,
                coeff: strip_leading(&coeff).to_vec(),
                exp: exp2,
            })
        }
    }
}

#[cfg(test)]
mod sqrt_tests {
    use super::{parse, sqrt, to_string};

    /// Every expectation is mongod 8.2.11's own answer, measured 2026-09-08.
    /// The exact cases pin the IDEAL-EXPONENT rule -- `sqrt(4)` is `2`, not
    /// `2.000...` -- which is the half a naive 34-digit implementation gets
    /// wrong.
    #[test]
    fn matches_mongod() {
        let cases = [
            ("0", "0"),
            ("0.00", "0.0"),
            ("1", "1"),
            ("4", "2"),
            ("100", "10"),
            ("0.25", "0.5"),
            ("1E+10", "1E+5"),
            ("1E-10", "0.00001"),
            ("1E-6176", "1E-3088"),
            ("2", "1.414213562373095048801688724209698"),
            ("2.5", "1.581138830084189665999446772216359"),
            ("0.5", "0.7071067811865475244008443621048490"),
            ("1.25", "1.118033988749894848204586834365638"),
            ("3", "1.732050807568877293527446341505872"),
            ("7.125", "2.669269563007827802702880991398928"),
            ("0.001", "0.03162277660168379331998893544432719"),
            ("1E+6111", "3.162277660168379331998893544432719E+3055"),
            (
                "9.999999999999999999999999999999999E+6144",
                "3.162277660168379331998893544432718E+3072",
            ),
        ];
        for (input, want) in cases {
            let got = sqrt(&parse(input).unwrap()).unwrap();
            assert_eq!(to_string(&got), want, "sqrt({input})");
        }
    }

    /// A negative operand is out of domain; the caller turns `None` into
    /// mongod's 28714. `-0` is NOT negative here -- mongod answers `-0`.
    #[test]
    fn negative_is_out_of_domain() {
        assert!(sqrt(&parse("-1").unwrap()).is_none());
        assert!(sqrt(&parse("-2.5").unwrap()).is_none());
        assert!(sqrt(&parse("-Infinity").unwrap()).is_none());
        assert_eq!(to_string(&sqrt(&parse("-0").unwrap()).unwrap()), "-0");
    }

    #[test]
    fn nan_and_infinity_pass_through() {
        assert_eq!(to_string(&sqrt(&parse("NaN").unwrap()).unwrap()), "NaN");
        assert_eq!(
            to_string(&sqrt(&parse("Infinity").unwrap()).unwrap()),
            "Infinity"
        );
    }

    /// Squaring the result must reproduce the input whenever the root is exact.
    #[test]
    fn exact_roots_round_trip() {
        for n in ["1", "4", "9", "16", "100", "0.25", "0.0001", "625"] {
            let r = sqrt(&parse(n).unwrap()).unwrap();
            let sq = super::mul(&r, &r).unwrap();
            let (a, b) = (
                to_string(&sq).parse::<f64>().unwrap(),
                n.parse::<f64>().unwrap(),
            );
            assert!((a - b).abs() < 1e-12, "sqrt({n})^2 = {a}, want {b}");
        }
    }
}

/// `x` rounded to an INTEGER quantum, or `None` when the integral value needs
/// more than decimal128's 34 digits.
///
/// This is the decimal spec's `quantize`, and the `None` is its Invalid
/// Operation: `$floor` / `$ceil` of `Decimal128("1E+34")` is `NaN` on mongod,
/// not the value. `$trunc` / `$round` deliberately do NOT share it -- they
/// answer `1.000000000000000000000000000000000E+34` for the same input
/// (measured 8.2.11, 2026-09-07), so the rule belongs here and not in
/// `round_to_exp`.
pub fn quantize_integral(d: &Dec, mode: RoundMode) -> Option<Dec> {
    let Dec::Fin { coeff, exp, .. } = d else {
        return Some(d.clone());
    };
    // `adjusted` is the exponent of the leading digit, so `>= MAX_DIGITS` means
    // the value alone already needs 35 or more integer digits.
    let mag = strip_leading(coeff);
    if !mag.iter().all(|x| *x == 0) && *exp + mag.len() as i32 > MAX_DIGITS as i32 {
        return None;
    }
    let r = round_to_exp(d, 0, mode)?;
    // Rounding AWAY can carry into a 35th digit -- `$ceil` of
    // `9999999999999999999999999999999999.5` -- which overflows the same way.
    match &r {
        Dec::Fin { coeff, exp, .. } if *exp > 0 && !coeff.iter().all(|x| *x == 0) => None,
        _ => Some(r),
    }
}

// ---------------------------------------------------------------------------
// high-precision arithmetic, for the transcendentals
// ---------------------------------------------------------------------------
//
// `add` / `mul` above round every result to decimal128's 34 digits, which is
// correct for arithmetic and useless for a series: an argument reduction can
// cancel 30 digits away, and rounding at each step would leave nothing behind
// the decimal point. These helpers do the same arithmetic at a caller-chosen
// width and skip the decimal128 range rules entirely -- an intermediate is
// allowed to be far outside the format. Only the final `to_bson` clamps.
//
// None of them handle NaN or the infinities; every caller settles those first.

/// Round a raw `(sign, coeff, exp)` to `prec` digits. The high-precision twin
/// of `finish`, without its 34-digit cap.
fn hp_norm(sign: i8, coeff: Vec<u8>, exp: i32, prec: usize) -> Dec {
    let c = strip_leading(&coeff).to_vec();
    let (c, bump) = round_half_even(&c, prec);
    Dec::Fin {
        sign,
        coeff: c,
        exp: exp + bump,
    }
}

/// The exponent of a value's LEADING digit, or `None` for a zero.
fn hp_adjusted(d: &Dec) -> Option<i32> {
    let Dec::Fin { coeff, exp, .. } = d else {
        return None;
    };
    let mag = strip_leading(coeff);
    (!mag.iter().all(|x| *x == 0)).then(|| exp + mag.len() as i32 - 1)
}

fn hp_is_zero(d: &Dec) -> bool {
    matches!(d, Dec::Fin { coeff, .. } if coeff.iter().all(|x| *x == 0))
}

fn hp_from_i64(n: i64, exp: i32) -> Dec {
    let sign = if n < 0 { -1 } else { 1 };
    let digits: Vec<u8> = if n == 0 {
        vec![0]
    } else {
        n.unsigned_abs()
            .to_string()
            .bytes()
            .map(|b| b - b'0')
            .collect()
    };
    Dec::Fin {
        sign,
        coeff: digits,
        exp,
    }
}

fn hp_neg(d: &Dec) -> Dec {
    match d {
        Dec::Fin { sign, coeff, exp } => Dec::Fin {
            sign: -sign,
            coeff: coeff.clone(),
            exp: *exp,
        },
        other => other.clone(),
    }
}

fn hp_mul(a: &Dec, b: &Dec, prec: usize) -> Dec {
    let (
        Dec::Fin {
            sign: s1,
            coeff: c1,
            exp: e1,
        },
        Dec::Fin {
            sign: s2,
            coeff: c2,
            exp: e2,
        },
    ) = (a, b)
    else {
        return Dec::Nan;
    };
    hp_norm(s1 * s2, mul_mag(c1, c2), e1 + e2, prec)
}

fn hp_add(a: &Dec, b: &Dec, prec: usize) -> Dec {
    if hp_is_zero(a) {
        return b.clone();
    }
    if hp_is_zero(b) {
        return a.clone();
    }
    // An operand more than `prec` orders below the other cannot change any
    // digit that survives, and aligning it would build a vector that size.
    match (hp_adjusted(a), hp_adjusted(b)) {
        (Some(x), Some(y)) if x - y > prec as i32 + 2 => return a.clone(),
        (Some(x), Some(y)) if y - x > prec as i32 + 2 => return b.clone(),
        _ => {}
    }
    let (
        Dec::Fin {
            sign: s1,
            coeff: c1,
            exp: e1,
        },
        Dec::Fin {
            sign: s2,
            coeff: c2,
            exp: e2,
        },
    ) = (a, b)
    else {
        return Dec::Nan;
    };
    let target = (*e1).min(*e2);
    let x = scale_to(c1, *e1, target);
    let y = scale_to(c2, *e2, target);
    let (sign, mag) = if s1 == s2 {
        (*s1, add_mag(&x, &y))
    } else {
        match cmp_mag(&x, &y) {
            std::cmp::Ordering::Equal => return hp_from_i64(0, target),
            std::cmp::Ordering::Greater => (*s1, sub_mag(&x, &y)),
            std::cmp::Ordering::Less => (*s2, sub_mag(&y, &x)),
        }
    };
    hp_norm(sign, mag, target, prec)
}

fn hp_sub(a: &Dec, b: &Dec, prec: usize) -> Dec {
    hp_add(a, &hp_neg(b), prec)
}

/// `a / b` to `prec` digits, by schoolbook long division.
///
/// The quotient is TRUNCATED, not rounded, at `prec + 2` digits -- the two
/// extra are what keeps the caller's own rounding honest.
fn hp_div(a: &Dec, b: &Dec, prec: usize) -> Dec {
    let (
        Dec::Fin {
            sign: s1,
            coeff: c1,
            exp: e1,
        },
        Dec::Fin {
            sign: s2,
            coeff: c2,
            exp: e2,
        },
    ) = (a, b)
    else {
        return Dec::Nan;
    };
    let num = strip_leading(c1);
    let den = strip_leading(c2);
    if den.iter().all(|x| *x == 0) {
        return Dec::Nan;
    }
    if num.iter().all(|x| *x == 0) {
        return hp_from_i64(0, 0);
    }
    let want = prec + 2;
    // Produce `want` quotient digits starting at the first non-zero one.
    let mut rem: Vec<u8> = Vec::with_capacity(den.len() + 2);
    let mut quot: Vec<u8> = Vec::with_capacity(want + 1);
    let mut taken = 0usize; // digits of the numerator consumed
    let mut started = false;
    while quot.len() < want {
        // Bring down the next numerator digit (zero once it is exhausted).
        rem.push(if taken < num.len() { num[taken] } else { 0 });
        taken += 1;
        let r = strip_leading(&rem).to_vec();
        let mut q = 0u8;
        let mut cur = r;
        while cmp_mag(&cur, den) != std::cmp::Ordering::Less {
            cur = sub_mag(&cur, den);
            cur = strip_leading(&cur).to_vec();
            q += 1;
        }
        rem = cur;
        if q > 0 {
            started = true;
        }
        if started {
            quot.push(q);
        }
        // While `started` is false the remainder is still below the divisor, so
        // no significant digit has appeared: the exponent absorbs the position
        // instead, which `shift` below accounts for via `taken`.
        // The first significant quotient digit cannot appear until the running
        // remainder reaches the divisor, which takes one iteration per digit
        // the DIVISOR has beyond the numerator -- `ln(10)` carries 130 of them.
        // A bound that ignored `den.len()` aborted `x / ln10` at 90 iterations
        // and returned ZERO, which left `hp_exp`'s argument unreduced and made
        // the Taylor series run past its own term cap for any `x` over ~1000.
        if !started && taken > num.len() + den.len() + prec + 4 {
            return hp_from_i64(0, 0); // unreachable for a non-zero numerator
        }
    }
    // `taken` numerator digits produced `quot.len()` quotient digits, and the
    // first quotient digit sits at numerator position `taken - quot.len()`.
    let shift = e1 - e2 + num.len() as i32 - taken as i32;
    hp_norm(s1 * s2, quot, shift, prec)
}

/// `sqrt(a)` to `prec` digits, from the exact integer root.
fn hp_sqrt(a: &Dec, prec: usize) -> Dec {
    let Dec::Fin { coeff, exp, .. } = a else {
        return Dec::Nan;
    };
    let mag = strip_leading(coeff);
    if mag.iter().all(|x| *x == 0) {
        return hp_from_i64(0, 0);
    }
    // Pad so the integer root carries `prec + 2` digits, keeping the exponent
    // even so it halves cleanly.
    let want = 2 * (prec + 2);
    let mut k = want.saturating_sub(mag.len());
    if (exp - k as i32) % 2 != 0 {
        k += 1;
    }
    let mut n = mag.to_vec();
    n.extend(std::iter::repeat_n(0u8, k));
    let (root, _) = isqrt_mag(&n);
    hp_norm(1, root, (exp - k as i32) / 2, prec)
}

/// `ln(2)` and `ln(10)` to 130 digits -- more than any working precision here
/// asks for, so the reduction below adds no error of its own.
const LN2_TEXT: &str = "0.6931471805599453094172321214581765680755001343602552541206800094933936219696947156058633269964186875420014810205706857336855202358";
const LN10_TEXT: &str = "2.302585092994045684017991454684364207601101488628772976033327900967572609677352480235997205089598298341967784042286248633409525465";

/// `ln(x)` for a POSITIVE finite `x`, to `prec` digits.
///
/// `x = m * 10^k` with `m` in `[1, 10)`, then `m = r * 2^j` with `r` near 1, so
/// `ln(x) = 2*atanh(z) + j*ln2 + k*ln10` where `z = (r-1)/(r+1)`. The halvings
/// put `|z|` under 0.172, which the atanh series clears in about 45 terms at 70
/// digits -- the series is the only slow part and it converges geometrically.
fn hp_ln(x: &Dec, prec: usize) -> Option<Dec> {
    let Dec::Fin { coeff, exp, .. } = x else {
        return None;
    };
    let mag = strip_leading(coeff);
    if mag.iter().all(|d| *d == 0) {
        return None;
    }
    // m in [1, 10): the coefficient with the point after its first digit.
    let k = exp + mag.len() as i32 - 1;
    let mut r = Dec::Fin {
        sign: 1,
        coeff: mag.to_vec(),
        exp: -(mag.len() as i32 - 1),
    };
    // Halve until r is under sqrt(2); at most four times, since m < 10.
    let two = hp_from_i64(2, 0);
    let sqrt2_upper = hp_from_i64(14142136, -7); // slightly above sqrt(2)
    let mut j: i64 = 0;
    while cmp_abs(&r, &sqrt2_upper) == Some(std::cmp::Ordering::Greater) {
        r = hp_div(&r, &two, prec);
        j += 1;
    }
    let one = hp_from_i64(1, 0);
    let z = hp_div(&hp_sub(&r, &one, prec), &hp_add(&r, &one, prec), prec);
    // 2 * (z + z^3/3 + z^5/5 + ...)
    let z2 = hp_mul(&z, &z, prec);
    let mut term = z.clone();
    let mut acc = z.clone();
    let mut n: i64 = 1;
    loop {
        term = hp_mul(&term, &z2, prec);
        n += 2;
        let piece = hp_div(&term, &hp_from_i64(n, 0), prec);
        if hp_is_zero(&piece) {
            break;
        }
        // Once a term sits entirely below the working precision it cannot move
        // any digit, and every later term is smaller still.
        match (hp_adjusted(&acc), hp_adjusted(&piece)) {
            (Some(a), Some(p)) if a - p > prec as i32 + 2 => break,
            _ => {}
        }
        acc = hp_add(&acc, &piece, prec);
        if n > 4 * prec as i64 + 40 {
            return None; // the reduction failed to make z small; refuse
        }
    }
    let mut out = hp_mul(&acc, &two, prec);
    if j != 0 {
        let ln2 = parse(LN2_TEXT)?;
        out = hp_add(&out, &hp_mul(&hp_from_i64(j, 0), &ln2, prec), prec);
    }
    if k != 0 {
        let ln10 = parse(LN10_TEXT)?;
        out = hp_add(&out, &hp_mul(&hp_from_i64(k as i64, 0), &ln10, prec), prec);
    }
    Some(out)
}

/// `e^x` for a finite `x`, to `prec` digits.
///
/// `x = m*ln10 + r` with `|r| <= ln10/2`, so `e^x = e^r * 10^m` and the power of
/// ten costs nothing but an exponent. `r` is then halved four more times before
/// the Taylor series and the result squared back, which cuts the term count by
/// about half.
fn hp_exp(x: &Dec, prec: usize) -> Option<Dec> {
    if hp_is_zero(x) {
        return Some(hp_from_i64(1, 0));
    }
    let ln10 = parse(LN10_TEXT)?;
    // m = round(x / ln10), as an integer.
    let quo = hp_div(x, &ln10, prec);
    let m = hp_round_to_i64(&quo)?;
    let r = hp_sub(x, &hp_mul(&hp_from_i64(m, 0), &ln10, prec), prec);
    // Halve r four times; |r| <= ln10/2 so |r/16| <= 0.072.
    const HALVINGS: u32 = 4;
    let mut t = r;
    for _ in 0..HALVINGS {
        t = hp_div(&t, &hp_from_i64(2, 0), prec);
    }
    // sum t^n / n!
    let mut term = hp_from_i64(1, 0);
    let mut acc = hp_from_i64(1, 0);
    let mut n: i64 = 1;
    loop {
        term = hp_div(&hp_mul(&term, &t, prec), &hp_from_i64(n, 0), prec);
        if hp_is_zero(&term) {
            break;
        }
        match (hp_adjusted(&acc), hp_adjusted(&term)) {
            (Some(a), Some(p)) if a - p > prec as i32 + 2 => break,
            _ => {}
        }
        acc = hp_add(&acc, &term, prec);
        n += 1;
        if n > 4 * prec as i64 + 40 {
            return None;
        }
    }
    for _ in 0..HALVINGS {
        acc = hp_mul(&acc, &acc, prec);
    }
    // Multiply by 10^m -- an exponent shift, not an arithmetic operation.
    let Dec::Fin { sign, coeff, exp } = acc else {
        return None;
    };
    Some(Dec::Fin {
        sign,
        coeff,
        exp: exp.checked_add(i32::try_from(m).ok()?)?,
    })
}

/// A `Dec` known to be a modest integer-valued quantity, as `i64`.
fn hp_round_to_i64(d: &Dec) -> Option<i64> {
    let rounded = round_to_exp(d, 0, RoundMode::HalfEven)?;
    let Dec::Fin { sign, coeff, exp } = rounded else {
        return None;
    };
    if exp < 0 {
        return None;
    }
    let mut v: i64 = 0;
    for digit in coeff.iter().chain(std::iter::repeat_n(&0u8, exp as usize)) {
        v = v.checked_mul(10)?.checked_add(i64::from(*digit))?;
    }
    Some(v * i64::from(sign))
}

/// Round a high-precision result to decimal128's 34 digits, or `None` when the
/// guard digits cannot decide the rounding.
///
/// The series above are computed at a wide working precision and are accurate
/// to within a few units of its last digit. That pins the 34-digit answer
/// UNLESS the true value sits astride a rounding boundary -- digits 35 onward
/// reading `4999…` or `5000…` all the way into the guard. Then the guard says
/// nothing and the caller recomputes wider (Ziv's strategy) rather than
/// guessing.
fn hp_round_34(d: &Dec, prec: usize) -> Option<Dec> {
    let Dec::Fin { sign, coeff, exp } = d else {
        return Some(d.clone());
    };
    let mag = strip_leading(coeff);
    if mag.len() <= MAX_DIGITS {
        return Some(d.clone());
    }
    // The window between the last digit we keep and the last few the series
    // cannot vouch for.
    let tail = &mag[MAX_DIGITS..];
    let trust = tail.len().saturating_sub(6);
    if trust > 1 {
        let window = &tail[1..trust];
        let borderline = (tail[0] == 4 && window.iter().all(|d| *d == 9))
            || (tail[0] == 5 && window.iter().all(|d| *d == 0));
        if borderline {
            return None;
        }
    }
    let _ = prec;
    // `round_half_even`'s `bump` ALREADY carries the dropped-digit count (see
    // `finish`, which adds nothing else); adding it again moved every result up
    // by `prec - 34` orders.
    let (kept, bump) = round_half_even(mag, MAX_DIGITS);
    Some(Dec::Fin {
        sign: *sign,
        coeff: kept,
        exp: exp + bump,
    })
}

/// Run `f` at increasing working precision until the 34-digit rounding is
/// decided. Three attempts is far past what any measured value needed.
fn with_precision(mut f: impl FnMut(usize) -> Option<Dec>) -> Option<Dec> {
    for prec in [80usize, 140, 260] {
        let raw = f(prec)?;
        if let Some(r) = hp_round_34(&raw, prec) {
            return Some(r);
        }
    }
    None
}

/// `ln(x)` at decimal128 precision. `None` for a value outside the domain --
/// the caller raises mongod's error, which differs per operator.
pub fn ln(a: &Dec) -> Option<Dec> {
    match a {
        Dec::Nan => Some(Dec::Nan),
        Dec::Inf(1) => Some(Dec::Inf(1)),
        Dec::Inf(_) => None,
        Dec::Fin { sign, .. } if *sign < 0 || a.is_zero() => None,
        _ => with_precision(|p| hp_ln(a, p)),
    }
}

/// `e^x` at decimal128 precision.
pub fn exp(a: &Dec) -> Option<Dec> {
    match a {
        Dec::Nan => Some(Dec::Nan),
        Dec::Inf(1) => Some(Dec::Inf(1)),
        Dec::Inf(_) => Some(Dec::Fin {
            sign: 1,
            coeff: vec![0],
            exp: 0,
        }),
        _ => with_precision(|p| hp_exp(a, p)),
    }
}

/// `log10(x)` for a POSITIVE finite `x`, to `prec` digits.
///
/// `x = m * 10^k` with `m` in `[1, 10)`, so `log10(x) = k + ln(m)/ln(10)`. An
/// exact power of ten therefore answers the INTEGER `k` with no series at all,
/// which is the only way `log10(100)` comes out as `2` rather than
/// `1.999…`.
fn hp_log10(x: &Dec, prec: usize) -> Option<Dec> {
    let Dec::Fin { coeff, exp, .. } = x else {
        return None;
    };
    let mag = strip_leading(coeff);
    if mag.iter().all(|d| *d == 0) {
        return None;
    }
    let k = exp + mag.len() as i32 - 1;
    // A coefficient of a single 1 followed by zeros IS a power of ten.
    if mag[0] == 1 && mag[1..].iter().all(|d| *d == 0) {
        return Some(hp_from_i64(i64::from(k), 0));
    }
    let m = Dec::Fin {
        sign: 1,
        coeff: mag.to_vec(),
        exp: -(mag.len() as i32 - 1),
    };
    let ln10 = parse(LN10_TEXT)?;
    let frac = hp_div(&hp_ln(&m, prec)?, &ln10, prec);
    Some(hp_add(&hp_from_i64(i64::from(k), 0), &frac, prec))
}

/// `log10(x)` at decimal128 precision.
pub fn log10(a: &Dec) -> Option<Dec> {
    match a {
        Dec::Nan => Some(Dec::Nan),
        Dec::Inf(1) => Some(Dec::Inf(1)),
        Dec::Inf(_) => None,
        Dec::Fin { sign, .. } if *sign < 0 || a.is_zero() => None,
        _ => with_precision(|p| hp_log10(a, p)),
    }
}

/// `asinh(x) = ln(x + sqrt(x^2 + 1))`, at decimal128 precision.
///
/// An odd function, computed on `|x|` and signed back: for a NEGATIVE `x` the
/// sum `x + sqrt(x^2+1)` cancels to about `1/(2|x|)`, which throws away as many
/// digits as `x` has, and no working precision fixes that in general.
pub fn asinh(a: &Dec) -> Option<Dec> {
    match a {
        Dec::Nan => Some(Dec::Nan),
        Dec::Inf(s) => Some(Dec::Inf(*s)),
        Dec::Fin { sign, .. } => {
            if a.is_zero() {
                // Measured 8.2.11: `$asinh` of a decimal zero carries the sign
                // and the MINIMUM quantum, which no arithmetic here produces.
                return Some(Dec::Fin {
                    sign: *sign,
                    coeff: vec![0],
                    exp: -6176,
                });
            }
            let neg = *sign < 0;
            let x = if neg { hp_neg(a) } else { a.clone() };
            // `asinh(x) = x - x^3/6 + ...`, so once `|x|` is 18 or more orders
            // below 1 the correction sits at least 36 orders under the leading
            // digit -- past all 34 of them -- and the answer IS `x`, expressed
            // at 34 significant digits.
            //
            // This is not an optimisation. Any FIXED working precision loses a
            // tiny argument entirely: `1 + 1E-100` is `1` at 80 digits, so
            // `asinh(Decimal128("1E-100"))` came back `0` where mongod and the
            // Python engine both answer `1.000000000000000000000000000000000E-100`.
            // Scaling the precision with the exponent instead would mean 6000-digit
            // series arithmetic at the bottom of the format.
            if let Some(adj) = hp_adjusted(&x) {
                // mongod's own implementation UNDERFLOWS below `1E-4966` and
                // answers a bare `0` (`-0` for a negative argument) -- note
                // that is not the `0E-6176` it gives for an exact zero.
                // Bisected against 8.2.11, 2026-09-08. Answering the
                // mathematically correct value here instead was a divergence
                // this server should not invent: mongod is the exemplar.
                if adj <= -4966 {
                    return Some(Dec::Fin {
                        sign: if neg { -1 } else { 1 },
                        coeff: vec![0],
                        exp: 0,
                    });
                }
                if adj <= -18 {
                    let Dec::Fin { coeff, exp, .. } = &x else {
                        return None;
                    };
                    let mag = strip_leading(coeff);
                    let mut c = mag.to_vec();
                    let pad = MAX_DIGITS.saturating_sub(c.len());
                    c.extend(std::iter::repeat_n(0u8, pad));
                    return Some(Dec::Fin {
                        sign: if neg { -1 } else { 1 },
                        coeff: c,
                        exp: exp - pad as i32,
                    });
                }
            }
            let out = with_precision(|p| {
                let x2 = hp_mul(&x, &x, p);
                let root = hp_sqrt(&hp_add(&x2, &hp_from_i64(1, 0), p), p);
                hp_ln(&hp_add(&x, &root, p), p)
            })?;
            Some(if neg { hp_neg(&out) } else { out })
        }
    }
}

#[cfg(test)]
mod transcendental_tests {
    use super::*;

    fn s(d: Option<Dec>) -> String {
        d.map(|x| to_string(&x)).unwrap_or_else(|| "<none>".into())
    }

    /// The CORRECTLY-ROUNDED 34-digit values, computed independently at 250
    /// digits and stable at 60 / 120 / 200.
    ///
    /// These are NOT all mongod's answers. Over 290 measured pairs mongod is
    /// correctly rounded on 231 -- it carries Intel RDFP's approximation error
    /// in the last digit on the rest -- so six expectations here differ from
    /// 8.2.11 by one unit in the last place. That divergence is deliberate and
    /// was asked for; see `tasks/backlog-rust-mongodb.md`.
    #[test]
    fn ln_is_correctly_rounded() {
        for (input, want) in [
            ("1", "0"),
            ("2", "0.6931471805599453094172321214581766"),
            ("10", "2.302585092994045684017991454684364"),
            ("2.5", "0.9162907318741550651835272117680111"),
            ("0.5", "-0.6931471805599453094172321214581766"),
            ("100", "4.605170185988091368035982909368728"),
            ("1E+400", "921.0340371976182736071965818737457"),
        ] {
            let got = s(ln(&parse(input).unwrap()));
            assert_eq!(got, want, "ln({input})");
        }
    }

    #[test]
    fn exp_is_correctly_rounded() {
        for (input, want) in [
            ("0", "1"),
            ("1", "2.718281828459045235360287471352662"),
            ("2.5", "12.18249396070347343807017595116797"),
            ("-1", "0.3678794411714423215955237701614609"),
            ("180", "1.489384200781838359564441023032289E+78"),
        ] {
            let got = s(exp(&parse(input).unwrap()));
            assert_eq!(got, want, "exp({input})");
        }
    }

    #[test]
    fn asinh_is_correctly_rounded() {
        for (input, want) in [
            ("1", "0.8813735870195430252326093249797923"),
            ("-1", "-0.8813735870195430252326093249797923"),
            ("2", "1.443635475178810342493276740273105"),
            ("2.5", "1.647231146371095710624858610443620"),
            ("10", "2.998222950297969738846595537596453"),
            ("0.5", "0.4812118250596034474977589134243684"),
            ("0.1", "0.09983407889920756332730312470476944"),
            ("100", "5.298342365610588757368825689112906"),
            ("3", "1.818446459232066823483698963560709"),
            ("7.125", "2.661645514507905051660213687863223"),
            ("0.001", "0.0009999998333334083332886905065723983"),
            ("1E+10", "23.71899811050040214959964666830182"),
            ("1E-10", "9.999999999999999999983333333333333E-11"),
            ("123456789.987654321", "19.32454895472796339991366575636355"),
            ("1E+34", "78.98104034235749856602894158072656"),
            ("1E+400", "921.7271843781782189166138139952039"),
            ("1E+310", "714.4945260087141073549945830736111"),
            ("1E+6144", "14147.77595853597662791595672970219"),
            ("-1E+6144", "-14147.77595853597662791595672970219"),
            // Below 1E-18 the answer is the argument at 34 digits. A fixed
            // working precision returned 0 for every one of these.
            ("1E-17", "1.000000000000000000000000000000000E-17"),
            ("1E-20", "1.000000000000000000000000000000000E-20"),
            ("1E-34", "1.000000000000000000000000000000000E-34"),
            ("1E-100", "1.000000000000000000000000000000000E-100"),
            ("1E-3000", "1.000000000000000000000000000000000E-3000"),
            ("-1E-100", "-1.000000000000000000000000000000000E-100"),
            // Just ABOVE the shortcut, where the series must still run.
            ("1E-15", "9.999999999999999999999999999998333E-16"),
            ("0.9", "0.8088669356527824625093501673816060"),
            ("1.1", "0.9503469298211342502700715942698944"),
            ("-2.5", "-1.647231146371095710624858610443620"),
            ("-100", "-5.298342365610588757368825689112906"),
        ] {
            let got = s(asinh(&parse(input).unwrap()));
            assert_eq!(got, want, "asinh({input})");
        }
    }

    #[test]
    fn log10_is_correctly_rounded() {
        for (input, want) in [
            // Exact powers of ten answer the integer, with no series.
            ("1", "0"),
            ("10", "1"),
            ("100", "2"),
            ("1E+400", "400"),
            ("0.001", "-3"),
            ("2", "0.3010299956639811952137388947244930"),
            ("2.5", "0.3979400086720376095725222105510139"),
            ("7.125", "0.8527848686805478131901446948385655"),
        ] {
            let got = s(log10(&parse(input).unwrap()));
            assert_eq!(got, want, "log10({input})");
        }
    }

    /// `hp_div` against a divisor far wider than the dividend -- the shape
    /// that silently returned zero.
    #[test]
    fn division_by_a_much_wider_divisor() {
        let x = parse("4920.26").unwrap();
        let ln10 = parse(LN10_TEXT).unwrap();
        let q = hp_div(&x, &ln10, 80);
        // 4920.26 / ln(10) = 2136.844...
        assert!(
            to_string(&q).starts_with("2136.84"),
            "quotient was {}",
            to_string(&q)
        );
        // And a plain one, to pin the exponent bookkeeping.
        assert!(
            to_string(&hp_div(&parse("1").unwrap(), &parse("3").unwrap(), 20))
                .starts_with("0.3333333333")
        );
    }

    /// Every case measured from mongod 8.2.11 on 2026-09-08.
    #[test]
    fn div_matches_mongod() {
        for (x, y, want) in [
            // The ideal exponent is what makes these differ from each other.
            ("2.5", "1", "2.5"),
            ("10", "4", "2.5"),
            ("1", "8", "0.125"),
            ("100", "10", "10"),
            ("2.50", "1.0", "2.5"),
            ("7", "2", "3.5"),
            ("0", "5", "0"),
            ("-0", "5", "-0"),
            // Inexact: 34 significant digits.
            ("1", "3", "0.3333333333333333333333333333333333"),
            ("1", "7", "0.1428571428571428571428571428571429"),
            ("2", "3", "0.6666666666666666666666666666666667"),
        ] {
            let got = s(div(&parse(x).unwrap(), &parse(y).unwrap()));
            assert_eq!(got, want, "{x} / {y}");
        }
        // Range and specials.
        assert_eq!(
            s(to_bson_str(div(
                &parse("1E+6144").unwrap(),
                &parse("1E-10").unwrap()
            ))),
            "Infinity"
        );
        assert_eq!(
            s(to_bson_str(div(
                &parse("1E-6176").unwrap(),
                &parse("10").unwrap()
            ))),
            "0E-6176"
        );
        assert_eq!(s(div(&parse("1").unwrap(), &Dec::Inf(1))), "0E-6176");
        assert_eq!(s(div(&Dec::Inf(1), &parse("2").unwrap())), "Infinity");
        assert_eq!(s(div(&Dec::Nan, &parse("2").unwrap())), "NaN");
        assert!(div(&parse("1").unwrap(), &parse("0").unwrap()).is_none());
    }

    #[test]
    fn rem_matches_mongod() {
        for (x, y, want) in [
            ("2.5", "1", "0.5"),
            ("10", "3", "1"),
            ("-10", "3", "-1"),
            ("10", "-3", "1"),
            // The quantum is min(e1, e2), so this is `0.0` and not `0`.
            ("7.5", "2.5", "0.0"),
            // Exact over 6145 digits, which a float route cannot reach.
            ("1E+6144", "7", "1"),
        ] {
            let got = s(rem(&parse(x).unwrap(), &parse(y).unwrap()));
            assert_eq!(got, want, "{x} % {y}");
        }
        assert_eq!(s(rem(&Dec::Inf(1), &parse("2").unwrap())), "NaN");
        assert_eq!(s(rem(&parse("5").unwrap(), &Dec::Inf(1))), "5");
        assert!(rem(&parse("2.5").unwrap(), &parse("0").unwrap()).is_none());
    }

    /// A `Dec` through the decimal128 clamp, as the wire would see it.
    fn to_bson_str(d: Option<Dec>) -> Option<Dec> {
        d.map(|x| clamp(&x))
    }

    #[test]
    fn specials_pass_through() {
        assert_eq!(s(asinh(&Dec::Nan)), "NaN");
        assert_eq!(s(asinh(&Dec::Inf(1))), "Infinity");
        assert_eq!(s(asinh(&Dec::Inf(-1))), "-Infinity");
        assert_eq!(s(ln(&Dec::Inf(1))), "Infinity");
        assert!(ln(&parse("0").unwrap()).is_none());
        assert!(ln(&parse("-1").unwrap()).is_none());
    }
}

/// Integer `a / b` and `a % b` over digit magnitudes, both exact.
fn int_divmod_mag(a: &[u8], b: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let den = strip_leading(b);
    let mut quot: Vec<u8> = Vec::with_capacity(a.len());
    let mut rem: Vec<u8> = vec![0];
    for d in a {
        // rem = rem * 10 + d
        if rem == [0] {
            rem[0] = *d;
        } else {
            rem.push(*d);
        }
        let mut q = 0u8;
        while cmp_mag(&rem, den) != std::cmp::Ordering::Less {
            rem = strip_leading(&sub_mag(&rem, den)).to_vec();
            q += 1;
        }
        quot.push(q);
    }
    (strip_leading(&quot).to_vec(), strip_leading(&rem).to_vec())
}

/// pi/2 to 330 significant digits, enough for the widest working precision
/// [`with_precision`] reaches (260) with room to spare.
///
/// Needed by `atan` (to fold an argument above 1) and by `acos`. The circular
/// SINE family is a different problem: reducing a decimal128 argument modulo
/// 2*pi needs pi to thousands of digits, so `sin` / `cos` / `tan` still defer.
const HALF_PI_TEXT: &str = "1.5707963267948966192313216916397514420985846996875529104874722961539082031431044993140174126710585339910740432566411533235469223047752911158626797040642405587251420513509692605527798223114744774651909822144054878329667230642378241168933915826356009545728242834617301743052271633241066968036301245706368622935033031577940874407";

fn hp_half_pi(prec: usize) -> Dec {
    let d = parse(HALF_PI_TEXT).expect("HALF_PI_TEXT parses");
    // Re-normalise to the working precision so it composes with the rest.
    hp_add(&d, &hp_from_i64(0, 0), prec)
}

/// `atan(x)`, by argument reduction then the Taylor series.
///
/// Two reductions, because the raw series only converges usefully for a small
/// `|x|`: an argument above 1 folds through `atan(x) = pi/2 - atan(1/x)`, and
/// what is left is halved with `atan(x) = 2*atan(x / (1 + sqrt(1 + x^2)))`
/// until it is under 1/64, which bounds the term count.
fn hp_atan(x: &Dec, prec: usize) -> Option<Dec> {
    let one = hp_from_i64(1, 0);
    let neg = matches!(x, Dec::Fin { sign, .. } if *sign < 0);
    let ax = if neg { hp_neg(x) } else { x.clone() };
    if hp_is_zero(&ax) {
        return Some(hp_from_i64(0, 0));
    }
    let big = cmp_abs(&ax, &one)? == std::cmp::Ordering::Greater;
    let mut t = if big {
        hp_div(&one, &ax, prec)
    } else {
        ax.clone()
    };
    // Halve until |t| < 2^-6, so the alternating series needs few terms.
    let mut halvings = 0u32;
    let limit = hp_div(&one, &hp_from_i64(64, 0), prec);
    while cmp_abs(&t, &limit)? == std::cmp::Ordering::Greater && halvings < 64 {
        let r = hp_sqrt(&hp_add(&one, &hp_mul(&t, &t, prec), prec), prec);
        t = hp_div(&t, &hp_add(&one, &r, prec), prec);
        halvings += 1;
    }
    // atan(t) = t - t^3/3 + t^5/5 - ...
    let t2 = hp_mul(&t, &t, prec);
    let mut term = t.clone();
    let mut acc = t.clone();
    let mut k: i64 = 1;
    loop {
        term = hp_mul(&term, &t2, prec);
        k += 2;
        let piece = hp_div(&term, &hp_from_i64(k, 0), prec);
        if hp_is_zero(&piece) {
            break;
        }
        // Stop once the term sits entirely below the working precision.
        if let (Some(a), Some(b)) = (hp_adjusted(&acc), hp_adjusted(&piece)) {
            if a - b > prec as i32 + 4 {
                break;
            }
        }
        acc = if k % 4 == 3 {
            hp_sub(&acc, &piece, prec)
        } else {
            hp_add(&acc, &piece, prec)
        };
        if k > 4 * prec as i64 + 64 {
            return None;
        }
    }
    for _ in 0..halvings {
        acc = hp_mul(&acc, &hp_from_i64(2, 0), prec);
    }
    if big {
        acc = hp_sub(&hp_half_pi(prec), &acc, prec);
    }
    Some(if neg { hp_neg(&acc) } else { acc })
}

/// `atan(x)` at decimal128 precision. Accepts every finite value and both
/// infinities (which answer +/- pi/2).
pub fn atan(a: &Dec) -> Option<Dec> {
    match a {
        Dec::Nan => Some(Dec::Nan),
        Dec::Inf(s) => {
            let h = with_precision(|p| Some(hp_half_pi(p)))?;
            Some(if *s < 0 { neg(&h) } else { h })
        }
        Dec::Fin { .. } => {
            if a.is_zero() {
                return Some(zero_shifted(a, 0));
            }
            with_precision(|p| hp_atan(a, p)).map(pad_34)
        }
    }
}

/// `asin(x) = atan(x / sqrt(1 - x^2))`. Domain `[-1, 1]`; `None` outside it.
pub fn asin(a: &Dec) -> Option<Dec> {
    match a {
        Dec::Nan => Some(Dec::Nan),
        Dec::Inf(_) => None,
        Dec::Fin { sign, .. } => {
            if a.is_zero() {
                return Some(zero_shifted(a, -40));
            }
            let one = hp_from_i64(1, 0);
            match cmp_abs(a, &one)? {
                std::cmp::Ordering::Greater => None,
                // asin(+/-1) is exactly +/- pi/2.
                std::cmp::Ordering::Equal => {
                    let h = with_precision(|p| Some(hp_half_pi(p)))?;
                    Some(if *sign < 0 { neg(&h) } else { h })
                }
                std::cmp::Ordering::Less => with_precision(|p| {
                    let r = hp_sqrt(&hp_sub(&one, &hp_mul(a, a, p), p), p);
                    hp_atan(&hp_div(a, &r, p), p)
                })
                .map(pad_34),
            }
        }
    }
}

/// `acos(x) = pi/2 - asin(x)`. Domain `[-1, 1]`; `None` outside it.
pub fn acos(a: &Dec) -> Option<Dec> {
    match a {
        Dec::Nan => Some(Dec::Nan),
        Dec::Inf(_) => None,
        Dec::Fin { .. } => {
            let one = hp_from_i64(1, 0);
            if cmp_abs(a, &one)? == std::cmp::Ordering::Greater {
                return None;
            }
            with_precision(|p| {
                let s = if a.is_zero() {
                    hp_from_i64(0, 0)
                } else {
                    match cmp_abs(a, &one)? {
                        std::cmp::Ordering::Equal => {
                            let h = hp_half_pi(p);
                            if matches!(a, Dec::Fin { sign, .. } if *sign < 0) {
                                hp_neg(&h)
                            } else {
                                h
                            }
                        }
                        _ => {
                            let r = hp_sqrt(&hp_sub(&one, &hp_mul(a, a, p), p), p);
                            hp_atan(&hp_div(a, &r, p), p)?
                        }
                    }
                };
                Some(hp_sub(&hp_half_pi(p), &s, p))
            })
            // `acos(1)` is a zero at the minimum quantum, `0E-6176`
            // (measured 8.2.11, 2026-10-22).
            .map(|r| {
                if r.is_zero() {
                    Dec::Fin {
                        sign: 1,
                        coeff: vec![0],
                        exp: MIN_EXP,
                    }
                } else {
                    r
                }
            })
        }
    }
}

/// 2*pi to ~1200 significant digits, for reducing a circular argument whose
/// decimal exponent is at most [`PAYNE_HANEK_FROM`]: `x - k*2pi` cancels away
/// everything above the remainder, so the reduction needs pi to roughly (the
/// argument's exponent + the working precision) digits.
const TWO_PI_TEXT: &str = "6.283185307179586476925286766559005768394338798750211641949889184615632812572417997256069650684234135964296173026564613294187689219101164463450718816256962234900568205403877042211119289245897909860763928857621951331866892256951296467573566330542403818291297133846920697220908653296426787214520498282547449174013212631176349763041841925658508183430728735785180720022661061097640933042768293903883023218866114540731519183906184372234763865223586210237096148924759925499134703771505449782455876366023898259667346724881313286172042789892790449474381404359721887405541078434352586353504769349636935338810264001136254290527121655571542685515579218347274357442936881802449906860293099170742101584559378517847084039912224258043921728068836319627259549542619921037414422699999996745956099902119463465632192637190048918910693816605285044616506689370070523862376342020006275677505773175066416762841234355338294607196506980857510937462319125727764707575187503915563715561064342453613226003855753222391818432840397876190514402130971726557731872306763655936460603904070603705937991547245198827782499443550566958263031149714484908301391901659066233723455711778150196763509274929878638510120801855403342278019697648025716723207";

/// Above this adjusted exponent the argument is reduced by Payne-Hanek
/// instead ([`hp_reduce_payne_hanek`]): dividing 6,000-digit numbers took
/// seven seconds for `$sin` of `1E+6000` in a debug build.
const PAYNE_HANEK_FROM: i32 = 300;

/// The digits of `1 / (2*pi)` after the point, 6,650 of them: enough for any
/// decimal128 exponent (at most 6111 for an integral coefficient) plus the
/// widest working precision. mongod reduces the whole format -- `$sin` of
/// `1E+6000` is a value, which agrees with the true one to the authorised last
/// digit -- where this server used to stop near `1E+1100` with 50989 (RM-245;
/// digits from mpmath, 2026-10-22, checked against 2*pi to 6,540 digits).
const INV_TWO_PI_DIGITS: &str = concat!(
    "159154943091895335768883763372514362034459645740456448747667344058896797634226535090113802",
    "766253085956072842726757958036892911846114578652877967410731699839229239966937409077573077",
    "746396925307688717392896217397661693362390241723629011832380114222699755715940461890086902",
    "673956120489410936937844085528723099946443400248672347739459610898323096783074906166986462",
    "804699448652187881574786566964241038995874139348609983868099199962442875585171178858431117",
    "518767160546547536988009739460364759333768059302494496635305327156775503220324777816397166",
    "022946748119598165840606016803035998133911987498832786654435279755070016240677564388849571",
    "310880122199376147681377764737890633068046457978481761312427314069960775024500297759857089",
    "056902796785131525210016317746020924811606240561456203146484089248459191435211575407556200",
    "871526606802217159140757474582722597746285399875155329390813981772409358254797073328719040",
    "699975907657707849347039358982808717342564036689511662545705943327631268650026122717971153",
    "211259950438667945037625560836317116952597581282249416233343145106123536878563113636692167",
    "142069746960129250578336053119608594509839556718709954746510431623815517580839442979970999",
    "505254387566129445883306846050785291515141040489298850638816077619699307341038999578691890",
    "598093737772061875432227189301366255261238780387538881106814067654340828278526933426799556",
    "070790386060352738996245125995749276297023594095584301164829641185577712405754449457021789",
    "769792409490327294770216649603565318153544003840689874717691588763190966506964404776970687",
    "683656778104779795450353395758301881838687937766124814953059965580219083598751035127129043",
    "231580498719686877759465663462210342044408554978503792738694293536619377829287359378434703",
    "230237145837923557118636341929460183182291964165008783079331353497790997458649290267450609",
    "893689094588305033703053805473123215809431976760322831314189809749822438335174356989847501",
    "039500683880039786723599608024002739010874954854787923568261139948903268997427083496114920",
    "828903776784743035504568456083671479308456723327035485392556202086839324099562211753318394",
    "020970793570774965498808686066360968661967037474542102831219251846224834991161149566556037",
    "969676139931282996077608277990100783036002338272987908540238761557445430926011910054337998",
    "389046549212482951607072853005227210236017523313173179759311050328155109373913639645305792",
    "607180083617954876724645980473977292448109200937125786918332895886283990435868666639756734",
    "451409503637327191743113880663830725923027597345060548212778037065337783032170987734966568",
    "490800326988506741791464683508281616853314336160730995149853119819733758444209841655954152",
    "250643394312864440383883561508797716450170647067518774560591608716857857939226234756331711",
    "132998655941596890719850688744230057519197705690038218392562203387423536256808354156517297",
    "108811721795936832564885187499748708553116598306101392144544601614884527702511411070248521",
    "739745103866736403872860099674893173561812071174047889936888655692307848502305705714406363",
    "863202368520107410057485922811157219680039782475953001669585221230346418773650435467646456",
    "565971901123084767099309708591283646669191776938791433315566506698132164152100895711728623",
    "842607067845176011134508006994768422356989624880515775980953397080854750597536265649034394",
    "454205817886435683042000315095594743439252544850674914290864751442303321332456951163494567",
    "753939424036090543833552829243422034948436615146632286024776666604953140657343575530140908",
    "279880914786693434922737602634997829957018161964321233140475762897484082891174097478263789",
    "918169993948749771519898187266629460183053958327520923635068538892284682472599725283007668",
    "569375836597229198244297474061638183113958306744348516928597383237392662402434501997809940",
    "402189613483427361367644991382715416606342482936374185061226108613211998633462847099418399",
    "427429559156283339904803821175011612116672051912579303552929241134403116134112495318385926",
    "958490443846807849097398280885529704515305399140098869884088365483665222466862408725401404",
    "009117874212204523075334739725381494038841905868423115946322744339066125162393106283195323",
    "883392131534556381511752035108745955820112375435976815534018740739434036339780388172100453",
    "169182951948795917673954177879243527617407246059391602732282879468193649128949714953432552",
    "723591659298072479985806126900733218844526794335045580195249256630620487661613436533992028",
    "754520855534414409905129827274546591181322232840511666156507098375574337295486312041121716",
    "380915606161165732000083306114606181280326258695951602463216613857661480471993270777131644",
    "120159496011063283052075958348503050790955849829821867402898385513832395702080763975504292",
    "259847647071016426974384504309165864528360324933604354657237557916136632412045780996971566",
    "340221588054579431328278005524613208890187421210924489104100521549680971137207540057109634",
    "066431357454399159769435788920793425617783022237011486424925239248728713132021766736075664",
    "559827260957415660234378743629132109748589715071307391040726435414179705722265479803815127",
    "595791240025344680482202617342299001020483062463033796474678190501811830375153802879523433",
    "419550213568977091290561431787879208620574499925789756901849210324206471385191138814756402",
    "097605548957937851414041453051515839642823265406020603311891586570272086250269916393751527",
    "887360608114556948421032240777272742165136423436699271634030940530748065268509301658921369",
    "214143129371341061571537140620397847618426502978078606266969960809184223476335047746719017",
    "450451446166382846208240867359510237130290444377940853503445442633413062630745951383031022",
    "931469344668328517663282415152101794226443957181217170217564921964449396532222187658488244",
    "511909401340504432139858628621083179393960844389801914787389772331028631013148695521262051",
    "827806349457118662778256598831005351552316659843940902218063144545212129789734471488741258",
    "268223860236027109981191520568823472398358013366068378632886792861973236725360668521685632",
    "011948978073395841919066595838678529412418718217279875061039460648195857456200608921228416",
    "394373846549589932028481236433466119707324309545859073361878629063185016510626757685121635",
    "758869630745199922001077667683094698149756226824347936713108412102195208994819124440487511",
    "710591844139907889455775184621619041530934543802808938628073237578615267797114332324196985",
    "780563763018088438664060717536832136262967122426094285401109632182627651201170225529292896",
    "555946082049384090690760692003954646191640021567336017909631872891998634341086903200579663",
    "710312861235698881764036425254083709810814835190312131862472281810508451236901906466322359",
    "388724546307372728087898300410189485913673742589418124056729191238003306344998219631580386",
    "38105424578934500845532803135118843410073730605956544373624887712926289807423539",
);

/// `x` reduced into `[-pi, pi]`, or `None` when the embedded 2*pi is too short
/// to do it without losing the remainder.
fn hp_reduce_2pi(x: &Dec, prec: usize) -> Option<Dec> {
    let adj = hp_adjusted(x).unwrap_or(0);
    if adj < 0 {
        // Already small; no reduction needed for |x| < 1.
        return Some(x.clone());
    }
    // Digits consumed by the quotient, plus the precision we must keep.
    if adj > PAYNE_HANEK_FROM {
        return hp_reduce_payne_hanek(x, prec);
    }
    if adj as usize + prec + 20 > 1180 {
        return None;
    }
    let wide = adj as usize + prec + 20;
    let two_pi = parse(TWO_PI_TEXT)?;
    let q = hp_div(x, &two_pi, wide);
    let k = hp_trunc_toward_zero(&q, wide);
    let mut r = hp_sub(x, &hp_mul(&k, &two_pi, wide), wide);
    // Fold into [-pi, pi] so the series argument is at most pi/2 after the
    // quadrant step below.
    let pi = hp_div(&two_pi, &hp_from_i64(2, 0), wide);
    if cmp_abs(&r, &pi)? == std::cmp::Ordering::Greater {
        let signed = if matches!(r, Dec::Fin { sign, .. } if sign < 0) {
            hp_add(&r, &two_pi, wide)
        } else {
            hp_sub(&r, &two_pi, wide)
        };
        r = signed;
    }
    Some(r)
}

/// Payne-Hanek reduction of a LARGE `x = C * 10^e` (`e > 0`) into `[-pi, pi]`.
///
/// `x / 2pi = C * (10^e / 2pi)`, and the integer part of `10^e / 2pi` only
/// adds whole turns, so the remainder needs just the digits of `1 / 2pi`
/// from position `e` on: the fractional part of `C * 0.d[e+1] d[e+2] ...`,
/// times 2pi. A window of `prec + 80` digits keeps the truncation error far
/// below the working precision.
fn hp_reduce_payne_hanek(x: &Dec, prec: usize) -> Option<Dec> {
    let Dec::Fin { sign, coeff, exp } = x else {
        return None;
    };
    let shift = usize::try_from(*exp).ok()?;
    let width = prec + 80;
    let digits = INV_TWO_PI_DIGITS.as_bytes().get(shift..shift + width)?;
    let window = Dec::Fin {
        sign: 1,
        coeff: digits.iter().map(|b| b - b'0').collect(),
        exp: -(width as i32),
    };
    let c = Dec::Fin {
        sign: 1,
        coeff: coeff.clone(),
        exp: 0,
    };
    let wide = width + coeff.len() + 4;
    let product = hp_mul(&c, &window, wide);
    let turns = hp_sub(&product, &hp_trunc_toward_zero(&product, wide), wide);
    let two_pi = parse(TWO_PI_TEXT)?;
    let mut r = hp_mul(&turns, &two_pi, prec + 20);
    let pi = hp_div(&two_pi, &hp_from_i64(2, 0), prec + 20);
    if cmp_abs(&r, &pi)? == std::cmp::Ordering::Greater {
        r = hp_sub(&r, &two_pi, prec + 20);
    }
    Some(if *sign < 0 { hp_neg(&r) } else { r })
}

/// Truncate toward zero to an integral `Dec`, at `prec` digits.
fn hp_trunc_toward_zero(d: &Dec, prec: usize) -> Dec {
    match d {
        Dec::Fin { sign, coeff, exp } if *exp < 0 => {
            let drop = (-*exp) as usize;
            if drop >= coeff.len() {
                return hp_from_i64(0, 0);
            }
            let kept = coeff[..coeff.len() - drop].to_vec();
            hp_norm(*sign, kept, 0, prec)
        }
        other => other.clone(),
    }
}

/// `sin(t)` for a REDUCED `t` in `[-pi, pi]`, by Taylor series.
fn hp_sin_series(t: &Dec, prec: usize) -> Dec {
    let t2 = hp_mul(t, t, prec);
    let mut term = t.clone();
    let mut acc = t.clone();
    let mut n: i64 = 1;
    loop {
        // term *= -t^2 / ((2n)(2n+1))
        term = hp_mul(&term, &t2, prec);
        let d = hp_from_i64((2 * n) * (2 * n + 1), 0);
        term = hp_div(&term, &d, prec);
        if hp_is_zero(&term) {
            break;
        }
        if let (Some(a), Some(b)) = (hp_adjusted(&acc), hp_adjusted(&term)) {
            if a - b > prec as i32 + 4 {
                break;
            }
        }
        acc = if n % 2 == 1 {
            hp_sub(&acc, &term, prec)
        } else {
            hp_add(&acc, &term, prec)
        };
        n += 1;
        if n > 4 * prec as i64 + 64 {
            break;
        }
    }
    acc
}

/// `cos(t)` for a REDUCED `t`, by Taylor series.
fn hp_cos_series(t: &Dec, prec: usize) -> Dec {
    let t2 = hp_mul(t, t, prec);
    let mut term = hp_from_i64(1, 0);
    let mut acc = hp_from_i64(1, 0);
    let mut n: i64 = 1;
    loop {
        term = hp_mul(&term, &t2, prec);
        let d = hp_from_i64((2 * n - 1) * (2 * n), 0);
        term = hp_div(&term, &d, prec);
        if hp_is_zero(&term) {
            break;
        }
        if let (Some(a), Some(b)) = (hp_adjusted(&acc), hp_adjusted(&term)) {
            if a - b > prec as i32 + 4 {
                break;
            }
        }
        acc = if n % 2 == 1 {
            hp_sub(&acc, &term, prec)
        } else {
            hp_add(&acc, &term, prec)
        };
        n += 1;
        if n > 4 * prec as i64 + 64 {
            break;
        }
    }
    acc
}

/// A zero result with the zero argument's sign and exponent moved by `shift`,
/// within the format: mongod's `$tan`, `$asin` and `$sinh` of a zero are the
/// argument's exponent less 40 (`0E+5` is `0E-35`, `-0.00` is `-0E-42`),
/// and `$sin`, `$atan` and `$tanh` return it as it came (`shift` 0).
/// Measured 8.2.11, 2026-10-22 (RM-245).
fn zero_shifted(zero: &Dec, shift: i32) -> Dec {
    match zero {
        Dec::Fin { sign, exp, .. } => Dec::Fin {
            sign: *sign,
            coeff: vec![0],
            exp: (exp + shift).clamp(MIN_EXP, MAX_EXP),
        },
        other => other.clone(),
    }
}

/// A result of exactly +/-1 as a bare `1`: mongod's `$cos`, `$cosh` and
/// `$tanh` answer `1`, not `1.000000000000000000000000000000000`, once the
/// computed value rounds to one (`$tanh` of 40, `$cos` of `1E-18`).
fn bare_if_one(d: Dec) -> Dec {
    if let Dec::Fin { sign, coeff, exp } = &d {
        let mag = strip_leading(coeff);
        let zeros = mag.iter().rev().take_while(|x| **x == 0).count();
        if mag.len() == zeros + 1 && mag[0] == 1 && exp + zeros as i32 == 0 {
            return Dec::Fin {
                sign: *sign,
                coeff: vec![1],
                exp: 0,
            };
        }
    }
    d
}

/// `|a|` compared with the decimal `bound`.
fn abs_cmp_text(a: &Dec, bound: &str) -> Option<std::cmp::Ordering> {
    cmp_abs(a, &parse(bound)?)
}

/// `sin(x)` at decimal128 precision. `None` for an infinity (mongod's 50989)
/// or an argument too large for the embedded 2*pi.
pub fn sin(a: &Dec) -> Option<Dec> {
    match a {
        Dec::Nan => Some(Dec::Nan),
        Dec::Inf(_) => None,
        Dec::Fin { .. } => {
            if a.is_zero() {
                return Some(zero_shifted(a, 0));
            }
            with_precision(|p| {
                let t = hp_reduce_2pi(a, p)?;
                Some(hp_sin_series(&t, p))
            })
            .map(pad_34)
        }
    }
}

/// `cos(x)` at decimal128 precision.
pub fn cos(a: &Dec) -> Option<Dec> {
    match a {
        Dec::Nan => Some(Dec::Nan),
        Dec::Inf(_) => None,
        Dec::Fin { .. } => {
            // An argument whose EXPONENT is -53 or less answers the padded
            // constant, whatever its digits (`999999E-53` included); one with
            // a larger exponent is computed, and a value that rounds to one is
            // a bare `1` (measured 8.2.11, 2026-10-22).
            if a.is_zero() || matches!(a, Dec::Fin { exp, .. } if *exp <= -53) {
                return parse("1.000000000000000000000000000000000");
            }
            with_precision(|p| {
                let t = hp_reduce_2pi(a, p)?;
                Some(hp_cos_series(&t, p))
            })
            .map(bare_if_one)
        }
    }
}

/// `tan(x) = sin(x) / cos(x)` at decimal128 precision.
pub fn tan(a: &Dec) -> Option<Dec> {
    match a {
        Dec::Nan => Some(Dec::Nan),
        Dec::Inf(_) => None,
        Dec::Fin { .. } => {
            if a.is_zero() {
                return Some(zero_shifted(a, -40));
            }
            with_precision(|p| {
                let t = hp_reduce_2pi(a, p)?;
                let c = hp_cos_series(&t, p);
                if hp_is_zero(&c) {
                    return None;
                }
                Some(hp_div(&hp_sin_series(&t, p), &c, p))
            })
            .map(pad_34)
        }
    }
}

/// The hyperbolic family at decimal128 precision, built from the same
/// `hp_exp` / `hp_ln` / `hp_sqrt` primitives the rest of this module uses and
/// rounded once via [`with_precision`].
///
/// The Rust server used to REFUSE every one of these for a `Decimal128`
/// operand, so a client got an error where mongod returns a number — the least
/// faithful outcome available. Measured 8.2.11 (2026-09-09): mongod answers all
/// of them, at 34 digits, and is itself correctly-rounded about 78% of the
/// time. Its residual error is Intel RDFP's and cannot be reproduced by
/// choosing a working precision, so being CORRECT is the closest we get: the
/// Python engine's agreement with mongod rose from 39/75 to 54/75 across these
/// operators when it stopped trying to imitate the error and computed wide.
fn hp_sinh(x: &Dec, prec: usize) -> Option<Dec> {
    // (e^x - e^-x) / 2
    let ex = hp_exp(x, prec)?;
    let enx = hp_exp(&hp_neg(x), prec)?;
    Some(hp_div(&hp_sub(&ex, &enx, prec), &hp_from_i64(2, 0), prec))
}

fn hp_cosh(x: &Dec, prec: usize) -> Option<Dec> {
    let ex = hp_exp(x, prec)?;
    let enx = hp_exp(&hp_neg(x), prec)?;
    Some(hp_div(&hp_add(&ex, &enx, prec), &hp_from_i64(2, 0), prec))
}

fn hp_tanh(x: &Dec, prec: usize) -> Option<Dec> {
    let ex = hp_exp(x, prec)?;
    let enx = hp_exp(&hp_neg(x), prec)?;
    Some(hp_div(
        &hp_sub(&ex, &enx, prec),
        &hp_add(&ex, &enx, prec),
        prec,
    ))
}

/// `sinh(x)`. Odd, and `|x|` past ~14000 overflows the format to +/-Infinity,
/// which is what mongod answers.
pub fn sinh(a: &Dec) -> Option<Dec> {
    match a {
        Dec::Nan => Some(Dec::Nan),
        Dec::Inf(s) => Some(Dec::Inf(*s)),
        Dec::Fin { sign, .. } => {
            if a.is_zero() {
                return Some(zero_shifted(a, -40));
            }
            // e^x overflows the format from about 14150; past 1E+5 the
            // exponential is not even attempted.
            if hp_adjusted(a)? >= 5 {
                return Some(Dec::Inf(*sign));
            }
            // sinh(x) = x + x^3/6: twenty orders below one, the cube is past
            // all 34 digits, and the fixed working precision would lose x
            // altogether (`1E-80` came back 0). mongod answers x, padded.
            if hp_adjusted(a)? <= -20 {
                return Some(pad_34(a.clone()));
            }
            with_precision(|p| hp_sinh(a, p)).map(pad_34)
        }
    }
}

/// `cosh(x)`. Even, so the sign is dropped; `cosh(0)` is exactly 1 at 34 digits.
pub fn cosh(a: &Dec) -> Option<Dec> {
    match a {
        Dec::Nan => Some(Dec::Nan),
        Dec::Inf(_) => Some(Dec::Inf(1)),
        Dec::Fin { .. } => {
            // Up to `1E-40` mongod answers the padded constant; above it a
            // value that rounds to one is a bare `1` (bisected against
            // 8.2.11, 2026-10-22).
            if a.is_zero() || abs_cmp_text(a, "1E-40")? != std::cmp::Ordering::Greater {
                return parse("1.000000000000000000000000000000000");
            }
            if hp_adjusted(a)? >= 5 {
                return Some(Dec::Inf(1));
            }
            with_precision(|p| hp_cosh(a, p)).map(bare_if_one)
        }
    }
}

/// `tanh(x)`, saturating to +/-1 at an infinity.
pub fn tanh(a: &Dec) -> Option<Dec> {
    match a {
        Dec::Nan => Some(Dec::Nan),
        Dec::Inf(s) => Some(hp_from_i64(*s as i64, 0)),
        Dec::Fin { sign, .. } => {
            if a.is_zero() {
                return Some(zero_shifted(a, 0));
            }
            // tanh rounds to +/-1 from about 40; past 100 the exponentials
            // are not even attempted.
            if hp_adjusted(a)? >= 2 {
                return Some(hp_from_i64(*sign as i64, 0));
            }
            // tanh(x) = x - x^3/3: as for `sinh`, x itself, padded.
            if hp_adjusted(a)? <= -20 {
                return Some(pad_34(a.clone()));
            }
            with_precision(|p| hp_tanh(a, p)).map(|r| bare_if_one(pad_34(r)))
        }
    }
}

/// `acosh(x) = ln(x + sqrt(x^2 - 1))`. Domain `[1, inf)`; `None` outside it, so
/// the caller raises mongod's `50989`.
pub fn acosh(a: &Dec) -> Option<Dec> {
    match a {
        Dec::Nan => Some(Dec::Nan),
        Dec::Inf(1) => Some(Dec::Inf(1)),
        Dec::Inf(_) => None,
        Dec::Fin { sign, .. } => {
            if *sign < 0 {
                return None;
            }
            let one = hp_from_i64(1, 0);
            if cmp_abs(a, &one)? == std::cmp::Ordering::Less {
                return None;
            }
            with_precision(|p| {
                let sq = hp_sub(&hp_mul(a, a, p), &one, p);
                hp_ln(&hp_add(a, &hp_sqrt(&sq, p), p), p)
            })
        }
    }
}

/// `atanh(x) = ln((1 + x) / (1 - x)) / 2`. Domain `(-1, 1)`; `+/-1` is an
/// infinity and anything beyond is out of domain.
pub fn atanh(a: &Dec) -> Option<Dec> {
    match a {
        Dec::Nan => Some(Dec::Nan),
        Dec::Inf(_) => None,
        Dec::Fin { sign, .. } => {
            if a.is_zero() {
                return Some(Dec::Fin {
                    sign: *sign,
                    coeff: vec![0],
                    exp: -6176,
                });
            }
            let one = hp_from_i64(1, 0);
            match cmp_abs(a, &one)? {
                std::cmp::Ordering::Greater => return None,
                std::cmp::Ordering::Equal => return Some(Dec::Inf(*sign)),
                std::cmp::Ordering::Less => {}
            }
            // An argument whose EXPONENT is below -50 is answered as it came,
            // unpadded -- `1.5E-50` (15E-51) and `1.000E-50` as written, where
            // `1E-50` and `2E-50` are computed (measured 8.2.11, 2026-10-22).
            if matches!(a, Dec::Fin { exp, .. } if *exp < -50) {
                return Some(a.clone());
            }
            with_precision(|p| {
                let num = hp_add(&one, a, p);
                let den = hp_sub(&one, a, p);
                let l = hp_ln(&hp_div(&num, &den, p), p)?;
                Some(hp_div(&l, &hp_from_i64(2, 0), p))
            })
        }
    }
}

/// `a / b` at decimal128 precision, with the decimal spec's IDEAL EXPONENT.
///
/// The ideal exponent of a quotient is `e1 - e2`, and an EXACT result is
/// expressed as close to it as its digits allow -- which is why
/// `100 / 10` is `10` and not `1E+1`, `2.50 / 1.0` is `2.5`, and `1 / 8` is
/// `0.125` (it cannot reach the ideal `0`, so it stops at `-3`). An inexact
/// result is 34 significant digits, round-half-even. Every case measured
/// against 8.2.11, 2026-09-08.
///
/// `None` when the divisor is zero -- the caller raises mongod's error, whose
/// code differs per operator.
pub fn div(a: &Dec, b: &Dec) -> Option<Dec> {
    use Dec::*;
    match (a, b) {
        (Nan, _) | (_, Nan) => return Some(Nan),
        (Inf(_), Inf(_)) => return Some(Nan),
        (Inf(x), Fin { sign, .. }) => return Some(Inf(x * sign)),
        // A finite over an infinity is a ZERO at the minimum quantum, not a
        // bare `0`: mongod answers `0E-6176`.
        (Fin { sign, .. }, Inf(y)) => {
            return Some(Fin {
                sign: sign * y,
                coeff: vec![0],
                exp: MIN_EXP,
            });
        }
        _ => {}
    }
    let (
        Fin {
            sign: s1,
            coeff: c1,
            exp: e1,
        },
        Fin {
            sign: s2,
            coeff: c2,
            exp: e2,
        },
    ) = (a, b)
    else {
        return Some(Nan);
    };
    if strip_leading(c2).iter().all(|d| *d == 0) {
        return None; // division by zero -- the caller names it
    }
    let sign = s1 * s2;
    let ideal = e1.checked_sub(*e2)?;
    if strip_leading(c1).iter().all(|d| *d == 0) {
        return Some(Fin {
            sign,
            coeff: vec![0],
            exp: ideal,
        });
    }
    let q = hp_div(a, b, 80);
    // `hp_round_34` refuses a quotient that reads as a tie, because a SERIES
    // cannot say which side of it the true value lies. Long division can:
    // its digits are exact, truncated rather than approximated, so a quotient
    // reading `…5000…` is a true tie when the division is exact and lies past
    // the tie otherwise, and one reading `…4999…` lies below it. Refusing
    // made `-222.2918400000001378633333333333333 / 2` answer "can't $divide
    // by zero" (found 2026-10-20 through `$covarianceSamp`).
    let rounded = match hp_round_34(&q, 80) {
        Some(r) => r,
        None => round_exact_quotient(&q, c1, *e1, c2, *e2)?,
    };
    let Fin {
        coeff: qc, exp: qe, ..
    } = &rounded
    else {
        return None;
    };
    // EXACT means the rounded quotient multiplied back reproduces the dividend
    // exactly -- checked, not inferred from the guard digits.
    let back = mul_mag(qc, c2);
    let lhs_exp = qe + e2;
    let exact = {
        let target = lhs_exp.min(*e1);
        cmp_mag(
            &scale_to(&back, lhs_exp, target),
            &scale_to(c1, *e1, target),
        ) == std::cmp::Ordering::Equal
    };
    let (mut coeff, mut exp) = (strip_leading(qc).to_vec(), *qe);
    if exact {
        while exp < ideal && coeff.len() > 1 && *coeff.last().unwrap() == 0 {
            coeff.pop();
            exp += 1;
        }
        while exp > ideal && coeff.len() < MAX_DIGITS {
            coeff.push(0);
            exp -= 1;
        }
    }
    Some(Fin { sign, coeff, exp })
}

/// Round an exact, truncated long-division quotient to 34 digits. A tail
/// that reads as a tie is one only when the truncated quotient times the
/// divisor gives back the dividend; otherwise the true value lies past it
/// and rounds up.
fn round_exact_quotient(q: &Dec, c1: &[u8], e1: i32, c2: &[u8], e2: i32) -> Option<Dec> {
    let Dec::Fin { sign, coeff, exp } = q else {
        return Some(q.clone());
    };
    let mag = strip_leading(coeff);
    let back = mul_mag(mag, c2);
    let lhs_exp = exp + e2;
    let target = lhs_exp.min(e1);
    let exact = cmp_mag(&scale_to(&back, lhs_exp, target), &scale_to(c1, e1, target))
        == std::cmp::Ordering::Equal;
    let mut digits = mag.to_vec();
    if !exact && mag.get(MAX_DIGITS) == Some(&5) {
        digits.push(1); // just past the tie
    }
    let (kept, bump) = round_half_even(&digits, MAX_DIGITS);
    let extra = (digits.len() - mag.len()) as i32;
    Some(Dec::Fin {
        sign: *sign,
        coeff: kept,
        exp: exp + bump - extra,
    })
}

/// `a % b`, with mongod's sign and quantum rules.
///
/// The sign follows the DIVIDEND (`-10 % 3` is `-1`, `10 % -3` is `1`) and the
/// exponent is `min(e1, e2)`, so `7.5 % 2.5` is `0.0` rather than `0`. Computed
/// as an exact integer remainder over the aligned coefficients, which keeps
/// `1E+6144 % 7` exact where a float route has nothing left to divide.
///
/// `None` when the divisor is zero.
pub fn rem(a: &Dec, b: &Dec) -> Option<Dec> {
    use Dec::*;
    match (a, b) {
        (Nan, _) | (_, Nan) => return Some(Nan),
        // An infinite DIVIDEND has no remainder; an infinite divisor leaves the
        // dividend untouched (`5 % Infinity` is `5`).
        (Inf(_), _) => return Some(Nan),
        (other, Inf(_)) => return Some(other.clone()),
        _ => {}
    }
    let (
        Fin {
            sign: s1,
            coeff: c1,
            exp: e1,
        },
        Fin {
            coeff: c2, exp: e2, ..
        },
    ) = (a, b)
    else {
        return Some(Nan);
    };
    if strip_leading(c2).iter().all(|d| *d == 0) {
        return None;
    }
    let target = (*e1).min(*e2);
    let x = scale_to(c1, *e1, target);
    let y = scale_to(c2, *e2, target);
    let (_, r) = int_divmod_mag(&x, &y);
    Some(Fin {
        sign: *s1,
        coeff: if r.is_empty() { vec![0] } else { r },
        exp: target,
    })
}

// --- `$bucketAuto` granularity on Decimal128 ------------------------------
//
// Transcribed from mongod 8.2's `granularity_rounder_preferred_numbers.cpp`:
// the series -- stored integer-valued, `[10, 16, 25, 40, 63]` for R5, see
// `group::series_for` -- are converted with `Decimal128(double)` (15
// significant digits, so `16.0000000000000`), and an exact Decimal128
// multiplier is scaled by x10 / /10 until the number falls inside the scaled
// series. The multiplier's quantum shows in the result: `(10^k, exp 0)` after k
// multiplications, `(1, exp -k)` after k divisions (1600 is
// `1600.0000000000000`, 0.025 is `0.0250000000000000`; measured 8.2.11,
// 2026-09-30). The only products mongod returns use a multiplier that has moved
// in one direction, so those two forms are all there is.

/// `series * 10^k` in the quantum mongod's multiplier gives it.
fn granularity_product(series: &Dec, k: i32) -> Dec {
    match series {
        Dec::Fin { sign, coeff, exp } if k >= 1 => {
            let mut c = coeff.clone();
            c.extend(std::iter::repeat_n(0u8, k as usize));
            Dec::Fin {
                sign: *sign,
                coeff: c,
                exp: *exp,
            }
        }
        Dec::Fin { sign, coeff, exp } => Dec::Fin {
            sign: *sign,
            coeff: coeff.clone(),
            exp: exp + k,
        },
        other => other.clone(),
    }
}

/// The furthest the multiplier may travel before the answer is decided by the
/// format's own range.
const GRANULARITY_MAX_STEPS: i32 = 6_200;

/// A preferred-number series rounding of a POSITIVE finite decimal (`up` =
/// `roundUp`). `None` if the scaling would leave decimal128's range.
pub fn granularity_round_series(number: &Dec, series: &[f64], up: bool) -> Option<Dec> {
    use std::cmp::Ordering::{Greater, Less};
    let ser: Vec<Dec> = series
        .iter()
        .map(|f| from_bson(&Bson::Double(*f)))
        .collect::<Option<_>>()?;
    let (front, back) = (ser.first()?, ser.last()?);
    let cmp = |k: i32, s: &Dec| cmp_abs(number, &granularity_product(s, k));
    let mut k = 0i32;
    if up {
        while cmp(k, back)? != Less {
            k += 1;
            if k > GRANULARITY_MAX_STEPS {
                return None;
            }
        }
        while cmp(k, front)? == Less {
            let previous_min = granularity_product(front, k);
            k -= 1;
            if k < -GRANULARITY_MAX_STEPS {
                return None;
            }
            if cmp(k, back)? != Less {
                return Some(previous_min);
            }
        }
        // The first series element strictly greater than the number.
        ser.iter()
            .find(|s| cmp(k, s) == Some(Less))
            .map(|s| granularity_product(s, k))
    } else {
        while cmp(k, front)? != Greater {
            k -= 1;
            if k < -GRANULARITY_MAX_STEPS {
                return None;
            }
        }
        while cmp(k, back)? == Greater {
            let previous_max = granularity_product(back, k);
            k += 1;
            if k > GRANULARITY_MAX_STEPS {
                return None;
            }
            if cmp(k, front)? != Greater {
                return Some(previous_max);
            }
        }
        // The element before the first one not less than the number.
        let idx = ser.iter().position(|s| cmp(k, s) != Some(Greater))?;
        idx.checked_sub(1).map(|i| granularity_product(&ser[i], k))
    }
}

/// `POWERSOF2` rounding of a positive finite decimal: `$pow(2, n)` with `n`
/// from the double `log2`, exactly as mongod computes it -- which makes the
/// result the exact power of two, padded to 34 digits.
pub fn granularity_round_pow2(number: &Dec, up: bool) -> Option<Dec> {
    let f: f64 = to_string(number).parse().ok()?;
    let l = f.log2();
    let n = if up { l.floor() + 1.0 } else { l.ceil() - 1.0 };
    if !n.is_finite() || n.abs() > 20_000.0 {
        return None;
    }
    pow(&hp_from_i64(2, 0), &hp_from_i64(n as i64, 0))
        .ok()
        .flatten()
}

// --- `$pow` and `$atan2` on Decimal128 -----------------------------------
//
// Both follow the rule the rest of the decimal transcendentals settled on
// (#1436): answer CORRECTLY ROUNDED at 34 digits. mongod carries Intel RDFP's
// last-digit error, so exact agreement is capped, and being correct is the
// closest approximation to it. For `$pow` that was measured rather than
// assumed: over 183 finite (base, exponent) pairs against 8.2.11
// (2026-09-30), the correctly-rounded value matched mongod on 130, where
// `exp(e * ln b)` evaluated at 34 digits -- mongod's apparent algorithm --
// matched on only 56.
//
// The special values are NOT a matter of rounding and are mongod's own,
// measured over a 12x12 grid of {0, -0, 1, -1, 2.5, -2.5, 0.5, 3, -3, Inf,
// -Inf, NaN} per operator. The padding is mongod's too: a result carries all
// 34 digits (`2^10` is `1024.000000000000000000000000000000`).

/// `0E-6176` / `-0E-6176`: the zero mongod answers from both operators.
fn min_zero(sign: i8) -> Dec {
    Dec::Fin {
        sign,
        coeff: vec![0],
        exp: MIN_EXP,
    }
}

/// `1.000000000000000000000000000000000`.
fn one_34() -> Dec {
    pad_34(hp_from_i64(1, 0))
}

/// Pad a finite non-zero value's coefficient to 34 significant digits, the way
/// mongod renders every `$pow` / `$atan2` result. Never below the minimum
/// exponent, which is where decimal128 runs out of room for the zeros.
fn pad_34(d: Dec) -> Dec {
    let Dec::Fin { sign, coeff, exp } = &d else {
        return d;
    };
    let mut mag = strip_leading(coeff).to_vec();
    if mag.iter().all(|x| *x == 0) || mag.len() >= MAX_DIGITS {
        return d;
    }
    let room = (*exp - MIN_EXP).max(0) as usize;
    let k = (MAX_DIGITS - mag.len()).min(room);
    mag.extend(std::iter::repeat_n(0u8, k));
    Dec::Fin {
        sign: *sign,
        coeff: mag,
        exp: exp - k as i32,
    }
}

/// Round an EXACT value to 34 digits, half-even.
fn round_exact_34(d: &Dec) -> Dec {
    match d {
        Dec::Fin { sign, coeff, exp } => {
            let mag = strip_leading(coeff).to_vec();
            let (kept, bump) = round_half_even(&mag, MAX_DIGITS);
            Dec::Fin {
                sign: *sign,
                coeff: kept,
                exp: exp + bump,
            }
        }
        other => other.clone(),
    }
}

fn is_sign_negative(d: &Dec) -> bool {
    matches!(d, Dec::Fin { sign, .. } | Dec::Inf(sign) if *sign < 0)
}

/// Whether a finite decimal is a whole number (`2.0`, `2E+3`, `-0`).
pub(crate) fn is_integral(d: &Dec) -> bool {
    let Dec::Fin { coeff, exp, .. } = d else {
        return false;
    };
    if *exp >= 0 {
        return true;
    }
    let frac = (-*exp) as usize;
    coeff[coeff.len().saturating_sub(frac)..]
        .iter()
        .all(|x| *x == 0)
}

/// Whether an INTEGRAL decimal is odd -- its units digit, however wide.
fn is_odd_integral(d: &Dec) -> bool {
    let Dec::Fin { coeff, exp, .. } = d else {
        return false;
    };
    if *exp > 0 {
        return false;
    }
    let units = coeff.len() as i64 - 1 + *exp as i64;
    units >= 0 && coeff[units as usize] % 2 == 1
}

/// `$pow` with a zero base and a NEGATIVE exponent -- mongod's 28764. Note
/// "negative" is the SIGN BIT: `$pow: [0, -0]` is refused too (measured).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZeroToNegativePower;

/// The widest exact power computed digit by digit before falling back to
/// `exp(e * ln b)`. Past it the product is thousands of digits that are then
/// rounded away, and the series is as accurate.
const EXACT_POW_DIGITS: usize = 4_000;

/// `b^e` at decimal128 precision. `Ok(None)` when the rounding could not be
/// settled, which the caller reports rather than guess.
pub fn pow(b: &Dec, e: &Dec) -> Result<Option<Dec>, ZeroToNegativePower> {
    use std::cmp::Ordering;
    let one = hp_from_i64(1, 0);
    if b.is_zero() {
        return match e {
            Dec::Nan => Ok(Some(Dec::Nan)),
            _ if is_sign_negative(e) => Err(ZeroToNegativePower),
            _ if e.is_zero() => Ok(Some(one_34())),
            _ => Ok(Some(min_zero(1))),
        };
    }
    if e.is_zero() {
        return Ok(Some(one_34()));
    }
    if matches!(b, Dec::Fin { sign: 1, .. }) && cmp_abs(b, &one) == Some(Ordering::Equal) {
        return Ok(Some(one_34()));
    }
    if matches!(b, Dec::Nan) || matches!(e, Dec::Nan) {
        return Ok(Some(Dec::Nan));
    }
    let b_neg = is_sign_negative(b);
    if b_neg && cmp_abs(b, &one) == Some(Ordering::Equal) {
        return Ok(Some(match e {
            Dec::Inf(_) => one_34(),
            _ if !is_integral(e) => Dec::Nan,
            _ if is_odd_integral(e) => neg(&one_34()),
            _ => one_34(),
        }));
    }
    let e_neg = is_sign_negative(e);
    if let Dec::Inf(_) = e {
        let grows = cmp_abs(b, &one) == Some(Ordering::Greater);
        return Ok(Some(if grows != e_neg {
            Dec::Inf(1)
        } else {
            min_zero(1)
        }));
    }
    if let Dec::Inf(_) = b {
        return Ok(Some(if e_neg {
            min_zero(1)
        } else if b_neg && is_odd_integral(e) {
            Dec::Inf(-1)
        } else {
            Dec::Inf(1)
        }));
    }
    // Both finite and non-zero from here.
    let integral = is_integral(e);
    if b_neg && !integral {
        return Ok(Some(Dec::Nan));
    }
    let result = if integral {
        pow_integral(b, e)
    } else {
        pow_series(b, e, false)
    };
    Ok(result.map(|r| pad_34(clamp(&r))))
}

/// An integral exponent: the exact power when it is small enough to write out,
/// otherwise the series with the sign restored from the exponent's parity.
fn pow_integral(b: &Dec, e: &Dec) -> Option<Dec> {
    let Dec::Fin { coeff: bc, .. } = b else {
        return None;
    };
    let width = strip_leading(bc).len().max(1);
    let n = trunc_to_i64(e).filter(|n| n.unsigned_abs() as usize * width <= EXACT_POW_DIGITS);
    let Some(n) = n else {
        return pow_series(b, e, is_sign_negative(b) && is_odd_integral(e));
    };
    // Exact: the working precision is wider than any product it can form.
    let prec = EXACT_POW_DIGITS + 2 * width + 8;
    let mut result = hp_from_i64(1, 0);
    let mut base = b.clone();
    let mut k = n.unsigned_abs();
    while k > 0 {
        if k & 1 == 1 {
            result = hp_mul(&result, &base, prec);
        }
        k >>= 1;
        if k > 0 {
            base = hp_mul(&base, &base, prec);
        }
    }
    if n > 0 {
        return Some(round_exact_34(&result));
    }
    // A negative exponent is a reciprocal. When it terminates (`2.5^-1` is
    // `0.4`) the quotient is exact and checking it by multiplying back says
    // so; otherwise the verified-precision loop rounds it.
    let one = hp_from_i64(1, 0);
    let q = hp_div(&one, &result, 400);
    let back = hp_mul(&q, &result, 2 * prec);
    if hp_sub(&back, &one, 2 * prec).is_zero() {
        return Some(round_exact_34(&q));
    }
    with_precision(|p| Some(hp_div(&one, &result, p)))
}

/// `exp(e * ln|b|)`, negated when `negate`. Saturates to the format's limits
/// before evaluating, so a huge result costs nothing.
fn pow_series(b: &Dec, e: &Dec, negate: bool) -> Option<Dec> {
    let ab = if is_sign_negative(b) {
        neg(b)
    } else {
        b.clone()
    };
    // `ln(9.99E+6144)` is about 14149.9 and `ln(0.5E-6176)` about -14223.1, so
    // outside (-14240, 14160) the answer is decided without the series.
    let t = hp_mul(e, &hp_ln(&ab, 40)?, 40);
    let decided = if cmp_abs(&t, &hp_from_i64(14_160, 0)) == Some(std::cmp::Ordering::Greater)
        && !is_sign_negative(&t)
    {
        Some(Dec::Inf(1))
    } else if cmp_abs(&t, &hp_from_i64(14_240, 0)) == Some(std::cmp::Ordering::Greater) {
        Some(min_zero(1))
    } else {
        None
    };
    let r = match decided {
        Some(r) => r,
        None => with_precision(|p| {
            let t = hp_mul(e, &hp_ln(&ab, p + 10)?, p + 10);
            hp_exp(&t, p)
        })?,
    };
    Some(if negate { neg(&r) } else { r })
}

/// `pi` rounded to 34 digits.
const PI_34: &str = "3.141592653589793238462643383279503";
/// `pi / 2` rounded to 34 digits.
const HALF_PI_34: &str = "1.570796326794896619231321691639751";
/// mongod's `atan2(Inf, Inf)` -- 33 digits, one short of the correctly
/// rounded `pi / 4` it answers for `atan2(1, 1)`. Measured, not derived.
const INF_INF_ATAN2: &str = "0.785398163397448309615660845819876";
/// mongod's `atan2(Inf, -Inf)`, `3 pi / 4`.
const INF_NEG_INF_ATAN2: &str = "2.356194490192344928846982537459627";

fn signed_const(text: &str, negative: bool) -> Dec {
    let d = parse(text).expect("constant parses");
    if negative {
        neg(&d)
    } else {
        d
    }
}

/// `atan2(y, x)` at decimal128 precision. `None` when the rounding could not
/// be settled.
pub fn atan2(y: &Dec, x: &Dec) -> Option<Dec> {
    if matches!(y, Dec::Nan) || matches!(x, Dec::Nan) {
        return Some(Dec::Nan);
    }
    let y_neg = is_sign_negative(y);
    let x_neg = is_sign_negative(x);
    if let Dec::Inf(_) = y {
        return Some(match x {
            Dec::Inf(_) if x_neg => signed_const(INF_NEG_INF_ATAN2, y_neg),
            Dec::Inf(_) => signed_const(INF_INF_ATAN2, y_neg),
            _ => signed_const(HALF_PI_34, y_neg),
        });
    }
    if y.is_zero() {
        // The zero's sign picks the side of the branch cut; `-0` in `x` counts
        // as negative (`atan2(0, -0)` is pi).
        return Some(if x_neg {
            signed_const(PI_34, y_neg)
        } else {
            min_zero(if y_neg { -1 } else { 1 })
        });
    }
    if let Dec::Inf(_) = x {
        return Some(if x_neg {
            signed_const(PI_34, y_neg)
        } else {
            min_zero(if y_neg { -1 } else { 1 })
        });
    }
    if x.is_zero() {
        return Some(signed_const(HALF_PI_34, y_neg));
    }
    let r = with_precision(|p| {
        let w = p + 10;
        let a = hp_atan(&hp_div(y, x, w), w)?;
        Some(if !x_neg {
            a
        } else {
            let pi = hp_mul(&hp_half_pi(w), &hp_from_i64(2, 0), w);
            if y_neg {
                hp_sub(&a, &pi, w)
            } else {
                hp_add(&a, &pi, w)
            }
        })
    })?;
    Some(pad_34(r))
}

#[cfg(test)]
mod pow_atan2_tests {
    use super::*;

    fn d(s: &str) -> Dec {
        parse(s).unwrap()
    }

    fn show(r: Option<Dec>) -> String {
        to_string(&r.expect("settled"))
    }

    fn p(b: &str, e: &str) -> String {
        show(pow(&d(b), &d(e)).expect("not the zero-base error"))
    }

    /// mongod 8.2.11's special values, measured 2026-09-30.
    #[test]
    fn pow_special_values_match_mongod() {
        let z = "0E-6176";
        let one = "1.000000000000000000000000000000000";
        for (b, e, want) in [
            ("0", "0", one),
            ("0", "2.5", z),
            ("0", "Infinity", z),
            ("0", "NaN", "NaN"),
            ("NaN", "0", one),
            ("NaN", "1", "NaN"),
            ("1", "NaN", one),
            ("1", "-Infinity", one),
            ("-1", "Infinity", one),
            ("-1", "3", "-1.000000000000000000000000000000000"),
            ("-1", "0.5", "NaN"),
            ("-1", "NaN", "NaN"),
            ("2.5", "Infinity", "Infinity"),
            ("2.5", "-Infinity", z),
            ("-2.5", "Infinity", "Infinity"),
            ("0.5", "Infinity", z),
            ("0.5", "-Infinity", "Infinity"),
            ("Infinity", "-1", z),
            ("-Infinity", "3", "-Infinity"),
            ("-Infinity", "2.5", "Infinity"),
            ("-Infinity", "-3", z),
            ("-2.5", "0.5", "NaN"),
        ] {
            assert_eq!(p(b, e), want, "pow({b}, {e})");
        }
        for (b, e) in [("0", "-0"), ("-0", "-1"), ("0", "-Infinity")] {
            assert_eq!(pow(&d(b), &d(e)), Err(ZeroToNegativePower), "pow({b}, {e})");
        }
    }

    /// Integral exponents are exact, then padded to 34 digits the way mongod
    /// renders them -- including where mongod itself is a digit off
    /// (`2.5^-1` is `0.4000...0001` there).
    #[test]
    fn pow_integral_exponent_is_exact_and_padded() {
        for (b, e, want) in [
            ("2", "10", "1024.000000000000000000000000000000"),
            ("2.5", "3", "15.62500000000000000000000000000000"),
            ("2.5", "-3", "0.06400000000000000000000000000000000"),
            ("2.5", "-1", "0.4000000000000000000000000000000000"),
            ("-2.5", "3", "-15.62500000000000000000000000000000"),
            ("0.5", "-1", "2.000000000000000000000000000000000"),
            ("3", "-1", "0.3333333333333333333333333333333333"),
            ("10", "400", "1.000000000000000000000000000000000E+400"),
            ("10", "7000", "Infinity"),
            ("1E-400", "50", "0E-6176"),
        ] {
            assert_eq!(p(b, e), want, "pow({b}, {e})");
        }
    }

    /// Non-integral exponents: the correctly-rounded value, checked against a
    /// 90-digit reference. mongod agrees on two of these five and is one ULP
    /// off on the other three -- which is the trade-off #1436 chose.
    #[test]
    fn pow_fractional_exponent_is_correctly_rounded() {
        for (b, e, want) in [
            ("2", "0.5", "1.414213562373095048801688724209698"),
            ("3", "-2.5", "0.06415002990995841827879430894466194"),
            // mongod: ...064 (true value ...0645477...)
            ("1.1", "2.2", "1.233286300554662510989000587952065"),
            // mongod: ...246
            ("2.5", "2.5", "9.882117688026185412496542326352245"),
            // mongod: ...491
            ("0.5", "0.5", "0.7071067811865475244008443621048490"),
        ] {
            assert_eq!(p(b, e), want, "pow({b}, {e})");
        }
    }

    #[test]
    fn atan2_matches_mongod() {
        let z = "0E-6176";
        let pi = "3.141592653589793238462643383279503";
        let half = "1.570796326794896619231321691639751";
        for (y, x, want) in [
            ("0", "0", z),
            ("0", "-0", pi),
            ("-0", "-1", "-3.141592653589793238462643383279503"),
            ("-0", "1", "-0E-6176"),
            ("1", "0", half),
            ("-1", "-0", "-1.570796326794896619231321691639751"),
            ("1", "Infinity", z),
            ("-1", "Infinity", "-0E-6176"),
            ("1", "-Infinity", pi),
            (
                "Infinity",
                "Infinity",
                "0.785398163397448309615660845819876",
            ),
            (
                "-Infinity",
                "-Infinity",
                "-2.356194490192344928846982537459627",
            ),
            ("Infinity", "-3", half),
            ("NaN", "1", "NaN"),
            ("1", "1", "0.7853981633974483096156608458198757"),
            ("2.5", "1", "1.190289949682531732927733774829318"),
            ("1", "-2.5", "2.761086276477428352159055466469070"),
            ("-2.5", "-1", "-1.951302703907261505534909608450185"),
            // mongod answers ...560, one ULP high: the true value is
            // 2.97644397617516640018351509363555943...
            ("0.5", "-3", "2.976443976175166400183515093635559"),
        ] {
            assert_eq!(show(atan2(&d(y), &d(x))), want, "atan2({y}, {x})");
        }
    }
}

#[cfg(test)]
mod granularity_tests {
    use super::*;

    const R5: [f64; 5] = [10.0, 16.0, 25.0, 40.0, 63.0];

    fn up(v: &str) -> String {
        to_string(&granularity_round_series(&parse(v).unwrap(), &R5, true).unwrap())
    }
    fn down(v: &str) -> String {
        to_string(&granularity_round_series(&parse(v).unwrap(), &R5, false).unwrap())
    }

    /// mongod 8.2.11, 2026-09-30: the multiplier's quantum shows in the result.
    #[test]
    fn preferred_series_quanta_match_mongod() {
        assert_eq!(up("1.5"), "1.60000000000000");
        assert_eq!(down("1.5"), "1.00000000000000");
        assert_eq!(up("20"), "25.0000000000000");
        assert_eq!(down("20"), "16.0000000000000");
        assert_eq!(down("200"), "160.0000000000000");
        assert_eq!(down("2000"), "1600.0000000000000");
        assert_eq!(up("4000"), "6300.0000000000000");
        assert_eq!(down("3E+10"), "25000000000.0000000000000");
        assert_eq!(up("0.2"), "0.250000000000000");
        assert_eq!(up("0.02"), "0.0250000000000000");
        assert_eq!(down("2E-7"), "1.60000000000000E-7");
    }
}

#[cfg(test)]
mod trig_edge_tests {
    use super::*;

    fn run(f: fn(&Dec) -> Option<Dec>, v: &str) -> String {
        to_string(&f(&parse(v).unwrap()).unwrap())
    }

    /// mongod 8.2.11, 2026-10-22 (RM-245).
    #[test]
    fn zeros_carry_mongods_quanta() {
        assert_eq!(run(sin, "0E+5"), "0E+5");
        assert_eq!(run(atan, "-0.00"), "-0.00");
        assert_eq!(run(tanh, "0E+6111"), "0E+6111");
        assert_eq!(run(tan, "0E+5"), "0E-35");
        assert_eq!(run(asin, "-0.00"), "-0E-42");
        assert_eq!(run(sinh, "0E+6111"), "0E+6071");
        assert_eq!(run(sinh, "0E-6176"), "0E-6176");
        assert_eq!(run(acos, "1"), "0E-6176");
    }

    #[test]
    fn tiny_results_are_padded_or_passed_through() {
        assert_eq!(run(sin, "1E-50"), "1.000000000000000000000000000000000E-50");
        assert_eq!(
            run(sinh, "1E-80"),
            "1.000000000000000000000000000000000E-80"
        );
        assert_eq!(run(tanh, "1E-6176"), "1E-6176");
        assert_eq!(
            run(atanh, "1E-50"),
            "1.000000000000000000000000000000000E-50"
        );
        assert_eq!(run(atanh, "1.5E-50"), "1.5E-50");
        assert_eq!(run(cos, "1E-52"), "1");
        assert_eq!(
            run(cos, "999999E-53"),
            "1.000000000000000000000000000000000"
        );
        assert_eq!(run(cosh, "1E-40"), "1.000000000000000000000000000000000");
        assert_eq!(run(cosh, "1.5E-40"), "1");
        assert_eq!(run(tanh, "40"), "1");
    }

    #[test]
    fn overflow_and_saturation() {
        assert_eq!(run(sinh, "-1E+34"), "-Infinity");
        assert_eq!(run(cosh, "1E+100"), "Infinity");
        assert_eq!(run(tanh, "-1E+34"), "-1");
    }

    /// Correctly rounded, from mpmath at 6,400 digits (2026-10-22): the
    /// Payne-Hanek path above `1E+300` and the division path below it.
    #[test]
    fn huge_arguments_reduce_correctly() {
        assert_eq!(run(sin, "1E+6000"), "-0.7249266534376325863453460198136025");
        assert_eq!(run(cos, "1E+1100"), "0.5014792131868715285357509814209175");
        assert_eq!(run(sin, "1E+1100"), "-0.8651696936101473595356098207779896");
        assert_eq!(run(tan, "1E+6000"), "1.052408860229401513505574301283600");
    }
}
