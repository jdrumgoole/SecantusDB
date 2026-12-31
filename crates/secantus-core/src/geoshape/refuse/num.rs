use bson::Bson;
use std::str::FromStr;

/// Numeric value as f64 (decimal read as nearest double). None if not a number.
pub fn num_f64(b: &Bson) -> Option<f64> {
    match b {
        Bson::Int32(i) => Some(*i as f64),
        Bson::Int64(i) => Some(*i as f64),
        Bson::Double(d) => Some(*d),
        Bson::Decimal128(d) => {
            let s = d.to_string();
            match s.as_str() {
                "NaN" | "-NaN" => Some(f64::NAN),
                "Infinity" => Some(f64::INFINITY),
                "-Infinity" => Some(f64::NEG_INFINITY),
                _ => f64::from_str(&s).ok(),
            }
        }
        _ => None,
    }
}

pub fn is_number(b: &Bson) -> bool {
    matches!(
        b,
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
    )
}
