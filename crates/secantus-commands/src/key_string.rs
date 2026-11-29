//! mongod's KeyString V1 encoding of index keys (`key_string.cpp`,
//! `BuilderBase::_appendBsonValue`), without the type bits: the bytes
//! `dbCheck`'s `extraIndexKeysCheck` hashes (RM-416). The decoder for the
//! same format is `resume_keystring.rs`.
//!
//! Each value is a canonical-type byte and a body; a descending field's
//! bytes are inverted; the key ends with the `kEnd` discriminator (4).
//! Numbers of every type share one encoding (the type bits, not kept here,
//! say which a number was), so `1`, `NumberLong(1)` and `1.0` give the same
//! bytes. Measured against mongod 8.2.11, 2026-11-14.

use bson::{Bson, Document};
use secantus_core::collation::Collation;

const MIN_KEY: u8 = 10;
const UNDEFINED: u8 = 15;
const NULLISH: u8 = 20;
const NUMERIC: u8 = 30;
const NUMERIC_NAN: u8 = 30;
const NEGATIVE_LARGE: u8 = 31;
const NEGATIVE_SMALL: u8 = 40;
const ZERO: u8 = 41;
const POSITIVE_SMALL: u8 = 42;
const POSITIVE_LARGE: u8 = 51;
const STRING_LIKE: u8 = 60;
const OBJECT: u8 = 70;
const ARRAY: u8 = 80;
const BIN_DATA: u8 = 90;
const OID: u8 = 100;
const BOOL_FALSE: u8 = 110;
const BOOL_TRUE: u8 = 111;
const DATE: u8 = 120;
const TIMESTAMP: u8 = 130;
const REGEX: u8 = 140;
const DB_REF: u8 = 150;
const CODE: u8 = 160;
const CODE_WITH_SCOPE: u8 = 170;
const MAX_KEY: u8 = 240;
/// The `kEnd` discriminator closing a key.
const END: u8 = 4;

/// `kMinLargeDouble`, 2**63.
const MIN_LARGE_DOUBLE: f64 = 9_223_372_036_854_775_808.0;
/// `kTinyDoubleExponentDownshiftFactor`, 2**-255.
const TINY_DOWNSHIFT_LIMIT: f64 = f64::from_bits((1023 - 255) << 52);
/// `kTinyDoubleExponentUpshiftFactor`, 2**256.
const TINY_UPSHIFT: f64 = f64::from_bits((1023 + 256) << 52);

/// A value this encoder does not write yet.
#[derive(Debug, PartialEq, Eq)]
pub struct Unsupported(pub &'static str);

struct Out<'a> {
    buf: &'a mut Vec<u8>,
    invert: bool,
    collation: Option<&'a Collation>,
}

impl Out<'_> {
    fn byte(&mut self, b: u8) {
        self.buf.push(if self.invert { !b } else { b });
    }

    fn bytes(&mut self, bs: &[u8]) {
        for b in bs {
            self.byte(*b);
        }
    }

    /// A string with each NUL written `00 FF`, then a NUL.
    fn string_with_nuls(&mut self, s: &[u8]) {
        for b in s {
            self.byte(*b);
            if *b == 0 {
                self.byte(0xff);
            }
        }
        self.byte(0);
    }
}

/// `bsonTypeToGenericKeyStringType`: the type byte ahead of a field name.
fn generic_type(v: &Bson) -> u8 {
    match v {
        Bson::MinKey => MIN_KEY,
        Bson::Undefined => UNDEFINED,
        Bson::Null => NULLISH,
        Bson::Double(_) | Bson::Int32(_) | Bson::Int64(_) | Bson::Decimal128(_) => NUMERIC,
        Bson::String(_) | Bson::Symbol(_) => STRING_LIKE,
        Bson::Document(_) => OBJECT,
        Bson::Array(_) => ARRAY,
        Bson::Binary(_) => BIN_DATA,
        Bson::ObjectId(_) => OID,
        Bson::Boolean(_) => BOOL_FALSE,
        Bson::DateTime(_) => DATE,
        Bson::Timestamp(_) => TIMESTAMP,
        Bson::RegularExpression(_) => REGEX,
        Bson::DbPointer(_) => DB_REF,
        Bson::JavaScriptCode(_) => CODE,
        Bson::JavaScriptCodeWithScope(_) => CODE_WITH_SCOPE,
        Bson::MaxKey => MAX_KEY,
    }
}

/// The KeyString of an index key: each value with its direction
/// (`true` descending), then `kEnd`.
pub fn encode_key(
    values: &[(&Bson, bool)],
    collation: Option<&Collation>,
) -> Result<Vec<u8>, Unsupported> {
    let mut buf = Vec::new();
    for (v, descending) in values {
        let mut out = Out {
            buf: &mut buf,
            invert: *descending,
            collation,
        };
        value(&mut out, v)?;
    }
    buf.push(END);
    Ok(buf)
}

fn object(out: &mut Out<'_>, d: &Document) -> Result<(), Unsupported> {
    for (name, v) in d {
        out.byte(generic_type(v));
        out.string_with_nuls(name.as_bytes());
        value(out, v)?;
    }
    out.byte(0);
    Ok(())
}

/// `_appendBsonValue`.
fn value(out: &mut Out<'_>, v: &Bson) -> Result<(), Unsupported> {
    if let Some(raw) = secantus_core::bsondoc::as_invalid_utf8(v) {
        // A string that is not UTF-8 is written as its bytes.
        out.byte(STRING_LIKE);
        out.string_with_nuls(raw);
        return Ok(());
    }
    if secantus_core::bsondoc::as_raw_text(v).is_some() {
        return Err(Unsupported(
            "a regex, DBPointer or JavaScript value that is not UTF-8",
        ));
    }
    match v {
        Bson::MinKey => out.byte(MIN_KEY),
        Bson::MaxKey => out.byte(MAX_KEY),
        Bson::Undefined => out.byte(UNDEFINED),
        Bson::Null => out.byte(NULLISH),
        Bson::Boolean(b) => out.byte(if *b { BOOL_TRUE } else { BOOL_FALSE }),
        Bson::DateTime(d) => {
            out.byte(DATE);
            out.bytes(&((d.timestamp_millis() as u64) ^ (1 << 63)).to_be_bytes());
        }
        Bson::Timestamp(t) => {
            out.byte(TIMESTAMP);
            out.bytes(&((u64::from(t.time) << 32) | u64::from(t.increment)).to_be_bytes());
        }
        Bson::ObjectId(o) => {
            out.byte(OID);
            out.bytes(&o.bytes());
        }
        Bson::String(s) | Bson::Symbol(s) => {
            out.byte(STRING_LIKE);
            match out.collation {
                // The collator's comparison key stands for the string.
                Some(c) => {
                    let key = secantus_core::collation::sort_key(s, c);
                    let key = key.strip_suffix(&[0]).unwrap_or(&key).to_vec();
                    out.string_with_nuls(&key);
                }
                None => out.string_with_nuls(s.as_bytes()),
            }
        }
        Bson::JavaScriptCode(s) => {
            out.byte(CODE);
            out.string_with_nuls(s.as_bytes());
        }
        Bson::JavaScriptCodeWithScope(c) => {
            out.byte(CODE_WITH_SCOPE);
            out.string_with_nuls(c.code.as_bytes());
            object(out, &c.scope)?;
        }
        Bson::Binary(b) => {
            out.byte(BIN_DATA);
            let len = b.bytes.len();
            if len < 0xff {
                out.byte(len as u8);
            } else {
                out.byte(0xff);
                out.bytes(&(len as u32).to_be_bytes());
            }
            out.byte(u8::from(b.subtype));
            out.bytes(&b.bytes);
        }
        Bson::RegularExpression(r) => {
            out.byte(REGEX);
            out.bytes(r.pattern.as_bytes());
            out.byte(0);
            out.bytes(r.options.as_bytes());
            out.byte(0);
        }
        Bson::DbPointer(p) => {
            // The driver keeps a DBPointer's parts private: read them back
            // from its BSON.
            let raw = crate::bsondoc::to_vec(&bson::doc! {"": p.clone()})
                .map_err(|_| Unsupported("DBPointer"))?;
            // doc: len(4) type(1) name "\0" strlen(4) ns\0 oid(12) \0
            let body = &raw[4 + 1 + 1..];
            let n = u32::from_le_bytes([body[0], body[1], body[2], body[3]]) as usize;
            let ns = &body[4..4 + n - 1];
            let oid = &body[4 + n..4 + n + 12];
            out.byte(DB_REF);
            out.bytes(&((ns.len()) as u32).to_be_bytes());
            out.bytes(ns);
            out.bytes(oid);
        }
        Bson::Document(d) => {
            out.byte(OBJECT);
            object(out, d)?;
        }
        Bson::Array(items) => {
            out.byte(ARRAY);
            for item in items {
                value(out, item)?;
            }
            out.byte(0);
        }
        Bson::Int32(n) => integer(out, i64::from(*n)),
        Bson::Int64(n) => integer(out, *n),
        Bson::Double(d) => double(out, *d, DCM_EQUAL),
        Bson::Decimal128(_) => decimal(out, v)?,
    }
    Ok(())
}

/// `_appendNumberDecimal`. A NaN, an infinity, a zero, and any finite
/// value a double holds exactly are written as that double
/// (`kDCMEqualToDouble`, so `NumberDecimal("1.5")` and `1.5` share bytes);
/// any other decimal is written as the double it truncates to, a decimal
/// continuation marker, and (unless 15 digits recover it) eight bytes of
/// continuation, or by the tiny and huge forms past the double range.
fn decimal(out: &mut Out<'_>, v: &Bson) -> Result<(), Unsupported> {
    if let Some(bin) = secantus_core::decimal_as_exact_double(v) {
        double(out, bin, DCM_EQUAL);
        return Ok(());
    }
    let Bson::Decimal128(d) = v else {
        return Err(Unsupported("Decimal128"));
    };
    let (negative, coeff, exp) = decimal_parts(d).ok_or(Unsupported("a non-finite Decimal128"))?;
    inexact_decimal(out, negative, coeff, Mag::new_u128(coeff, exp))
}

/// A finite Decimal128's sign, coefficient and exponent (BID encoding; a
/// non-canonical coefficient reads as zero).
fn decimal_parts(d: &bson::Decimal128) -> Option<(bool, u128, i32)> {
    let raw = u128::from_le_bytes(d.bytes());
    let hi = (raw >> 64) as u64;
    let negative = hi >> 63 == 1;
    let (biased, coeff) = match (hi >> 61) & 3 {
        3 => {
            if (hi >> 59) & 3 == 3 {
                return None; // NaN or an infinity
            }
            (((hi >> 47) & 0x3fff) as i32, 0)
        }
        _ => {
            let c = raw & ((1u128 << 113) - 1);
            (
                ((hi >> 49) & 0x3fff) as i32,
                if c >= 10u128.pow(34) { 0 } else { c },
            )
        }
    };
    Some((negative, coeff, biased - DECIMAL_EXPONENT_BIAS))
}

/// The inexact half of `_appendNumberDecimal`; `raw_coeff` is the
/// decimal's coefficient as stored (trailing zeros kept), `m` its magnitude.
fn inexact_decimal(
    out: &mut Out<'_>,
    negative: bool,
    raw_coeff: u128,
    m: Option<Mag>,
) -> Result<(), Unsupported> {
    let Some(m) = m else {
        // A zero with a non-canonical coefficient.
        out.byte(ZERO);
        return Ok(());
    };
    let (bin_abs, exact) = m.to_f64_toward_zero();
    let bin = if negative { -bin_abs } else { bin_abs };
    if exact {
        double(out, bin, DCM_EQUAL);
        return Ok(());
    }
    if bin_abs < f64::MIN_POSITIVE {
        return tiny_decimal(out, negative, &m, bin_abs);
    }
    if bin_abs >= f64::MAX {
        // `_appendHugeDecimalWithoutTypeBits`.
        out.byte(if negative {
            NEGATIVE_LARGE
        } else {
            POSITIVE_LARGE
        });
        let (hi, lo) = m.normalized_bits().ok_or(UNSUPPORTED_DECIMAL)?;
        signed_u64(out, hi | (1 << 63), negative);
        signed_u64(out, lo, negative);
        return Ok(());
    }
    let stored = if bin_abs >= MIN_LARGE_DOUBLE {
        large_double(out, bin, DCM_GREATER);
        Mag::of_f64(bin_abs).round_sig(34, true)
    } else if bin_abs < TINY_DOWNSHIFT_LIMIT {
        small_double(out, bin_abs, negative, DCM_GREATER);
        Mag::of_f64(bin_abs).round_sig(34, true)
    } else if bin_abs >= MAX_INT_FOR_DOUBLE {
        // The double may have lost the integer part's low digits: write
        // the decimal's own integer part.
        let (integer_part, has_fraction) = m.trunc_u64().ok_or(UNSUPPORTED_DECIMAL)?;
        preshifted_integer(out, (integer_part << 1) | u64::from(has_fraction), negative);
        if !has_fraction {
            return Ok(());
        }
        if integer_part < (1 << 55) {
            out.byte(if negative { !DCM_GREATER } else { DCM_GREATER });
        }
        Mag::new_u128(u128::from(integer_part), 0).ok_or(UNSUPPORTED_DECIMAL)?
    } else if raw_coeff < 1_000_000_000_000_000 {
        // At most 15 digits: the double recovers them.
        double(out, bin, DCM_EQUAL_15);
        return Ok(());
    } else {
        let from_bin = Mag::of_f64(bin_abs).round_sig(15, true);
        if from_bin == m {
            double(out, bin, DCM_EQUAL_15);
            return Ok(());
        }
        let dcm = if m < from_bin { DCM_LESS } else { DCM_GREATER };
        double(out, bin, dcm);
        Mag::of_f64(bin_abs).round_sig(34, true)
    };
    let continuation = m.continuation_over(&stored).ok_or(UNSUPPORTED_DECIMAL)?;
    signed_u64(out, continuation, negative);
    Ok(())
}

/// `_appendTinyDecimalWithoutTypeBits`: a decimal below the normal doubles.
fn tiny_decimal(
    out: &mut Out<'_>,
    negative: bool,
    m: &Mag,
    bin_abs: f64,
) -> Result<(), Unsupported> {
    out.byte(if negative {
        NEGATIVE_SMALL
    } else {
        POSITIVE_SMALL
    });
    if bin_abs == 0.0 {
        let (hi, lo) = m.normalized_bits().ok_or(UNSUPPORTED_DECIMAL)?;
        signed_u64(out, hi, negative);
        signed_u64(out, lo, negative);
        return Ok(());
    }
    // `kTinyDoubleExponentUpshiftFactorAsDecimal` and its downshift twin,
    // both rounded toward zero to 34 digits.
    let up = Mag::of_f64(TINY_UPSHIFT).round_sig(34, false);
    let down = Mag::of_f64(1.0 / TINY_UPSHIFT).round_sig(34, false);
    let (scaled, _) = m.mul(&up).round_sig(34, false).to_f64_toward_zero();
    let scaled = scaled.max(bin_abs * TINY_UPSHIFT);
    let encoded = ((scaled.to_bits() << 1) | 1) + (1 << 62);
    signed_u64(out, encoded, negative);
    let stored = Mag::of_f64(scaled)
        .round_sig(34, false)
        .mul(&down)
        .round_sig(34, false);
    let continuation = m.continuation_over(&stored).ok_or(UNSUPPORTED_DECIMAL)?;
    signed_u64(out, continuation, negative);
    Ok(())
}

/// Eight big-endian bytes, inverted for a negative number.
fn signed_u64(out: &mut Out<'_>, v: u64, negative: bool) {
    for b in v.to_be_bytes() {
        out.byte(if negative { !b } else { b });
    }
}

const UNSUPPORTED_DECIMAL: Unsupported = Unsupported("a Decimal128 out of the KeyString range");
const DECIMAL_EXPONENT_BIAS: i32 = 6176;
/// `kMaxIntForDouble`, 2**53.
const MAX_INT_FOR_DOUBLE: f64 = 9_007_199_254_740_992.0;
/// The decimal continuation markers (`DecimalContinuationMarker`).
const DCM_EQUAL: u8 = 0;
const DCM_LESS: u8 = 1;
const DCM_EQUAL_15: u8 = 2;
const DCM_GREATER: u8 = 3;

/// A positive decimal, exactly: `d` (digits, no leading or trailing zero)
/// times ten to `e`. Its order is the value's.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Mag {
    d: Vec<u8>,
    e: i32,
}

impl Mag {
    fn new(mut d: Vec<u8>, mut e: i32) -> Option<Mag> {
        let lead = d.iter().take_while(|x| **x == 0).count();
        d.drain(..lead);
        while d.last() == Some(&0) {
            d.pop();
            e += 1;
        }
        (!d.is_empty()).then_some(Mag { d, e })
    }

    fn new_u128(c: u128, e: i32) -> Option<Mag> {
        Mag::new(c.to_string().bytes().map(|b| b - b'0').collect(), e)
    }

    /// A positive finite double's exact value.
    fn of_f64(x: f64) -> Mag {
        let s = format!("{:.767e}", x.abs());
        let (mant, ex) = s.split_once('e').expect("exponent form");
        let digits = mant
            .bytes()
            .filter(u8::is_ascii_digit)
            .map(|b| b - b'0')
            .collect();
        Mag::new(digits, ex.parse::<i32>().expect("exponent") - 767).expect("non-zero double")
    }

    /// The value as a digit string's power of ten: it lies in
    /// [10^(adj-1), 10^adj).
    fn adj(&self) -> i32 {
        self.e + self.d.len() as i32
    }

    /// Rounded to `n` significant digits, toward zero or away from it.
    fn round_sig(&self, n: usize, away: bool) -> Mag {
        if self.d.len() <= n {
            return self.clone();
        }
        let mut kept = self.d[..n].to_vec();
        let e = self.e + (self.d.len() - n) as i32;
        if away {
            // The dropped digits are non-zero (no trailing zeros).
            let mut i = n;
            loop {
                if i == 0 {
                    kept.insert(0, 1);
                    break;
                }
                i -= 1;
                if kept[i] == 9 {
                    kept[i] = 0;
                } else {
                    kept[i] += 1;
                    break;
                }
            }
        }
        Mag::new(kept, e).expect("non-zero")
    }

    fn mul(&self, o: &Mag) -> Mag {
        let mut acc = vec![0u32; self.d.len() + o.d.len()];
        for (i, a) in self.d.iter().enumerate() {
            for (j, b) in o.d.iter().enumerate() {
                acc[i + j + 1] += u32::from(*a) * u32::from(*b);
            }
        }
        for k in (1..acc.len()).rev() {
            acc[k - 1] += acc[k] / 10;
            acc[k] %= 10;
        }
        Mag::new(acc.into_iter().map(|x| x as u8).collect(), self.e + o.e).expect("non-zero")
    }

    /// `Decimal128::toDouble` rounding toward zero: the double, and whether
    /// it is exact. Past the doubles it is the largest one.
    fn to_f64_toward_zero(&self) -> (f64, bool) {
        let s: String = self.d.iter().map(|x| char::from(b'0' + x)).collect();
        let near: f64 = format!("{s}e{}", self.e).parse().expect("decimal string");
        if near.is_infinite() {
            return (f64::MAX, false);
        }
        if near == 0.0 {
            return (0.0, false);
        }
        match Mag::of_f64(near).cmp(self) {
            std::cmp::Ordering::Equal => (near, true),
            std::cmp::Ordering::Less => (near, false),
            std::cmp::Ordering::Greater => (f64::from_bits(near.to_bits() - 1), false),
        }
    }

    /// The coefficient written at exponent `e`, when it fits.
    fn coeff_at(&self, e: i32) -> Option<u128> {
        if e > self.e {
            return None;
        }
        let mut c: u128 = 0;
        for x in &self.d {
            c = c.checked_mul(10)?.checked_add(u128::from(*x))?;
        }
        for _ in 0..(self.e - e) {
            c = c.checked_mul(10)?;
        }
        Some(c)
    }

    /// `normalize()`'s exponent: 34 digits, or the least exponent.
    fn normalized_exp(&self) -> i32 {
        (self.adj() - 34).max(-DECIMAL_EXPONENT_BIAS)
    }

    /// The normalized value's BID high and low words.
    fn normalized_bits(&self) -> Option<(u64, u64)> {
        let e = self.normalized_exp();
        let c = self.coeff_at(e)?;
        let hi = (((e + DECIMAL_EXPONENT_BIAS) as u64) << 49) | (c >> 64) as u64;
        Some((hi, c as u64))
    }

    /// `self - stored` at `stored`'s normalized exponent, as mongod's
    /// continuation: the difference's coefficient.
    fn continuation_over(&self, stored: &Mag) -> Option<u64> {
        let e = stored.normalized_exp();
        let diff = self.coeff_at(e)?.checked_sub(stored.coeff_at(e)?)?;
        u64::try_from(diff).ok()
    }

    /// The integer part, and whether a fraction follows it.
    fn trunc_u64(&self) -> Option<(u64, bool)> {
        if self.e >= 0 {
            return Some((u64::try_from(self.coeff_at(0)?).ok()?, false));
        }
        let int_len = self.adj().max(0) as usize;
        let ip = Mag::new(self.d[..int_len].to_vec(), 0).map_or(Some(0), |m| m.coeff_at(0))?;
        Some((u64::try_from(ip).ok()?, true))
    }
}

impl PartialOrd for Mag {
    fn partial_cmp(&self, o: &Mag) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}

impl Ord for Mag {
    fn cmp(&self, o: &Mag) -> std::cmp::Ordering {
        self.adj().cmp(&o.adj()).then_with(|| self.d.cmp(&o.d))
    }
}

/// `_appendInteger`.
fn integer(out: &mut Out<'_>, n: i64) {
    if n == 0 {
        out.byte(ZERO);
    } else if n == i64::MIN {
        large_double(out, -MIN_LARGE_DOUBLE, DCM_EQUAL);
    } else {
        preshifted_integer(out, n.unsigned_abs() << 1, n < 0);
    }
}

/// `_appendPreshiftedIntegerPortion`: the fewest big-endian bytes, their
/// count in the type byte.
fn preshifted_integer(out: &mut Out<'_>, encoded: u64, negative: bool) -> usize {
    let n = 8 - (encoded.leading_zeros() / 8) as usize;
    out.byte(if negative {
        NEGATIVE_SMALL - n as u8
    } else {
        POSITIVE_SMALL + n as u8
    });
    let be = encoded.to_be_bytes();
    for b in &be[8 - n..] {
        out.byte(if negative { !*b } else { *b });
    }
    n
}

/// `_appendDoubleWithoutTypeBits`, with a decimal continuation marker.
fn double(out: &mut Out<'_>, num: f64, dcm: u8) {
    if num.is_nan() {
        out.byte(NUMERIC_NAN);
        return;
    }
    if num == 0.0 {
        out.byte(ZERO);
        return;
    }
    let negative = num.is_sign_negative();
    let magnitude = num.abs();
    if magnitude < MIN_LARGE_DOUBLE {
        let integer_part = magnitude as u64;
        if integer_part as f64 == magnitude && dcm == DCM_EQUAL {
            preshifted_integer(out, integer_part << 1, negative);
            return;
        }
        if integer_part == 0 {
            small_double(out, magnitude, negative, dcm);
            return;
        }
        // An integer part and a fraction: the integer's bytes, low bit set,
        // then the fraction filling the rest of eight bytes, its low two
        // bits the continuation marker.
        let n = preshifted_integer(out, (integer_part << 1) | 1, negative);
        let frac_bytes = 8 - n;
        let scaled = (magnitude - integer_part as f64) * 256f64.powi(frac_bytes as i32);
        let fraction = scaled as u64 | u64::from(dcm);
        let be = fraction.to_be_bytes();
        for b in &be[8 - frac_bytes..] {
            out.byte(if negative { !*b } else { *b });
        }
        return;
    }
    large_double(out, num, dcm);
}

/// `_appendSmallDouble`: a magnitude below one.
fn small_double(out: &mut Out<'_>, magnitude: f64, negative: bool, dcm: u8) {
    let encoded = if magnitude >= TINY_DOWNSHIFT_LIMIT {
        (magnitude.to_bits() << 2) | u64::from(dcm)
    } else {
        (((magnitude * TINY_UPSHIFT).to_bits() << 1) | u64::from(dcm != DCM_EQUAL)) + (1 << 62)
    };
    out.byte(if negative {
        NEGATIVE_SMALL
    } else {
        POSITIVE_SMALL
    });
    for b in encoded.to_be_bytes() {
        out.byte(if negative { !b } else { b });
    }
}

/// `_appendLargeDouble`: 2**63 and above, infinity included.
fn large_double(out: &mut Out<'_>, num: f64, dcm: u8) {
    let negative = num.is_sign_negative();
    let magnitude = num.abs();
    let encoded = if magnitude.is_infinite() {
        u64::MAX
    } else {
        ((magnitude.to_bits() & !(1 << 62)) << 1) | u64::from(dcm != DCM_EQUAL)
    };
    out.byte(if negative {
        NEGATIVE_LARGE
    } else {
        POSITIVE_LARGE
    });
    for b in encoded.to_be_bytes() {
        out.byte(if negative { !b } else { b });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;
    use md5::{Digest, Md5};

    fn md5_of(keys: &[Bson]) -> String {
        let mut m = Md5::new();
        for k in keys {
            m.update(encode_key(&[(k, false)], None).unwrap());
        }
        m.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Digests mongod 8.2.11 wrote for one-key batches, 2026-11-14.
    #[test]
    fn matches_mongod_digests() {
        let cases: &[(Bson, &str)] = &[
            (Bson::Int32(1), "b5c54e4624123e81d712a68d99825698"),
            (Bson::Null, "984ea8b06596c0c007d9f86d797bd776"),
            (
                Bson::String("ab".into()),
                "e60c7d0f872e988cc09acd60a33ed2df",
            ),
            (Bson::Double(1.5), "ab1f8fd94c2a8138db664d4c1e43f7ac"),
            (Bson::Double(f64::NAN), "d58e078a948eed7070cb33950025c968"),
            (
                Bson::Double(f64::NEG_INFINITY),
                "0519d64453eedc73d0899c850008108a",
            ),
            (Bson::Int64(i64::MIN), "8df5bb3401f16e920e9d930a49d8ac8a"),
            (Bson::Double(-2.25), "210a2d1b1dfb7e6e7efbf553e0f393d2"),
            (Bson::Double(-0.0), "9f2d45ee695def07af5eb95de82561ce"),
            (Bson::Double(1e-300), "9c8d5ab80fe0276ad6dd5b9d14b7abba"),
            (Bson::Double(0.1), "71a00cf6e0ca37cc90f309313841cda0"),
            (Bson::Double(123456.789), "a5a73b84af4fdcbb8abc0b0eccde4ce8"),
            (
                Bson::Double(2f64.powi(60)),
                "e78a1c83d08db21e2091604a7f8bd63c",
            ),
            (Bson::Double(1e300), "4a4d9050b915e3ebdb0f0541b3d8d25e"),
            (
                Bson::Double(f64::INFINITY),
                "65550c111b004e96d0f3220aa4260045",
            ),
        ];
        for (v, want) in cases {
            assert_eq!(md5_of(std::slice::from_ref(v)), *want, "{v:?}");
        }
    }

    /// A decimal a double holds exactly shares the double's bytes (RM-838).
    #[test]
    fn decimal_equal_to_a_double() {
        let d = |s: &str| Bson::Decimal128(s.parse().unwrap());
        for (dv, n) in [
            (d("4"), Bson::Int32(4)),
            (d("1.50"), Bson::Double(1.5)),
            (d("-2.25"), Bson::Double(-2.25)),
            (d("-0"), Bson::Int32(0)),
            (d("NaN"), Bson::Double(f64::NAN)),
            (d("-Infinity"), Bson::Double(f64::NEG_INFINITY)),
            (d("1180591620717411303424"), Bson::Double(2f64.powi(70))),
        ] {
            assert_eq!(
                encode_key(&[(&dv, false)], None),
                encode_key(&[(&n, false)], None),
                "{dv:?}"
            );
        }
    }

    #[test]
    fn compound_and_descending() {
        let k = encode_key(
            &[(&Bson::Int32(1), false), (&Bson::String("a".into()), false)],
            None,
        )
        .unwrap();
        assert_eq!(k, vec![43, 2, 60, b'a', 0, 4]);
        let d = encode_key(&[(&Bson::Int32(1), true)], None).unwrap();
        assert_eq!(d, vec![!43, !2, 4]);
        let o = encode_key(&[(&Bson::Document(doc! {"a": 1}), false)], None).unwrap();
        assert_eq!(o, vec![70, 30, b'a', 0, 43, 2, 0, 4]);
    }
}
