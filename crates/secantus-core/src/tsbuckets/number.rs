//! Numbers of all four types compared by value, exactly.

use std::cmp::Ordering;

use bson::{Bson, Decimal128};

/// `coefficient * 2^two * 10^ten`, or one of the special values.
#[derive(Clone, Copy, Debug)]
enum Number {
    Nan,
    Infinite {
        negative: bool,
    },
    Finite {
        negative: bool,
        coefficient: u128,
        two: i32,
        ten: i32,
    },
}

/// `None` when one of them is no number. NaN is the lowest and equal to itself; zeros are equal.
pub fn compare(a: &Bson, b: &Bson) -> Option<Ordering> {
    if let (Some(a), Some(b)) = (integer(a), integer(b)) {
        return Some(a.cmp(&b));
    }
    if let (Bson::Double(a), Bson::Double(b)) = (a, b) {
        if let Some(order) = a.partial_cmp(b) {
            return Some(order);
        }
    }
    Some(compare_numbers(number(a)?, number(b)?))
}

fn integer(v: &Bson) -> Option<i64> {
    match v {
        Bson::Int32(v) => Some((*v).into()),
        Bson::Int64(v) => Some(*v),
        _ => None,
    }
}

fn number(v: &Bson) -> Option<Number> {
    match v {
        Bson::Double(v) => Some(of_double(*v)),
        Bson::Decimal128(v) => Some(of_decimal(*v)),
        _ => integer(v).map(|v| Number::Finite {
            negative: v < 0,
            coefficient: v.unsigned_abs().into(),
            two: 0,
            ten: 0,
        }),
    }
}

fn of_double(v: f64) -> Number {
    let negative = v.is_sign_negative();
    if v.is_nan() {
        return Number::Nan;
    }
    if v.is_infinite() {
        return Number::Infinite { negative };
    }
    let bits = v.to_bits();
    let fraction = bits & ((1 << 52) - 1);
    let (coefficient, two) = match (bits >> 52) as i32 & 0x7ff {
        0 => (fraction, -1074),
        exponent => (fraction | 1 << 52, exponent - 1075),
    };
    Number::Finite {
        negative,
        coefficient: coefficient.into(),
        two,
        ten: 0,
    }
}

fn of_decimal(v: Decimal128) -> Number {
    const MOST: u128 = 10u128.pow(34) - 1;
    let bits = u128::from_le_bytes(v.bytes());
    let high = (bits >> 64) as u64;
    let negative = high >> 63 == 1;
    match high >> 58 & 0x1f {
        0x1f => return Number::Nan,
        0x1e => return Number::Infinite { negative },
        _ => {}
    }
    // The other form of the exponent has a coefficient over the limit, which stands for zero.
    let (exponent, coefficient) = if high >> 61 & 3 == 3 {
        (high >> 47 & 0x3fff, 0)
    } else {
        (high >> 49 & 0x3fff, bits & ((1 << 113) - 1))
    };
    Number::Finite {
        negative,
        coefficient: if coefficient > MOST { 0 } else { coefficient },
        two: 0,
        ten: exponent as i32 - 6176,
    }
}

fn compare_numbers(a: Number, b: Number) -> Ordering {
    use Number::*;
    /// The sign, and whether it is infinite.
    fn rough(v: Number) -> (i32, bool) {
        let sign = |negative| if negative { -1 } else { 1 };
        match v {
            Nan => (-2, true),
            Infinite { negative } => (sign(negative), true),
            Finite { coefficient: 0, .. } => (0, false),
            Finite { negative, .. } => (sign(negative), false),
        }
    }
    let ((a_sign, a_infinite), (b_sign, b_infinite)) = (rough(a), rough(b));
    if a_sign != b_sign {
        return a_sign.cmp(&b_sign);
    }
    let sizes = match (a, b) {
        _ if a_infinite || b_infinite => a_infinite.cmp(&b_infinite),
        (
            Finite {
                coefficient: a,
                two: a_two,
                ten: a_ten,
                ..
            },
            Finite {
                coefficient: b,
                two: b_two,
                ten: b_ten,
                ..
            },
        ) if a_sign != 0 => compare_sizes((a, a_two, a_ten), (b, b_two, b_ten)),
        _ => Ordering::Equal,
    };
    if a_sign < 0 {
        sizes.reverse()
    } else {
        sizes
    }
}

type Size = (u128, i32, i32);

/// Compares two values over zero.
fn compare_sizes(a: Size, b: Size) -> Ordering {
    let power = |(c, two, ten): Size| {
        (c as f64).log2() + f64::from(two) + f64::from(ten) * std::f64::consts::LOG2_10
    };
    let (rough_a, rough_b) = (power(a), power(b));
    if (rough_a - rough_b).abs() > 1.0 {
        return rough_a.total_cmp(&rough_b);
    }
    // Both sides are multiplied until no power is below zero. The values are close, so the powers are small.
    let ten = a.2.min(b.2);
    let twos = |v: Size| v.1 + v.2 - ten;
    let two = twos(a).min(twos(b));
    let whole = |v: Size| {
        Whole::new(v.0)
            .times_power_of_5(v.2 - ten)
            .shifted(twos(v) - two)
    };
    whole(a).compare(&whole(b))
}

/// A whole number, lowest digits first, without zeros at the end.
struct Whole(Vec<u32>);

impl Whole {
    fn new(v: u128) -> Whole {
        let digits = (0..4).map(|i| (v >> (32 * i)) as u32).collect();
        Whole(digits).trimmed()
    }

    fn trimmed(mut self) -> Whole {
        while self.0.last() == Some(&0) {
            self.0.pop();
        }
        self
    }

    fn times_power_of_5(mut self, power: i32) -> Whole {
        for _ in 0..power {
            let mut carry = 0;
            for digit in &mut self.0 {
                carry += u64::from(*digit) * 5;
                *digit = carry as u32;
                carry >>= 32;
            }
            if carry > 0 {
                self.0.push(carry as u32);
            }
        }
        self
    }

    fn shifted(self, bits: i32) -> Whole {
        let mut digits = vec![0; bits as usize / 32];
        let mut carry = 0;
        for digit in self.0 {
            carry |= u64::from(digit) << (bits % 32);
            digits.push(carry as u32);
            carry >>= 32;
        }
        digits.push(carry as u32);
        Whole(digits).trimmed()
    }

    fn compare(&self, other: &Whole) -> Ordering {
        let length = self.0.len().cmp(&other.0.len());
        length.then_with(|| self.0.iter().rev().cmp(other.0.iter().rev()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decimal(text: &str) -> Bson {
        Bson::Decimal128(text.parse().unwrap())
    }

    #[test]
    fn by_value_whatever_the_type() {
        let ascending = [
            Bson::Double(f64::NAN),
            Bson::Double(f64::NEG_INFINITY),
            decimal("-1E+6000"),
            Bson::Double(f64::MIN),
            Bson::Int64(i64::MIN),
            Bson::Int64(i64::MIN + 1),
            Bson::Double(-1.5),
            Bson::Int32(-1),
            decimal("-1E-6000"),
            Bson::Int32(0),
            decimal("1E-6000"),
            Bson::Double(5e-324),
            decimal("5E-324"),
            decimal("0.1"),
            Bson::Double(0.1),
            decimal("0.1000000000000000055511151231257828"),
            Bson::Double(0.5),
            Bson::Int32(1),
            Bson::Int64((1 << 53) + 1),
            Bson::Double(9007199254740994.0),
            Bson::Int64(i64::MAX),
            Bson::Double(9223372036854775808.0),
            Bson::Double(1e300),
            decimal("1.000000000000000052504760255204421E+300"),
            decimal("Infinity"),
        ];
        for (i, a) in ascending.iter().enumerate() {
            for (j, b) in ascending.iter().enumerate() {
                assert_eq!(compare(a, b), Some(i.cmp(&j)), "{a} and {b}");
            }
        }
    }

    #[test]
    fn equal_values() {
        let equal = [
            (Bson::Int32(1), decimal("1.0")),
            (Bson::Double(0.5), decimal("0.500")),
            (Bson::Double(-0.0), Bson::Int64(0)),
            (decimal("NaN"), Bson::Double(f64::NAN)),
            (decimal("1E+22"), Bson::Double(1e22)),
        ];
        for (a, b) in equal {
            assert_eq!(compare(&a, &b), Some(Ordering::Equal), "{a} and {b}");
        }
        assert_eq!(compare(&Bson::Null, &Bson::Int32(1)), None);
    }
}
