//! The number that stands for a value, and the decimal scales of doubles.

use super::block::Slot;
use super::value::{
    BINARY, BOOL, CODE, DATE, DECIMAL, DOUBLE, INT32, INT64, OBJECT_ID, STRING, TIMESTAMP,
};

/// How the entries of a type follow from each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Difference of 64 bits: int32, int64.
    Integer,
    /// Difference of the differences: date, timestamp.
    Steady,
    ObjectId,
    Bool,
    Double,
    /// Difference of 128 bits.
    Decimal,
    /// String and code.
    Text,
    /// Binary of at most 16 bytes.
    Binary,
    /// Only the same bytes again.
    Same,
}

impl Kind {
    /// A payload that does not have the length of its type can only be repeated.
    pub fn of(ty: u8, payload: &[u8]) -> Kind {
        match (ty, payload.len()) {
            (INT32, 4) | (INT64, 8) => Kind::Integer,
            (DATE | TIMESTAMP, 8) => Kind::Steady,
            (OBJECT_ID, 12) => Kind::ObjectId,
            (BOOL, 1) => Kind::Bool,
            (DOUBLE, 8) => Kind::Double,
            (DECIMAL, 16) => Kind::Decimal,
            (STRING | CODE, 5..) => Kind::Text,
            (BINARY, 5..=21) => Kind::Binary,
            _ => Kind::Same,
        }
    }

    /// The width of the type's numbers in bits.
    pub fn width(self) -> u32 {
        match self {
            Kind::Decimal | Kind::Text | Kind::Binary => 128,
            _ => 64,
        }
    }
}

/// A signed difference of 64 bits as an unsigned number: 0, -1, 1, -2 give 0, 1, 2, 3.
pub fn zigzag64(d: i64) -> Slot {
    Slot::from((d << 1 ^ d >> 63) as u64)
}

pub fn unzigzag64(slot: Slot) -> i64 {
    let v = slot as u64;
    (v >> 1) as i64 ^ -((v & 1) as i64)
}

pub fn zigzag128(d: i128) -> Slot {
    (d << 1 ^ d >> 127) as u128
}

pub fn unzigzag128(v: Slot) -> i128 {
    (v >> 1) as i128 ^ -((v & 1) as i128)
}

/// The number of up to 16 bytes, the first one lowest.
pub fn from_low_first(bytes: &[u8]) -> u128 {
    let mut all = [0; 16];
    all[..bytes.len()].copy_from_slice(bytes);
    u128::from_le_bytes(all)
}

/// The payload of a fixed-length integer type as a number, int32 with its sign.
pub fn integer(payload: &[u8]) -> i64 {
    match payload.try_into() {
        Ok(bytes) => i64::from_le_bytes(bytes),
        Err(_) => i64::from(from_low_first(payload) as u32 as i32),
    }
}

/// The bytes of an ObjectId that its number is made of, lowest first. The other five must not change.
const OBJECT_ID_BYTES: [usize; 7] = [11, 3, 10, 2, 9, 1, 0];

pub fn object_id_number(payload: &[u8]) -> i64 {
    OBJECT_ID_BYTES
        .iter()
        .rev()
        .fold(0, |n, &at| n << 8 | i64::from(payload[at]))
}

pub fn set_object_id_number(payload: &mut [u8], number: i64) {
    for (i, &at) in OBJECT_ID_BYTES.iter().enumerate() {
        payload[at] = (number >> (8 * i)) as u8;
    }
}

/// The number of a string or code: its text with the last byte lowest. A text of more than 16 bytes,
/// or with a zero byte in front, has none.
pub fn text_number(payload: &[u8]) -> Option<u128> {
    let text = &payload[4..payload.len() - 1];
    if text.len() > 16 || text.first() == Some(&0) || payload.last() != Some(&0) {
        return None;
    }
    Some(text.iter().fold(0, |n, &b| n << 8 | u128::from(b)))
}

/// The payload of the text with this number.
pub fn set_text_number(payload: &mut Vec<u8>, number: u128) {
    let bytes = number.to_be_bytes();
    let text = &bytes[(number.leading_zeros() / 8) as usize..];
    payload.clear();
    payload.extend_from_slice(&(text.len() as u32 + 1).to_le_bytes());
    payload.extend_from_slice(text);
    payload.push(0);
}

/// A decimal scale of doubles by its place: x1, x10, x100, x10^4, x10^8; then [`RAW`].
pub type Scale = u8;

/// The scale at which the number of a double is its 64 bits.
pub const RAW: Scale = 5;

const MULTIPLIERS: [f64; 5] = [1.0, 1e1, 1e2, 1e4, 1e8];

/// The largest number at a decimal scale, 2^53.
const LIMIT: f64 = 9_007_199_254_740_992.0;

/// The high four bits of a control byte for this scale. Blocks of other types have those of `RAW`.
pub fn control_bits(scale: Scale) -> u8 {
    if scale == RAW {
        0x80
    } else {
        0x90 + (scale << 4)
    }
}

pub fn scale_of_control(control: u8) -> Scale {
    match control >> 4 {
        8 => RAW,
        high => high - 9,
    }
}

/// The number of `v` at `scale`, if it gives back exactly the bits of `v`.
pub fn double_number(v: f64, scale: Scale) -> Option<i64> {
    if scale == RAW {
        return Some(v.to_bits() as i64);
    }
    let multiplier = MULTIPLIERS[usize::from(scale)];
    let product = v * multiplier;
    if product.is_nan() || product.abs() > LIMIT {
        return None;
    }
    let number = product.round() as i64;
    (double_from_number(number, scale).to_bits() == v.to_bits()).then_some(number)
}

pub fn double_from_number(number: i64, scale: Scale) -> f64 {
    if scale == RAW {
        f64::from_bits(number as u64)
    } else {
        number as f64 / MULTIPLIERS[usize::from(scale)]
    }
}

/// Whether the double of this payload has a number at `scale`.
pub fn has_number(payload: &[u8], scale: Scale) -> bool {
    double_number(f64::from_bits(integer(payload) as u64), scale).is_some()
}

/// The smallest scale at which `v` has a number.
pub fn smallest_scale(v: f64) -> Scale {
    (0..RAW)
        .find(|&scale| double_number(v, scale).is_some())
        .unwrap_or(RAW)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zigzag_goes_both_ways() {
        for (d, slot) in [(0, 0), (-1, 1), (1, 2), (-2, 3)] {
            assert_eq!(zigzag64(d), slot);
            assert_eq!(zigzag128(d.into()), slot);
        }
        for d in [i64::MIN, i64::MIN + 1, -77, i64::MAX] {
            assert_eq!(unzigzag64(zigzag64(d)), d);
        }
        for d in [i128::MIN, i128::MIN + 1, -77, i128::MAX] {
            assert_eq!(unzigzag128(zigzag128(d)), d);
        }
    }

    #[test]
    fn scales_of_doubles() {
        for (v, scale) in [
            (0.0, 0),
            (9_007_199_254_740_992.0, 0),
            (0.1, 1),
            (-0.25, 2),
            (0.0001, 3),
            (0.000_000_01, 4),
            (-0.0, RAW),
            (1.0 / 3.0, RAW),
            (f64::NAN, RAW),
            (f64::INFINITY, RAW),
            (f64::from_bits(1), RAW),
            (1e300, RAW),
        ] {
            assert_eq!(smallest_scale(v), scale, "{v}");
            let number = double_number(v, scale).unwrap();
            assert_eq!(double_from_number(number, scale).to_bits(), v.to_bits());
        }
    }

    #[test]
    fn object_id_number_goes_both_ways() {
        let id: Vec<u8> = (1..=12).collect();
        assert_eq!(object_id_number(&id), 0x01_02_0a_03_0b_04_0c);
        let mut other = [0, 0, 0, 0, 5, 6, 7, 8, 9, 0, 0, 0];
        set_object_id_number(&mut other, object_id_number(&id));
        assert_eq!(other, id[..]);
    }
}
