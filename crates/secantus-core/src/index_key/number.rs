//! Numbers: int, long, double and decimal in one order.
//!
//! The class byte gives the sign and the size of the integer part; the magnitude follows, and
//! all of it is inverted for a negative number, so that larger magnitudes come first there.
//! Equal numbers of different types get equal bytes. A decimal between two doubles is written
//! as the double below it, a mark that it is more than that, and how much more.

use super::exact::{bit_len, cut_tiny, cut_to_double, is_tiny, ten_to, Binary, Ruler};
use super::read::Cursor;
use super::{class, KeyError, KeyVersion};
use bson::Decimal128;

pub const ZERO: u8 = 0x29;
pub const UNDER_ONE: u8 = 0x2a;
/// 2^63: from here on numbers are written like doubles.
pub const LONG_LIMIT: u64 = 1 << 63;
/// From 2^53 on, a double has no bits left for a fraction.
const DOUBLE_WHOLE: u64 = 1 << 53;
/// The power of two up to which small doubles are moved to make room for decimals below them.
pub const SMALL_LIFT: i32 = 768;
/// 2^-255 as a power of two: smaller magnitudes are moved by [`SMALL_LIFT`].
const SMALL: i32 = -255;
/// Eight-byte forms under [`UNDER_ONE`], by their first value: below the first one lie packed
/// decimals, below the second the moved small numbers, then plain ones.
const FIRST_MOVED: u64 = 0x59a0 << 48;
const FIRST_PLAIN: u64 = 0xc000 << 48;
/// The top exponent bit of a double. All those from 2^63 up have it, so their form drops it.
pub const HIGH_EXPONENT: u64 = 1 << 62;
pub const TOP_BIT: u64 = 1 << 63;
pub const INFINITE_BITS: u64 = 0x7ff << 52;

/// Added to a decimal's exponent to make it positive.
pub const EXPONENT_BIAS: i32 = 6176;
const MAX_EXPONENT: i32 = 6111;

/// Marks after a fraction: how a decimal lies against the double `d` below it and against
/// that double rounded up to 15 digits. Decimals people type are the latter, and need no more.
pub mod mark {
    pub const EQUAL: u64 = 0;
    pub const UNDER_SHORT: u64 = 1;
    pub const SHORT: u64 = 2;
    pub const OVER_SHORT: u64 = 3;
}

/// The class byte of the same magnitude with the other sign.
pub fn negated(class: u8) -> u8 {
    0x52 - class
}

/// Bytes that hold 2n + 1: the integer part and the bit that says whether a fraction follows.
fn whole_width(n: u64) -> usize {
    (bit_len(n as u128) as usize + 8) / 8
}

/// Append a number: its class byte, and what `magnitude` writes, inverted if negative.
fn put_signed(out: &mut Vec<u8>, negative: bool, class: u8, magnitude: impl FnOnce(&mut Vec<u8>)) {
    out.push(if negative { negated(class) } else { class });
    let start = out.len();
    magnitude(out);
    if negative {
        out[start..].iter_mut().for_each(|b| *b = !*b);
    }
}

fn put_low_bytes(out: &mut Vec<u8>, n: u64, count: usize) {
    out.extend_from_slice(&n.to_be_bytes()[8 - count..]);
}

/// Append a whole number below 2^63.
fn put_whole(out: &mut Vec<u8>, negative: bool, n: u64) {
    if n == 0 {
        out.push(ZERO);
        return;
    }
    let width = whole_width(n);
    put_signed(out, negative, UNDER_ONE + width as u8, |out| {
        put_low_bytes(out, n << 1, width)
    });
}

pub fn put_integer(out: &mut Vec<u8>, version: KeyVersion, n: i64) {
    if n == i64::MIN {
        put_double(out, version, n as f64);
    } else {
        put_whole(out, n < 0, n.unsigned_abs());
    }
}

pub fn put_double(out: &mut Vec<u8>, version: KeyVersion, d: f64) {
    if d.is_nan() {
        out.push(class::NAN);
        return;
    }
    let negative = d < 0.0;
    let size = d.abs();
    if (1.0..LONG_LIMIT as f64).contains(&size) {
        put_middle_double(out, version, negative, size);
        return;
    }
    if size == 0.0 {
        out.push(ZERO);
        return;
    }
    let class = if size < 1.0 {
        UNDER_ONE
    } else {
        class::OVER_LONG
    };
    let form = match version {
        KeyVersion::One => d.to_bits(),
        KeyVersion::Two if size.is_infinite() => u64::MAX,
        KeyVersion::Two if size >= 1.0 => (size.to_bits() & !HIGH_EXPONENT) << 1,
        KeyVersion::Two if size >= power_of_two(SMALL) => size.to_bits() << 2,
        // Exact, also for subnormal doubles: they gain the bits they lack.
        KeyVersion::Two => (size * power_of_two(SMALL_LIFT)).to_bits() << 1,
    };
    put_signed(out, negative, class, |out| put_low_bytes(out, form, 8));
}

/// 2^n for a normal double.
fn power_of_two(n: i32) -> f64 {
    f64::from_bits(((n + 1023) as u64) << 52)
}

/// A double in [1, 2^63).
fn put_middle_double(out: &mut Vec<u8>, version: KeyVersion, negative: bool, size: f64) {
    let n = size as u64;
    if n as f64 == size {
        put_whole(out, negative, n);
        return;
    }
    let width = whole_width(n);
    // The bits of the double after the point; there are some, so n < 2^53.
    let count = 53 - bit_len(n as u128) as usize;
    let fraction = size.to_bits() & ((1 << count) - 1);
    put_signed(out, negative, UNDER_ONE + width as u8, |out| {
        let whole = n << 1 | 1;
        match version {
            KeyVersion::One => {
                put_low_bytes(out, whole, width);
                put_low_bytes(out, fraction, count.div_ceil(8));
            }
            KeyVersion::Two => {
                let room = 64 - 8 * width;
                put_low_bytes(out, whole << room | fraction << (room - count), 8);
            }
        }
    });
}

/// A decimal taken apart.
pub enum DecimalParts {
    Nan,
    Infinite {
        negative: bool,
    },
    Finite {
        negative: bool,
        coefficient: u128,
        exponent: i32,
    },
}

impl DecimalParts {
    pub fn of(d: &Decimal128) -> Self {
        let raw = u128::from_le_bytes(d.bytes());
        let negative = raw >> 127 == 1;
        match raw >> 122 & 0x1f {
            0x1f => return DecimalParts::Nan,
            0x1e => return DecimalParts::Infinite { negative },
            _ => {}
        }
        let long_form = raw >> 125 & 3 == 3;
        let exponent = (raw >> if long_form { 111 } else { 113 }) & 0x3fff;
        let coefficient = raw & ((1 << 113) - 1);
        // The long form starts above 34 digits. A coefficient that is too long counts as zero.
        let valid = !long_form && coefficient < ten_to(34);
        DecimalParts::Finite {
            negative,
            coefficient: if valid { coefficient } else { 0 },
            exponent: exponent as i32 - EXPONENT_BIAS,
        }
    }
}

pub fn decimal(negative: bool, coefficient: u128, exponent: i32) -> Decimal128 {
    let raw = (negative as u128) << 127 | packed(coefficient, exponent);
    Decimal128::from_bytes(raw.to_le_bytes())
}

/// Exponent and coefficient side by side: 14 and 113 bits, the top bit left free.
fn packed(coefficient: u128, exponent: i32) -> u128 {
    ((exponent + EXPONENT_BIAS) as u128) << 113 | coefficient
}

/// The bits a decimal adds to the type note after those for its type, and how many.
pub fn exponent_note(negative: bool, coefficient: u128, exponent: i32) -> (u16, u32) {
    let exponent = (exponent + EXPONENT_BIAS) as u16;
    if coefficient != 0 {
        // The value fixes the exponent to one of 34, so six bits tell which.
        return (exponent & 0x3f, 6);
    }
    // The key says nothing of a zero. The offsets keep the first three bits off 000, which
    // stands for the double -0.0.
    (exponent + if negative { 20_480 } else { 8_192 }, 15)
}

/// What follows the class byte of a decimal that no double equals.
enum Magnitude {
    /// The double below it, in the form of its class, and perhaps the distance to it.
    Near { form: u64, rest: Option<u64> },
    /// The decimal itself.
    Packed(u128),
}

/// Append a finite decimal, in the version 2 form.
pub fn put_decimal(out: &mut Vec<u8>, negative: bool, coefficient: u128, exponent: i32) {
    if let Some(n) = small_whole(coefficient, exponent) {
        put_whole(out, negative, n);
        return;
    }
    let (class, magnitude) = place_decimal(coefficient, exponent);
    put_signed(out, negative, class, |out| match magnitude {
        Magnitude::Near { form, rest } => {
            put_low_bytes(out, form, 8);
            if let Some(rest) = rest {
                put_low_bytes(out, rest, 8);
            }
        }
        Magnitude::Packed(p) => out.extend_from_slice(&p.to_be_bytes()),
    });
}

/// The decimal, if it is a whole number below 2^63.
fn small_whole(coefficient: u128, exponent: i32) -> Option<u64> {
    let n = match exponent {
        0 => coefficient,
        _ if coefficient == 0 => 0,
        1..=18 => coefficient.checked_mul(ten_to(exponent))?,
        -33..=-1 => {
            let one = ten_to(-exponent);
            if !coefficient.is_multiple_of(one) {
                return None;
            }
            coefficient / one
        }
        _ => return None,
    };
    (n < LONG_LIMIT as u128).then_some(n as u64)
}

/// Class byte and magnitude of a decimal that [`small_whole`] has not taken.
fn place_decimal(coefficient: u128, exponent: i32) -> (u8, Magnitude) {
    let full = || {
        // Every spelling of a value gets the same bytes: the most digits there is room for.
        let digits = coefficient.ilog10() as i32 + 1;
        let more = (34 - digits).min(exponent + EXPONENT_BIAS);
        packed(coefficient * ten_to(more), exponent - more)
    };
    let over_doubles = || {
        let top = 1 << 127;
        (class::OVER_LONG, Magnitude::Packed(full() | top))
    };
    let under_doubles = || (UNDER_ONE, Magnitude::Packed(full()));

    // The first digit alone settles most of the range of decimals, and keeps the exact
    // arithmetic to numbers of the size of doubles.
    let power = exponent + coefficient.ilog10() as i32;
    if power > 308 {
        return over_doubles();
    } else if power < -324 {
        return under_doubles();
    }
    let below = nearest_below(coefficient, exponent);
    let magnitude = below.double.magnitude();
    let rest = |b: Binary| Some(distance(&Ruler::new(b), coefficient, exponent));

    if magnitude > 1023 || (below.double == Binary::of_double(f64::MAX) && !below.exact) {
        over_doubles()
    } else if magnitude >= 63 {
        let form = (lifted_bits(below.double, 0) & !HIGH_EXPONENT) << 1;
        let near = if below.exact {
            Magnitude::Near { form, rest: None }
        } else {
            Magnitude::Near {
                form: form | 1,
                rest: rest(below.double),
            }
        };
        (class::OVER_LONG, near)
    } else if magnitude >= 0 {
        // Not whole, so there are digits after the point, at most 33 of them.
        let n = (coefficient / ten_to(-exponent)) as u64;
        let width = whole_width(n);
        let room = 64 - 8 * width;
        let whole = (n << 1 | 1) << room;
        let near = if n < DOUBLE_WHOLE {
            let count = -below.double.exponent as usize;
            let fraction = below.double.bits & ((1 << count) - 1);
            below.marked(whole | fraction << (room - count), coefficient, exponent)
        } else {
            // A double here would lose part of n, so n itself is what the rest counts from.
            let mark = if room > 0 { mark::OVER_SHORT } else { 0 };
            Magnitude::Near {
                form: whole | mark,
                rest: rest(Binary {
                    bits: n,
                    exponent: 0,
                }),
            }
        };
        (UNDER_ONE + width as u8, near)
    } else if magnitude >= SMALL {
        let form = lifted_bits(below.double, 0) << 2;
        (UNDER_ONE, below.marked(form, coefficient, exponent))
    } else if magnitude >= -1074 {
        // A number this small has more digits than a decimal unless it is not a double.
        let double = if is_tiny(magnitude) {
            cut_tiny(coefficient, exponent)
        } else {
            below.double
        };
        let near = Magnitude::Near {
            form: lifted_bits(double, SMALL_LIFT) << 1 | 1,
            rest: rest(double),
        };
        (UNDER_ONE, near)
    } else {
        under_doubles()
    }
}

/// The bits of the double `b` * 2^`lift`; `b` has 53 bits.
fn lifted_bits(b: Binary, lift: i32) -> u64 {
    ((b.exponent + lift + 1075) as u64) << 52 | (b.bits & ((1 << 52) - 1))
}

/// Units from the start of the ruler up to a decimal that is not below it.
fn distance(ruler: &Ruler, coefficient: u128, exponent: i32) -> u64 {
    // The decimal has at most 34 digits and the unit is the 34th digit of a number not above
    // it, so this is whole, and less than one step between doubles: far below 2^64.
    (coefficient * ten_to(exponent - ruler.unit) - ruler.start) as u64
}

/// The largest number of 53 bits not above a decimal.
struct Below {
    double: Binary,
    exact: bool,
    /// Known without exact arithmetic to be the 15-digit decimal of `double`.
    short: bool,
}

fn nearest_below(coefficient: u128, exponent: i32) -> Below {
    // Prices, percentages and the like: here 128 bits are enough. And as 15 digits are always
    // coarser than doubles, a decimal that short is the first one at or above the double.
    if (-22..0).contains(&exponent) && coefficient < ten_to(15) {
        let one = ten_to(-exponent);
        let shift = bit_len(one) + 53 - bit_len(coefficient);
        let n = coefficient << shift;
        let bits = (n / one) as u64;
        let over = bit_len(bits as u128) - 53;
        let double = Binary {
            bits: bits >> over,
            exponent: over - shift,
        };
        return Below {
            double,
            exact: n.is_multiple_of(one) && double.bits << over == bits,
            short: true,
        };
    }
    let (double, exact) = cut_to_double(coefficient, exponent);
    Below {
        double,
        exact,
        short: false,
    }
}

impl Below {
    /// The mark for the two free bits of `form`, and the rest where that is needed.
    fn marked(&self, form: u64, coefficient: u128, exponent: i32) -> Magnitude {
        let near = |mark, rest| Magnitude::Near {
            form: form | mark,
            rest,
        };
        if self.exact {
            return near(mark::EQUAL, None);
        }
        if self.short {
            return near(mark::SHORT, None);
        }
        let ruler = Ruler::new(self.double);
        let rest = distance(&ruler, coefficient, exponent);
        match (ruler.start + rest as u128).cmp(&ruler.short) {
            std::cmp::Ordering::Less => near(mark::UNDER_SHORT, Some(rest)),
            std::cmp::Ordering::Equal => near(mark::SHORT, None),
            std::cmp::Ordering::Greater => near(mark::OVER_SHORT, Some(rest)),
        }
    }
}

/// A number as its bytes give it, before the type note says which type it had.
#[derive(Clone, Copy)]
pub struct Number {
    negative: bool,
    size: Size,
}

#[derive(Clone, Copy)]
enum Size {
    Nan,
    Zero,
    Infinite,
    Whole(u64),
    /// A binary number and how far above it the value is.
    Near(Binary, Above),
    Packed {
        coefficient: u128,
        exponent: i32,
    },
}

#[derive(Clone, Copy)]
enum Above {
    Nothing,
    /// The value is the number rounded up to 15 digits.
    Short,
    Rest(u64),
}

const NOT_A_MAGNITUDE: KeyError = KeyError::Malformed("number is out of the range of its class");
const WRONG_TYPE: KeyError = KeyError::Malformed("number does not fit the type in the note");

/// Read a number whose class byte has been taken. The bytes alone say where it ends.
pub fn read_number(cur: &mut Cursor, class: u8, version: KeyVersion) -> Result<Number, KeyError> {
    let negative = class != class::NAN && class < ZERO;
    let of_class = if negative { negated(class) } else { class };
    if negative {
        cur.invert();
    }
    let size = match of_class {
        class::NAN => Ok(Size::Nan),
        ZERO => Ok(Size::Zero),
        UNDER_ONE | class::OVER_LONG => match version {
            KeyVersion::One => read_outer_one(cur, negative, of_class == UNDER_ONE),
            KeyVersion::Two if of_class == UNDER_ONE => read_under_one(cur),
            KeyVersion::Two => read_over_long(cur),
        },
        _ => read_middle(cur, (of_class - UNDER_ONE) as usize, version),
    };
    if negative {
        cur.invert();
    }
    size.map(|size| Number { negative, size })
}

/// Version 1, outside [1, 2^63): the double as it is, sign included.
fn read_outer_one(cur: &mut Cursor, negative: bool, under_one: bool) -> Result<Size, KeyError> {
    let raw = cur.word(8)?;
    let size = f64::from_bits(raw & !TOP_BIT);
    let in_range = if under_one {
        size > 0.0 && size < 1.0
    } else {
        size >= LONG_LIMIT as f64
    };
    if !in_range || negative != (raw & TOP_BIT != 0) {
        return Err(NOT_A_MAGNITUDE);
    }
    Ok(if size.is_infinite() {
        Size::Infinite
    } else {
        Size::Near(Binary::of_double(size), Above::Nothing)
    })
}

/// Version 2, in (0, 1).
fn read_under_one(cur: &mut Cursor) -> Result<Size, KeyError> {
    let form = cur.word(8)?;
    if form < FIRST_MOVED {
        return unpack(form, cur.word(8)?);
    }
    if form < FIRST_PLAIN {
        let moved = Binary::of_double(f64::from_bits(form >> 1));
        let above = read_rest(cur, form & 1 == 1)?;
        return Ok(Size::Near(moved.times_two_to(-SMALL_LIFT), above));
    }
    let size = f64::from_bits(form >> 2);
    if size >= 1.0 {
        return Err(NOT_A_MAGNITUDE);
    }
    let above = read_marked(cur, form & 3)?;
    Ok(Size::Near(Binary::of_double(size), above))
}

/// Version 2, from 2^63 up.
fn read_over_long(cur: &mut Cursor) -> Result<Size, KeyError> {
    let form = cur.word(8)?;
    if form == u64::MAX {
        return Ok(Size::Infinite);
    }
    if form & TOP_BIT != 0 {
        return unpack(form & !TOP_BIT, cur.word(8)?);
    }
    let raw = form >> 1 | HIGH_EXPONENT;
    if raw >= INFINITE_BITS || f64::from_bits(raw) < LONG_LIMIT as f64 {
        return Err(NOT_A_MAGNITUDE);
    }
    let above = read_rest(cur, form & 1 == 1)?;
    Ok(Size::Near(Binary::of_double(f64::from_bits(raw)), above))
}

/// In [1, 2^63), the integer part taking `width` bytes.
fn read_middle(cur: &mut Cursor, width: usize, version: KeyVersion) -> Result<Size, KeyError> {
    let whole = cur.word(width)?;
    let n = whole >> 1;
    if n == 0 || whole_width(n) != width {
        return Err(NOT_A_MAGNITUDE);
    }
    if whole & 1 == 0 {
        return Ok(Size::Whole(n));
    }
    let integer = Binary {
        bits: n,
        exponent: 0,
    };
    let (binary, above) = match version {
        KeyVersion::One => {
            let count = 53 - bit_len(n as u128);
            if count <= 0 {
                return Err(NOT_A_MAGNITUDE);
            }
            let fraction = cur.word(count.unsigned_abs().div_ceil(8) as usize)?;
            if fraction == 0 || fraction >> count != 0 {
                return Err(NOT_A_MAGNITUDE);
            }
            let bits = n << count | fraction;
            let exponent = -count;
            (Binary { bits, exponent }, Above::Nothing)
        }
        KeyVersion::Two if width == 8 => (integer, read_rest(cur, true)?),
        KeyVersion::Two => {
            let room = 8 - width;
            let field = cur.word(room)?;
            let above = read_marked(cur, field & 3)?;
            let fraction = field & !3;
            let binary = Binary {
                bits: n << (8 * room) | fraction,
                exponent: -8 * room as i32,
            };
            // Without this a whole number could be spelled as one with a fraction.
            let nothing_after_point = fraction == 0 && matches!(above, Above::Nothing);
            let not_a_double = if n < DOUBLE_WHOLE {
                binary.to_double().is_none()
            } else {
                fraction != 0
            };
            if nothing_after_point || not_a_double {
                return Err(NOT_A_MAGNITUDE);
            }
            (binary, above)
        }
    };
    Ok(Size::Near(binary, above))
}

fn read_rest(cur: &mut Cursor, follows: bool) -> Result<Above, KeyError> {
    Ok(if follows {
        Above::Rest(cur.word(8)?)
    } else {
        Above::Nothing
    })
}

fn read_marked(cur: &mut Cursor, mark: u64) -> Result<Above, KeyError> {
    if mark == mark::SHORT {
        return Ok(Above::Short);
    }
    read_rest(cur, mark != mark::EQUAL)
}

fn unpack(high: u64, low: u64) -> Result<Size, KeyError> {
    let raw = (high as u128) << 64 | low as u128;
    let coefficient = raw & ((1 << 113) - 1);
    let exponent = (raw >> 113) as i32 - EXPONENT_BIAS;
    if coefficient == 0 || coefficient >= ten_to(34) || exponent > MAX_EXPONENT {
        return Err(KeyError::Malformed("packed decimal is not one"));
    }
    Ok(Size::Packed {
        coefficient,
        exponent,
    })
}

impl Number {
    pub fn is_zero(&self) -> bool {
        matches!(self.size, Size::Zero)
    }

    pub fn to_integer(self) -> Result<i64, KeyError> {
        let n = match self.size {
            Size::Zero => 0,
            Size::Whole(n) => n as i64,
            // The one long whose magnitude is not below 2^63.
            Size::Near(b, Above::Nothing)
                if self.negative && b.to_double() == Some(LONG_LIMIT as f64) =>
            {
                return Ok(i64::MIN)
            }
            _ => return Err(WRONG_TYPE),
        };
        Ok(if self.negative { -n } else { n })
    }

    pub fn to_double(self) -> Result<f64, KeyError> {
        let exact = |b: Binary| b.to_double().ok_or(WRONG_TYPE);
        let size = match self.size {
            Size::Nan => return Ok(f64::NAN),
            Size::Zero => 0.0,
            Size::Infinite => f64::INFINITY,
            Size::Whole(bits) => exact(Binary { bits, exponent: 0 })?,
            Size::Near(b, Above::Nothing) => exact(b)?,
            Size::Near(..) | Size::Packed { .. } => return Err(WRONG_TYPE),
        };
        Ok(if self.negative { -size } else { size })
    }

    /// The decimal, whose exponent is known to need no more of the note.
    pub fn to_special_decimal(self) -> Option<Decimal128> {
        let raw: u128 = match self.size {
            Size::Nan => 0x7c << 120,
            Size::Infinite => 0x78 << 120 | (self.negative as u128) << 127,
            _ => return None,
        };
        Some(Decimal128::from_bytes(raw.to_le_bytes()))
    }

    /// The decimal of this value whose exponent has these six low bits.
    pub fn to_decimal(self, low_bits: u16) -> Result<Decimal128, KeyError> {
        let (mut coefficient, mut exponent) = match self.size {
            Size::Whole(n) => (n as u128, 0),
            Size::Packed {
                coefficient,
                exponent,
            } => (coefficient, exponent),
            Size::Near(b, above) => {
                let ruler = Ruler::new(b);
                let units = match above {
                    Above::Nothing if ruler.exact => ruler.start,
                    Above::Nothing => return Err(WRONG_TYPE),
                    Above::Short => ruler.short,
                    Above::Rest(rest) => ruler.start + rest as u128,
                };
                (units, ruler.unit)
            }
            Size::Nan | Size::Zero | Size::Infinite => return Err(WRONG_TYPE),
        };
        // From the shortest spelling, find the one with the exponent asked for.
        while coefficient % 10 == 0 {
            coefficient /= 10;
            exponent += 1;
        }
        // The first digit stays where it is, so at 34 digits the exponent is `least`.
        let least = (exponent + coefficient.ilog10() as i32 - 33).max(-EXPONENT_BIAS);
        let wanted = least + ((low_bits as i32 - (least + EXPONENT_BIAS)) & 0x3f);
        if exponent < least || wanted > exponent || wanted > MAX_EXPONENT {
            return Err(WRONG_TYPE);
        }
        let coefficient = coefficient * ten_to(exponent - wanted);
        Ok(decimal(self.negative, coefficient, wanted))
    }
}

/// The decimal zero whose 15 bits in the note are these.
pub fn zero_from_note(bits: u16) -> Result<Decimal128, KeyError> {
    let (negative, exponent) = match bits {
        20_480.. => (true, bits - 20_480),
        8_192.. => (false, bits - 8_192),
        _ => return Err(KeyError::Malformed("unknown kind of zero in the type note")),
    };
    // Both ranges are exactly as wide as the range of exponents.
    Ok(decimal(negative, 0, exponent as i32 - EXPONENT_BIAS))
}
