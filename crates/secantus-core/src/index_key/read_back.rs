//! The one number that an index key gives back as another number.

use bson::{Bson, Decimal128};

/// 2^53 + 1, the only integer part that is misread.
const ODD_ONE: u128 = (1 << 53) + 1;
const EXPONENT_BIAS: u128 = 6176;
const COEFFICIENT_BITS: u32 = 113;
/// The most digits a decimal has after the point when its integer part has the 16 of `ODD_ONE`.
const MAX_FRACTION_DIGITS: u128 = 18;

/// The value mongod reads back from an index entry of `v`: `None` when it is `v` itself.
///
/// Only numbers are covered, at the top level and in documents, arrays and code scopes. A decimal
/// with the integer part 2^53 + 1 and a fraction that is not zero comes back one lower in magnitude.
/// The caller bounds the nesting depth.
pub fn misread(v: &Bson) -> Option<Bson> {
    if let Bson::Decimal128(d) = v {
        return misread_decimal(d).map(Bson::Decimal128);
    }
    // Looked for first, so that a value that is not concerned is never copied.
    if !is_misread(v) {
        return None;
    }
    let mut back = v.clone();
    apply(&mut back);
    Some(back)
}

fn is_misread(v: &Bson) -> bool {
    match v {
        Bson::Decimal128(d) => misread_decimal(d).is_some(),
        Bson::Document(d) => d.values().any(is_misread),
        Bson::Array(a) => a.iter().any(is_misread),
        Bson::JavaScriptCodeWithScope(c) => c.scope.values().any(is_misread),
        _ => false,
    }
}

fn apply(v: &mut Bson) {
    match v {
        Bson::Decimal128(d) => {
            if let Some(back) = misread_decimal(d) {
                *d = back;
            }
        }
        Bson::Document(d) => d.iter_mut().for_each(|(_, v)| apply(v)),
        Bson::Array(a) => a.iter_mut().for_each(apply),
        Bson::JavaScriptCodeWithScope(c) => c.scope.iter_mut().for_each(|(_, v)| apply(v)),
        _ => {}
    }
}

fn misread_decimal(d: &Decimal128) -> Option<Decimal128> {
    let bits = u128::from_le_bytes(d.bytes());
    // NaN, infinity and the second packed form have the two bits after the sign set. Read as an
    // exponent they are far above the bias, so the range check leaves them out.
    let exponent = (bits << 1) >> (COEFFICIENT_BITS + 1);
    let fraction_digits = EXPONENT_BIAS.checked_sub(exponent)?;
    if !(1..=MAX_FRACTION_DIGITS).contains(&fraction_digits) {
        return None;
    }
    let coefficient = bits & ((1 << COEFFICIENT_BITS) - 1);
    let one = 10u128.pow(fraction_digits as u32);
    let whole = ODD_ONE * one;
    if coefficient <= whole || coefficient >= whole + one {
        return None;
    }
    // The coefficient is larger than `one`, so the sign and the exponent are not touched.
    Some(Decimal128::from_bytes((bits - one).to_le_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::{doc, JavaScriptCodeWithScope};

    fn dec(s: &str) -> Bson {
        Bson::Decimal128(s.parse().unwrap())
    }

    /// A decimal from its sign, biased exponent and coefficient.
    fn packed(negative: bool, exponent: u128, coefficient: u128) -> Bson {
        let bits = (u128::from(negative) << 127) | (exponent << COEFFICIENT_BITS) | coefficient;
        Bson::Decimal128(Decimal128::from_bytes(bits.to_le_bytes()))
    }

    #[test]
    fn the_odd_one_with_a_fraction_comes_back_one_lower() {
        for (stored, back) in [
            ("9007199254740993.5", "9007199254740992.5"),
            ("-9007199254740993.5", "-9007199254740992.5"),
            ("9007199254740993.50", "9007199254740992.50"),
            (
                "9007199254740993.000000000000000001",
                "9007199254740992.000000000000000001",
            ),
            (
                "-9007199254740993.999999999999999999",
                "-9007199254740992.999999999999999999",
            ),
        ] {
            assert_eq!(misread(&dec(stored)), Some(dec(back)), "{stored}");
        }
    }

    #[test]
    fn every_length_of_fraction_keeps_its_exponent_and_sign() {
        for digits in 1..=18 {
            let one = 10u128.pow(digits);
            let exponent = EXPONENT_BIAS - u128::from(digits);
            for negative in [false, true] {
                for fraction in [1, one / 2, one - 1] {
                    assert_eq!(
                        misread(&packed(negative, exponent, ODD_ONE * one + fraction)),
                        Some(packed(negative, exponent, (ODD_ONE - 1) * one + fraction))
                    );
                }
                assert_eq!(misread(&packed(negative, exponent, ODD_ONE * one)), None);
            }
        }
    }

    #[test]
    fn other_numbers_come_back_as_they_are() {
        for s in [
            "9007199254740993",
            "9007199254740993.0",
            "9007199254740993.000000000000000000",
            "9007199254740992.5",
            "9007199254740992.999999999999999999",
            "9007199254740994.5",
            "18014398509481985.5",
            "36028797018963969.5",
            "9007199254740993.5E+1",
            "9007199254740993.5E-1",
            "9007199254740993.5E+20",
            "0",
            "-0.0",
            "NaN",
            "Infinity",
            "-Infinity",
        ] {
            assert_eq!(misread(&dec(s)), None, "{s}");
        }
        assert_eq!(misread(&Bson::Int64(9007199254740993)), None);
        assert_eq!(misread(&Bson::Int32(1)), None);
        assert_eq!(misread(&Bson::Double(9007199254740992.0)), None);
        assert_eq!(misread(&Bson::Double(f64::NAN)), None);
        assert_eq!(misread(&Bson::Null), None);
    }

    #[test]
    fn the_second_packed_form_and_nan_are_left_alone() {
        for top in [0b11000u128, 0b11010, 0b11110, 0b11111] {
            for rest in [0, 1, u128::MAX >> 6, ODD_ONE * 10 + 5] {
                let bits = (top << 122) | rest;
                let v = Bson::Decimal128(Decimal128::from_bytes(bits.to_le_bytes()));
                assert_eq!(misread(&v), None);
            }
        }
    }

    #[test]
    fn nested_numbers_change_each_on_its_own() {
        let nest = |a: &str, b: &str| {
            Bson::Document(doc! {
                "a": dec(a),
                "n": 9007199254740993i64,
                "l": [1.5, dec("2.50"), { "d": dec(b) }],
                "c": Bson::JavaScriptCodeWithScope(JavaScriptCodeWithScope {
                    code: "f".into(),
                    scope: doc! { "s": [dec(a)], "t": "x" },
                }),
            })
        };
        assert_eq!(
            misread(&nest("9007199254740993.5", "-9007199254740993.25")),
            Some(nest("9007199254740992.5", "-9007199254740992.25"))
        );
        assert_eq!(
            misread(&nest("1", "-9007199254740993.25")),
            Some(nest("1", "-9007199254740992.25"))
        );
        assert_eq!(misread(&nest("1", "9007199254740993")), None);
        assert_eq!(misread(&Bson::Document(doc! {})), None);
        assert_eq!(misread(&Bson::Array(vec![])), None);
    }
}
