//! Reading the numbers of a token.
//!
//! A writer picks one form for each number. Forged bytes can have any, and then the answer
//! depends on when the server notices: the steps here are in that order.

use super::bytes::{Field, Walk};
use super::Refused;
use crate::index_key::class;
use crate::index_key::exact::{is_tiny, ten_to, undo_lift, Binary, Ruler, LIFT};
use crate::index_key::number::{
    mark, negated, EXPONENT_BIAS, HIGH_EXPONENT, INFINITE_BITS, LONG_LIMIT, SMALL_LIFT, TOP_BIT,
    UNDER_ONE, ZERO,
};

/// The type that the note gives a number.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Int,
    Long,
    Double,
    Decimal,
}

impl Kind {
    fn is_integer(self) -> bool {
        matches!(self, Kind::Int | Kind::Long)
    }
}

/// A decimal before its exponent is chosen: `digits` * 10^`exponent`.
struct Decimal {
    digits: u128,
    exponent: i32,
}

/// Read the number whose class byte has been taken.
pub fn read(walk: &mut Walk, class: u8) -> Result<Field, Refused> {
    let kind = match walk.bits(2)? {
        0b00 => Kind::Int,
        0b01 => Kind::Long,
        0b10 => Kind::Double,
        _ => Kind::Decimal,
    };
    let negative = class != class::NAN && class < ZERO;
    let mut reader = Reader {
        walk,
        kind,
        negative,
    };
    match if negative { negated(class) } else { class } {
        class::NAN if kind.is_integer() => {
            Err(Refused::key(50819, "Invalid type bits for numeric NaN"))
        }
        class::NAN => Ok(Field::Other),
        ZERO => reader.zero(),
        UNDER_ONE => reader.under_one(),
        class::OVER_LONG => reader.over_long(),
        class => reader.middle((class - UNDER_ONE) as usize),
    }
}

struct Reader<'w, 'a> {
    walk: &'w mut Walk<'a>,
    kind: Kind,
    negative: bool,
}

impl Reader<'_, '_> {
    /// Eight bytes, not inverted.
    fn word(&mut self) -> Result<u64, Refused> {
        let word = u64::from_be_bytes(self.walk.array()?);
        Ok(if self.negative { !word } else { word })
    }

    /// Up to eight bytes, which the server takes one at a time.
    fn single_bytes(&mut self, count: usize) -> Result<u64, Refused> {
        let mut word = 0;
        for _ in 0..count {
            let byte = self.walk.byte()?;
            word = word << 8 | if self.negative { !byte } else { byte } as u64;
        }
        Ok(word)
    }

    fn zero(&mut self) -> Result<Field, Refused> {
        match self.kind {
            Kind::Int => return Ok(Field::Int(0)),
            Kind::Long | Kind::Double => return Ok(Field::Other),
            Kind::Decimal => {}
        }
        // 000 is the double -0.0; the others start the exponent of a decimal zero.
        let first = self.walk.bits(3)?;
        if first != 0 {
            self.walk.bits(12)?;
        }
        if first == 1 {
            return Err(Refused::key(50846, "Invalid numeric zero decimal."));
        }
        Ok(Field::Other)
    }

    /// Magnitudes in [1, 2^63), the integer part in `width` bytes.
    fn middle(&mut self, width: usize) -> Result<Field, Refused> {
        let whole = self.single_bytes(width)?;
        let n = whole >> 1;
        if whole & 1 == 0 {
            return match self.kind {
                Kind::Int => {
                    // An int that is too long is cut, not refused.
                    let n = n as i32;
                    let n = if self.negative { n.wrapping_neg() } else { n };
                    Ok(Field::Int(n))
                }
                Kind::Long | Kind::Double => Ok(Field::Other),
                Kind::Decimal => self.finish(Decimal {
                    digits: n as u128,
                    exponent: 0,
                }),
            };
        }
        let room = 8 - width;
        let field = self.single_bytes(room)?;
        match self.kind {
            Kind::Int | Kind::Long => return Err(Refused::key(50810, "Expected type Decimal.")),
            Kind::Double => return Ok(Field::Other),
            Kind::Decimal => {}
        }
        // Without room for a mark there is always a rest.
        let mark = if room == 0 {
            mark::OVER_SHORT
        } else {
            field & 3
        };
        let rest = self.rest_after(mark)?;
        let near = Binary {
            bits: n.checked_shl(8 * room as u32).unwrap_or(0) | (field & !3),
            exponent: -8 * room as i32,
        };
        if near.bits == 0 {
            return Err(zero_decimal());
        }
        self.finish(add(rounded(near), mark, rest)?)
    }

    fn rest_after(&mut self, mark: u64) -> Result<u64, Refused> {
        match mark {
            mark::EQUAL | mark::SHORT => Ok(0),
            _ => self.word(),
        }
    }

    /// Magnitudes in (0, 1).
    fn under_one(&mut self) -> Result<Field, Refused> {
        let form = self.word()?;
        match form >> 62 {
            0b00 => {
                // This form alone makes it a decimal: the type is not looked at.
                let low = self.word()?;
                self.packed(form, low)
            }
            0b11 => {
                let mark = form & 3;
                match self.kind {
                    Kind::Int | Kind::Long => {
                        let message = "Unexpected type for small number, expected decimal.";
                        return Err(Refused::key(50825, message));
                    }
                    Kind::Double if mark != mark::EQUAL => {
                        return Err(Refused::key(50824, "Decimal contuation mismatch."))
                    }
                    Kind::Double => return Ok(Field::Other),
                    Kind::Decimal => {}
                }
                let rest = self.rest_after(mark)?;
                let near = Binary::of_double(f64::from_bits(form >> 2));
                self.finish(add(near, mark, rest)?)
            }
            _ => {
                let continued = form & 1 == 1;
                if self.kind == Kind::Double {
                    return if continued {
                        Err(Refused::key(50822, "Unexpected decimal continuation."))
                    } else {
                        Ok(Field::Other)
                    };
                }
                if self.kind != Kind::Decimal || !continued {
                    return Err(Refused::key(50823, "Expected decimal continuation."));
                }
                let rest = self.word()?;
                self.finish(add_to_moved(form >> 1, rest)?)
            }
        }
    }

    /// Magnitudes from 2^63 up.
    fn over_long(&mut self) -> Result<Field, Refused> {
        let form = self.word()?;
        let infinite = form == u64::MAX;
        if !infinite && form & TOP_BIT != 0 {
            if self.kind != Kind::Decimal {
                return Err(Refused::key(50818, "Invalid type bits for decimal number."));
            }
            let low = self.word()?;
            return self.packed(form, low);
        }
        let raw = form >> 1 | HIGH_EXPONENT;
        match self.kind {
            Kind::Int => return Err(Refused::key(50826, "Unexpected type of large number.")),
            Kind::Long if self.negative && raw == (LONG_LIMIT as f64).to_bits() => {
                return Ok(Field::Other)
            }
            Kind::Long => return Err(Refused::key(50821, "Unexpected value for large number.")),
            Kind::Double => return Ok(Field::Other),
            Kind::Decimal if infinite => return Ok(Field::Other),
            Kind::Decimal => {}
        }
        let continued = form & 1 == 1;
        let rest = if continued { self.word()? } else { 0 };
        if raw >= INFINITE_BITS {
            return if continued {
                Err(Refused::key(50850, "Invalid decimal continuation."))
            } else {
                Ok(Field::Other)
            };
        }
        let near = Binary::of_double(f64::from_bits(raw));
        let mark = if continued {
            mark::OVER_SHORT
        } else {
            mark::EQUAL
        };
        self.finish(add(near, mark, rest)?)
    }

    /// A decimal given as itself. The top bit is not its sign and is ignored.
    fn packed(&mut self, high: u64, low: u64) -> Result<Field, Refused> {
        let raw = (high as u128) << 64 | low as u128;
        if raw >> 123 & 0xf == 0xf {
            // Infinity or NaN.
            return Ok(Field::Other);
        }
        // Two set bits start the form for coefficients of more than 34 digits. Those are zero.
        let digits = raw & ((1 << 113) - 1);
        let valid = raw >> 125 & 3 != 3 && digits < ten_to(34);
        self.finish(Decimal {
            digits: if valid { digits } else { 0 },
            exponent: (raw >> 113 & 0x3fff) as i32 - EXPONENT_BIAS,
        })
    }

    /// Read the last six bits of the exponent, and see if the decimal can be written with it.
    fn finish(&mut self, d: Decimal) -> Result<Field, Refused> {
        if d.digits == 0 {
            return Err(zero_decimal());
        }
        let low_bits = self.walk.bits(6)? as i32;
        let exponent = d.exponent + EXPONENT_BIAS;
        // The server looks for the exponent around the one the number came with, further down
        // when there is room for more digits.
        let least = if d.digits <= u64::MAX as u128 {
            -44
        } else {
            -30
        };
        let step = least + ((low_bits - exponent - least) & 0x3f);
        let digits = d.digits.ilog10() as i32 + 1;
        let refuse = |code, message| Err(Refused::key(code, message));
        const ADJUSTING: &str = "Unexpected exponent values after adjusting Decimal.";
        if exponent + step > 12_287 {
            return refuse(50845, ADJUSTING);
        }
        if step < -33 || (step < 0 && exponent < 33) {
            return refuse(50814, ADJUSTING);
        }
        if step < 0 && digits - step > 34 {
            return refuse(50830, "Unexpected biased exponent in decimal.");
        }
        if step > 0 && !d.digits.is_multiple_of(ten_to(step)) {
            return refuse(50813, "Unexpected signaling flag for Decimal quantization.");
        }
        Ok(Field::Other)
    }
}

fn zero_decimal() -> Refused {
    Refused::key(50829, "Expected non-zero number for decimal.")
}

/// The nearest number of 53 bits, the even one of two.
fn rounded(b: Binary) -> Binary {
    let over = 11 - b.bits.leading_zeros() as i32;
    if over <= 0 {
        return b;
    }
    let cut = b.bits >> over;
    let lost = b.bits - (cut << over);
    let half = 1 << (over - 1);
    let up = lost > half || (lost == half && cut & 1 == 1);
    Binary {
        bits: cut + up as u64,
        exponent: b.exponent + over,
    }
}

/// The decimal that a binary number, its mark and its rest stand for.
fn add(near: Binary, mark: u64, rest: u64) -> Result<Decimal, Refused> {
    if mark == mark::EQUAL {
        if let Some(exact) = exactly(near) {
            return Ok(exact);
        }
    }
    let ruler = Ruler::new(near);
    let (digits, exponent) = match mark {
        mark::EQUAL => (ruler.start, ruler.unit),
        // 15 digits, whose zeros at the end count.
        mark::SHORT => (ruler.short / ten_to(19), ruler.unit + 19),
        _ => return with_rest(ruler.start, ruler.unit, rest),
    };
    // Rounding up may have made it the next power of ten, with a digit too many.
    let limit = ten_to(if mark == mark::SHORT { 15 } else { 34 });
    Ok(if digits == limit {
        Decimal {
            digits: digits / 10,
            exponent: exponent + 1,
        }
    } else {
        Decimal { digits, exponent }
    })
}

/// A binary number as a decimal of at most 34 digits, with the exponent that writing out all
/// its binary places gives.
fn exactly(b: Binary) -> Option<Decimal> {
    let zeros = b.bits.trailing_zeros();
    let odd = (b.bits >> zeros) as u128;
    let exponent = b.exponent + zeros as i32;
    let digits = if exponent >= 0 {
        // 2^113 is over 10^34.
        (exponent < 113).then(|| odd.checked_mul(1 << exponent))??
    } else {
        odd.checked_mul(5u128.checked_pow(exponent.unsigned_abs())?)?
    };
    (digits < ten_to(34)).then_some(Decimal {
        digits,
        exponent: exponent.min(0),
    })
}

/// `start` and `rest`, both counting 10^`unit`.
fn with_rest(start: u128, unit: i32, rest: u64) -> Result<Decimal, Refused> {
    let digits = start + rest as u128;
    if digits < ten_to(34) {
        return Ok(Decimal {
            digits,
            exponent: unit,
        });
    }
    if !digits.is_multiple_of(10) {
        let message = "Unexpected inexact flag set after Decimal addition.";
        return Err(Refused::key(50815, message));
    }
    Ok(Decimal {
        digits: digits / 10,
        exponent: unit + 1,
    })
}

/// The decimal above a small double, given with the bits `moved` it has times 2^768.
fn add_to_moved(moved: u64, rest: u64) -> Result<Decimal, Refused> {
    /// The exponent bits with which the double becomes subnormal on the server's way back.
    const LOST: u64 = 0x200;
    let double = Binary::of_double(f64::from_bits(moved));
    let near = double.times_two_to(-SMALL_LIFT);
    if !is_tiny(near.magnitude()) {
        let ruler = Ruler::new(near);
        return with_rest(ruler.start, ruler.unit, rest);
    }
    let mut lifted = near.times_two_to(LIFT);
    if moved >> 52 == LOST {
        // No writer gets here. The server drops the leading bit.
        lifted = Binary {
            bits: moved & ((1 << 52) - 1),
            exponent: -1074,
        };
        if lifted.bits == 0 {
            return Ok(Decimal {
                digits: rest as u128,
                exponent: -EXPONENT_BIAS,
            });
        }
    }
    let (start, unit) = undo_lift(lifted);
    with_rest(start, unit, rest)
}
