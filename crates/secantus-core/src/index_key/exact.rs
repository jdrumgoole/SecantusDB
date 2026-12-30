//! Exact arithmetic between binary and decimal fractions.
//!
//! A decimal's key is the largest double not above it plus the distance to it, so both have to
//! be known exactly. Everything needed is a product or quotient by powers of two and ten of a
//! number of at most 128 bits, so the big integer here only multiplies and divides by single
//! words: dividing by 10^n is dividing by 5^27 again and again, and a floor of a floor is the
//! floor of the whole quotient.

/// Bits in the significand of a double.
const DOUBLE_BITS: i32 = 53;
/// The exponent of the smallest double, 2^-1074.
const LOWEST_DOUBLE_EXPONENT: i32 = -1074;
/// Below 2^-1022 doubles have fewer than 53 bits.
const LOWEST_FULL_EXPONENT: i32 = -1022;
/// The power of two that brings subnormal doubles into the normal range on the way to a key.
pub const LIFT: i32 = 256;

const POWERS: [u128; 39] = {
    let mut p = [1u128; 39];
    let mut i = 1;
    while i < 39 {
        p[i] = p[i - 1] * 10;
        i += 1;
    }
    p
};

/// 10^n, for n in 0..=38.
pub fn ten_to(n: i32) -> u128 {
    POWERS[n as usize]
}

/// Bits up to and including the highest one set.
pub fn bit_len(n: u128) -> i32 {
    128 - n.leading_zeros() as i32
}

/// An unsigned integer of any size, lowest word first, without leading zero words.
struct Big(Vec<u64>);

impl Big {
    fn new(n: u128) -> Self {
        // Room for the longest number met here, about 1,300 bits.
        let mut words = Vec::with_capacity(24);
        words.extend([n as u64, (n >> 64) as u64]);
        let mut big = Big(words);
        big.trim();
        big
    }

    fn product(a: u128, b: u128) -> Self {
        let mut words = vec![0u64; 4];
        for (i, x) in [a as u64, (a >> 64) as u64].into_iter().enumerate() {
            let mut carry = 0u128;
            for (j, y) in [b as u64, (b >> 64) as u64].into_iter().enumerate() {
                carry += x as u128 * y as u128 + words[i + j] as u128;
                words[i + j] = carry as u64;
                carry >>= 64;
            }
            words[i + 2] = carry as u64;
        }
        let mut big = Big(words);
        big.trim();
        big
    }

    fn trim(&mut self) {
        while self.0.last() == Some(&0) {
            self.0.pop();
        }
    }

    /// The value, which the caller knows to fit.
    fn low(&self) -> u128 {
        debug_assert!(self.0.len() <= 2);
        let word = |i: usize| self.0.get(i).copied().unwrap_or(0) as u128;
        word(0) | word(1) << 64
    }

    fn multiply(&mut self, by: u64) {
        let mut carry = 0u128;
        for w in &mut self.0 {
            carry += *w as u128 * by as u128;
            *w = carry as u64;
            carry >>= 64;
        }
        if carry > 0 {
            self.0.push(carry as u64);
        }
    }

    /// Divide, rounding down. Whether nothing was lost.
    fn divide(&mut self, by: u64) -> bool {
        let mut rem = 0u128;
        for w in self.0.iter_mut().rev() {
            let part = rem << 64 | *w as u128;
            *w = (part / by as u128) as u64;
            rem = part % by as u128;
        }
        self.trim();
        rem == 0
    }

    /// Multiply by 2^n, rounding down when n is negative. Whether nothing was lost.
    fn shift(&mut self, n: i32) -> bool {
        let (words, bits) = ((n.unsigned_abs() / 64) as usize, n.unsigned_abs() % 64);
        if n >= 0 {
            self.multiply(1 << bits);
            self.0.splice(0..0, std::iter::repeat_n(0, words));
            return true;
        }
        let gone = words.min(self.0.len());
        let whole = self.0.drain(..gone).all(|w| w == 0);
        self.divide(1 << bits) && whole
    }
}

/// floor(c * 10^ten * 2^two), and whether that is exact.
fn scaled(c: u128, ten: i32, two: i32) -> (Big, bool) {
    /// 5^27, the largest power of five in a word.
    const FIVES: u64 = 5u64.pow(27);
    let mut n = Big::new(c);
    let last = 5u64.pow(ten.unsigned_abs() % 27);
    let rounds = ten.unsigned_abs() / 27;
    // 10^ten = 5^ten * 2^ten
    let shift = ten + two;
    if ten >= 0 {
        (0..rounds).for_each(|_| n.multiply(FIVES));
        n.multiply(last);
        let exact = n.shift(shift);
        return (n, exact);
    }
    // Shift up before dividing, so that no digit asked for is lost, and down after it.
    let mut exact = shift < 0 || n.shift(shift);
    for _ in 0..rounds {
        exact &= n.divide(FIVES);
    }
    exact &= n.divide(last);
    if shift < 0 {
        exact &= n.shift(shift);
    }
    (n, exact)
}

/// `bits` * 2^`exponent`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Binary {
    pub bits: u64,
    pub exponent: i32,
}

impl Binary {
    /// A positive finite double.
    pub fn of_double(d: f64) -> Self {
        let raw = d.to_bits();
        let (e, low) = ((raw >> 52) as i32, raw & ((1 << 52) - 1));
        if e == 0 {
            return Binary {
                bits: low,
                exponent: LOWEST_DOUBLE_EXPONENT,
            };
        }
        Binary {
            bits: low | 1 << 52,
            exponent: e - 1075,
        }
    }

    /// The power of two of the highest bit.
    pub fn magnitude(self) -> i32 {
        bit_len(self.bits as u128) - 1 + self.exponent
    }

    pub fn times_two_to(self, n: i32) -> Self {
        Binary {
            exponent: self.exponent + n,
            ..self
        }
    }

    /// The same value with exactly 53 bits, if it has no more.
    fn full(self) -> Option<Self> {
        let spare = DOUBLE_BITS - bit_len(self.bits as u128);
        let bits = if spare >= 0 {
            self.bits << spare
        } else {
            let cut = self.bits >> -spare;
            if cut << -spare != self.bits {
                return None;
            }
            cut
        };
        Some(Binary {
            bits,
            exponent: self.exponent - spare,
        })
    }

    /// The double of exactly this value, if there is one.
    pub fn to_double(self) -> Option<f64> {
        let n = self.full()?;
        let e = n.magnitude();
        if e > 1023 {
            return None;
        }
        if e >= LOWEST_FULL_EXPONENT {
            let low = n.bits & ((1 << 52) - 1);
            return Some(f64::from_bits(((e + 1023) as u64) << 52 | low));
        }
        let lost = LOWEST_DOUBLE_EXPONENT - n.exponent;
        let bits = n.bits.checked_shr(lost as u32).unwrap_or(0);
        (bits != 0 && bits << lost == n.bits).then(|| f64::from_bits(bits))
    }
}

/// The largest number of 53 bits that is not above c * 10^ten, and whether it is equal.
/// Only for values from about 10^-400 to 10^400.
pub fn cut_to_double(c: u128, ten: i32) -> (Binary, bool) {
    // 217705 / 2^16 is just under log2(10): this aims at 60 bits and gets 59 to 62.
    let magnitude = bit_len(c) - 1 + ((ten * 217_705) >> 16);
    let two = 60 - magnitude;
    let (n, exact) = scaled(c, ten, two);
    let n = n.low() as u64;
    let over = bit_len(n as u128) - DOUBLE_BITS;
    let bits = n >> over;
    let cut = Binary {
        bits,
        exponent: over - two,
    };
    (cut, exact && bits << over == n)
}

/// `digits` * 10^(`power` - 33), with 10^33 <= `digits` < 10^34: 34 significant digits, the
/// precision of a decimal. `power` is the power of ten of the first digit.
#[derive(Clone, Copy, Debug)]
struct Digits34 {
    digits: u128,
    power: i32,
}

/// `b` cut to 34 digits, and whether that is exact.
fn cut_to_digits(b: Binary) -> (Digits34, bool) {
    // 78913 / 2^18 is just under log10(2); the guess is at most one off.
    let mut power = (b.magnitude() * 78_913) >> 18;
    loop {
        let (n, exact) = scaled(b.bits as u128, 33 - power, b.exponent);
        let digits = n.low();
        if digits >= ten_to(34) {
            power += 1;
        } else if digits < ten_to(33) {
            power -= 1;
        } else {
            return (Digits34 { digits, power }, exact);
        }
    }
}

/// a * b cut to 34 digits.
fn cut_product(a: Digits34, b: Digits34) -> Digits34 {
    let mut n = Big::product(a.digits, b.digits);
    n.divide(ten_to(16) as u64);
    n.divide(ten_to(17) as u64);
    let digits = n.low();
    let power = a.power + b.power;
    if digits < ten_to(34) {
        return Digits34 { digits, power };
    }
    Digits34 {
        digits: digits / 10,
        power: power + 1,
    }
}

/// For x = c * 10^ten from 2^-1074 up to 2^-1022: the number of 53 bits that stands in for the
/// largest double below it.
///
/// Doubles of this size have lost low bits, so the format computes with x * 2^256. It rounds
/// that product, and 2^256 itself, down to 34 digits first, and keeps the plain double when it is
/// larger. The roundings are part of the format: exact arithmetic gives other bytes.
pub fn cut_tiny(c: u128, ten: i32) -> Binary {
    let extra = 33 - c.ilog10() as i32;
    let x = Digits34 {
        digits: c * ten_to(extra),
        power: ten - extra + 33,
    };
    let lifted = cut_product(x, two_to(LIFT));
    let (fine, _) = cut_to_double(lifted.digits, lifted.power - 33);
    let fine = fine.times_two_to(-LIFT);

    let (cut, _) = cut_to_double(c, ten);
    let lost = LOWEST_DOUBLE_EXPONENT - cut.exponent;
    let bits = cut.bits >> lost;
    // The highest bit is still there, so shifting back gives 53 bits again.
    let coarse = Binary {
        bits: bits << lost,
        exponent: cut.exponent,
    };
    // Both have 53 bits, so the exponent decides first.
    if (coarse.exponent, coarse.bits) > (fine.exponent, fine.bits) {
        coarse
    } else {
        fine
    }
}

/// Undo the lift of [`cut_tiny`] with the format's own roundings: `lifted` * 2^-256 as 34 digits
/// and the power of ten they count.
pub fn undo_lift(lifted: Binary) -> (u128, i32) {
    let (lifted, _) = cut_to_digits(lifted);
    let back = cut_product(lifted, two_to(-LIFT));
    (back.digits, back.power - 33)
}

/// 2^n cut to 34 digits.
fn two_to(n: i32) -> Digits34 {
    let one = Binary {
        bits: 1,
        exponent: n,
    };
    cut_to_digits(one).0
}

/// Whether [`cut_tiny`] and its roundings apply to a number of this [`Binary::magnitude`].
pub fn is_tiny(magnitude: i32) -> bool {
    magnitude < LOWEST_FULL_EXPONENT
}

/// The decimals around a binary number, counted in its *unit*: one in its 34th digit. Every
/// decimal from it up to the next double is a whole number of units.
pub struct Ruler {
    /// The unit is 10^`unit`.
    pub unit: i32,
    /// The number itself, rounded up to a whole unit: where distances are measured from.
    pub start: u128,
    /// Whether `start` is the number itself.
    pub exact: bool,
    /// The number rounded up to 15 digits: the short decimal people write for this double.
    pub short: u128,
}

impl Ruler {
    pub fn new(b: Binary) -> Self {
        let (d, exact) = cut_to_digits(b);
        let unit = d.power - 33;
        let round_up = |n: u128, more: bool| n + more as u128;
        let coarse = ten_to(19);
        let short = round_up(d.digits / coarse, d.digits % coarse != 0 || !exact) * coarse;
        let start = if is_tiny(b.magnitude()) {
            let (digits, unit) = undo_lift(b.times_two_to(LIFT));
            // Cutting may have dropped it below a power of ten: then its digits are finer.
            digits.div_ceil(ten_to(d.power - 33 - unit))
        } else {
            round_up(d.digits, !exact)
        };
        Ruler {
            unit,
            start,
            exact,
            short,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaled_agrees_with_small_arithmetic() {
        for c in [1u128, 7, 999, 123_456_789] {
            for ten in -12i32..12 {
                for two in -20i32..20 {
                    let (mut num, mut den) = (c, 1u128);
                    *(if ten < 0 { &mut den } else { &mut num }) *= ten_to(ten.abs());
                    *(if two < 0 { &mut den } else { &mut num }) *= 1 << two.abs();
                    let (n, exact) = scaled(c, ten, two);
                    assert_eq!((n.low(), exact), (num / den, num % den == 0));
                }
            }
        }
    }

    #[test]
    fn doubles_survive_the_split() {
        for d in [
            1.0,
            0.1,
            f64::MAX,
            f64::MIN_POSITIVE,
            5e-324,
            1.2e-310,
            4503599627370497.5,
        ] {
            assert_eq!(Binary::of_double(d).to_double(), Some(d));
        }
        let half_of_smallest = Binary {
            bits: 1,
            exponent: -1075,
        };
        assert_eq!(half_of_smallest.to_double(), None);
        let past_53_bits = Binary {
            bits: (1 << 53) + 1,
            exponent: 0,
        };
        assert_eq!(past_53_bits.to_double(), None);
    }

    #[test]
    fn cutting_never_rounds_up() {
        let (d, exact) = cut_to_double(1, -1);
        assert!(!exact);
        // The double written 0.1 is above a tenth; the one below it is wanted.
        assert_eq!(d.to_double().unwrap().to_bits(), 0.1f64.to_bits() - 1);
        assert_eq!(
            cut_to_double(25, -2),
            (
                Binary {
                    bits: 1 << 52,
                    exponent: -54
                },
                true
            )
        );
    }

    #[test]
    fn ruler_of_a_third_of_four() {
        let r = Ruler::new(Binary::of_double(1.333_333_333_333_333_3));
        assert_eq!(r.unit, -33);
        assert_eq!(r.start, 1_333_333_333_333_333_259_318_465_024_989_564);
        assert_eq!(r.short, 1_333_333_333_333_340_000_000_000_000_000_000);
        assert!(!r.exact);
    }
}
