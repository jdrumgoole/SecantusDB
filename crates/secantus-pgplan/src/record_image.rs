//! The `record_image` operators `*=`, `*<>`, `*<`, `*<=`, `*>` and `*>=`
//! (`record_image_eq` .. `record_image_ge` in PostgreSQL's `rowtypes.c`),
//! which compare two record values by their fields' BINARY images rather
//! than by each type's own operators: `row(1.0) *= row(1.00)` is false,
//! since the two numerics differ in their display scale (RP-650).
//!
//! `record_image_cmp` walks the field pairs in order. A pair of different
//! types is 42804; two NULLs are equal and a NULL sorts after any value; a
//! by-value datum is compared as the unsigned machine word it is stored as
//! (so `-1` sorts after `1`); a varlena is compared by `memcmp` of its data
//! over the shorter length, then by length. The first unequal pair decides,
//! and records of different widths that agree on every common field are
//! 42804. A field type whose image this module does not model is refused
//! by name (0A000) rather than compared some other way.
//! Modelled: the integers, oid, bool, `"char"`, the floats, numeric, date,
//! time, timetz, the timestamps, interval, uuid, macaddr / macaddr8, inet /
//! cidr, tid, pg_lsn, name, text / varchar / bpchar, bytea, money, bit /
//! varbit, json, xml, jsonb, the ranges and multiranges (built-in, or over
//! a subtype this list holds), named composites, anonymous records
//! ([`RowTypes`] says which), and arrays of any of those but bit / varbit.

use std::cell::RefCell;
use std::cmp::Ordering;

use bson::Bson;

use crate::{record_field_types, record_fields, Error, Result};

/// Is `op` one of the `record_image` operators?
pub(crate) fn is_image_operator(op: &str) -> bool {
    matches!(op, "*=" | "*<>" | "*<" | "*<=" | "*>" | "*>=")
}

/// One field's datum, as `record_image_cmp` compares it.
enum Image {
    ByValue(u64),
    Bytes(Vec<u8>),
}

/// The anonymous row types one field pair's images hold.
///
/// An anonymous record's image carries the typmod its session blessed its
/// row type with (`assign_record_type_typmod`), a number shared by exactly
/// the records whose `TupleDesc`s are equal: the field names, types,
/// typmods and collations (`equalTupleDescs`). A record here keeps its
/// names and types only, so a row type is known when no field's type can
/// carry a typmod or a collation ([`settled`]), and any other is refused.
///
/// The session's numbering is not kept: PostgreSQL blesses a row type as it
/// plans and starts a statement, an EXPLAINed one and an arm that never
/// runs included. So the numbers here only say which row types are the
/// same, and an ordering that the typmods would decide is refused
/// ([`RowTypes::decides`]).
#[derive(Default)]
struct RowTypes {
    seen: RefCell<Vec<(Vec<String>, Vec<String>)>>,
    /// Write each typmod's complement: every byte of it, and no other byte
    /// of an image, then changes.
    complement: bool,
}

impl RowTypes {
    /// The typmod standing for the row type of these field names and types.
    fn typmod(&self, names: Vec<String>, types: Vec<String>) -> i32 {
        let mut seen = self.seen.borrow_mut();
        let row = (names, types);
        let n = seen.iter().position(|r| *r == row).unwrap_or_else(|| {
            seen.push(row);
            seen.len() - 1
        }) as i32;
        if self.complement {
            !n
        } else {
            n
        }
    }
}

impl RowTypes {
    /// Whether byte `at` of `image_of_v`, the first to differ from the other
    /// side's image, lies in a typmod.
    fn decides(self, v: &Bson, ty: &str, image_of_v: &[u8], at: usize) -> Result<bool> {
        if self.seen.borrow().len() < 2 {
            return Ok(false);
        }
        let flipped = RowTypes {
            complement: true,
            ..self
        };
        Ok(match image(v, ty, &flipped)? {
            Image::Bytes(b) => b.get(at) != image_of_v.get(at),
            Image::ByValue(_) => false,
        })
    }
}

/// Whether a field of type `t` adds nothing but its type to a row type: the
/// type takes no typmod and has no collation.
fn settled(t: &str) -> bool {
    let t = canonical(t.trim_end_matches("[]"));
    matches!(
        t.as_str(),
        "bool"
            | "\"char\""
            | "int2"
            | "int4"
            | "int8"
            | "oid"
            | "float4"
            | "float8"
            | "money"
            | "date"
            | "uuid"
            | "macaddr"
            | "macaddr8"
            | "inet"
            | "cidr"
            | "tid"
            | "pg_lsn"
            | "bytea"
            | "json"
            | "jsonb"
            | "xml"
            | "unknown"
            | "record"
    ) || range_oid(&t).is_some()
        || multirange_oid(&t).is_some()
        || crate::user_composite_fields(&t).is_some()
}

/// `a op b` for two record values; NULL when either is NULL (the
/// functions are strict).
pub(crate) fn compare(op: &str, a: &Bson, b: &Bson) -> Result<Bson> {
    if matches!(a, Bson::Null) || matches!(b, Bson::Null) {
        return Ok(Bson::Null);
    }
    Ok(Bson::Boolean(decides(op, order(op, a, b)?)))
}

/// What `op` answers for two records `record_image_cmp` put in `order`.
fn decides(op: &str, order: Ordering) -> bool {
    use Ordering::{Equal, Greater, Less};
    match op {
        "*=" => order == Equal,
        "*<>" => order != Equal,
        "*<" => order == Less,
        "*<=" => order != Greater,
        "*>" => order == Greater,
        _ => order != Less,
    }
}

/// Two ROW constructors compared by `op`, as `make_row_comparison_op`
/// builds it from each pair's `record op record`: `*=` is the pairs'
/// `record_image_eq` ANDed, `*<>` their `record_image_ne` ORed, and the
/// ordering operators a `RowCompareExpr`, which walks the pairs by
/// `btrecordimagecmp` until one is unequal and is NULL at the first pair
/// holding a NULL (the support function is strict). The typing has made
/// every pair a row, or a row beside an untyped NULL (RP-1174).
pub(crate) fn compare_rows(op: &str, a: &[Bson], b: &[Bson]) -> Result<Bson> {
    let null = |x: &Bson, y: &Bson| matches!(x, Bson::Null) || matches!(y, Bson::Null);
    if matches!(op, "*=" | "*<>") {
        // AND stops at a false, OR at a true; a NULL pair leaves the
        // answer NULL unless a later pair decides it.
        let decisive = op == "*<>";
        let mut unknown = false;
        for (x, y) in a.iter().zip(b) {
            if null(x, y) {
                unknown = true;
            } else if decides(op, order(op, x, y)?) == decisive {
                return Ok(Bson::Boolean(decisive));
            }
        }
        return Ok(if unknown {
            Bson::Null
        } else {
            Bson::Boolean(!decisive)
        });
    }
    for (x, y) in a.iter().zip(b) {
        if null(x, y) {
            return Ok(Bson::Null);
        }
        let o = order(op, x, y)?;
        if o != Ordering::Equal {
            return Ok(Bson::Boolean(decides(op, o)));
        }
    }
    Ok(Bson::Boolean(matches!(op, "*<=" | "*>=")))
}

/// `record_image_cmp` of two non-NULL record values.
fn order(op: &str, a: &Bson, b: &Bson) -> Result<Ordering> {
    let (Some(fa), Some(fb)) = (record_fields(a), record_fields(b)) else {
        return Err(Error::Unsupported(format!(
            "operator {op} on these operands"
        )));
    };
    let (ta, tb) = (
        record_field_types(a).unwrap_or_default(),
        record_field_types(b).unwrap_or_default(),
    );
    let ty = |types: &[String], i: usize, v: &Bson| {
        types
            .get(i)
            .map(|t| canonical(t))
            .unwrap_or_else(|| crate::inferred_type(v).to_string())
    };
    let mut order = Ordering::Equal;
    for (i, (x, y)) in fa.iter().zip(fb).enumerate() {
        let (t1, t2) = (ty(&ta, i, x), ty(&tb, i, y));
        if t1 != t2 {
            return Err(Error::DatatypeMismatch(format!(
                "cannot compare dissimilar column types {} and {} at record column {}",
                crate::display_type(&t1),
                crate::display_type(&t2),
                i + 1
            )));
        }
        order = match (x, y) {
            (Bson::Null, Bson::Null) => Ordering::Equal,
            (Bson::Null, _) => Ordering::Greater,
            (_, Bson::Null) => Ordering::Less,
            // `record_image_eq` compares a pair by `datum_image_eq`, which
            // reads an `unknown` field (a bare literal in `row(1, 'a')`, a
            // cstring of attlen -2) by its strlen; `record_image_cmp` has
            // no case for one (RP-1174).
            _ if t1 == "unknown" && matches!(op, "*=" | "*<>") => {
                if crate::value_text(x) == crate::value_text(y) {
                    Ordering::Equal
                } else {
                    Ordering::Greater
                }
            }
            _ => {
                let rows = RowTypes::default();
                match (image(x, &t1, &rows)?, image(y, &t2, &rows)?) {
                    (Image::ByValue(p), Image::ByValue(q)) => p.cmp(&q),
                    (Image::Bytes(p), Image::Bytes(q)) => {
                        let at = p.iter().zip(&q).position(|(a, b)| a != b);
                        if let (Some(at), false) = (at, matches!(op, "*=" | "*<>")) {
                            if rows.decides(x, &t1, &p, at)? {
                                return Err(Error::Unsupported(
                                    "a record_image ordering of records of different row types"
                                        .into(),
                                ));
                            }
                        }
                        let n = p.len().min(q.len());
                        p[..n].cmp(&q[..n]).then(p.len().cmp(&q.len()))
                    }
                    _ => return Err(Error::Internal("mixed record images".into())),
                }
            }
        };
        if order != Ordering::Equal {
            break;
        }
    }
    if order == Ordering::Equal && fa.len() != fb.len() {
        return Err(Error::DatatypeMismatch(
            "cannot compare record types with different numbers of columns".into(),
        ));
    }
    Ok(order)
}

/// 2000-01-01 00:00:00 UTC in microseconds since the Unix epoch.
const POSTGRES_EPOCH_MICROS: i64 = 946_684_800_000_000;

/// A field type's internal name, its typmod dropped.
fn canonical(t: &str) -> String {
    let base = t.split('(').next().unwrap_or(t).trim();
    match base {
        "integer" | "int" => "int4",
        "smallint" => "int2",
        "bigint" => "int8",
        "boolean" => "bool",
        "real" => "float4",
        "double precision" => "float8",
        "decimal" => "numeric",
        "character varying" => "varchar",
        "character" | "char" if !t.starts_with('"') => "bpchar",
        other => other,
    }
    .to_string()
}

/// The datum `record_image_cmp` reads for one non-NULL field of type `ty`.
fn image(v: &Bson, ty: &str, rows: &RowTypes) -> Result<Image> {
    let int = |v: &Bson| match v {
        Bson::Int32(i) => Some(i64::from(*i)),
        Bson::Int64(i) => Some(*i),
        _ => None,
    };
    let refused = || {
        Error::Unsupported(format!(
            "a record_image comparison over a field of type {ty}"
        ))
    };
    Ok(match ty {
        // A by-value integer is sign-extended into the Datum word
        // (`Int16GetDatum`, `Int32GetDatum`), which is compared unsigned.
        "int2" | "int4" | "int8" => Image::ByValue(int(v).ok_or_else(refused)? as u64),
        // `ObjectIdGetDatum` zero-extends.
        "oid" => Image::ByValue(int(v).ok_or_else(refused)? as u32 as u64),
        "bool" => match v {
            Bson::Boolean(b) => Image::ByValue(u64::from(*b)),
            _ => return Err(refused()),
        },
        "float8" => match v {
            Bson::Double(d) => Image::ByValue(d.to_bits()),
            _ => return Err(refused()),
        },
        // `Float4GetDatum` stores the 32 bits, zero-extended.
        "float4" => match v {
            Bson::Double(d) => Image::ByValue(u64::from((*d as f32).to_bits())),
            _ => return Err(refused()),
        },
        "text" | "varchar" | "bpchar" => match v {
            Bson::String(s) => Image::Bytes(s.as_bytes().to_vec()),
            _ => return Err(refused()),
        },
        // `json_in` and `xml_in` keep the input text as it was written
        // (`cstring_to_text`), so `{"a":1}` and `{"a": 1}` differ.
        "json" | "xml" => Image::Bytes(
            crate::hashfn::text_of(v, ty)
                .map_err(|_| refused())?
                .into_bytes(),
        ),
        "bytea" => match v {
            Bson::Binary(b) => Image::Bytes(b.bytes.clone()),
            _ => return Err(refused()),
        },
        // `DateADTGetDatum`: the int32 day count from 2000-01-01, sign-extended.
        "date" => match v {
            Bson::String(t) => {
                Image::ByValue(i64::from(crate::date_to_pg_days(t).ok_or_else(refused)?) as u64)
            }
            _ => return Err(refused()),
        },
        // `TimestampGetDatum`: int64 microseconds from 2000-01-01 UTC.
        "timestamp"
        | "timestamptz"
        | "timestamp without time zone"
        | "timestamp with time zone" => {
            let micros = crate::instant_micros_pub(v).ok_or_else(refused)?;
            Image::ByValue((micros - POSTGRES_EPOCH_MICROS) as u64)
        }
        // A fixed-length by-reference datum (attlen 16): `memcmp` of its bytes.
        "uuid" => match v {
            Bson::String(t) => Image::Bytes(crate::uuid_to_wire(t).ok_or_else(refused)?),
            _ => return Err(refused()),
        },
        // `TimeADTGetDatum`: int64 microseconds since midnight.
        "time" | "time without time zone" => {
            Image::ByValue(crate::hashfn::time_micros(v).map_err(|_| refused())? as u64)
        }
        // `TimeTzADT`, attlen 12: the int64 time, then the int32 zone in
        // seconds west of Greenwich, as they lie in memory.
        "timetz" | "time with time zone" => {
            let (micros, zone) = crate::hashfn::timetz_parts(v).map_err(|_| refused())?;
            let mut b = micros.to_le_bytes().to_vec();
            b.extend_from_slice(&zone.to_le_bytes());
            Image::Bytes(b)
        }
        // `Interval`, attlen 16: int64 time, int32 day, int32 month. So
        // `1 day` and `24 hours` differ.
        "interval" => {
            let iv = crate::Interval::from_bson(
                &crate::cast_value(v.clone(), "interval").map_err(|_| refused())?,
            )
            .ok_or_else(refused)?;
            let mut b = iv.micros.to_le_bytes().to_vec();
            b.extend_from_slice(&iv.days.to_le_bytes());
            b.extend_from_slice(&iv.months.to_le_bytes());
            Image::Bytes(b)
        }
        // `NameData`, attlen 64: the name NUL-padded to NAMEDATALEN.
        "name" => match v {
            Bson::String(s) => {
                let mut b = s.as_bytes().to_vec();
                b.resize(64, 0);
                Image::Bytes(b)
            }
            _ => return Err(refused()),
        },
        // `CharGetDatum`: one byte.
        "\"char\"" => {
            let t = crate::hashfn::text_of(v, "\"char\"").map_err(|_| refused())?;
            Image::ByValue(u64::from(t.bytes().next().unwrap_or(0)))
        }
        // Fixed-length by reference: attlen 6 and 8, the address bytes.
        "macaddr" | "macaddr8" => {
            let t = crate::hashfn::text_of(v, ty).map_err(|_| refused())?;
            Image::Bytes(crate::hashfn::hex_bytes(&t).map_err(|_| refused())?)
        }
        // A varlena `inet_struct`: family, bits, then the address.
        "inet" | "cidr" => {
            let t = crate::hashfn::text_of(v, ty).map_err(|_| refused())?;
            Image::Bytes(crate::hashfn::inet_bytes(&t).map_err(|_| refused())?)
        }
        // `ItemPointerData`, attlen 6: `bi_hi`, `bi_lo`, `ip_posid`.
        "tid" => {
            let n = match crate::cast_value(v.clone(), "tid").map_err(|_| refused())? {
                Bson::Int64(n) => n,
                Bson::Int32(n) => i64::from(n),
                _ => return Err(refused()),
            };
            let (block, offset) = ((n >> 16) as u32, (n & 0xffff) as u16);
            let mut b = ((block >> 16) as u16).to_le_bytes().to_vec();
            b.extend_from_slice(&(block as u16).to_le_bytes());
            b.extend_from_slice(&offset.to_le_bytes());
            Image::Bytes(b)
        }
        // `LSNGetDatum`: the uint64 position.
        "pg_lsn" => Image::ByValue(
            crate::systypes::lsn_of(v)
                .or_else(|| crate::systypes::lsn_of(&crate::cast_value(v.clone(), "pg_lsn").ok()?))
                .ok_or_else(refused)?,
        ),
        "numeric" => {
            let text = crate::numeric::numeric_text(v)
                .or_else(|| int(v).map(|i| i.to_string()))
                .ok_or_else(refused)?;
            Image::Bytes(numeric_image(&text).ok_or_else(refused)?)
        }
        // `Cash` is an int64 passed by value (`CashGetDatum`).
        "money" => Image::ByValue(crate::money::cents_of(v).ok_or_else(refused)? as u64),
        // A `VarBit` varlena: the int32 bit count as it lies in memory, then
        // the bits packed MSB-first, the pad bits zero.
        t if crate::bits::is_bit_type(t) => match v {
            Bson::String(s) => {
                let mut b = crate::bits::to_wire(s);
                let n = i32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                b[..4].copy_from_slice(&n.to_le_bytes());
                Image::Bytes(b)
            }
            _ => return Err(refused()),
        },
        t if t.ends_with("[]") => {
            let elem = canonical(t.trim_end_matches("[]"));
            Image::Bytes(array_image(v, &elem, rows).ok_or_else(refused)?)
        }
        "jsonb" => {
            let t = crate::hashfn::text_of(v, "jsonb").map_err(|_| refused())?;
            let j = crate::json::parse(&t).map_err(|_| refused())?;
            Image::Bytes(jsonb_image(&j).ok_or_else(refused)?)
        }
        t if range_oid(t).is_some() => Image::Bytes(range_image(v, t, rows).ok_or_else(refused)?),
        t if multirange_oid(t).is_some() => {
            Image::Bytes(multirange_image(v, t, rows).ok_or_else(refused)?)
        }
        t if crate::user_composite_fields(t).is_some() => {
            Image::Bytes(composite_image(v, t, rows).ok_or_else(refused)?)
        }
        "record" => Image::Bytes(anonymous_image(v, rows).ok_or_else(refused)?),
        // An `unknown` field (a bare literal in `row(1, 'a')`) is a cstring,
        // attlen -2, which `record_image_cmp` has no case for.
        "unknown" => {
            return Err(Error::Sqlstate(
                "XX000",
                "unexpected attlen: -2".to_string(),
            ))
        }
        _ => return Err(refused()),
    })
}

/// A fixed-length element type's `pg_type` facts: `(oid, typlen,
/// typalign)`. Its stored bytes are the low `typlen` bytes of its Datum.
fn fixed_element(ty: &str) -> Option<(u32, usize, usize)> {
    Some(match ty {
        "bool" => (16, 1, 1),
        "\"char\"" => (18, 1, 1),
        "int2" => (21, 2, 2),
        "int4" => (23, 4, 4),
        "int8" => (20, 8, 8),
        "oid" => (26, 4, 4),
        "float4" => (700, 4, 4),
        "float8" => (701, 8, 8),
        "money" => (790, 8, 8),
        "date" => (1082, 4, 4),
        "time" | "time without time zone" => (1083, 8, 8),
        "timestamp" | "timestamp without time zone" => (1114, 8, 8),
        "timestamptz" | "timestamp with time zone" => (1184, 8, 8),
        "pg_lsn" => (3220, 8, 8),
        _ => return None,
    })
}

/// A fixed-length by-reference element type's `pg_type` facts: `(oid,
/// typlen, typalign)`. Its stored bytes are its whole image.
fn fixed_byref_element(ty: &str) -> Option<(u32, usize, usize)> {
    Some(match ty {
        "name" => (19, 64, 1),
        "tid" => (27, 6, 2),
        "macaddr8" => (774, 8, 4),
        "macaddr" => (829, 6, 4),
        "interval" => (1186, 16, 8),
        "timetz" | "time with time zone" => (1266, 12, 8),
        "uuid" => (2950, 16, 1),
        _ => return None,
    })
}

/// One fixed-length element as it lies in an array or range: the low
/// `len` bytes of its Datum, native (little-endian) order.
fn fixed_bytes(v: &Bson, ty: &str, len: usize, rows: &RowTypes) -> Option<Vec<u8>> {
    match image(v, ty, rows).ok()? {
        Image::ByValue(w) => Some(w.to_le_bytes()[..len].to_vec()),
        Image::Bytes(b) if b.len() == len && fixed_byref_element(ty).is_some() => Some(b),
        Image::Bytes(_) => None,
    }
}

fn pad_to(out: &mut Vec<u8>, base: usize, align: usize) {
    while !(base + out.len()).is_multiple_of(align) {
        out.push(0);
    }
}

/// An `ArrayType`'s varlena data (`array.h`): `ndim`, `dataoffset` (0
/// without a NULL, else the offset of the data with the bitmap), the
/// element type's oid, each dimension's length then each lower bound, the
/// NULL bitmap (a set bit is a present element, LSB first), padding to
/// MAXALIGN, then the present elements, each at its type's alignment.
/// A varlena element keeps the 4-byte header `array_in` and `ARRAY[]` give
/// it (`(size << 2)`, little-endian), measured on PostgreSQL 15.19:
/// `row('{b}'::text[]) *< row('{<63 a>}'::text[])` is false. So does a
/// range, multirange or composite element: `range_serialize`,
/// `make_multirange` and `heap_form_tuple` build each with a 4-byte header.
fn array_image(v: &Bson, elem: &str, rows: &RowTypes) -> Option<Vec<u8>> {
    let (oid, len, align) = match fixed_element(elem).or_else(|| fixed_byref_element(elem)) {
        Some(f) => f,
        None => (varlena_oid(elem)?, 0, varlena_align(elem)?),
    };
    let dims = crate::arrays::dim_lengths(&crate::arrays::strip(v));
    let lbs = crate::arrays::lower_bounds(v);
    let items = if dims.is_empty() {
        Vec::new()
    } else {
        crate::arrays::flatten(v)
    };
    let nitems = items.len();
    let has_nulls = items.iter().any(|i| matches!(i, Bson::Null));
    let ndim = dims.len();
    // Offsets are from the start of the ArrayType, its 4-byte length word
    // included, which the image leaves out.
    let maxalign = |n: usize| n.div_ceil(8) * 8;
    let bitmap = if has_nulls { nitems.div_ceil(8) } else { 0 };
    let data_offset = maxalign(16 + 8 * ndim + bitmap);
    let mut out = Vec::new();
    out.extend((ndim as i32).to_le_bytes());
    out.extend((if has_nulls { data_offset as i32 } else { 0 }).to_le_bytes());
    out.extend(oid.to_le_bytes());
    for d in &dims {
        out.extend((*d as i32).to_le_bytes());
    }
    for i in 0..ndim {
        out.extend((lbs.get(i).copied().unwrap_or(1) as i32).to_le_bytes());
    }
    if has_nulls {
        let mut bits = vec![0u8; bitmap];
        for (i, it) in items.iter().enumerate() {
            if !matches!(it, Bson::Null) {
                bits[i / 8] |= 1 << (i % 8);
            }
        }
        out.extend(bits);
    }
    out.resize(data_offset - 4, 0);
    for it in items.iter().filter(|i| !matches!(i, Bson::Null)) {
        pad_to(&mut out, 4, align);
        if len == 0 {
            let Image::Bytes(data) = image(it, elem, rows).ok()? else {
                return None;
            };
            out.extend((((data.len() + 4) as u32) << 2).to_le_bytes());
            out.extend(data);
        } else {
            out.extend(fixed_bytes(it, elem, len, rows)?);
        }
    }
    Some(out)
}

const HEAP_HASNULL: u16 = 0x0001;
const HEAP_HASVARWIDTH: u16 = 0x0002;

/// A named composite's datum, its 4-byte length word left out: the
/// `HeapTupleHeaderData` `heap_form_tuple` builds (`heaptuple.c`) --
/// `datum_typmod` -1, `datum_typeid` the type's oid, `t_ctid` invalid
/// (block `0xFFFFFFFF`, offset 0), `t_infomask2` the attribute count,
/// `t_infomask` `HEAP_HASNULL` / `HEAP_HASVARWIDTH`, `t_hoff` -- then the
/// NULL bitmap (a set bit is a present field), padding to MAXALIGN, and
/// the fields as `heap_fill_tuple` lays them: a by-value or fixed-length
/// field at its alignment, a varlena of at most 126 data bytes with a
/// 1-byte header and no alignment, a longer one aligned with its 4-byte
/// header. Offsets count from the tuple's start. A type with a dropped
/// attribute keeps its slot: `t_infomask2` counts it, and the NULL bitmap
/// always marks it absent, as `heap_form_tuple` builds the value from the
/// type's whole `TupleDesc` (measured on PostgreSQL 15.20).
fn composite_image(v: &Bson, ty: &str, rows: &RowTypes) -> Option<Vec<u8>> {
    let oid = crate::user_composite_oid(ty)?;
    let defs = crate::user_composite_fields(ty)?;
    let fields = crate::record_fields(v)?;
    if fields.len() != defs.len() {
        return None;
    }
    let (attnums, natts) = match crate::user_composite_slots(ty) {
        Some((attnums, natts)) if attnums.len() == fields.len() => (attnums, natts),
        Some(_) => return None,
        None => ((1..=fields.len()).collect(), fields.len()),
    };
    let types: Vec<String> = defs.iter().map(|(_, t)| canonical(t)).collect();
    tuple_image(fields, &types, (&attnums, natts), (oid as u32, -1), rows)
}

/// An anonymous record's datum: a named composite's layout with
/// `datum_typeid` `record` (2249) and its row type's typmod. A field with
/// no name of its own is `f1`, `f2`, ... (`transformRowExpr`). `None` when
/// the row type is not known ([`RowTypes`]).
fn anonymous_image(v: &Bson, rows: &RowTypes) -> Option<Vec<u8>> {
    const RECORDOID: u32 = 2249;
    let fields = crate::record_fields(v)?;
    let types: Vec<String> = record_field_types(v)?
        .iter()
        .map(|t| canonical(t))
        .collect();
    let names = crate::record_names(v)
        .unwrap_or_else(|| (1..=fields.len()).map(|i| format!("f{i}")).collect());
    if types.len() != fields.len()
        || names.len() != fields.len()
        || !types.iter().all(|t| settled(t))
    {
        return None;
    }
    let attnums: Vec<usize> = (1..=fields.len()).collect();
    let typmod = rows.typmod(names, types.clone());
    tuple_image(
        fields,
        &types,
        (&attnums, fields.len()),
        (RECORDOID, typmod),
        rows,
    )
}

/// The tuple `heap_form_tuple` builds of `fields`, whose types are `types`:
/// `attnums` are their attribute numbers among the type's `natts`, and
/// `typeid` and `typmod` the datum's own (see [`composite_image`]).
fn tuple_image(
    fields: &[Bson],
    types: &[String],
    (attnums, natts): (&[usize], usize),
    (typeid, typmod): (u32, i32),
    rows: &RowTypes,
) -> Option<Vec<u8>> {
    let has_nulls = natts > fields.len() || fields.iter().any(|f| matches!(f, Bson::Null));
    let bitmap = if has_nulls { natts.div_ceil(8) } else { 0 };
    let hoff = (23 + bitmap).div_ceil(8) * 8;
    let mut data: Vec<u8> = Vec::new();
    let mut infomask = if has_nulls { HEAP_HASNULL } else { 0 };
    for (f, t) in fields.iter().zip(types) {
        if matches!(f, Bson::Null) {
            continue;
        }
        if let Some((_, len, align)) = fixed_element(t).or_else(|| fixed_byref_element(t)) {
            pad_to(&mut data, hoff, align);
            data.extend(fixed_bytes(f, t, len, rows)?);
            continue;
        }
        // A cstring (attlen -2): its bytes and the closing NUL, unaligned.
        if t == "unknown" {
            infomask |= HEAP_HASVARWIDTH;
            data.extend(crate::value_text(f).into_bytes());
            data.push(0);
            continue;
        }
        let align = varlena_align(t)?;
        let Image::Bytes(b) = image(f, t, rows).ok()? else {
            return None;
        };
        infomask |= HEAP_HASVARWIDTH;
        if b.len() < 0x7f {
            data.push((((b.len() + 1) as u8) << 1) | 1);
        } else {
            pad_to(&mut data, hoff, align);
            data.extend((((b.len() + 4) as u32) << 2).to_le_bytes());
        }
        data.extend(b);
    }
    let mut out = Vec::with_capacity(hoff + data.len());
    out.extend(typmod.to_le_bytes());
    out.extend(typeid.to_le_bytes());
    out.extend([0xff, 0xff, 0xff, 0xff, 0, 0]);
    out.extend((natts as u16).to_le_bytes());
    out.extend(infomask.to_le_bytes());
    out.push(hoff as u8);
    if has_nulls {
        let mut bits = vec![0u8; bitmap];
        for (f, n) in fields.iter().zip(attnums) {
            if !matches!(f, Bson::Null) {
                let i = n.checked_sub(1)?;
                *bits.get_mut(i / 8)? |= 1 << (i % 8);
            }
        }
        out.extend(bits);
    }
    out.resize(hoff - 4, 0);
    out.extend(data);
    Some(out)
}

/// The `typalign` of a varlena field type whose image `image` models.
fn varlena_align(t: &str) -> Option<usize> {
    if let Some(elem) = t.strip_suffix("[]") {
        let elem = canonical(elem);
        let double = fixed_element(&elem)
            .or_else(|| fixed_byref_element(&elem))
            .is_some_and(|(_, _, a)| a == 8);
        return Some(if double { 8 } else { 4 });
    }
    if varlena_element(t).is_some() || crate::bits::is_bit_type(t) {
        return Some(4);
    }
    if t == "record" || crate::user_composite_fields(t).is_some() {
        return Some(8);
    }
    // A range or multirange is double-aligned when its subtype is, else
    // int-aligned (`DefineRange`).
    let range = if multirange_oid(t).is_some() {
        crate::range::multirange_member(t)?
    } else {
        t.to_string()
    };
    range_oid(&range)?;
    let (elem, _) = crate::range::range_element(&range)?;
    Some(if subtype_align(&canonical(&elem))? == 8 {
        8
    } else {
        4
    })
}

/// A type's `typalign`, for a type whose image `image` models.
fn subtype_align(t: &str) -> Option<usize> {
    match fixed_element(t).or_else(|| fixed_byref_element(t)) {
        Some((_, _, align)) => Some(align),
        None => varlena_align(t),
    }
}

/// The `pg_type` oid of a varlena type whose image `image` models: an
/// element type of [`varlena_element`], a range or multirange, a named
/// composite, or `record`.
fn varlena_oid(t: &str) -> Option<u32> {
    if t == "record" {
        return Some(2249);
    }
    varlena_element(t)
        .or_else(|| range_oid(t))
        .or_else(|| multirange_oid(t))
        .or_else(|| u32::try_from(crate::user_composite_oid(t)?).ok())
}

/// The `pg_type` oid of a varlena element type with int alignment whose
/// image `image` models.
fn varlena_element(ty: &str) -> Option<u32> {
    Some(match ty {
        "bytea" => 17,
        "text" => 25,
        "bpchar" => 1042,
        "varchar" => 1043,
        "numeric" => 1700,
        "cidr" => 650,
        "inet" => 869,
        "jsonb" => 3802,
        "json" => 114,
        "xml" => 142,
        _ => return None,
    })
}

const JB_FSCALAR: u32 = 0x1000_0000;
const JB_FOBJECT: u32 = 0x2000_0000;
const JB_FARRAY: u32 = 0x4000_0000;
const JENTRY_ISNUMERIC: u32 = 0x1000_0000;
const JENTRY_ISBOOL_FALSE: u32 = 0x2000_0000;
const JENTRY_ISBOOL_TRUE: u32 = 0x3000_0000;
const JENTRY_ISNULL: u32 = 0x4000_0000;
const JENTRY_ISCONTAINER: u32 = 0x5000_0000;
const JENTRY_HAS_OFF: u32 = 0x8000_0000;
const JB_OFFSET_STRIDE: usize = 32;

/// A jsonb's varlena data as `convertToJsonb` lays it out (`jsonb_util.c`):
/// a `JsonbContainer` -- the header word (count and `JB_F*` flags), one
/// `JEntry` per child (an object's keys first, then its values), then the
/// children's data. A raw scalar is a one-element array flagged
/// `JB_FSCALAR`. Object keys are sorted by length, then bytes, the last of
/// a duplicate kept. A numeric child is padded to int alignment and stored
/// as its whole varlena (4-byte header included); a nested container is
/// padded likewise. Every `JB_OFFSET_STRIDE`th `JEntry` holds the end
/// offset (`JENTRY_HAS_OFF`), the others the child's length, padding
/// included.
fn jsonb_image(j: &crate::json::Json) -> Option<Vec<u8>> {
    use crate::json::Json;
    let mut out = Vec::new();
    match j {
        Json::Array(_) | Json::Object(_) => jsonb_container(j, &mut out)?,
        scalar => jsonb_children(JB_FARRAY | JB_FSCALAR, &[scalar], &mut out)?,
    }
    Some(out)
}

fn jsonb_container(j: &crate::json::Json, out: &mut Vec<u8>) -> Option<()> {
    use crate::json::Json;
    match j {
        Json::Array(items) => {
            let items: Vec<&Json> = items.iter().collect();
            jsonb_children(JB_FARRAY, &items, out)
        }
        Json::Object(pairs) => {
            let mut kept: Vec<(&String, &Json)> = Vec::new();
            for (k, v) in pairs {
                match kept.iter_mut().find(|(e, _)| *e == k) {
                    Some(slot) => slot.1 = v,
                    None => kept.push((k, v)),
                }
            }
            kept.sort_by(|x, y| x.0.len().cmp(&y.0.len()).then_with(|| x.0.cmp(y.0)));
            let keys: Vec<Json> = kept.iter().map(|(k, _)| Json::Str((*k).clone())).collect();
            let children: Vec<&Json> = keys.iter().chain(kept.iter().map(|(_, v)| *v)).collect();
            jsonb_children(JB_FOBJECT, &children, out)
        }
        _ => None,
    }
}

/// Writes a container header with `flags`, then `children`' JEntries and
/// data. `out` is already int-aligned relative to the jsonb's start.
fn jsonb_children(flags: u32, children: &[&crate::json::Json], out: &mut Vec<u8>) -> Option<()> {
    use crate::json::Json;
    let count = if flags & JB_FOBJECT != 0 {
        children.len() / 2
    } else {
        children.len()
    };
    out.extend((flags | count as u32).to_le_bytes());
    let entries_at = out.len();
    out.resize(entries_at + 4 * children.len(), 0);
    let mut total = 0usize;
    for (i, child) in children.iter().enumerate() {
        let start = out.len();
        let kind = match child {
            Json::Null => JENTRY_ISNULL,
            Json::Bool(false) => JENTRY_ISBOOL_FALSE,
            Json::Bool(true) => JENTRY_ISBOOL_TRUE,
            Json::Str(s) => {
                out.extend(s.as_bytes());
                0
            }
            Json::Number(n) => {
                pad_to(out, 0, 4);
                let text = crate::json::normalise_number(n);
                let data = numeric_image(&text)?;
                out.extend((((data.len() + 4) as u32) << 2).to_le_bytes());
                out.extend(data);
                JENTRY_ISNUMERIC
            }
            Json::Array(_) | Json::Object(_) => {
                pad_to(out, 0, 4);
                jsonb_container(child, out)?;
                JENTRY_ISCONTAINER
            }
        };
        total += out.len() - start;
        let meta = if i % JB_OFFSET_STRIDE == 0 {
            kind | total as u32 | JENTRY_HAS_OFF
        } else {
            kind | (out.len() - start) as u32
        };
        out[entries_at + 4 * i..entries_at + 4 * i + 4].copy_from_slice(&meta.to_le_bytes());
    }
    Some(())
}

/// The built-in range types and their `pg_type` oids.
const RANGE_TYPES: &[(&str, u32)] = &[
    ("int4range", 3904),
    ("numrange", 3906),
    ("tsrange", 3908),
    ("tstzrange", 3910),
    ("daterange", 3912),
    ("int8range", 3926),
];

/// A range type's oid: a built-in one, or one `CREATE TYPE ... AS RANGE`
/// made.
fn range_oid(ty: &str) -> Option<u32> {
    match RANGE_TYPES.iter().find(|(n, _)| *n == ty) {
        Some((_, oid)) => Some(*oid),
        None => u32::try_from(crate::user_range_oid(ty)?).ok(),
    }
}

/// A multirange type's oid: a built-in one, or the one made beside a user
/// range.
fn multirange_oid(ty: &str) -> Option<u32> {
    match MULTIRANGE_TYPES.iter().find(|(n, _)| *n == ty) {
        Some((_, oid)) => Some(*oid),
        None => u32::try_from(crate::user_multirange_oid(ty)?).ok(),
    }
}

/// A `RangeType`'s varlena data (`range_serialize`): the range type's oid,
/// each finite bound as `datum_write` lays it (a by-value or fixed-length
/// bound at its subtype's alignment; a varlena one of at most 126 data
/// bytes with a one-byte short header, unaligned; a longer one aligned with
/// its 4-byte header), then the flags byte (`EMPTY` 0x01, `LB_INC` 0x02,
/// `UB_INC` 0x04, `LB_INF` 0x08, `UB_INF` 0x10).
fn range_image(v: &Bson, ty: &str, rows: &RowTypes) -> Option<Vec<u8>> {
    let oid = range_oid(ty)?;
    let Bson::String(text) = v else { return None };
    let r = crate::range::parse_stored(text).ok()?;
    let mut out = oid.to_le_bytes().to_vec();
    let flags = range_bounds(&r, ty, &mut out, rows)?;
    out.push(flags);
    Some(out)
}

/// Appends `r`'s finite bounds as `range_serialize` lays them after the
/// range's oid (`out` holds that oid, so it is 4 bytes past the varlena
/// header), and returns the flags byte.
fn range_bounds(
    r: &crate::range::Range,
    ty: &str,
    out: &mut Vec<u8>,
    rows: &RowTypes,
) -> Option<u8> {
    let (elem, _) = crate::range::range_element(ty)?;
    let elem = canonical(&elem);
    let mut flags = 0u8;
    if r.empty {
        return Some(0x01);
    }
    for (bound, inc, inc_flag, inf_flag) in [
        (&r.lower, r.lower_inc, 0x02, 0x08),
        (&r.upper, r.upper_inc, 0x04, 0x10),
    ] {
        let Some(b) = bound else {
            flags |= inf_flag;
            continue;
        };
        if inc {
            flags |= inc_flag;
        }
        if let Some((_, len, align)) = fixed_element(&elem).or_else(|| fixed_byref_element(&elem)) {
            let value = match elem.as_str() {
                "int4" | "int8" => Bson::Int64(b.parse().ok()?),
                "date" => Bson::String(b.clone()),
                "timestamp" | "timestamptz" => {
                    crate::cast_value(Bson::String(b.clone()), "timestamp").ok()?
                }
                _ => crate::cast_value(Bson::String(b.clone()), &elem).ok()?,
            };
            pad_to(out, 4, align);
            out.extend(fixed_bytes(&value, &elem, len, rows)?);
            continue;
        }
        let data = if elem == "numeric" {
            numeric_image(b)?
        } else {
            let value = crate::cast_value(Bson::String(b.clone()), &elem).ok()?;
            match image(&value, &elem, rows).ok()? {
                Image::Bytes(d) => d,
                Image::ByValue(_) => return None,
            }
        };
        if data.len() < 0x7f {
            out.push((((data.len() + 1) << 1) | 1) as u8);
        } else {
            pad_to(out, 4, varlena_align(&elem)?);
            out.extend((((data.len() + 4) as u32) << 2).to_le_bytes());
        }
        out.extend(data);
    }
    Some(flags)
}

/// The built-in multirange types and their `pg_type` oids.
const MULTIRANGE_TYPES: &[(&str, u32)] = &[
    ("int4multirange", 4451),
    ("nummultirange", 4532),
    ("tsmultirange", 4533),
    ("tstzmultirange", 4534),
    ("datemultirange", 4535),
    ("int8multirange", 4536),
];

/// A `MultirangeType`'s varlena data (`make_multirange` and
/// `write_multirange_data` in `multirangetypes.c`): the multirange type's
/// oid, the range count, one uint32 item for every range but the first
/// (every `MULTIRANGE_ITEM_OFFSET_STRIDE`th the offset of its bounds with
/// `MULTIRANGE_ITEM_OFF_BIT`, the others the length of the previous
/// range's), one flags byte per range, padding to the element type's
/// alignment, then each range's bounds as `range_serialize` wrote them
/// (without its header, oid and flags), each padded to that alignment.
fn multirange_image(v: &Bson, ty: &str, rows: &RowTypes) -> Option<Vec<u8>> {
    const STRIDE: usize = 4;
    const OFF_BIT: u32 = 0x8000_0000;
    let oid = multirange_oid(ty)?;
    let Bson::String(text) = v else { return None };
    let member = crate::range::multirange_member(ty)?;
    let (elem, _) = crate::range::range_element(&member)?;
    let align = subtype_align(&canonical(&elem))?;
    let members = crate::range::multirange_from_text(text, ty).ok()?;
    let n = members.len();
    let mut bounds: Vec<Vec<u8>> = Vec::with_capacity(n);
    let mut flags = Vec::with_capacity(n);
    for r in &members {
        // The bounds as they lie in the range, 8 bytes past its start
        // (varlena header and oid), which keeps their alignment.
        let mut b = vec![0u8; 4];
        flags.push(range_bounds(r, &member, &mut b, rows)?);
        bounds.push(b.split_off(4));
    }
    let mut out = oid.to_le_bytes().to_vec();
    out.extend((n as u32).to_le_bytes());
    let items_at = out.len();
    out.resize(items_at + 4 * n.saturating_sub(1), 0);
    out.extend(&flags);
    pad_to(&mut out, 4, align);
    let begin = out.len();
    let mut prev = 0u32;
    for (i, b) in bounds.iter().enumerate() {
        let at = (out.len() - begin) as u32;
        if i > 0 {
            let item = if i % STRIDE != 0 {
                at - prev
            } else {
                at | OFF_BIT
            };
            out[items_at + 4 * (i - 1)..items_at + 4 * i].copy_from_slice(&item.to_le_bytes());
            prev = at;
        }
        out.extend(b);
        let len = b.len().div_ceil(align) * align;
        out.resize(begin + at as usize + len, 0);
    }
    Some(out)
}

/// A numeric's varlena data as `make_result` lays it out: the short
/// format's one 16-bit header, or the long format's sign-and-scale word and
/// weight, then the base-10000 digits, each a native (little-endian) int16,
/// leading and trailing zero digits stripped.
fn numeric_image(text: &str) -> Option<Vec<u8>> {
    const SHORT: u16 = 0x8000;
    match text {
        "NaN" => return Some(0xC000u16.to_le_bytes().to_vec()),
        "Infinity" => return Some(0xD000u16.to_le_bytes().to_vec()),
        "-Infinity" => return Some(0xF000u16.to_le_bytes().to_vec()),
        _ => {}
    }
    let (neg, body) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let (int_part, frac_part) = body.split_once('.').unwrap_or((body, ""));
    if !int_part
        .bytes()
        .chain(frac_part.bytes())
        .all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let dscale = frac_part.len();
    let int_part = int_part.trim_start_matches('0');
    let int_groups = int_part.len().div_ceil(4);
    let mut digits_text = format!("{:0>w$}", int_part, w = int_groups * 4);
    digits_text.push_str(frac_part);
    while digits_text.len() % 4 != 0 {
        digits_text.push('0');
    }
    let mut digits: Vec<i16> = digits_text
        .as_bytes()
        .chunks(4)
        .map(|c| std::str::from_utf8(c).ok()?.parse().ok())
        .collect::<Option<_>>()?;
    let mut weight = i64::try_from(int_groups).ok()? - 1;
    let lead = digits.iter().take_while(|d| **d == 0).count();
    digits.drain(..lead);
    weight -= i64::try_from(lead).ok()?;
    while digits.last() == Some(&0) {
        digits.pop();
    }
    let neg = neg && !digits.is_empty();
    if digits.is_empty() {
        weight = 0;
    }
    let mut out = Vec::with_capacity(4 + 2 * digits.len());
    if dscale <= 0x3F && (-64..=63).contains(&weight) {
        let header = SHORT
            | if neg { 0x2000 } else { 0 }
            | (u16::try_from(dscale).ok()? << 7)
            | if weight < 0 { 0x0040 } else { 0 }
            | (weight as u16 & 0x003F);
        out.extend(header.to_le_bytes());
    } else {
        let sign_dscale = if neg { 0x4000 } else { 0 } | (u16::try_from(dscale).ok()? & 0x3FFF);
        out.extend(sign_dscale.to_le_bytes());
        out.extend(i16::try_from(weight).ok()?.to_le_bytes());
    }
    for d in digits {
        out.extend(d.to_le_bytes());
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::{
        array_image, composite_image, jsonb_image, multirange_image, numeric_image, RowTypes,
    };

    fn jsonb(text: &str) -> Vec<u8> {
        jsonb_image(&crate::json::parse(text).unwrap()).unwrap()
    }

    /// `convertToJsonb`'s layout, read off `jsonb_send`-free images: a raw
    /// scalar is a one-element array, keys sort by length then bytes, and
    /// a numeric is padded to int alignment with its 4-byte header kept.
    #[test]
    fn jsonb_images_follow_convert_to_jsonb() {
        // true: [FSCALAR|FARRAY|1][BOOL_TRUE|HAS_OFF|0]
        assert_eq!(
            jsonb("true"),
            [0x5000_0001u32, 0xB000_0000]
                .iter()
                .flat_map(|w| w.to_le_bytes())
                .collect::<Vec<_>>()
        );
        // {"bb":null,"a":"x"}: keys a, bb; then values "x", null.
        let mut want: Vec<u8> = [0x2000_0002u32, 0x8000_0001, 2, 0x0000_0001, 0x4000_0000]
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect();
        want.extend(b"abbx");
        assert_eq!(jsonb(r#"{"bb":null,"a":"x"}"#), want);
        // ["a",1]: the numeric is padded from offset 1 to 4.
        let img = jsonb(r#"["a",1]"#);
        assert_eq!(&img[8..12], &(0x1000_0000u32 | (3 + 4 + 4)).to_le_bytes());
        assert_eq!(&img[12..16], b"a\0\0\0");
        // 1 and 1.0 differ in display scale.
        assert_ne!(jsonb("1"), jsonb("1.0"));
        assert_eq!(jsonb("1e0"), jsonb("1"));
    }

    /// `make_multirange`'s layout for `{[1,3),[5,6)}`: oid, count, one
    /// item (the first range's bounds' length), the two flags bytes padded
    /// to int alignment, then each range's two int4 bounds.
    #[test]
    fn multirange_images_follow_make_multirange() {
        let img = multirange_image(
            &bson::Bson::String("{[1,3),[5,6)}".into()),
            "int4multirange",
            &RowTypes::default(),
        )
        .unwrap();
        let mut want: Vec<u8> = [4451u32, 2, 8]
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect();
        want.extend([0x02, 0x02, 0, 0]);
        want.extend([1u32, 3, 5, 6].iter().flat_map(|w| w.to_le_bytes()));
        assert_eq!(img, want);
    }

    /// An array of ranges: the int4range oid as its element type, then the
    /// element with the 4-byte header `range_serialize` gave it -- the
    /// range's oid, its two int4 bounds and the flags byte.
    #[test]
    fn range_array_elements_keep_their_header() {
        let v = bson::Bson::Array(vec![bson::Bson::String("[1,3)".into())]);
        let img = array_image(&v, "int4range", &RowTypes::default()).unwrap();
        let mut want: Vec<u8> = [1i32, 0, 3904, 1, 1]
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect();
        want.extend((((4 + 13) as u32) << 2).to_le_bytes());
        want.extend([3904u32, 1, 3].iter().flat_map(|w| w.to_le_bytes()));
        want.push(0x02);
        assert_eq!(img, want);
    }

    /// The bytes `make_result`'s short format lays out for each value on a
    /// little-endian machine (`numeric.c`'s NUMERIC_SHORT header bits).
    #[test]
    fn numeric_images_follow_make_result() {
        // 1.0: weight 0, dscale 1, one digit 1.
        assert_eq!(numeric_image("1.0"), Some(vec![0x80, 0x80, 1, 0]));
        // 1.00: dscale 2, the same digit.
        assert_eq!(numeric_image("1.00"), Some(vec![0x00, 0x81, 1, 0]));
        // 0: no digits.
        assert_eq!(numeric_image("0"), Some(vec![0x00, 0x80]));
        // -12345.6: weight 1, digits 1 2345 6000, negative, dscale 1.
        assert_eq!(
            numeric_image("-12345.6"),
            Some(vec![0x81, 0xA0, 1, 0, 0x29, 0x09, 0x70, 0x17])
        );
        // 0.0001: weight -1, digit 1.
        assert_eq!(numeric_image("0.0001"), Some(vec![0x7F, 0x82, 1, 0]));
    }
    #[test]
    fn composite_images_keep_a_dropped_attribute_slot() {
        // `create type cx as (a int, b int, c text); alter type cx drop
        // attribute b`: attnums 1 and 3, natts 3.
        crate::set_user_composites(vec![(
            "cx".to_string(),
            90001,
            vec![
                ("a".to_string(), "int4".to_string()),
                ("c".to_string(), "text".to_string()),
            ],
        )]);
        crate::defer_user_composite_slots(|| {
            [("cx".to_string(), (vec![1, 3], 3))].into_iter().collect()
        });
        let record = |a: bson::Bson| {
            bson::Bson::Document(bson::doc! {
                crate::RECORD_KEY: [a, "a"],
            })
        };
        let full =
            composite_image(&record(bson::Bson::Int32(1)), "cx", &RowTypes::default()).unwrap();
        // t_infomask2 counts three attributes; HEAP_HASNULL | HEAP_HASVARWIDTH.
        assert_eq!(&full[14..16], &3u16.to_le_bytes());
        assert_eq!(&full[16..18], &3u16.to_le_bytes());
        // t_hoff 24, and the bitmap marks attnums 1 and 3 only.
        assert_eq!(full[18], 24);
        assert_eq!(full[19], 0b101);
        let null_a =
            composite_image(&record(bson::Bson::Null), "cx", &RowTypes::default()).unwrap();
        assert_eq!(null_a[19], 0b100);
        // So `row(null, 'a')::cx` images below `row(1, 'a')::cx`.
        assert!(null_a < full);
    }

    /// An anonymous record is `record` (2249) with its row type's typmod.
    /// Records of one row type share it, so their fields order them; two
    /// row types are never equal, and their order is the session's to say,
    /// so it is refused, as is a row type that may carry a typmod.
    #[test]
    fn anonymous_records_compare_within_a_row_type() {
        use super::compare;
        use bson::{doc, Bson};
        let rec = |fields: Vec<Bson>, types: Vec<&str>| {
            Bson::Document(doc! {
                crate::RECORD_KEY: fields,
                crate::RECORD_TYPES_KEY: types,
            })
        };
        let ints = |a: i32, b: i32| rec(vec![a.into(), b.into()], vec!["int4", "int4"]);
        let outer = |v: Bson| rec(vec![v], vec!["record"]);
        let go = |op: &str, a: &Bson, b: &Bson| compare(op, a, b);

        let img = super::anonymous_image(&ints(1, 2), &RowTypes::default()).unwrap();
        assert_eq!(&img[..8], [0, 0, 0, 0, 0xc9, 0x08, 0, 0]);

        let (a, b) = (outer(ints(1, 2)), outer(ints(1, 3)));
        assert_eq!(go("*=", &a, &a).unwrap(), Bson::Boolean(true));
        assert_eq!(go("*<", &a, &b).unwrap(), Bson::Boolean(true));

        let other = outer(rec(vec![1.into(), true.into()], vec!["int4", "bool"]));
        assert_eq!(go("*=", &a, &other).unwrap(), Bson::Boolean(false));
        assert!(go("*<", &a, &other).is_err());
        // One record deeper, a tuple's length byte comes before its typmod:
        // `(int4, bool)` is the shorter, whichever was blessed first
        // (PostgreSQL 15.20). `(int4, date)` is as long as `(int4, int4)`,
        // so there the typmods decide.
        let (deep, shorter) = (outer(a.clone()), outer(other));
        assert_eq!(go("*<", &deep, &shorter).unwrap(), Bson::Boolean(false));
        assert_eq!(go("*<", &shorter, &deep).unwrap(), Bson::Boolean(true));
        let date = rec(vec![1.into(), "2000-01-03".into()], vec!["int4", "date"]);
        assert!(go("*<", &deep, &outer(outer(date))).is_err());

        let text = outer(rec(vec!["a".into()], vec!["text"]));
        assert!(go("*=", &text, &text).is_err());
    }

    /// `make_row_comparison_op` over two ROW constructors whose fields are
    /// records: `*=` ANDs the pairs' `record_image_eq` (a false decides
    /// past a NULL), `*<>` ORs their `record_image_ne`, and an ordering
    /// operator is a RowCompareExpr, NULL at the first pair holding a NULL
    /// and decided by the first unequal pair before it (RP-1174).
    #[test]
    fn row_constructors_compare_pair_by_pair() {
        use super::compare_rows;
        use bson::{doc, Bson};
        let rec = |x: i32| {
            Bson::Document(doc! {
                crate::RECORD_KEY: [Bson::Int32(x)],
                crate::RECORD_TYPES_KEY: ["int4"],
            })
        };
        let (one, two, null) = (rec(1), rec(2), Bson::Null);
        let go = |op: &str, a: &[&Bson], b: &[&Bson]| {
            let own = |v: &[&Bson]| v.iter().map(|x| (*x).clone()).collect::<Vec<_>>();
            compare_rows(op, &own(a), &own(b)).unwrap()
        };
        assert_eq!(
            go("*=", &[&null, &one], &[&one, &two]),
            Bson::Boolean(false)
        );
        assert_eq!(go("*=", &[&null, &one], &[&one, &one]), Bson::Null);
        assert_eq!(
            go("*<>", &[&null, &one], &[&one, &two]),
            Bson::Boolean(true)
        );
        assert_eq!(go("*<>", &[&one, &null], &[&one, &one]), Bson::Null);
        assert_eq!(
            go("*<", &[&one, &null], &[&two, &null]),
            Bson::Boolean(true)
        );
        assert_eq!(go("*<", &[&one, &null], &[&one, &two]), Bson::Null);
        assert_eq!(go("*<=", &[&one, &two], &[&one, &two]), Bson::Boolean(true));
        assert_eq!(go("*<", &[&one, &two], &[&one, &two]), Bson::Boolean(false));
        assert_eq!(go("*>=", &[&two], &[&one]), Bson::Boolean(true));
    }
}
