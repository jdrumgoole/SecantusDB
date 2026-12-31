//! Writes the entries of one scalar field: a whole column, or one leaf of an object section.

use super::block::{
    pack, pack_run, Most, Slot, Waiting, MAX_RUN_UNITS, MISSING, NO_SLOT, RUN_UNIT,
};
use super::number::{
    control_bits, double_from_number, double_number, from_low_first, integer, object_id_number,
    smallest_scale, text_number, unzigzag64, zigzag128, zigzag64, Kind, Scale, RAW,
};
use super::value::{BINARY, CODE, DECIMAL, STRING};

/// The most entries that one block other than a run holds.
const MAX_SLOTS: u64 = 60;
/// The most blocks under one control byte.
const MAX_BLOCKS: u8 = 16;

/// The bytes before the content of a shared buffer.
pub const HEADER: usize = 16;
/// The longest text that lies inside its object.
const SHORT: usize = 15;
/// The types whose differences are kept in 128 bits, also those of values that have no number.
const WIDE: [u8; 4] = [STRING, CODE, BINARY, DECIMAL];
/// A leaf of a section without anything written.
const LEAF: usize = 256;

/// A buffer of at first `first` bytes that has grown to hold so many.
pub fn grown(bytes: usize, first: usize) -> usize {
    if bytes <= first {
        first + HEADER
    } else {
        (bytes + HEADER).next_power_of_two()
    }
}

/// The last entry that was not missing.
#[derive(Clone, Debug)]
struct Previous {
    ty: u8,
    kind: Kind,
    payload: Vec<u8>,
    /// Its number; that of a double at the current scale. 64-bit numbers have their sign carried up.
    number: i128,
    /// Its difference from the entry before it.
    difference: i64,
}

/// An element of the stream, in the order of a section: the first entry it covers, and its place.
#[derive(Clone, Copy, Debug)]
pub struct Start {
    pub entry: u64,
    pub at: usize,
}

#[derive(Clone, Debug)]
pub struct Stream {
    pub out: Vec<u8>,
    /// Where the elements begin; kept only in a section.
    pub starts: Option<Vec<Start>>,
    /// The entries that literals and written blocks cover.
    covered: u64,
    /// The control byte that the next block may join.
    control: Option<usize>,
    /// The next block begins a control byte in any case.
    pub cut: bool,
    previous: Option<Previous>,
    scale: Scale,
    waiting: Vec<Waiting>,
    /// Of all waiting values.
    most: Most,
    /// The last slot value written; 0 after a literal and at the start.
    last: Slot,
    /// So many further entries have the slot value `last`. Nothing waits then.
    run: u64,
    /// A block was written since this was last cleared.
    wrote: bool,
    /// The room of the text in which the server keeps the last value as an element.
    room: usize,
    /// The blocks under the last control byte are as good as written: the scale went up after them.
    finished: bool,
}

impl Stream {
    /// A stream of which nothing is known yet: the start of a column, or what follows a section.
    pub fn new() -> Stream {
        Stream {
            out: Vec::new(),
            starts: None,
            covered: 0,
            control: None,
            cut: false,
            previous: None,
            scale: RAW,
            waiting: Vec::new(),
            most: Most::ANY,
            last: 0,
            run: 0,
            wrote: false,
            room: SHORT,
            finished: false,
        }
    }

    /// A stream after `out`, which ends with the literal of this value.
    pub fn after_literal(out: Vec<u8>, ty: u8, payload: &[u8]) -> Stream {
        let mut stream = Stream::new();
        stream.out = out;
        stream.set_reference(ty, payload);
        stream
    }

    /// The stream of a leaf whose first value stands in the reference of the section.
    pub fn of_leaf(ty: u8, payload: &[u8]) -> Stream {
        let mut stream = Stream::after_literal(Vec::new(), ty, payload);
        stream.starts = Some(Vec::new());
        stream
    }

    /// A stream after blocks: `payload` is the double before, which has a number at `scale`, and `control` the control byte that a block of this scale may join.
    /// The entries to come were in blocks, so the first ones do not make up a run.
    pub fn after_doubles(
        out: Vec<u8>,
        control: Option<usize>,
        payload: &[u8],
        scale: Scale,
    ) -> Stream {
        let mut stream = Stream::after_literal(out, super::value::DOUBLE, payload);
        stream.set_scale(scale);
        stream.last = NO_SLOT;
        stream.control = control;
        stream
    }

    /// Forgets the values, as after an object section. What is written stays.
    pub fn restart(&mut self) {
        let out = std::mem::take(&mut self.out);
        *self = Stream::new();
        self.out = out;
    }

    pub fn is_double(&self) -> bool {
        matches!(&self.previous, Some(p) if p.kind == Kind::Double)
    }

    pub fn push(&mut self, ty: u8, payload: &[u8]) {
        let kind = Kind::of(ty, payload);
        let Some(previous) = &mut self.previous else {
            return self.write_literal(ty, payload);
        };
        if previous.ty != ty || previous.kind != kind {
            return self.write_literal(ty, payload);
        }
        if kind == Kind::Double {
            return self.push_double(payload);
        }
        let Some((slot, number, difference)) = follow(previous, payload) else {
            return self.write_literal(ty, payload);
        };
        let value = Waiting::new(slot);
        // The widest difference of 128 bits looks like the mark of a missing entry.
        if slot == MISSING || !value.most.fits_some_row() {
            return self.write_literal(ty, payload);
        }
        previous.payload.clear();
        previous.payload.extend_from_slice(payload);
        previous.number = number;
        previous.difference = difference;
        self.keep(payload.len());
        self.add(value);
    }

    pub fn push_missing(&mut self) {
        self.wrote = false;
        self.add(Waiting::new(MISSING));
        if self.wrote && self.is_double() && self.waiting.len() as u64 + self.run == 1 {
            self.lower_scale();
        }
    }

    /// The same as `count` times `push_missing`, in a time that does not grow with `count`.
    pub fn push_missing_times(&mut self, count: u64) {
        for done in 0..count {
            if self.run > 0 && self.last == MISSING {
                self.run += count - done;
                return;
            }
            self.push_missing();
        }
    }

    /// Writes what waits.
    pub fn flush(&mut self) {
        self.end_run();
        while !self.waiting.is_empty() {
            self.write_block();
        }
    }

    fn write_literal(&mut self, ty: u8, payload: &[u8]) {
        self.flush();
        self.begin_element();
        self.out.extend_from_slice(&[ty, 0]);
        self.out.extend_from_slice(payload);
        self.covered += 1;
        self.set_reference(ty, payload);
    }

    /// The state right after the literal of this value.
    fn set_reference(&mut self, ty: u8, payload: &[u8]) {
        let kind = Kind::of(ty, payload);
        let mut previous = match self.previous.take() {
            Some(previous) => previous,
            None => Previous {
                ty,
                kind,
                payload: Vec::new(),
                number: 0,
                difference: 0,
            },
        };
        previous.ty = ty;
        previous.kind = kind;
        previous.payload.clear();
        previous.payload.extend_from_slice(payload);
        previous.difference = 0;
        self.scale = RAW;
        previous.number = match kind {
            Kind::Double => {
                let v = double(payload);
                self.scale = smallest_scale(v);
                double_number(v, self.scale).unwrap_or(0).into()
            }
            _ => number(kind, payload).unwrap_or(0),
        };
        self.previous = Some(previous);
        self.keep(payload.len());
        self.control = None;
        self.cut = false;
        self.last = 0;
    }

    /// The last value is put into its text, whose room at least doubles when it grows.
    fn keep(&mut self, payload: usize) {
        let element = payload + 2;
        if element > self.room {
            self.room = element.max(2 * self.room);
        }
    }

    /// A command is over: a long last value gets a text of just its length.
    pub fn settle(&mut self) {
        let element = self.previous.as_ref().map_or(0, |p| p.payload.len() + 2);
        if element > SHORT {
            self.room = element;
        }
    }

    /// The entries so far were read from a column: only the last one was put into the text.
    pub fn settle_read(&mut self) {
        self.room = SHORT;
        self.keep(self.previous.as_ref().map_or(0, |p| p.payload.len()));
    }

    /// The end of a command for a leaf: nothing is left of the longer values before.
    pub fn settle_leaf(&mut self) {
        self.room = SHORT;
        self.settle();
    }

    /// The blocks under a control byte that may take more.
    fn blocks(&self) -> usize {
        let control = self.control.filter(|_| !self.finished);
        let blocks = control.map_or(0, |at| (self.out.len() - at - 1) / 8);
        blocks % usize::from(MAX_BLOCKS)
    }

    /// The bytes the server keeps for the last value and for what waits.
    fn waiting_bytes(&self) -> usize {
        let is_wide = matches!(&self.previous, Some(p) if WIDE.contains(&p.ty));
        let last = if self.room > SHORT { self.room + 1 } else { 0 };
        last + self.waiting.len() * if is_wide { 48 } else { 24 }
    }

    /// The bytes the server keeps for a column of its own: of what is written, only the blocks under the
    /// last control byte.
    pub fn memory(&self) -> usize {
        let blocks = self.blocks();
        let written = if blocks > 0 {
            HEADER + 1 + 8 * blocks
        } else {
            0
        };
        self.waiting_bytes() + written
    }

    /// The same for a column that was read back and to which nothing was added yet.
    pub fn read_memory(&self) -> usize {
        let is_wide = matches!(&self.previous, Some(p) if WIDE.contains(&p.ty));
        let waiting = match self.waiting.len() {
            0 => 0,
            count => count.next_power_of_two() * if is_wide { 48 } else { 24 },
        };
        let last = if self.room > SHORT { self.room + 1 } else { 0 };
        let blocks = self.blocks();
        let written = match &self.previous {
            _ if blocks > 0 => 1 + 8 * blocks,
            // Nothing after a literal: its type, an empty name and the value.
            Some(p) if self.control.is_none() && self.waiting.is_empty() && self.run == 0 => {
                2 + p.payload.len()
            }
            _ => 0,
        };
        last + waiting + grown(written, 32)
    }

    /// As [`Stream::memory`], for a leaf of a section. All that is written stays, with a record for each
    /// literal and each full run of blocks.
    pub fn leaf_memory(&self) -> usize {
        let starts = self.starts.as_ref().map_or(0, Vec::len);
        let done = starts - usize::from(self.blocks() > 0);
        LEAF + grown(self.out.len(), 32) + 16 * done + self.waiting_bytes()
    }

    fn begin_element(&mut self) {
        let start = Start {
            entry: self.covered,
            at: self.out.len(),
        };
        if let Some(starts) = &mut self.starts {
            starts.push(start);
        }
    }

    /// Adds the slot value of the next entry.
    fn add(&mut self, value: Waiting) {
        if self.waiting.is_empty() {
            if value.slot == self.last {
                self.run += 1;
                return;
            }
            self.end_run();
        }
        self.wait(value, true);
    }

    /// Makes a value wait, after the blocks that must be written first. When these take all that waits,
    /// the value may begin a run.
    fn wait(&mut self, value: Waiting, may_run: bool) {
        loop {
            let most = self.most.both(value.most);
            if most.allows(self.waiting.len() + 1) {
                self.most = most;
                self.waiting.push(value);
                return;
            }
            self.write_block();
            if may_run && self.waiting.is_empty() && value.slot == self.last {
                self.run = 1;
                return;
            }
        }
    }

    /// Writes the run blocks of an open run; what is left of it waits.
    fn end_run(&mut self) {
        let mut left = std::mem::take(&mut self.run);
        while left >= RUN_UNIT {
            let units = (left / RUN_UNIT).min(MAX_RUN_UNITS);
            self.put_word(pack_run(units), units * RUN_UNIT);
            left -= units * RUN_UNIT;
        }
        if left > 0 {
            let value = Waiting::new(self.last);
            for _ in 0..left {
                self.wait(value, false);
            }
        }
    }

    fn write_block(&mut self) {
        let (word, slots) = pack(&self.waiting);
        self.last = self.waiting[slots - 1].slot;
        self.put_word(word, slots as u64);
        self.set_waiting_after(slots);
    }

    fn set_waiting_after(&mut self, written: usize) {
        self.waiting.drain(..written);
        self.most = self
            .waiting
            .iter()
            .fold(Most::ANY, |most, value| most.both(value.most));
    }

    fn put_word(&mut self, word: u64, entries: u64) {
        let high = control_bits(self.scale);
        self.finished = false;
        match self.control {
            Some(at)
                if !self.cut
                    && self.out[at] & 0xf0 == high
                    && self.out[at] & 0x0f < MAX_BLOCKS - 1 =>
            {
                self.out[at] += 1;
            }
            _ => {
                self.begin_element();
                self.control = Some(self.out.len());
                self.cut = false;
                self.out.push(high);
            }
        }
        self.out.extend_from_slice(&word.to_le_bytes());
        self.covered += entries;
        self.wrote = true;
    }

    // Doubles.

    fn push_double(&mut self, payload: &[u8]) {
        let previous = self.previous.as_ref().expect("a double came before");
        if previous.payload == payload {
            return self.add(Waiting::new(0));
        }
        self.wrote = false;
        let v = double(payload);
        if double_number(v, self.scale).is_none() && self.raise_scale(v) {
            self.set_double(payload);
            return;
        }
        let number = double_number(v, self.scale).expect("the scale was raised for it");
        let value = Waiting::new(difference(number, self.double_number()));
        if !value.most.fits_some_row() {
            return self.write_literal(super::value::DOUBLE, payload);
        }
        self.set_double(payload);
        self.add(value);
        if self.wrote {
            self.lower_scale();
        }
    }

    /// The number of the previous double at the current scale.
    fn double_number(&self) -> i64 {
        self.previous.as_ref().map_or(0, |p| p.number as i64)
    }

    fn set_double(&mut self, payload: &[u8]) {
        if let Some(previous) = &mut self.previous {
            previous.payload.clear();
            previous.payload.extend_from_slice(payload);
        }
        self.set_scale(self.scale);
    }

    /// Changes the scale; the previous double has a number at it.
    fn set_scale(&mut self, scale: Scale) {
        self.scale = scale;
        if let Some(previous) = &mut self.previous {
            let number = double_number(double(&previous.payload), scale);
            debug_assert!(number.is_some());
            previous.number = number.unwrap_or(0).into();
        }
    }

    /// Raises the scale to one at which `v` has a number. When what waits can be taken along, `v` is
    /// made to wait with it and the answer is true. Otherwise what waits is written.
    fn raise_scale(&mut self, v: f64) -> bool {
        let next = (self.scale + 1..=RAW)
            .find(|&scale| double_number(v, scale).is_some())
            .unwrap_or(RAW);
        if self.run < MAX_SLOTS {
            let (base, mut entries) = self.waiting_doubles();
            // Raw only when no decimal scale has a number for the value.
            let mut scales = next..=next.max(RAW - 1);
            let scale = scales.find(|&scale| {
                let has_number = |v: f64| double_number(v, scale).is_some();
                has_number(v)
                    && has_number(base)
                    && entries.iter().flatten().all(|&v| has_number(v))
            });
            if let Some(scale) = scale {
                entries.push(Some(v));
                let values = at_scale(base, &entries, scale);
                let most = most_of(&values);
                if most.allows(values.len()) {
                    self.scale = scale;
                    if let [value] = values[..] {
                        self.add(value);
                    } else {
                        self.run = 0;
                        self.waiting = values;
                        self.most = most;
                    }
                    return true;
                }
            }
        }
        self.flush();
        // These blocks do not lower the scale again.
        self.wrote = false;
        let previous = self.previous.as_ref().map_or(0.0, |p| double(&p.payload));
        let scale = (next..RAW)
            .find(|&scale| {
                double_number(v, scale).is_some() && double_number(previous, scale).is_some()
            })
            .unwrap_or(RAW);
        self.finished |= scale != self.scale;
        self.set_scale(scale);
        false
    }

    /// After a block: goes to the lowest scale that does for all that waits and for the entry before.
    fn lower_scale(&mut self) {
        let previous = self.previous.as_ref().map_or(0.0, |p| double(&p.payload));
        if self.scale == 0 || smallest_scale(previous) >= self.scale {
            return;
        }
        let (base, entries) = self.waiting_doubles();
        let scale = entries
            .iter()
            .flatten()
            .fold(smallest_scale(base), |s, &v| s.max(smallest_scale(v)));
        let has_number = |v: f64| double_number(v, scale).is_some();
        if scale >= self.scale || !entries.iter().flatten().all(|&v| has_number(v)) {
            return;
        }
        if !has_number(base) {
            self.cut = true;
            return;
        }
        let values = at_scale(base, &entries, scale);
        self.set_scale(scale);
        self.waiting.clear();
        self.most = Most::ANY;
        self.run = 0;
        if values.iter().all(|value| value.slot == self.last) {
            self.run = values.len() as u64;
        } else {
            for value in values {
                self.wait(value, false);
            }
        }
    }

    /// The doubles that wait, or make up the open run, and the one before them.
    fn waiting_doubles(&self) -> (f64, Vec<Option<f64>>) {
        let mut number = self.double_number();
        let mut entries: Vec<Option<f64>> = Vec::with_capacity(self.waiting.len() + 1);
        let run = std::iter::repeat_n(self.last, self.run as usize);
        for slot in run.chain(self.waiting.iter().rev().map(|value| value.slot)) {
            if slot == MISSING {
                entries.push(None);
            } else {
                entries.push(Some(double_from_number(number, self.scale)));
                number = number.wrapping_sub(unzigzag64(slot));
            }
        }
        entries.reverse();
        (double_from_number(number, self.scale), entries)
    }
}

fn double(payload: &[u8]) -> f64 {
    f64::from_bits(integer(payload) as u64)
}

fn difference(number: i64, previous: i64) -> Slot {
    zigzag64(number.wrapping_sub(previous))
}

fn most_of(values: &[Waiting]) -> Most {
    values
        .iter()
        .fold(Most::ANY, |most, value| most.both(value.most))
}

/// The slot values of doubles that all have a number at `scale`.
fn at_scale(base: f64, entries: &[Option<f64>], scale: Scale) -> Vec<Waiting> {
    let mut previous = double_number(base, scale).unwrap_or(0);
    let slot = |entry: &Option<f64>| match entry {
        None => MISSING,
        Some(v) => {
            let number = double_number(*v, scale).unwrap_or(0);
            let slot = difference(number, previous);
            previous = number;
            slot
        }
    };
    entries.iter().map(slot).map(Waiting::new).collect()
}

/// The number of a value that is no double; `None` for a text without one.
fn number(kind: Kind, payload: &[u8]) -> Option<i128> {
    Some(match kind {
        Kind::Integer | Kind::Steady => integer(payload).into(),
        Kind::ObjectId => object_id_number(payload).into(),
        Kind::Bool => payload[0].into(),
        Kind::Decimal => from_low_first(payload) as i128,
        Kind::Text => text_number(payload)? as i128,
        Kind::Binary => from_low_first(&payload[5..]) as i128,
        Kind::Double | Kind::Same => 0,
    })
}

/// The slot value, the number and the difference of a value of the same kind after `previous`.
/// `None`: only a literal can stand for it.
fn follow(previous: &Previous, payload: &[u8]) -> Option<(Slot, i128, i64)> {
    let old = &previous.payload[..];
    let steady = |number: i64| {
        let difference = number.wrapping_sub(previous.number as i64);
        let change = difference.wrapping_sub(previous.difference);
        (zigzag64(change), number.into(), difference)
    };
    match previous.kind {
        Kind::Integer => {
            let number = integer(payload);
            let slot = difference(number, previous.number as i64);
            Some((slot, number.into(), 0))
        }
        Kind::Steady => Some(steady(integer(payload))),
        Kind::ObjectId => (old[4..9] == payload[4..9]).then(|| steady(object_id_number(payload))),
        _ if old == payload => Some((0, previous.number, 0)),
        // A byte other than 0 and 1 could not be read back from a difference.
        Kind::Bool if old[0] > 1 || payload[0] > 1 => None,
        Kind::Binary if old[..5] != payload[..5] => None,
        Kind::Same | Kind::Double => None,
        Kind::Bool | Kind::Binary | Kind::Decimal | Kind::Text => {
            let number = number(previous.kind, payload)?;
            // Other bytes with the same number: the empty text after a text that has none.
            (number != previous.number).then(|| {
                let slot = zigzag128(number.wrapping_sub(previous.number));
                (slot, number, 0)
            })
        }
    }
}
