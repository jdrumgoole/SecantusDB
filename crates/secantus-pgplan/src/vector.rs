//! The `vector` extension's type (pgvector 0.6.0, `vector.c`): its input and
//! output, its casts, operators, functions and aggregates, with pgvector's
//! order of checks, messages and SQLSTATEs.
//!
//! A value is carried and stored as BSON's own vector: a binary of subtype 9
//! holding packed little-endian `f32`s, which is what `mongod` keeps an
//! embedding in. So a `vector` column read through `secantusd-mdb` is a
//! MongoDB vector, and nothing is parsed to compute a distance.

use super::*;
use bson::spec::BinarySubtype;
use secantus_vector::distance::{self, kernels, ELEMENT};
use secantus_vector::hnsw::{
    DEFAULT_EF_CONSTRUCTION, DEFAULT_M, MAX_DIMENSIONS, MAX_EF_CONSTRUCTION, MAX_M,
    MIN_EF_CONSTRUCTION, MIN_M,
};
use std::cmp::Ordering;

/// `VECTOR_MAX_DIM`.
pub const MAX_DIM: usize = 16000;

/// The header of a BSON vector of `f32`s: the element type, and the bits of
/// the last byte that are padding (always none).
const HEADER: [u8; 2] = [0x27, 0];

/// The functions the extension makes that a query can call, but for `vector`
/// itself, whose name is also the type's.
pub(crate) const FUNCTIONS: &[&str] = &[
    "l2_distance",
    "inner_product",
    "cosine_distance",
    "l1_distance",
    "vector_dims",
    "vector_norm",
    "vector_add",
    "vector_sub",
    "vector_mul",
    "vector_lt",
    "vector_le",
    "vector_eq",
    "vector_ne",
    "vector_ge",
    "vector_gt",
    "vector_cmp",
    "vector_l2_squared_distance",
    "vector_negative_inner_product",
    "vector_spherical_distance",
    "vector_accum",
    "vector_avg",
    "vector_combine",
    "array_to_vector",
    "vector_to_float4",
    "vector_in",
    "vector_out",
    "vector_send",
];

/// The bytes before the elements of a datum, its varlena header aside:
/// `dim` and `unused`.
pub(crate) const HEADER_SIZE: usize = 4;

/// The size of a vector's datum, its varlena header aside.
pub fn varlena_data(v: &Bson) -> Option<usize> {
    data(v).map(|d| HEADER_SIZE + d.len())
}

/// `vector_out` of a value, empty for one that is no vector.
pub fn value_text(v: &Bson) -> String {
    data(v).map(text).unwrap_or_default()
}

fn from_elements(x: &[f32]) -> Bson {
    let mut bytes = Vec::with_capacity(HEADER.len() + x.len() * ELEMENT);
    bytes.extend_from_slice(&HEADER);
    for v in x {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    Bson::Binary(bson::Binary {
        subtype: BinarySubtype::Vector,
        bytes,
    })
}

/// The elements of a stored vector's binary, when it is one.
pub fn elements_of(subtype: u8, bytes: &[u8]) -> Option<&[u8]> {
    if subtype != u8::from(BinarySubtype::Vector) {
        return None;
    }
    bytes
        .strip_prefix(&HEADER)
        .filter(|d| !d.is_empty() && d.len() % ELEMENT == 0)
}

/// The elements of `v`, little-endian `f32`s, when it is a vector.
#[inline]
pub fn data(v: &Bson) -> Option<&[u8]> {
    match v {
        Bson::Binary(b) if b.subtype == BinarySubtype::Vector => {
            elements_of(b.subtype.into(), &b.bytes)
        }
        _ => None,
    }
}

pub fn is_vector(v: &Bson) -> bool {
    data(v).is_some()
}

/// Whether `ty` names the installed extension's type (not its array).
pub fn is_vector_type(ty: &str) -> bool {
    !ty.trim_end().ends_with("[]") && extension_type(ty) == Some(ExtensionType::Vector)
}

/// Whether `oid` is the installed type's or its array's.
pub(crate) fn is_vector_oid(oid: i64) -> bool {
    crate::user_type_name(oid)
        .or_else(|| crate::user_type_name(oid - crate::USER_TYPE_ARRAY_OID_OFFSET))
        .is_some_and(|key| is_vector_type(&key))
}

fn dims(data: &[u8]) -> usize {
    data.len() / ELEMENT
}

fn data_exception(m: String) -> Error {
    Error::DataException(m)
}

/// `CheckDims`.
fn check_dims(a: &[u8], b: &[u8]) -> Result<()> {
    if a.len() != b.len() {
        return Err(data_exception(format!(
            "different vector dimensions {} and {}",
            dims(a),
            dims(b)
        )));
    }
    Ok(())
}

/// `CheckExpectedDim`.
fn check_expected_dim(typmod: i32, dim: usize) -> Result<()> {
    if typmod != -1 && usize::try_from(typmod) != Ok(dim) {
        return Err(data_exception(format!(
            "expected {typmod} dimensions, not {dim}"
        )));
    }
    Ok(())
}

/// `CheckDim`.
fn check_dim(dim: i64) -> Result<()> {
    if dim < 1 {
        return Err(data_exception(
            "vector must have at least 1 dimension".into(),
        ));
    }
    if dim > MAX_DIM as i64 {
        return Err(too_many_dims());
    }
    Ok(())
}

fn too_many_dims() -> Error {
    Error::Sqlstate(
        "54000",
        format!("vector cannot have more than {MAX_DIM} dimensions"),
    )
}

/// `CheckElement`.
fn check_element(x: f32) -> Result<()> {
    if x.is_nan() {
        return Err(data_exception("NaN not allowed in vector".into()));
    }
    if x.is_infinite() {
        return Err(data_exception(
            "infinite value not allowed in vector".into(),
        ));
    }
    Ok(())
}

fn overflow() -> Error {
    Error::NumericOutOfRange("value out of range: overflow".into())
}

fn underflow() -> Error {
    Error::NumericOutOfRange("value out of range: underflow".into())
}

/// `vector_isspace`, which is also what C's `isspace` skips before a number.
fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// C's `strtof`: the value of the longest number `s` starts with and the
/// bytes it takes, 0 when it starts with none.
fn strtof(s: &[u8]) -> (f32, usize) {
    let mut i = s.iter().take_while(|c| is_space(**c)).count();
    let negative = s.get(i) == Some(&b'-');
    if matches!(s.get(i), Some(b'+' | b'-')) {
        i += 1;
    }
    let sign = if negative { -1.0f32 } else { 1.0 };
    let word = |at: usize, w: &str| {
        s.get(at..at + w.len())
            .is_some_and(|t| t.eq_ignore_ascii_case(w.as_bytes()))
    };
    if word(i, "infinity") {
        return (sign * f32::INFINITY, i + 8);
    }
    if word(i, "inf") {
        return (sign * f32::INFINITY, i + 3);
    }
    if word(i, "nan") {
        // `nan(chars)` is one word when it closes.
        let rest = &s[i + 3..];
        let inner = rest.strip_prefix(b"(").map_or(0, |r| {
            let n = r
                .iter()
                .take_while(|c| c.is_ascii_alphanumeric() || **c == b'_')
                .count();
            if r.get(n) == Some(&b')') {
                n + 2
            } else {
                0
            }
        });
        return (f32::NAN, i + 3 + inner);
    }
    let digits = |at: usize, hex: bool| {
        s.get(at..).map_or(0, |t| {
            t.iter()
                .take_while(|c| {
                    if hex {
                        c.is_ascii_hexdigit()
                    } else {
                        c.is_ascii_digit()
                    }
                })
                .count()
        })
    };
    // The exponent at `at` (`e5`, `p-3`), when a digit follows it.
    let exponent = |at: usize, mark: u8| {
        if !s.get(at).is_some_and(|c| c.to_ascii_lowercase() == mark) {
            return 0;
        }
        let signed = usize::from(matches!(s.get(at + 1), Some(b'+' | b'-')));
        match digits(at + 1 + signed, false) {
            0 => 0,
            n => 1 + signed + n,
        }
    };
    if word(i, "0x") {
        let whole = digits(i + 2, true);
        let mut end = i + 2 + whole;
        let mut fraction = 0;
        if s.get(end) == Some(&b'.') {
            fraction = digits(end + 1, true);
            if whole + fraction > 0 {
                end += 1 + fraction;
            }
        }
        if whole + fraction > 0 {
            let exp = exponent(end, b'p');
            let written = |a: usize, b: usize| std::str::from_utf8(&s[a..b]).unwrap_or_default();
            let mantissa = &s[i + 2..end];
            let scale: i64 = match exp {
                0 => 0,
                n => written(end + 1, end + n)
                    .trim_start_matches('+')
                    .parse()
                    .unwrap_or(if s[end + 1] == b'-' {
                        i64::from(i32::MIN)
                    } else {
                        i64::from(i32::MAX)
                    }),
            };
            return (sign * hex_float(mantissa, scale), end + exp);
        }
    }
    let start = i;
    let whole = digits(i, false);
    let mut end = i + whole;
    let mut fraction = 0;
    if s.get(end) == Some(&b'.') {
        fraction = digits(end + 1, false);
        if whole + fraction > 0 {
            end += 1 + fraction;
        }
    }
    if whole + fraction == 0 {
        return (0.0, 0);
    }
    end += exponent(end, b'e');
    let text = std::str::from_utf8(&s[start..end]).unwrap_or_default();
    (sign * text.parse::<f32>().unwrap_or(0.0), end)
}

/// A hexadecimal mantissa (`1a.8`) times `2^exp`, rounded once to the
/// nearest `f32`, ties to even.
fn hex_float(mantissa: &[u8], exp: i64) -> f32 {
    // The leading 64 bits of the digits, the bits past them as one sticky
    // bit, and the power of two they are scaled by.
    let (mut bits, mut scale, mut sticky, mut point) = (0u64, exp, false, false);
    for c in mantissa {
        let Some(d) = (*c as char).to_digit(16) else {
            point = true;
            continue;
        };
        if bits >> 60 == 0 {
            bits = bits << 4 | u64::from(d);
            scale = scale.saturating_sub(if point { 4 } else { 0 });
        } else {
            sticky |= d != 0;
            scale = scale.saturating_add(if point { 0 } else { 4 });
        }
    }
    if bits == 0 {
        return 0.0;
    }
    // The value is in [2^top, 2^(top+1)).
    let top = scale.saturating_add(63 - i64::from(bits.leading_zeros()));
    if top > 127 {
        return f32::INFINITY;
    }
    // Keep 24 bits, or fewer for a subnormal, whose last bit is 2^-149.
    let last = (top - 23).max(-149);
    let drop = last - scale;
    let kept = if drop <= 0 {
        // Exact: at most 24 bits, each a multiple of `last`.
        (bits as f64) * 2f64.powi((scale - last) as i32)
    } else if drop > 64 {
        0.0
    } else {
        let wide = u128::from(bits);
        let (kept, rest) = (wide >> drop, wide & ((1u128 << drop) - 1));
        let half = 1u128 << (drop - 1);
        let up = rest > half || rest == half && (sticky || kept & 1 == 1);
        (kept + u128::from(up)) as f64
    };
    (kept * 2f64.powi(last as i32)) as f32
}

/// `vector_in`. pgvector reads its copy of the literal with `strtok`, which
/// skips empty fields and ends the text at each comma it passes; what it
/// accepts follows from that (`'[,1]'` is `[1]`), so this does the same.
pub fn parse(lit: &str, typmod: i32) -> Result<Bson> {
    let syntax = || Error::InvalidText(format!("invalid input syntax for type vector: \"{lit}\""));
    let malformed = |detail: &str| {
        let detail = if detail.is_empty() {
            String::new()
        } else {
            format!("\nDetail: {detail}")
        };
        Error::InvalidText(format!("malformed vector literal: \"{lit}\"{detail}"))
    };
    // A C string: it ends at the first NUL, which `strtok` writes.
    let mut s: Vec<u8> = lit.bytes().chain([0]).collect();
    let skip = |s: &[u8], mut at: usize| {
        while is_space(s[at]) {
            at += 1;
        }
        at
    };
    let open = skip(&s, 0);
    if s[open] != b'[' {
        return Err(malformed("Vector contents must start with \"[\"."));
    }
    // `strtok(s, ",")` from `at`: the token's start, and where to go on.
    let token = |s: &mut [u8], at: &mut usize| -> Option<usize> {
        while s[*at] == b',' {
            *at += 1;
        }
        if s[*at] == 0 {
            return None;
        }
        let start = *at;
        while s[*at] != b',' && s[*at] != 0 {
            *at += 1;
        }
        if s[*at] == b',' {
            s[*at] = 0;
            *at += 1;
        }
        Some(start)
    };
    let mut next = open + 1;
    let mut pt = token(&mut s, &mut next);
    let mut end = pt;
    let mut x: Vec<f32> = Vec::new();
    while let (Some(at), Some(e)) = (pt, end) {
        if s[e] == b']' {
            break;
        }
        if x.len() == MAX_DIM {
            return Err(too_many_dims());
        }
        let at = skip(&s, at);
        if s[at] == 0 {
            return Err(syntax());
        }
        let stop = at + s[at..].iter().position(|c| *c == 0).unwrap_or(0);
        let (v, used) = strtof(&s[at..stop]);
        check_element(v)?;
        x.push(v);
        if used == 0 {
            return Err(syntax());
        }
        let e = skip(&s, at + used);
        end = Some(e);
        if s[e] != 0 && s[e] != b']' {
            return Err(syntax());
        }
        pt = token(&mut s, &mut next);
    }
    let Some(close) = end.filter(|e| s[*e] == b']') else {
        return Err(malformed("Unexpected end of input."));
    };
    if s[skip(&s, close + 1)] != 0 {
        return Err(malformed("Junk after closing right brace."));
    }
    // `strtok` skips an empty field, so look for one.
    if lit.contains(",,") {
        return Err(malformed(""));
    }
    if x.is_empty() {
        return Err(data_exception(
            "vector must have at least 1 dimension".into(),
        ));
    }
    check_expected_dim(typmod, x.len())?;
    Ok(from_elements(&x))
}

/// `vector_out`.
pub fn text(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len() * 3);
    out.push('[');
    for (i, x) in distance::elements(data).enumerate() {
        if i > 0 {
            out.push(',');
        }
        geo::push_float4_shortest(&mut out, x);
    }
    out.push(']');
    out
}

/// A vector's datum without its varlena header, on a little-endian machine.
pub(crate) fn varlena(v: &Bson) -> Vec<u8> {
    let data = data(v).unwrap_or_default();
    let mut out = (dims(data) as u16).to_le_bytes().to_vec();
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(data);
    out
}

/// `vector_send`: the dimensions and an unused zero as `int2`, then each
/// element as a `float4`, big-endian.
pub fn send(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + data.len());
    out.extend_from_slice(&(dims(data) as u16).to_be_bytes());
    out.extend_from_slice(&[0, 0]);
    for x in distance::elements(data) {
        out.extend_from_slice(&x.to_be_bytes());
    }
    out
}

/// `vector_recv`, without the modifier: the column the value goes to checks
/// it. A message with bytes left over is the caller's 22P03, as for any type.
pub fn recv(bytes: &[u8]) -> Result<Bson> {
    let short = || Error::Sqlstate("08P01", "insufficient data left in message".into());
    let int2 = |at: usize| -> Result<i16> {
        let b = bytes.get(at..at + 2).ok_or_else(short)?;
        Ok(i16::from_be_bytes([b[0], b[1]]))
    };
    let (dim, unused) = (int2(0)?, int2(2)?);
    check_dim(i64::from(dim))?;
    if unused != 0 {
        return Err(data_exception(format!(
            "expected unused to be 0, not {unused}"
        )));
    }
    let mut x = Vec::with_capacity(dim as usize);
    let mut rest = &bytes[4..];
    for _ in 0..dim {
        let (b, after) = rest.split_at_checked(ELEMENT).ok_or_else(short)?;
        let v = f32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        check_element(v)?;
        x.push(v);
        rest = after;
    }
    if !rest.is_empty() {
        return Err(Error::Sqlstate(
            "22P03",
            "incorrect binary data format".into(),
        ));
    }
    Ok(from_elements(&x))
}

/// The dimensions `vector(n)` declares, or why it cannot
/// (`vector_typmod_in`): `None` when `tn` is not this type or declares none.
pub(crate) fn typmod_of(tn: &pg_query::protobuf::TypeName) -> Option<Result<i32>> {
    use pg_query::protobuf::a_const::Val;
    if tn.typmods.is_empty() || extension_type(&type_name(&tn.names)) != Some(ExtensionType::Vector)
    {
        return None;
    }
    let bad = |m: String| Some(Err(Error::Sqlstate("22023", m)));
    let mut mods = Vec::new();
    for m in &tn.typmods {
        // `typenameTypeMod` hands each modifier over as text, a constant's or
        // a one-word column reference's, and `ArrayGetIntegerTypmods` reads
        // it as an integer.
        let text = match m.node.as_ref() {
            Some(N::AConst(c)) => match c.val.as_ref() {
                Some(Val::Ival(v)) => v.ival.to_string(),
                Some(Val::Fval(v)) => v.fval.clone(),
                Some(Val::Sval(v)) => v.sval.clone(),
                _ => return bad("type modifiers must be simple constants or identifiers".into()),
            },
            Some(N::ColumnRef(c)) if c.fields.len() == 1 => match c.fields[0].node.as_ref() {
                Some(N::String(s)) => s.sval.clone(),
                _ => return bad("type modifiers must be simple constants or identifiers".into()),
            },
            _ => {
                return Some(Err(Error::Parse(
                    "type modifiers must be simple constants or identifiers".into(),
                )))
            }
        };
        match cast_value(Bson::String(text), "int4") {
            Ok(Bson::Int32(v)) => mods.push(v),
            Ok(_) => return bad("invalid type modifier".into()),
            Err(e) => return Some(Err(e)),
        }
    }
    match mods.as_slice() {
        [n] if *n < 1 => bad("dimensions for type vector must be at least 1".into()),
        [n] if *n > MAX_DIM as i32 => bad(format!(
            "dimensions for type vector cannot exceed {MAX_DIM}"
        )),
        [n] => Some(Ok(*n)),
        _ => bad("invalid type modifier".into()),
    }
}

/// The `vector(vector, integer, boolean)` cast: a value held to its column's
/// dimensions.
pub fn check_typmod(v: &Bson, typmod: i32) -> Result<()> {
    match data(v) {
        Some(d) => check_expected_dim(typmod, dims(d)),
        None => Ok(()),
    }
}

/// `array_to_vector`, over an array of integers, floats or numerics.
fn from_array(v: &Bson, element: &str, typmod: i32) -> Result<Bson> {
    let plain = arrays::strip(v);
    let Bson::Array(items) = &plain else {
        return Err(Error::Parse("array_to_vector over no array".into()));
    };
    if items
        .iter()
        .any(|i| matches!(i, Bson::Array(_)) || arrays::is_bounded(i))
    {
        return Err(data_exception("array must be 1-D".into()));
    }
    if items.contains(&Bson::Null) {
        return Err(Error::NullValueNotAllowed(
            "array must not contain nulls".into(),
        ));
    }
    check_dim(items.len() as i64)?;
    check_expected_dim(typmod, items.len())?;
    let x = items
        .iter()
        .map(|i| match i {
            Bson::Int32(n) => Ok(*n as f32),
            Bson::Int64(n) => Ok(*n as f32),
            Bson::Double(d) => Ok(*d as f32),
            // `numeric_float4`, which refuses what a `real` cannot hold. A
            // `real` beside an array may still be its text.
            n if matches!(element, "numeric" | "float4") || is_numeric(n) => {
                match cast_value(n.clone(), "float4")? {
                    Bson::Double(d) => Ok(d as f32),
                    _ => Err(data_exception("unsupported array type".into())),
                }
            }
            _ => Err(data_exception("unsupported array type".into())),
        })
        .collect::<Result<Vec<f32>>>()?;
    for v in &x {
        check_element(*v)?;
    }
    Ok(from_elements(&x))
}

/// `vector_to_float4`: a `real[]`, whose elements are carried as `f64`s.
pub(crate) fn to_array(data: &[u8]) -> Bson {
    Bson::Array(
        distance::elements(data)
            .map(|x| Bson::Double(f64::from(x)))
            .collect(),
    )
}

/// The element type of an array `array_to_vector` takes.
fn castable_array(ty: &str) -> Option<&str> {
    let element = ty.trim().strip_suffix("[]")?.trim_end();
    matches!(
        element,
        "int4"
            | "integer"
            | "int"
            | "float4"
            | "real"
            | "float8"
            | "double precision"
            | "numeric"
            | "decimal"
    )
    .then_some(element)
}

/// Whether an array of type `ty` is assigned to a `vector` column
/// (`pg_cast`'s four assignment casts).
pub fn assignable_array(ty: &str) -> bool {
    castable_array(ty).is_some()
}

/// An array assigned to a `vector` column, before its dimensions are held to
/// the column's.
pub fn assign_array(v: &Bson, ty: &str) -> Result<Bson> {
    match (v, castable_array(ty)) {
        (Bson::Null, _) => Ok(Bson::Null),
        (v, Some(element)) => from_array(v, element, -1),
        (v, None) => Ok(v.clone()),
    }
}

/// An array cast to `vector` where only the value says its type.
pub(crate) fn from_value(v: &Bson) -> Result<Bson> {
    let ty = inferred_type(v);
    match castable_array(ty) {
        Some(element) => from_array(v, element, -1),
        None => Err(Error::CannotCoerce(format!(
            "cannot cast type {} to vector",
            display_type(ty)
        ))),
    }
}

/// The 42846 of an explicit cast to or from `vector` that `pg_cast` has no
/// row for.
pub(crate) fn cast_refused(source: &str, target: &str) -> Option<Error> {
    if matches!(source, "" | "unknown") || is_string_type(source) || is_string_type(target) {
        return None;
    }
    let (from, to) = (is_vector_type(source), is_vector_type(target));
    let known = from && to
        || to && castable_array(source).is_some()
        || from && matches!(target, "float4[]" | "real[]" | "cstring");
    // A domain, or any other type with casts of its own, is its own check's.
    let builtin = |t: &str| pgtypes::is_builtin_type(t.trim_end_matches("[]"));
    let other = if from { target } else { source };
    ((from || to) && !known && builtin(other)).then(|| {
        Error::CannotCoerce(format!(
            "cannot cast type {} to {}",
            display_type(source),
            display_type(target)
        ))
    })
}

/// An explicit cast to or from `vector`, `None` when `source` and `target`
/// are neither. `typmod` is the target's, -1 for none; `untyped` is a bare
/// literal, which the type's input reads.
pub(crate) fn cast(
    v: &Bson,
    source: &str,
    target: &str,
    typmod: i32,
    untyped: bool,
) -> Option<Result<Bson>> {
    if is_vector_type(target) {
        if untyped || matches!(source, "" | "unknown") || is_string_type(source) {
            return Some(match v {
                Bson::Null => Ok(Bson::Null),
                v if is_vector(v) => check_typmod(v, typmod).map(|()| v.clone()),
                v => parse(&crate::value_text(v), typmod),
            });
        }
        if is_vector_type(source) {
            return Some(check_typmod(v, typmod).map(|()| v.clone()));
        }
        return match (castable_array(source), v) {
            (Some(_), Bson::Null) => Some(Ok(Bson::Null)),
            (Some(element), v) => Some(from_array(v, element, typmod)),
            (None, _) => cast_refused(source, target).map(Err),
        };
    }
    if untyped || !is_vector_type(source) {
        return None;
    }
    if matches!(target, "float4[]" | "real[]") {
        return Some(Ok(data(v).map_or(Bson::Null, to_array)));
    }
    cast_refused(source, target).map(Err)
}

/// `vector_cmp_internal` over vectors of the same dimensions.
fn compare_elements(a: &[u8], b: &[u8]) -> Ordering {
    distance::elements(a)
        .zip(distance::elements(b))
        .map(|(x, y)| x.partial_cmp(&y).unwrap_or(Ordering::Equal))
        .find(|o| *o != Ordering::Equal)
        .unwrap_or(Ordering::Equal)
}

thread_local! {
    /// The error `vector_cmp` raised in the sort running on this thread.
    static SORT_ERROR: std::cell::RefCell<Option<Error>> = const { std::cell::RefCell::new(None) };
}

/// Did a comparison raise since the last [`take_sort_error`]?
pub fn sort_error() -> bool {
    SORT_ERROR.with(|e| e.borrow().is_some())
}

/// What a sort's comparisons raised.
pub fn take_sort_error() -> Option<Error> {
    SORT_ERROR.with(|e| e.borrow_mut().take())
}

/// `vector_cmp`, in a sort: `None` unless both are vectors. Vectors of two
/// dimensions raise there, which the sort's caller reads from
/// [`take_sort_error`].
pub fn order(a: &Bson, b: &Bson) -> Option<Ordering> {
    let (a, b) = (data(a)?, data(b)?);
    if let Err(raised) = check_dims(a, b) {
        SORT_ERROR.with(|e| {
            e.borrow_mut().get_or_insert(raised);
        });
        return Some(a.len().cmp(&b.len()));
    }
    Some(compare_elements(a, b))
}

/// The btree order of two rows' grouping keys, NULLs last. Vectors have no
/// hash operator class, so PostgreSQL groups them by sorting; two of
/// different dimensions leave the sort's error ([`take_sort_error`]).
pub fn compare_keys(a: &[Option<Bson>], b: &[Option<Bson>]) -> Ordering {
    a.iter()
        .zip(b)
        .map(|pair| match pair {
            (Some(x), Some(y)) => compare_values(x, y).unwrap_or(Ordering::Equal),
            (x, y) => x.is_none().cmp(&y.is_none()),
        })
        .find(|o| *o != Ordering::Equal)
        .unwrap_or(Ordering::Equal)
}

/// The value two vectors share exactly when `vector_cmp` calls them equal:
/// the vector, a negative zero as zero.
pub fn identity(data: &[u8]) -> Bson {
    let x: Vec<f32> = distance::elements(data).map(|x| x + 0.0).collect();
    from_elements(&x)
}

/// A stored vector's key in its column's statistics: its [`sort_key`].
pub fn statistics_key(v: &Bson) -> Option<Vec<u8>> {
    match sort_key(data(v)?) {
        Bson::Binary(b) => Some(b.bytes),
        _ => None,
    }
}

/// The text of the vector whose [`sort_key`] is `key`.
pub fn text_of_sort_key(key: &[u8]) -> String {
    let (words, _) = key.as_chunks::<4>();
    let x: Vec<f32> = words
        .iter()
        .map(|w| {
            let bits = u32::from_be_bytes(*w);
            f32::from_bits(if bits >> 31 == 1 {
                bits & !(1 << 31)
            } else {
                !bits
            })
        })
        .collect();
    value_text(&from_elements(&x))
}

/// `__vector_sortkey`: bytes that compare as `vector_cmp` compares, for a
/// btree's keys.
pub(crate) fn sort_key(data: &[u8]) -> Bson {
    let bytes = distance::elements(data)
        .flat_map(|x| {
            let bits = (x + 0.0).to_bits();
            let ordered = if bits >> 31 == 0 {
                bits | 1 << 31
            } else {
                !bits
            };
            ordered.to_be_bytes()
        })
        .collect();
    Bson::Binary(bson::Binary {
        subtype: bson::spec::BinarySubtype::Generic,
        bytes,
    })
}

/// `vector_add`, `vector_sub`, `vector_mul`.
fn arithmetic(op: char, a: &[u8], b: &[u8]) -> Result<Bson> {
    check_dims(a, b)?;
    let mut out = Vec::with_capacity(dims(a));
    for (x, y) in distance::elements(a).zip(distance::elements(b)) {
        let r = match op {
            '+' => x + y,
            '-' => x - y,
            _ => x * y,
        };
        if r.is_infinite() {
            return Err(overflow());
        }
        if op == '*' && r == 0.0 && !(x == 0.0 || y == 0.0) {
            return Err(underflow());
        }
        out.push(r);
    }
    Ok(from_elements(&out))
}

/// The distance an operator orders by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Distance {
    /// `<->`.
    L2,
    /// `<#>`.
    NegativeInnerProduct,
    /// `<=>`.
    Cosine,
}

impl Distance {
    pub fn of_operator(op: &str) -> Option<Distance> {
        Some(match op {
            "<->" => Distance::L2,
            "<#>" => Distance::NegativeInnerProduct,
            "<=>" => Distance::Cosine,
            _ => return None,
        })
    }

    /// The distance between two vectors' elements.
    #[inline]
    pub fn between(self, a: &[u8], b: &[u8]) -> Result<f64> {
        check_dims(a, b)?;
        let k = kernels();
        Ok(match self {
            Distance::L2 => f64::from(k.l2_squared(a, b)).sqrt(),
            Distance::NegativeInnerProduct => -f64::from(k.inner_product(a, b)),
            Distance::Cosine => k.cosine(a, b),
        })
    }
}

/// An ORDER BY by the distance of a row's vector to a constant one, which
/// an index of the vectors can answer.
#[derive(Clone, Debug, PartialEq)]
pub struct NearestOrder {
    pub distance: Distance,
    /// The constant's elements, `None` for NULL.
    pub query: Option<Vec<u8>>,
    /// The field the vector is stored in, when it is a column.
    pub field: Option<String>,
    /// The vector as an expression over the table's columns, when it is not
    /// one of them.
    pub expression: String,
    /// The constant is a subquery's value, known only as the plan runs.
    pub from_subquery: bool,
}

impl NearestOrder {
    /// The distance over `column` as EXPLAIN prints it.
    pub fn over(&self, column: &str) -> String {
        let op = match self.distance {
            Distance::L2 => "<->",
            Distance::NegativeInnerProduct => "<#>",
            Distance::Cosine => "<=>",
        };
        let query = self
            .query
            .as_deref()
            .map_or("NULL".into(), |q| format!("'{}'", text(q)));
        let column = crate::scalar::quote_identifier(column);
        format!("({column} {op} {query}::vector)")
    }

    pub fn of(expr: &ColumnExpr) -> Option<NearestOrder> {
        let ColumnExpr::Row {
            expr,
            fields,
            params,
            own_params,
            ..
        } = expr
        else {
            return None;
        };
        let Some(N::AExpr(e)) = expr.node.as_ref() else {
            return None;
        };
        let Some(N::String(op)) = e.name.last()?.node.as_ref() else {
            return None;
        };
        let distance = Distance::of_operator(&op.sval)?;
        if e.kind != pg_query::protobuf::AExprKind::AexprOp as i32 {
            return None;
        }
        let (l, r) = (e.lexpr.as_deref()?, e.rexpr.as_deref()?);
        // The distances are symmetric.
        let (vector, constant, query) = match (fixed_value(l, params), fixed_value(r, params)) {
            (None, Some(q)) => (l, r, q),
            (Some(q), None) => (r, l, q),
            _ => return None,
        };
        let from_subquery = expr_any(constant, &|n| {
            initplan::init_plan_param(n).is_some()
                || matches!(n.node.as_ref(), Some(N::ParamRef(p))
                    if p.number as usize > *own_params && p.number as usize <= params.len())
        });
        let query = match query {
            Bson::Null => None,
            Bson::String(s) => Some(data(&parse(&s, -1).ok()?)?.to_vec()),
            v => Some(data(&v)?.to_vec()),
        };
        let column = field_of(vector, fields, params);
        if column.is_some_and(|(_, _, ty)| !is_vector_type(ty)) {
            return None;
        }
        Some(NearestOrder {
            distance,
            query,
            field: column.map(|(_, f, _)| f.clone()),
            expression: match column {
                Some(_) => String::new(),
                None => with_names(vector, fields, params)?,
            },
            from_subquery,
        })
    }
}

/// The field a row expression's parameter past the statement's own stands
/// for.
fn field_of<'a>(
    n: &pg_query::protobuf::Node,
    fields: &'a [RowField],
    params: &[Bson],
) -> Option<&'a RowField> {
    match n.node.as_ref()? {
        N::ParamRef(p) => fields.get((p.number as usize).checked_sub(params.len() + 1)?),
        _ => None,
    }
}

/// Part of a row expression as SQL over its table's columns.
fn with_names(
    n: &pg_query::protobuf::Node,
    fields: &[RowField],
    params: &[Bson],
) -> Option<String> {
    deparse_expr(&named(n, fields, params)?).ok()
}

/// Part of a row expression, each field it reads as its column.
fn named(
    n: &pg_query::protobuf::Node,
    fields: &[RowField],
    params: &[Bson],
) -> Option<pg_query::protobuf::Node> {
    let mut named = n.clone();
    walk_expr(&mut named, &mut |n| {
        if let Some((name, ..)) = field_of(n, fields, params) {
            n.node = Some(N::ColumnRef(pg_query::protobuf::ColumnRef {
                fields: vec![pg_query::protobuf::Node {
                    node: Some(N::String(pg_query::protobuf::String { sval: name.clone() })),
                }],
                location: -1,
            }));
        }
        Ok(())
    })
    .ok()?;
    Some(named)
}

/// An expression written in SQL as [`NearestOrder::expression`] writes one.
pub fn normalised(sql: &str) -> Option<String> {
    deparse_expr(&parse_expression(sql)?).ok()
}

/// A planned row expression as SQL, to tell whether two are the same.
pub fn row_expression_sql(expr: &ColumnExpr) -> Option<String> {
    match expr {
        ColumnExpr::Row {
            expr,
            fields,
            params,
            ..
        } => with_names(expr, fields, params),
        _ => None,
    }
}

/// The conjuncts of a planned WHERE residual over `def`'s columns, as the
/// planner estimates them (`ExplainOptions::scan_expr_quals`). A parameter
/// stands for some constant: of an expression without statistics, no estimate
/// depends on which.
pub fn residual_quals(residual: &ColumnExpr, def: &TableDef) -> Option<Vec<crate::ExprQual>> {
    let mut whole = parse_expression(&row_expression_sql(residual)?)?;
    walk_expr(&mut whole, &mut |n| {
        if matches!(n.node, Some(N::ParamRef(_))) {
            n.node = parse_expression("'0'").and_then(|c| c.node);
        }
        Ok(())
    })
    .ok()?;
    let (mut quals, mut left) = (Vec::new(), vec![&whole]);
    while let Some(n) = left.pop() {
        match n.node.as_ref() {
            Some(N::BoolExpr(b))
                if b.boolop == pg_query::protobuf::BoolExprType::AndExpr as i32 =>
            {
                left.extend(b.args.iter().rev());
            }
            _ => quals.extend(crate::expr_quals(n, def)?),
        }
    }
    Some(quals)
}

/// A distance between vectors, or a call of the extension's that measures
/// them, over `def`'s columns: its SQL, its type, the operators
/// `cost_qual_eval` charges it and the stored fields it reads. `None` for
/// anything else, and for one that reads no column.
pub(crate) fn measure(
    n: &pg_query::protobuf::Node,
    def: &TableDef,
) -> Option<(String, &'static str, u32, Vec<String>)> {
    if !in_use() {
        return None;
    }
    let (mut fields, mut operators) = (Vec::new(), 1);
    let ty = match n.node.as_ref()? {
        N::AExpr(e) if is_distance(e) => {
            vector_reads(e.lexpr.as_deref()?, def, &mut fields, &mut operators)?;
            vector_reads(e.rexpr.as_deref()?, def, &mut fields, &mut operators)?;
            "float8"
        }
        N::FuncCall(f) => {
            let Some(N::String(name)) = f.funcname.last()?.node.as_ref() else {
                return None;
            };
            let ty = signatures(&name.sval)?.1;
            if !matches!(ty, "float8" | "int4") {
                return None;
            }
            for a in &f.args {
                vector_reads(a, def, &mut fields, &mut operators)?;
            }
            ty
        }
        _ => return None,
    };
    (!fields.is_empty()).then_some(())?;
    Some((deparse_expr(n).ok()?, ty, operators, fields))
}

/// [`measure`] of an operand, which is a vector.
fn vector_reads(
    n: &pg_query::protobuf::Node,
    def: &TableDef,
    fields: &mut Vec<String>,
    operators: &mut u32,
) -> Option<()> {
    match n.node.as_ref()? {
        N::AConst(_) => {}
        N::ColumnRef(c) => {
            let Some(N::String(name)) = c.fields.last()?.node.as_ref() else {
                return None;
            };
            let column = def.column(&name.sval)?;
            is_vector_type(&column.pg_type).then_some(())?;
            if !fields.contains(&column.field()) {
                fields.push(column.field());
            }
        }
        N::TypeCast(tc) => {
            let (arg, before) = (tc.arg.as_deref()?, fields.len());
            vector_reads(arg, def, fields, operators)?;
            *operators += u32::from(fields.len() > before);
        }
        N::AExpr(e) => {
            let Some(N::String(op)) = e.name.last()?.node.as_ref() else {
                return None;
            };
            matches!(op.sval.as_str(), "+" | "-" | "*").then_some(())?;
            vector_reads(e.lexpr.as_deref()?, def, fields, operators)?;
            vector_reads(e.rexpr.as_deref()?, def, fields, operators)?;
            *operators += 1;
        }
        _ => return None,
    }
    Some(())
}

/// An index's key as `pg_get_indexdef` prints it: the extension's type and
/// operator classes under their schema where the search path has it not, as
/// pg_dump's has not.
pub fn index_key(key: &str) -> String {
    let Some(schema) = crate::extension_schema("vector") else {
        return key.to_string();
    };
    let schema = crate::scalar::quote_identifier(&schema);
    let bare = key.replace(&format!("{schema}.vector"), "vector");
    if hidden_schema().is_none() {
        return bare;
    }
    bare.replace("::vector", &format!("::{schema}.vector"))
        .replace(" vector_", &format!(" {schema}.vector_"))
}

/// The extension's schema where the search path does not reach it.
pub(crate) fn hidden_schema() -> Option<String> {
    crate::extension_schema("vector").filter(|_| !crate::extension_visible("vector"))
}

/// Is `schema.name` a function of the extension's?
pub(crate) fn is_own_function(schema: &str, name: &str) -> bool {
    is_function(name) && crate::extension_schema("vector").as_deref() == Some(schema)
}

/// A computed ORDER BY key as EXPLAIN prints it: a distance to a vector, or
/// an expression with no parameter.
/// `by_index` is an index scan's, whose operand is the left one.
pub fn explain_key(expr: &ColumnExpr, def: &TableDef, by_index: bool) -> Option<String> {
    let ColumnExpr::Row {
        expr,
        fields,
        params,
        ..
    } = expr
    else {
        return None;
    };
    let mut shown = (**expr).clone();
    if let Some(N::AExpr(e)) = shown.node.as_mut() {
        let fixed = |side: &Option<Box<pg_query::protobuf::Node>>| {
            side.as_deref()
                .is_some_and(|n| fixed_value(n, params).is_some())
        };
        if by_index && fixed(&e.lexpr) {
            std::mem::swap(&mut e.lexpr, &mut e.rexpr);
        }
        for side in [&mut e.lexpr, &mut e.rexpr].into_iter().flatten() {
            if initplan::init_plan_param(side).is_some() {
                continue;
            }
            if let Some(q) = fixed_value(side, params).as_ref().and_then(data) {
                **side = parse_expression(&format!("'{}'::vector", text(q)))?;
            }
        }
    }
    ruleutils::explain_expr(&named(&shown, fields, params)?, def)
}

fn parse_expression(sql: &str) -> Option<pg_query::protobuf::Node> {
    let N::SelectStmt(s) = parse_one(&format!("SELECT {sql}")).ok()? else {
        return None;
    };
    match s.target_list.into_iter().next()?.node? {
        N::ResTarget(t) => t.val.map(|v| *v),
        _ => None,
    }
}

/// `hnsw`'s storage parameters (`HnswInit`), as `check_index_reloption`
/// takes them.
pub(crate) const HNSW_OPTIONS: &[(&str, char, f64, f64)] = &[
    ("m", 'i', MIN_M as f64, MAX_M as f64),
    (
        "ef_construction",
        'i',
        MIN_EF_CONSTRUCTION as f64,
        MAX_EF_CONSTRUCTION as f64,
    ),
];

/// What an `hnsw` index is built with: its operator class's distance, its
/// key's dimensions and its storage parameters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IndexParameters {
    pub distance: Distance,
    /// -1 for a key that declares none, as an index on a partitioned table
    /// may have.
    pub dimensions: i32,
    pub m: usize,
    pub ef_construction: usize,
}

impl IndexParameters {
    pub(crate) fn of(opclass: i64, dimensions: i32, options: &[String]) -> Result<IndexParameters> {
        let class = crate::misc_alter::all_opclasses()
            .into_iter()
            .find(|c| c.oid == opclass);
        let distance = match class.as_ref().map(|c| c.name.as_str()) {
            Some("vector_l2_ops") => Distance::L2,
            Some("vector_ip_ops") => Distance::NegativeInnerProduct,
            Some("vector_cosine_ops") => Distance::Cosine,
            _ => return Err(Error::Unsupported("an index of this operator class".into())),
        };
        let option = |name: &str, default: usize| {
            options
                .iter()
                .rev()
                .find_map(|o| o.strip_prefix(name)?.strip_prefix('=')?.trim().parse().ok())
                .unwrap_or(default)
        };
        Ok(IndexParameters {
            distance,
            dimensions,
            m: option("m", DEFAULT_M),
            ef_construction: option("ef_construction", DEFAULT_EF_CONSTRUCTION),
        })
    }

    /// `InitBuildState`'s checks, made when the index is built.
    pub fn check(&self) -> Result<()> {
        let bad = |m: String| Err(Error::Sqlstate("XX000", m));
        if self.dimensions < 0 {
            return bad("column does not have dimensions".into());
        }
        if self.dimensions as usize > MAX_DIMENSIONS {
            return bad(format!(
                "column cannot have more than {MAX_DIMENSIONS} dimensions for hnsw index"
            ));
        }
        if self.ef_construction < 2 * self.m {
            return bad("ef_construction must be greater than or equal to 2 * m".into());
        }
        Ok(())
    }
}

/// The dimensions a cast at the top of an index's expression declares
/// (`exprTypmod`), -1 for none.
pub(crate) fn cast_typmod(expr: &pg_query::protobuf::Node) -> i32 {
    match expr.node.as_ref() {
        Some(N::TypeCast(c)) => match c.type_name.as_ref().and_then(typmod_of) {
            Some(Ok(n)) => n,
            _ => -1,
        },
        _ => -1,
    }
}

/// `column <-> constant`: the order a search asks for.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnDistance {
    /// The field the column is stored in.
    pub field: String,
    pub distance: Distance,
    /// The constant's elements.
    pub query: Vec<u8>,
}

impl ColumnDistance {
    /// `expr`, when it is the distance of a column to a constant.
    pub fn of(expr: &ColumnExpr) -> Option<ColumnDistance> {
        let order = NearestOrder::of(expr)?;
        Some(ColumnDistance {
            field: order.field?,
            distance: order.distance,
            query: order.query?,
        })
    }

    /// The distance of a stored vector, `None` where the expression would
    /// raise.
    pub fn to(&self, v: &[u8]) -> Option<f64> {
        self.distance.between(v, &self.query).ok()
    }
}

/// The value of an expression that is the same for every row: one that
/// reads no column (a parameter past the statement's own) and calls nothing
/// volatile. An error is left to the row that raises it.
fn fixed_value(node: &pg_query::protobuf::Node, params: &[Bson]) -> Option<Bson> {
    let varies = expr_any(node, &|n| match n.node.as_ref() {
        Some(N::ParamRef(p)) => p.number as usize > params.len(),
        Some(
            N::AConst(_)
            | N::TypeCast(_)
            | N::FuncCall(_)
            | N::AExpr(_)
            | N::AArrayExpr(_)
            | N::NamedArgExpr(_),
        ) => false,
        _ => true,
    });
    if varies || correlated::has_volatile_call(node) {
        return None;
    }
    const_value(node, params).ok()
}

/// `vector_out` of an expression that is one vector for every row.
pub(crate) fn fixed_text(node: &pg_query::protobuf::Node) -> Option<String> {
    fixed_value(node, &[]).as_ref().and_then(data).map(text)
}

/// Is `e` a distance between vectors, by its operator?
pub(crate) fn is_distance(e: &pg_query::protobuf::AExpr) -> bool {
    in_use()
        && e.name.last().is_some_and(|n| {
            matches!(n.node.as_ref(), Some(N::String(s))
                if Distance::of_operator(&s.sval).is_some())
        })
}

/// Whether the extension has a binary operator `op`.
pub(crate) fn has_operator(op: &str) -> bool {
    Distance::of_operator(op).is_some() || matches!(op, "+" | "-" | "*") || is_comparison(op)
}

fn is_comparison(op: &str) -> bool {
    matches!(op, "<" | "<=" | "=" | "<>" | "!=" | ">=" | ">")
}

/// Whether the extension is installed, so that a value or a type can be its
/// own: what every per-row check asks first.
pub(crate) fn in_use() -> bool {
    PLAN_EXTENSION_TYPES.with(|t| !t.borrow().is_empty()) && extension_installed("vector")
}

/// The type `l op r` has when either is a vector.
pub(crate) fn static_operator_type(
    op: &str,
    l: Option<&str>,
    r: Option<&str>,
) -> Option<&'static str> {
    if ![l, r].into_iter().flatten().any(is_vector_type) {
        return None;
    }
    operator_type(op)
}

/// The type `vector op vector` has.
fn operator_type(op: &str) -> Option<&'static str> {
    if Distance::of_operator(op).is_some() {
        Some("float8")
    } else if matches!(op, "+" | "-" | "*") {
        Some(type_ref())
    } else if is_comparison(op) {
        Some("bool")
    } else {
        None
    }
}

/// `lhs op rhs` where a side is a vector: `None` for an operator that is not
/// the extension's, or a side of another type. An untyped literal is read as
/// a vector.
#[inline]
pub(crate) fn operator(op: &str, lhs: &Bson, rhs: &Bson) -> Option<Result<Bson>> {
    let (a, b) = (data(lhs), data(rhs));
    if a.is_none() && b.is_none() || !has_operator(op) {
        return None;
    }
    if *lhs == Bson::Null || *rhs == Bson::Null {
        return Some(Ok(Bson::Null));
    }
    let read = |v: &Bson| match v {
        Bson::String(s) => Some(parse(s, -1)),
        _ => None,
    };
    let (a, b) = match (a, b) {
        (Some(a), Some(b)) => (a, b),
        (Some(_), None) => {
            return Some(read(rhs)?.and_then(|r| operator(op, lhs, &r).unwrap_or(Ok(Bson::Null))))
        }
        _ => return Some(read(lhs)?.and_then(|l| operator(op, &l, rhs).unwrap_or(Ok(Bson::Null)))),
    };
    if let Some(d) = Distance::of_operator(op) {
        return Some(d.between(a, b).map(Bson::Double));
    }
    if let "+" | "-" | "*" = op {
        return Some(arithmetic(op.chars().next().unwrap_or('+'), a, b));
    }
    Some(check_dims(a, b).map(|()| {
        let o = compare_elements(a, b);
        Bson::Boolean(match op {
            "<" => o == Ordering::Less,
            "<=" => o != Ordering::Greater,
            "=" => o == Ordering::Equal,
            "<>" | "!=" => o != Ordering::Equal,
            ">=" => o != Ordering::Less,
            _ => o == Ordering::Greater,
        })
    }))
}

/// The state `avg(vector)` keeps: the rows counted, then each element's sum
/// (`vector_accum`'s `float8[]`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AvgState {
    n: f64,
    sums: Vec<f64>,
}

impl AvgState {
    pub fn add(&mut self, v: &[u8]) -> Result<()> {
        if self.sums.is_empty() {
            self.sums = distance::elements(v).map(f64::from).collect();
        } else {
            check_expected_dim(self.sums.len() as i32, dims(v))?;
            for (s, x) in self.sums.iter_mut().zip(distance::elements(v)) {
                *s += f64::from(x);
                if s.is_infinite() {
                    return Err(overflow());
                }
            }
        }
        self.n += 1.0;
        Ok(())
    }

    /// The heap bytes the sums take.
    pub fn mem_bytes(&self) -> usize {
        std::mem::size_of_val(self.sums.as_slice())
    }

    /// `vector_combine`.
    fn combine(self, other: AvgState) -> Result<AvgState> {
        if self.n == 0.0 {
            return Ok(other);
        }
        if other.n == 0.0 {
            return Ok(self);
        }
        check_expected_dim(self.sums.len() as i32, other.sums.len())?;
        let mut sums = Vec::with_capacity(self.sums.len());
        for (a, b) in self.sums.iter().zip(&other.sums) {
            let v = a + b;
            if v.is_infinite() {
                return Err(overflow());
            }
            sums.push(v);
        }
        Ok(AvgState {
            n: self.n + other.n,
            sums,
        })
    }

    /// `vector_avg`: NULL over no rows.
    pub fn result(&self) -> Result<Bson> {
        if self.n == 0.0 {
            return Ok(Bson::Null);
        }
        check_dim(self.sums.len() as i64)?;
        let mut x = Vec::with_capacity(self.sums.len());
        for s in &self.sums {
            let v = (s / self.n) as f32;
            check_element(v)?;
            x.push(v);
        }
        Ok(from_elements(&x))
    }

    /// `CheckStateArray`, for a state a query passes by hand.
    fn read(v: &Bson, caller: &str) -> Result<AvgState> {
        let refused = || Error::Sqlstate("XX000", format!("{caller}: expected state array"));
        let plain = arrays::strip(v);
        let Bson::Array(items) = &plain else {
            return Err(refused());
        };
        let mut values = items.iter().map(|i| match i {
            Bson::Double(d) => Ok(*d),
            Bson::Int32(n) => Ok(f64::from(*n)),
            Bson::Int64(n) => Ok(*n as f64),
            Bson::Null | Bson::Array(_) => Err(refused()),
            other => match cast_value(other.clone(), "float8")? {
                Bson::Double(d) => Ok(d),
                _ => Err(refused()),
            },
        });
        let n = values.next().ok_or_else(refused)??;
        Ok(AvgState {
            n,
            sums: values.collect::<Result<_>>()?,
        })
    }

    fn array(&self) -> Bson {
        Bson::Array(
            std::iter::once(self.n)
                .chain(self.sums.iter().copied())
                .map(Bson::Double)
                .collect(),
        )
    }
}

/// `sum` of the non-NULL vectors `values`.
pub fn sum(values: &[&Bson]) -> Result<Bson> {
    let mut total = None;
    for v in values {
        total = Some(sum_step(total, v)?);
    }
    Ok(total.unwrap_or(Bson::Null))
}

/// `avg` of the non-NULL vectors `values`.
pub fn avg(values: &[&Bson]) -> Result<Bson> {
    let mut state = AvgState::default();
    for v in values.iter().filter_map(|v| data(v)) {
        state.add(v)?;
    }
    state.result()
}

/// `sum(vector)`'s next state (`vector_add`; the first row is the state).
pub fn sum_step(state: Option<Bson>, v: &Bson) -> Result<Bson> {
    match (state.as_ref().and_then(data), data(v)) {
        (Some(a), Some(b)) => arithmetic('+', a, b),
        _ => Ok(v.clone()),
    }
}

/// The argument types of each overload of the function `name`, and its
/// result, as `pg_proc` has them. `None` for a name that is not the
/// extension's.
pub(crate) fn signatures(name: &str) -> Option<(&'static [&'static [&'static str]], &'static str)> {
    const PAIR: &[&[&str]] = &[&["vector", "vector"]];
    const ONE: &[&[&str]] = &[&["vector"]];
    Some(match name {
        "l2_distance"
        | "inner_product"
        | "cosine_distance"
        | "l1_distance"
        | "vector_l2_squared_distance"
        | "vector_negative_inner_product"
        | "vector_spherical_distance" => (PAIR, "float8"),
        "vector_add" | "vector_sub" | "vector_mul" => (PAIR, "vector"),
        "vector_lt" | "vector_le" | "vector_eq" | "vector_ne" | "vector_ge" | "vector_gt" => {
            (PAIR, "bool")
        }
        "vector_cmp" => (PAIR, "int4"),
        "vector_dims" => (ONE, "int4"),
        "vector_norm" => (ONE, "float8"),
        "vector_accum" => (&[&["float8[]", "vector"]], "float8[]"),
        "vector_avg" => (&[&["float8[]"]], "vector"),
        "vector_combine" => (&[&["float8[]", "float8[]"]], "float8[]"),
        "vector" => (&[&["vector", "int4", "bool"]], "vector"),
        "array_to_vector" => (
            &[
                &["int4[]", "int4", "bool"],
                &["float4[]", "int4", "bool"],
                &["float8[]", "int4", "bool"],
                &["numeric[]", "int4", "bool"],
            ],
            "vector",
        ),
        "vector_to_float4" => (&[&["vector", "int4", "bool"]], "float4[]"),
        "vector_in" => (&[&["cstring", "oid", "int4"]], "vector"),
        "vector_out" => (ONE, "cstring"),
        "vector_send" => (ONE, "bytea"),
        _ => return None,
    })
}

/// Whether `name` is a function of the installed extension.
pub(crate) fn is_function(name: &str) -> bool {
    signatures(name).is_some() && extension_installed("vector")
}

/// The type a call of `name` has, spelled as the installed type is.
pub(crate) fn result_type(name: &str) -> Option<&'static str> {
    let (_, result) = signatures(name).filter(|_| is_function(name))?;
    Some(if result == "vector" {
        type_ref()
    } else {
        result
    })
}

/// For ruleutils, the parameters of a call of the extension's function
/// `name`: empty where the argument is passed as it is.
pub(crate) fn declared_args(name: &str, types: &[String]) -> Option<Vec<String>> {
    if !is_function(name) {
        return None;
    }
    let params = resolve(name, types)?;
    Some(
        params
            .iter()
            .zip(types)
            .map(|(p, t)| match (*p, accepts(t, p)) {
                (_, Some(true)) => String::new(),
                ("vector", _) => type_ref().to_string(),
                (p, _) => p.to_string(),
            })
            .collect(),
    )
}

/// The result type of that call.
pub(crate) fn declared_result(name: &str, types: &[String]) -> Option<&'static str> {
    result_type(name).filter(|_| resolve(name, types).is_some())
}

/// The type's resolution name, its schema included when it is not `public`.
pub(crate) fn type_ref() -> &'static str {
    match extension_schema("vector") {
        Some(s) if s != "public" => interned(&canonical_type_ref(&format!("{s}.vector"))),
        _ => "vector",
    }
}

/// `name` for the life of the process: the type's names, one per schema the
/// extension was ever in.
fn interned(name: &str) -> &'static str {
    use std::sync::RwLock;
    static NAMES: RwLock<Vec<&'static str>> = RwLock::new(Vec::new());
    let find = |names: &[&'static str]| names.iter().find(|n| **n == name).copied();
    if let Some(n) = find(&NAMES.read().unwrap_or_else(|e| e.into_inner())) {
        return n;
    }
    let mut names = NAMES.write().unwrap_or_else(|e| e.into_inner());
    find(&names).unwrap_or_else(|| {
        let n: &'static str = Box::leak(name.to_string().into_boxed_str());
        names.push(n);
        n
    })
}

/// [`type_ref`] of the type's array.
pub(crate) fn array_type_ref() -> &'static str {
    interned(&format!("{}[]", type_ref()))
}

/// Whether an argument of type `from` is passed for a parameter of type `to`
/// (an implicit cast), and whether it is one exactly.
fn accepts(from: &str, to: &str) -> Option<bool> {
    if matches!(from, "" | "unknown") {
        return Some(false);
    }
    if to == "vector" {
        return is_vector_type(from).then_some(true);
    }
    if from == to {
        return Some(true);
    }
    let implicit = match to {
        "int4" => matches!(from, "int2"),
        "float8[]" => matches!(
            from,
            "float4[]" | "int4[]" | "int8[]" | "int2[]" | "numeric[]"
        ),
        "float4[]" => {
            is_vector_type(from) || matches!(from, "int4[]" | "int8[]" | "int2[]" | "numeric[]")
        }
        "numeric[]" => matches!(from, "int4[]" | "int8[]" | "int2[]"),
        "int4[]" => matches!(from, "int2[]"),
        "oid" => matches!(from, "int4" | "int8" | "int2"),
        "cstring" => false,
        _ => false,
    };
    implicit.then_some(false)
}

/// The overload of `name` its argument types choose, with whether any of
/// them must be read or cast: `None` when none takes them.
pub(crate) fn resolve(name: &str, types: &[String]) -> Option<&'static [&'static str]> {
    let (overloads, _) = signatures(name)?;
    overloads
        .iter()
        .filter(|o| o.len() == types.len())
        .filter_map(|o| {
            let exact = o
                .iter()
                .zip(types)
                .map(|(to, from)| accepts(from, to).map(usize::from))
                .sum::<Option<usize>>()?;
            Some((exact, *o))
        })
        // The most exact matches; a tie goes to the preferred type,
        // `float8`, which its place in the list gives it.
        .max_by_key(|(exact, o)| (*exact, usize::from(o[0] == "float8[]")))
        .map(|(_, o)| o)
}

/// Call the extension's function `name`, `None` for a name that is not its
/// own. Every one is STRICT. The overload is chosen by the values' own types;
/// a call no overload takes is refused before it (`check_call`).
pub(crate) fn call(name: &str, args: &[Bson]) -> Option<Result<Bson>> {
    if !is_function(name) {
        return None;
    }
    if args.contains(&Bson::Null) {
        return Some(Ok(Bson::Null));
    }
    let types: Vec<String> = args
        .iter()
        .map(|a| match a {
            Bson::String(_) => String::new(),
            a => inferred_type(a).to_string(),
        })
        .collect();
    Some(match resolve(name, &types) {
        Some(params) => call_overload(name, args, params),
        None => Err(no_such_function(name, &types)),
    })
}

pub(crate) fn no_such_function(name: &str, types: &[String]) -> Error {
    let shown: Vec<String> = types
        .iter()
        .map(|t| {
            if t.is_empty() {
                "unknown".to_string()
            } else {
                display_type(t)
            }
        })
        .collect();
    Error::UndefinedFunction(format!(
        "function {name}({}) does not exist",
        shown.join(", ")
    ))
}

/// Refuse a call of the extension's function `name` that no overload takes,
/// given its argument types (empty for an untyped literal).
pub(crate) fn check_call(name: &str, types: &[String]) -> Result<()> {
    if is_function(name) && resolve(name, types).is_none() {
        return Err(no_such_function(name, types));
    }
    Ok(())
}

/// Refuse an operator with a vector operand that `pg_operator` has none for,
/// given the operands' types: `None` for one whose type is not known, empty
/// for an untyped literal.
pub(crate) fn check_operator(op: &str, l: Option<&str>, r: Option<&str>) -> Result<()> {
    let is = |t: Option<&str>| t.is_some_and(is_vector_type);
    let (lv, rv) = (is(l), is(r));
    if !lv && !rv {
        return Ok(());
    }
    // The other side: another vector, an untyped literal, or unknown here.
    let other = if lv { r } else { l };
    let takes = lv && rv || matches!(other, None | Some("" | "unknown"));
    if takes && has_operator(op) {
        return Ok(());
    }
    // `anynonarray || text` and its commutator.
    let text = |t: Option<&str>| t.is_none_or(|t| matches!(t, "" | "unknown") || is_string_type(t));
    if op == "||" && !(lv && rv) && text(other) {
        return Ok(());
    }
    let array = |t: Option<&str>| t.is_none_or(|t| t.ends_with("[]"));
    if matches!(op, "||") && array(other) {
        return Ok(());
    }
    Err(no_such_operator(op, l, r))
}

pub(crate) fn no_such_operator(op: &str, l: Option<&str>, r: Option<&str>) -> Error {
    let show = |t: Option<&str>| match t {
        None | Some("") => "unknown".to_string(),
        Some(t) => display_type(t),
    };
    let op = if op == "!=" { "<>" } else { op };
    Error::UndefinedFunction(format!(
        "operator does not exist: {} {op} {}",
        show(l),
        show(r)
    ))
}

/// Does the search path reach the extension's functions and operators?
pub(crate) fn visible() -> bool {
    extension_visible("vector")
}

fn call_overload(name: &str, args: &[Bson], params: &[&str]) -> Result<Bson> {
    // An argument read as its parameter's type: an untyped literal, or one
    // with an implicit cast.
    let args = args
        .iter()
        .zip(params)
        .map(|(a, to)| match (*to, a) {
            ("vector", Bson::String(s)) => parse(s, -1),
            ("vector", a) => Ok(a.clone()),
            (to, a) if to.ends_with("[]") && is_vector(a) => {
                Ok(data(a).map_or(Bson::Null, to_array))
            }
            // `array_to_vector` reads the array itself.
            (_, a @ Bson::Array(_)) => Ok(a.clone()),
            ("cstring", a) => Ok(a.clone()),
            (to, a) => cast_value(a.clone(), to),
        })
        .collect::<Result<Vec<_>>>()?;
    let vec = |i: usize| -> Result<&[u8]> {
        args.get(i)
            .and_then(data)
            .ok_or_else(|| Error::Unsupported(format!("{name} over this argument")))
    };
    let int = |i: usize| match args.get(i) {
        Some(Bson::Int32(n)) => *n,
        _ => -1,
    };
    let binary = |op: &str| operator(op, &args[0], &args[1]).unwrap_or(Ok(Bson::Null));
    Ok(match name {
        "l2_distance" => return binary("<->"),
        "cosine_distance" => return binary("<=>"),
        "vector_negative_inner_product" => return binary("<#>"),
        "vector_add" => return binary("+"),
        "vector_sub" => return binary("-"),
        "vector_mul" => return binary("*"),
        "vector_lt" => return binary("<"),
        "vector_le" => return binary("<="),
        "vector_eq" => return binary("="),
        "vector_ne" => return binary("<>"),
        "vector_ge" => return binary(">="),
        "vector_gt" => return binary(">"),
        "inner_product"
        | "l1_distance"
        | "vector_l2_squared_distance"
        | "vector_spherical_distance"
        | "vector_cmp" => {
            let (a, b) = (vec(0)?, vec(1)?);
            check_dims(a, b)?;
            let k = kernels();
            match name {
                "inner_product" => Bson::Double(f64::from(k.inner_product(a, b))),
                "l1_distance" => Bson::Double(f64::from(k.l1(a, b))),
                "vector_l2_squared_distance" => Bson::Double(f64::from(k.l2_squared(a, b))),
                "vector_spherical_distance" => Bson::Double(
                    f64::from(k.inner_product(a, b)).clamp(-1.0, 1.0).acos() / std::f64::consts::PI,
                ),
                _ => Bson::Int32(compare_elements(a, b) as i32),
            }
        }
        "vector_dims" => Bson::Int32(dims(vec(0)?) as i32),
        "vector_norm" => Bson::Double(distance::norm(vec(0)?)),
        "vector_accum" => {
            let mut s = AvgState::read(&args[0], name)?;
            s.add(vec(1)?)?;
            s.array()
        }
        "vector_combine" => AvgState::read(&args[0], name)?
            .combine(AvgState::read(&args[1], name)?)?
            .array(),
        "vector_avg" => return AvgState::read(&args[0], name)?.result(),
        "vector" => {
            check_expected_dim(int(1), dims(vec(0)?))?;
            args[0].clone()
        }
        "array_to_vector" => return from_array(&args[0], "", int(1)),
        "vector_to_float4" => to_array(vec(0)?),
        "vector_in" => return parse(&crate::value_text(&args[0]), int(2)),
        "vector_out" => Bson::String(text(vec(0)?)),
        "vector_send" => Bson::Binary(bson::Binary {
            subtype: BinarySubtype::Generic,
            bytes: send(vec(0)?),
        }),
        _ => return Err(Error::Unsupported(format!("function {name}"))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(lit: &str) -> std::result::Result<String, (String, String)> {
        parse(lit, -1)
            .map(|v| text(data(&v).expect("a vector")))
            .map_err(|e| (e.sqlstate().to_string(), e.to_string()))
    }

    /// `test/sql/input.sql`, and what `strtok` lets through; each answer is
    /// pgvector 0.6.0's on PostgreSQL 16.
    #[test]
    fn reads_what_vector_in_reads() {
        for (lit, out) in [
            ("[1,2,3]", "[1,2,3]"),
            ("[-1,-2,-3]", "[-1,-2,-3]"),
            ("[1.,2.,3.]", "[1,2,3]"),
            (" [ 1,  2 ,    3  ] ", "[1,2,3]"),
            ("[1.23456]", "[1.23456]"),
            ("[1.5e38,-1.5e38]", "[1.5e+38,-1.5e+38]"),
            ("[1.5e-38,-1.5e-38]", "[1.5e-38,-1.5e-38]"),
            ("[0x1p3, 1e-50, 1e-40]", "[8,0,1e-40]"),
            ("[0x1.8p1,0X.8,-0xffffff8]", "[3,0.5,-2.6843546e+08]"),
            ("[1,2],3]", "[1,2]"),
            ("[,1]", "[1]"),
            ("[-0]", "[-0]"),
        ] {
            assert_eq!(read(lit).as_deref(), Ok(out), "{lit}");
        }
        let detail =
            |lit: &str, d: &str| format!("malformed vector literal: \"{lit}\"\nDetail: {d}");
        for (lit, code, message) in [
            (
                "[1,2,3",
                "22P02",
                detail("[1,2,3", "Unexpected end of input."),
            ),
            (
                "[1,2,3]9",
                "22P02",
                detail("[1,2,3]9", "Junk after closing right brace."),
            ),
            (
                "1,2,3",
                "22P02",
                detail("1,2,3", "Vector contents must start with \"[\"."),
            ),
            ("[", "22P02", detail("[", "Unexpected end of input.")),
            ("[,", "22P02", detail("[,", "Unexpected end of input.")),
            (
                "[1,,3]",
                "22P02",
                "malformed vector literal: \"[1,,3]\"".into(),
            ),
            (
                "[]",
                "22000",
                "vector must have at least 1 dimension".into(),
            ),
            (
                "[1,]",
                "22P02",
                "invalid input syntax for type vector: \"[1,]\"".into(),
            ),
            (
                "[1, ,3]",
                "22P02",
                "invalid input syntax for type vector: \"[1, ,3]\"".into(),
            ),
            (
                "[1a]",
                "22P02",
                "invalid input syntax for type vector: \"[1a]\"".into(),
            ),
            ("[NaN,1]", "22000", "NaN not allowed in vector".into()),
            (
                "[4e38,1]",
                "22000",
                "infinite value not allowed in vector".into(),
            ),
        ] {
            assert_eq!(read(lit), Err((code.into(), message)), "{lit}");
        }
    }

    #[test]
    fn a_hex_float_rounds_once() {
        // Halfway between two floats, and just past it.
        assert_eq!(strtof(b"0x1.000001p0").0, 1.0);
        assert_eq!(strtof(b"0x1.0000010000000000001p0").0, 1.000_000_1);
        assert_eq!(strtof(b"0x1.000003p0").0, 1.000_000_2);
        assert_eq!(strtof(b"0x1p-149").0, f32::from_bits(1));
        assert_eq!(strtof(b"0x1p-150").0, 0.0);
        assert_eq!(strtof(b"0x1.8p-150").0, f32::from_bits(1));
        assert_eq!(strtof(b"0x1p128").0, f32::INFINITY);
        assert_eq!(strtof(b"0x1p99999999999999999999").0, f32::INFINITY);
        // `0x` with no digit is the number 0, then an `x`.
        assert_eq!(strtof(b"0xg"), (0.0, 1));
    }

    #[test]
    fn the_binary_form_is_pgvectors() {
        let v = parse("[1,2]", -1).unwrap();
        let wire = send(data(&v).unwrap());
        assert_eq!(wire, [0, 2, 0, 0, 0x3f, 0x80, 0, 0, 0x40, 0, 0, 0]);
        assert_eq!(recv(&wire).unwrap(), v);
        let code = |b: &[u8]| recv(b).unwrap_err().to_string();
        assert_eq!(code(&[0, 0, 0, 0]), "vector must have at least 1 dimension");
        assert_eq!(code(&[0, 1, 0, 1]), "expected unused to be 0, not 1");
        assert_eq!(code(&[0, 1, 0, 0]), "insufficient data left in message");
        assert_eq!(
            code(&[0, 1, 0, 0, 0x7f, 0xc0, 0, 0]),
            "NaN not allowed in vector"
        );
    }

    #[test]
    fn a_negative_zero_is_a_zero() {
        let (a, b) = (parse("[-0,1]", -1).unwrap(), parse("[0,1]", -1).unwrap());
        assert_eq!(operator("=", &a, &b).unwrap().unwrap(), Bson::Boolean(true));
        assert_eq!(identity(data(&a).unwrap()), identity(data(&b).unwrap()));
        assert_eq!(order(&a, &b), Some(Ordering::Equal));
    }
}
