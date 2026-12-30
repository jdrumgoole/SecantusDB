//! The 8-byte blocks: their tables, which row a block uses, packing and unpacking.

use super::Error;

/// The unsigned number that stands for one entry in a block, or [`MISSING`].
pub type Slot = u128;

/// The mark of a missing entry. As a number it fits no row.
pub const MISSING: Slot = u128::MAX;

/// No slot value: nothing repeats it.
pub const NO_SLOT: Slot = u128::MAX - 1;

/// The entries that one unit of a run block stands for.
pub const RUN_UNIT: u64 = 120;
/// The most units in one run block.
pub const MAX_RUN_UNITS: u64 = 16;

const TABLES: usize = 4;

struct Row {
    tag: u64,
    slots: usize,
    width: u32,
}

struct Table {
    /// The low bits of a slot that hold the count.
    count_bits: u32,
    /// The bits that one count stands for.
    unit: u32,
    rows: &'static [Row],
}

const fn row(tag: u64, slots: usize, width: u32) -> Row {
    Row { tag, slots, width }
}

/// N, A, B and C, each with its rows from the most slots to one slot.
static TABLE: [Table; TABLES] = [
    Table {
        count_bits: 0,
        unit: 1,
        rows: &[
            row(0x1, 60, 1),
            row(0x2, 30, 2),
            row(0x3, 20, 3),
            row(0x4, 15, 4),
            row(0x5, 12, 5),
            row(0x6, 10, 6),
            row(0x07, 8, 7),
            row(0x08, 7, 8),
            row(0x9, 6, 10),
            row(0xa, 5, 12),
            row(0xb, 4, 15),
            row(0xc, 3, 20),
            row(0xd, 2, 30),
            row(0xe, 1, 60),
        ],
    },
    Table {
        count_bits: 4,
        unit: 1,
        rows: &[
            row(0x17, 9, 6),
            row(0x27, 8, 7),
            row(0x37, 7, 8),
            row(0x47, 6, 9),
            row(0x57, 5, 11),
            row(0x67, 4, 14),
            row(0x77, 3, 18),
            row(0x87, 2, 28),
            row(0x97, 1, 56),
        ],
    },
    Table {
        count_bits: 4,
        unit: 4,
        rows: &[
            row(0x18, 7, 8),
            row(0x28, 6, 9),
            row(0x38, 5, 11),
            row(0x48, 4, 14),
            row(0x58, 3, 18),
            row(0x68, 2, 28),
            row(0x78, 1, 56),
        ],
    },
    Table {
        count_bits: 5,
        unit: 4,
        rows: &[
            row(0x88, 6, 9),
            row(0x98, 5, 11),
            row(0xa8, 4, 14),
            row(0xb8, 3, 18),
            row(0xc8, 2, 28),
            row(0xd8, 1, 56),
        ],
    },
];

/// For each table, the slots of the narrowest row that is at least so many bits wide; 0 if none is.
static SLOTS_FOR_WIDTH: [[u8; 134]; TABLES] = slots_for_width();
/// For each table, a bit for each slot count that has a row.
static HAS_ROW: [u64; TABLES] = has_row();

const fn slots_for_width() -> [[u8; 134]; TABLES] {
    let mut result = [[0; 134]; TABLES];
    let mut t = 0;
    while t < TABLES {
        let mut r = TABLE[t].rows.len();
        while r > 0 {
            r -= 1;
            let mut width = 0;
            while width <= TABLE[t].rows[r].width {
                result[t][width as usize] = TABLE[t].rows[r].slots as u8;
                width += 1;
            }
        }
        t += 1;
    }
    result
}

const fn has_row() -> [u64; TABLES] {
    let mut result = [0; TABLES];
    let mut t = 0;
    while t < TABLES {
        let mut r = 0;
        while r < TABLE[t].rows.len() {
            result[t] |= 1 << TABLE[t].rows[r].slots;
            r += 1;
        }
        t += 1;
    }
    result
}

/// For each table, the most slots that a row can have so that a value fits it. 0: it fits no row.
#[derive(Clone, Copy, Debug)]
pub struct Most([u8; TABLES]);

impl Most {
    /// Of no values at all.
    pub const ANY: Most = Most([60, 9, 7, 6]);

    pub fn of(slot: Slot) -> Most {
        if slot == MISSING {
            return Most::ANY;
        }
        let mut most = [0; TABLES];
        most[0] = SLOTS_FOR_WIDTH[0][bits(slot + 1)];
        // Every row of A to C has a number of at least 2 bits.
        for t in 1..TABLES {
            let (count, number) = split(&TABLE[t], slot);
            let refuses_ones = count == 0 || count == max_count(&TABLE[t]);
            let width = bits(number + Slot::from(refuses_ones)) + TABLE[t].count_bits as usize;
            most[t] = SLOTS_FOR_WIDTH[t][width];
        }
        Most(most)
    }

    pub fn fits_some_row(self) -> bool {
        self.0 != [0; TABLES]
    }

    /// Of the values of both.
    pub fn both(self, other: Most) -> Most {
        Most(std::array::from_fn(|t| self.0[t].min(other.0[t])))
    }

    /// Whether one table can hold `count` such values in one block.
    pub fn allows(self, count: usize) -> bool {
        self.0.iter().any(|&most| usize::from(most) >= count)
    }
}

fn bits(v: u128) -> usize {
    (u128::BITS - v.leading_zeros()) as usize
}

fn max_count(table: &Table) -> u32 {
    (1 << table.count_bits) - 1
}

/// The count and the number of a slot value in table A, B or C.
fn split(table: &Table, slot: Slot) -> (u32, u128) {
    if slot == 0 {
        return (0, 0);
    }
    let count = (slot.trailing_zeros() / table.unit).min(max_count(table));
    (count, slot >> (count * table.unit))
}

/// A slot value that waits to be written.
#[derive(Clone, Copy, Debug)]
pub struct Waiting {
    pub slot: Slot,
    pub most: Most,
}

impl Waiting {
    pub fn new(slot: Slot) -> Waiting {
        Waiting {
            slot,
            most: Most::of(slot),
        }
    }
}

/// Packs the first of the waiting values, at least one, into a block: its number and how many it took.
pub fn pack(waiting: &[Waiting]) -> (u64, usize) {
    let (table, slots) = choose(waiting);
    let table = &TABLE[table];
    let row = table
        .rows
        .iter()
        .find(|row| row.slots == slots)
        .expect("a row with these slots was chosen");
    let mut word = row.tag;
    let mut shift = tag_bits(row.tag);
    for value in &waiting[..slots] {
        let field = if value.slot == MISSING {
            ones(row.width)
        } else if table.count_bits == 0 {
            value.slot as u64
        } else {
            let (count, number) = split(table, value.slot);
            (number as u64) << table.count_bits | u64::from(count)
        };
        word |= field << shift;
        shift += row.width;
    }
    (word, slots)
}

/// The table and the slot count of the row with the most slots that the first waiting values fill.
/// Among equals the first table wins.
fn choose(waiting: &[Waiting]) -> (usize, usize) {
    let mut best = (0, 0);
    for (t, has_row) in HAS_ROW.iter().enumerate() {
        let mut most = u8::MAX;
        for (i, value) in waiting.iter().enumerate() {
            most = most.min(value.most.0[t]);
            let slots = i + 1;
            if usize::from(most) < slots {
                break;
            }
            if has_row >> slots & 1 == 1 && slots > best.1 {
                best = (t, slots);
            }
        }
    }
    debug_assert!(best.1 > 0, "a waiting value fits some row");
    // Nine values that would fit six bits plainly do not take the nine slots of table A.
    let is_plain = |value: &Waiting| value.slot == MISSING || value.slot < 63;
    if best == (1, 9) && waiting[..9].iter().all(is_plain) {
        return (0, 8);
    }
    best
}

fn ones(width: u32) -> u64 {
    (1 << width) - 1
}

/// Tags 7 and 8 have four bits more than the others.
fn tag_bits(tag: u64) -> u32 {
    if matches!(tag & 15, 7 | 8) {
        8
    } else {
        4
    }
}

/// A run block of 1 to [`MAX_RUN_UNITS`] units.
pub fn pack_run(units: u64) -> u64 {
    0xf | (units - 1) << 4
}

/// A block being read.
#[derive(Clone, Debug, Default)]
pub struct Unpacked {
    word: u64,
    left: usize,
    width: u32,
    count_bits: u32,
    unit: u32,
    run: u64,
}

impl Unpacked {
    pub fn new(word: u64) -> Result<Unpacked, Error> {
        let tag = match word & 15 {
            0 => return Err(Error::new(8_787_300, "invalid selector 0")),
            0xf => {
                return Ok(Unpacked {
                    run: ((word >> 4 & 15) + 1) * RUN_UNIT,
                    ..Unpacked::default()
                })
            }
            7 | 8 => word & 0xff,
            tag => tag,
        };
        for table in &TABLE {
            if let Some(row) = table.rows.iter().find(|row| row.tag == tag) {
                return Ok(Unpacked {
                    word: word >> tag_bits(tag),
                    left: row.slots,
                    width: row.width,
                    count_bits: table.count_bits,
                    unit: table.unit,
                    run: 0,
                });
            }
        }
        Err(Error::new(8_787_301, "invalid extended selector"))
    }

    pub fn is_done(&self) -> bool {
        self.left == 0 && self.run == 0
    }

    /// The next slot value, or `None` at the end of the block. A run repeats `last`. `width` is that
    /// of the type's numbers, 64 or 128 bits: a shift is taken modulo it, and higher bits are lost.
    pub fn next(&mut self, last: Slot, width: u32) -> Option<Slot> {
        if self.run > 0 {
            self.run -= 1;
            return Some(last);
        }
        self.left = self.left.checked_sub(1)?;
        let field = self.word & ones(self.width);
        self.word >>= self.width;
        if field == ones(self.width) {
            return Some(MISSING);
        }
        if self.count_bits == 0 {
            return Some(Slot::from(field));
        }
        let count = (field & ones(self.count_bits)) as u32;
        let slot = Slot::from(field >> self.count_bits) << (count * self.unit % width);
        Some(if width == 64 {
            Slot::from(slot as u64)
        } else {
            slot
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unpack(word: u64) -> Vec<Slot> {
        let mut block = Unpacked::new(word).unwrap();
        std::iter::from_fn(|| block.next(0, 128)).collect()
    }

    #[test]
    fn every_row_gives_back_its_largest_values() {
        for (t, table) in TABLE.iter().enumerate() {
            for row in table.rows {
                let used = tag_bits(row.tag) + row.slots as u32 * row.width;
                assert!((62..=64).contains(&used));
                let number_bits = row.width - table.count_bits;
                let largest = Slot::from(ones(number_bits)).saturating_sub(1);
                for count in 0..=max_count(table) {
                    let slot = largest << (count * table.unit);
                    if t > 0 && split(table, slot).0 != count {
                        continue;
                    }
                    assert!(usize::from(Most::of(slot).0[t]) >= row.slots);
                    let values = vec![Waiting::new(slot); row.slots];
                    let (word, taken) = pack(&values);
                    assert!(taken >= 1);
                    assert_eq!(unpack(word), vec![slot; taken]);
                }
            }
        }
    }

    #[test]
    fn all_ones_does_not_fit() {
        assert_eq!(Most::of(0).0[0], 60);
        assert_eq!(Most::of(1).0[0], 30);
        assert_eq!(Most::of((1 << 60) - 2).0[0], 1);
        assert_eq!(Most::of((1 << 60) - 1).0[0], 0);
        // 3 << 1 has all ones in two bits, with a count between the ends.
        assert_eq!(Most::of(3).0[1], 8);
        assert_eq!(Most::of(3 << 1).0[1], 9);
        assert_eq!(Most::of(3 << 15).0[1], 8);
        assert!(!Most::of((1 << 61) - 1).fits_some_row());
    }

    #[test]
    fn nine_small_values_take_eight_slots() {
        assert_eq!(pack(&[Waiting::new(1); 9]).1, 8);
        assert_eq!(pack(&[Waiting::new(64); 9]).1, 9);
    }

    #[test]
    fn unknown_tags_are_refused() {
        assert_eq!(Unpacked::new(0).unwrap_err().code, 8_787_300);
        for tag in [0xa7, 0xf7, 0xe8, 0xf8] {
            assert_eq!(Unpacked::new(tag).unwrap_err().code, 8_787_301);
        }
    }
}
