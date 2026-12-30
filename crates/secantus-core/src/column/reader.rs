//! Reads a column entry by entry.

use super::block::{Slot, Unpacked, MISSING};
use super::number::{
    double_from_number, double_number, from_low_first, integer, object_id_number, scale_of_control,
    set_object_id_number, set_text_number, text_number, unzigzag128, unzigzag64, Kind, Scale, RAW,
};
use super::value::{payload_len, put_together, take_apart, Node, ARRAY, BINARY, OBJECT};
use super::{Error, Value};

/// The most memory that [`read_all`] fills: a run of 8 bytes can stand for 1,920 long values.
const MAX_READ: usize = 1 << 28;

/// An element of a column outside object sections, by its place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Literal { end: usize },
    Control { start: usize },
    Section,
}

/// Goes over the elements without decoding blocks, and checks that the column has the form of one.
/// A control byte that no writer knows ends the walk: reading refuses it when it comes to it.
pub fn walk(data: &[u8], mut part: impl FnMut(Part)) -> Result<(), Error> {
    walk_parts(data, &mut part).ok_or_else(Error::malformed)
}

fn walk_parts(data: &[u8], part: &mut impl FnMut(Part)) -> Option<()> {
    let mut at = 0;
    let mut in_section = false;
    let mut nodes = Vec::new();
    loop {
        let start = at;
        let first = *data.get(at)?;
        at += 1;
        match first {
            0 if in_section => in_section = false,
            0 => return (at == data.len()).then_some(()),
            0x70 | 0xe0..=0xef => return Some(()),
            0x80..=0xdf => {
                at += 8 * (usize::from(first & 15) + 1);
                if at > data.len() {
                    return None;
                }
                if !in_section {
                    part(Part::Control { start });
                }
            }
            0xf0..=0xf2 => {
                if in_section {
                    return None;
                }
                at += take_reference(first, &data[at..], &mut nodes)?;
                in_section = true;
                part(Part::Section);
            }
            _ => {
                at = start + literal_len(&data[start..])?;
                if !in_section {
                    part(Part::Literal { end: at });
                }
            }
        }
    }
}

/// The length of the literal that `bytes` begins with, its type and empty name included.
fn literal_len(bytes: &[u8]) -> Option<usize> {
    if *bytes.get(1)? != 0 {
        return None;
    }
    Some(2 + payload_len(bytes[0], &bytes[2..])?)
}

/// Takes the reference of a section apart. Gives its length.
fn take_reference(control: u8, bytes: &[u8], nodes: &mut Vec<Node>) -> Option<usize> {
    let length = payload_len(OBJECT, bytes)?;
    let ty = if control == 0xf2 { ARRAY } else { OBJECT };
    take_apart(ty, &bytes[..length], control == 0xf0, nodes)?;
    Some(length)
}

/// Reads a column value by value (`None`: missing). A block is decoded when its entries are asked for.
#[derive(Clone, Debug)]
pub struct Reader<B: AsRef<[u8]>> {
    data: B,
    /// The next element.
    at: usize,
    plain: Stream,
    section: Option<Section>,
    done: bool,
}

impl<B: AsRef<[u8]>> Reader<B> {
    /// Refuses bytes that do not have the form of a column. What a block holds is not looked at.
    pub fn new(column: B) -> Result<Self, Error> {
        walk(column.as_ref(), |_| {})?;
        Ok(Reader {
            data: column,
            at: 0,
            plain: Stream::default(),
            section: None,
            done: false,
        })
    }

    /// The next element of the column, once no entry is left of those before it.
    pub(super) fn next_element(&self) -> Option<usize> {
        (self.section.is_none() && self.plain.is_spent()).then_some(self.at)
    }

    /// The next block outside a section, once no entry is left of the one before it.
    pub(super) fn next_block(&self) -> Option<usize> {
        if self.section.is_some() || !self.plain.block.is_done() {
            return None;
        }
        Some(if self.plain.blocks > 0 {
            self.plain.next_block
        } else {
            self.at + 1
        })
    }

    /// The last value outside a section.
    pub(super) fn present(&self) -> &[u8] {
        &self.plain.payload
    }

    fn read(&mut self) -> Result<Option<Option<Value>>, Error> {
        let data = self.data.as_ref();
        loop {
            if let Some(section) = &mut self.section {
                match section.next(data, &mut self.at)? {
                    Some(entry) => return Ok(Some(entry)),
                    None => {
                        self.section = None;
                        self.plain = Stream::default();
                    }
                }
            }
            match self.plain.next(data, &mut self.at)? {
                Step::Missing => return Ok(Some(None)),
                Step::Value => {
                    return Ok(Some(Some(Value {
                        ty: self.plain.ty,
                        payload: self.plain.payload.clone(),
                    })))
                }
                Step::End => return Ok(None),
                Step::Section(control) => {
                    self.section = Some(Section::new(control, data, &mut self.at)?);
                }
            }
        }
    }
}

impl<B: AsRef<[u8]>> Iterator for Reader<B> {
    type Item = Result<Option<Value>, Error>;

    /// After an error, and after the end, there is nothing more.
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let entry = self.read().transpose();
        self.done = !matches!(entry, Some(Ok(_)));
        entry
    }
}

/// Reads a whole column. Refuses one whose values would fill more than 256 MB.
pub fn read_all(column: &[u8]) -> Result<Vec<Option<Value>>, Error> {
    let mut entries = Vec::new();
    let mut size = 0;
    for entry in Reader::new(column)? {
        let entry = entry?;
        size += std::mem::size_of_val(&entry) + entry.as_ref().map_or(0, |v| v.payload.len());
        if size > MAX_READ {
            return Err(Error::new(378, "BSON column too large when decompressed"));
        }
        entries.push(entry);
    }
    Ok(entries)
}

enum Step {
    Missing,
    /// The present value of the stream.
    Value,
    /// The end of the column or of the section.
    End,
    /// The control byte of an object section.
    Section(u8),
}

/// The entries of a scalar field, or of one leaf of a section.
#[derive(Clone, Debug)]
struct Stream {
    /// The present value: its type, or 0 before the first.
    ty: u8,
    kind: Kind,
    payload: Vec<u8>,
    /// Its number; a double's at `scale`. 64-bit numbers use the low half.
    number: u128,
    /// Its difference from the value before it.
    difference: i64,
    /// Of the last blocks; `None` after a literal.
    scale: Option<Scale>,
    block: Unpacked,
    /// The next block, and how many are left under the control byte.
    next_block: usize,
    blocks: usize,
    last: Slot,
}

impl Default for Stream {
    fn default() -> Stream {
        Stream {
            ty: 0,
            kind: Kind::Same,
            payload: Vec::new(),
            number: 0,
            difference: 0,
            scale: None,
            block: Unpacked::default(),
            next_block: 0,
            blocks: 0,
            last: 0,
        }
    }
}

impl Stream {
    /// Whether the next entry needs a new element.
    fn is_spent(&self) -> bool {
        self.blocks == 0 && self.block.is_done()
    }

    /// The next entry. Takes the element at `at` when none is left of the last one.
    fn next(&mut self, data: &[u8], at: &mut usize) -> Result<Step, Error> {
        loop {
            if let Some(slot) = self.block.next(self.last, self.kind.width()) {
                self.last = slot;
                if slot == MISSING || self.ty == 0 {
                    return Ok(Step::Missing);
                }
                if slot != 0 || self.difference != 0 {
                    self.follow(slot)?;
                }
                return Ok(Step::Value);
            }
            if self.blocks > 0 {
                let bytes = data
                    .get(self.next_block..self.next_block + 8)
                    .ok_or_else(Error::malformed)?;
                self.block = Unpacked::new(from_low_first(bytes) as u64)?;
                self.next_block += 8;
                self.blocks -= 1;
                continue;
            }
            let rest = data.get(*at..).ok_or_else(Error::malformed)?;
            let first = *rest.first().ok_or_else(Error::malformed)?;
            match first {
                0 => {
                    *at += 1;
                    return Ok(Step::End);
                }
                0x70 | 0xe0..=0xef => {
                    return Err(Error::new(6_067_606, "Invalid control byte in BSON Column"))
                }
                0x80..=0xdf => {
                    self.set_scale(scale_of_control(first))?;
                    self.next_block = *at + 1;
                    self.blocks = usize::from(first & 15) + 1;
                    *at = self.next_block + 8 * self.blocks;
                }
                0xf0..=0xf2 => {
                    *at += 1;
                    return Ok(Step::Section(first));
                }
                _ => {
                    let length = literal_len(rest).ok_or_else(Error::malformed)?;
                    self.set_literal(first, &rest[2..length]);
                    *at += length;
                    return Ok(Step::Value);
                }
            }
        }
    }

    fn set_literal(&mut self, ty: u8, payload: &[u8]) {
        self.ty = ty;
        self.kind = Kind::of(ty, payload);
        self.payload.clear();
        self.payload.extend_from_slice(payload);
        self.number = match self.kind {
            Kind::Integer | Kind::Steady => integer(payload) as u64 as u128,
            Kind::ObjectId => object_id_number(payload) as u128,
            Kind::Bool => u128::from(payload[0] != 0),
            Kind::Decimal => from_low_first(payload),
            Kind::Text => text_number(payload).unwrap_or(0),
            Kind::Binary => from_low_first(&payload[5..]),
            Kind::Double | Kind::Same => 0,
        };
        self.difference = 0;
        self.scale = None;
        self.last = 0;
    }

    /// Blocks at this scale follow.
    fn set_scale(&mut self, scale: Scale) -> Result<(), Error> {
        if self.kind != Kind::Double {
            return if scale == RAW {
                Ok(())
            } else {
                Err(Error::new(
                    8_827_800,
                    "Unexpected control for type in BSONColumn",
                ))
            };
        }
        if self.scale != Some(scale) {
            let v = f64::from_bits(integer(&self.payload) as u64);
            let number = double_number(v, scale)
                .ok_or_else(|| Error::new(6_067_607, "Invalid double encoding in BSON Column"))?;
            self.number = number as u64 as u128;
            self.scale = Some(scale);
        }
        Ok(())
    }

    /// Goes on to the next value. `slot` is not 0, or the type has differences of differences.
    fn follow(&mut self, slot: Slot) -> Result<(), Error> {
        match self.kind {
            Kind::Decimal | Kind::Text | Kind::Binary => {
                self.number = self.number.wrapping_add(unzigzag128(slot) as u128);
            }
            Kind::Steady | Kind::ObjectId => {
                self.difference = self.difference.wrapping_add(unzigzag64(slot));
                self.number = (self.number as i64).wrapping_add(self.difference) as u64 as u128;
            }
            _ => {
                self.number = (self.number as i64).wrapping_add(unzigzag64(slot)) as u64 as u128;
            }
        }
        match self.kind {
            Kind::Integer | Kind::Steady => {
                let length = self.payload.len();
                self.payload
                    .copy_from_slice(&self.number.to_le_bytes()[..length]);
            }
            Kind::ObjectId => set_object_id_number(&mut self.payload, self.number as i64),
            Kind::Bool => self.payload[0] = u8::from(self.number != 0),
            Kind::Double => {
                let v = double_from_number(self.number as i64, self.scale.unwrap_or(RAW));
                self.payload.copy_from_slice(&v.to_bits().to_le_bytes());
            }
            Kind::Decimal => self.payload.copy_from_slice(&self.number.to_le_bytes()),
            Kind::Text => set_text_number(&mut self.payload, self.number),
            Kind::Binary => {
                let length = self.payload.len() - 5;
                self.payload[5..].copy_from_slice(&self.number.to_le_bytes()[..length]);
            }
            Kind::Same if self.ty == BINARY => {
                return Err(Error::new(
                    8_412_601,
                    "BinData length should not exceed 16 in a delta encoding",
                ))
            }
            Kind::Same => {
                return Err(Error::new(
                    6_785_500,
                    "Invalid delta in BSON Column encoding",
                ))
            }
        }
        Ok(())
    }
}

/// An object section being read.
#[derive(Clone, Debug)]
struct Section {
    ty: u8,
    /// Where the reference begins; the names in `nodes` are counted from there.
    reference: usize,
    nodes: Vec<Node>,
    streams: Vec<Stream>,
}

impl Section {
    /// `at` stands behind the control byte, and is moved behind the reference.
    fn new(control: u8, data: &[u8], at: &mut usize) -> Result<Section, Error> {
        let reference = *at;
        let bytes = data.get(reference..).ok_or_else(Error::malformed)?;
        let mut nodes = Vec::new();
        *at += take_reference(control, bytes, &mut nodes).ok_or_else(Error::malformed)?;
        if nodes[0].leaves == 0 {
            return Err(Error::new(6_067_610, "Invalid BSONColumn encoding"));
        }
        let stream = |node: &Node| {
            let mut stream = Stream::default();
            stream.set_literal(node.ty, node.payload.of(bytes));
            stream
        };
        Ok(Section {
            ty: nodes[0].ty,
            reference,
            streams: nodes.iter().filter(|n| !n.tree).map(stream).collect(),
            nodes,
        })
    }

    /// The next entry; `None` at the end of the section.
    fn next(&mut self, data: &[u8], at: &mut usize) -> Result<Option<Option<Value>>, Error> {
        let uneven = || Error::new(6_067_604, "Invalid BSON Column interleaved encoding");
        let mut present = Vec::with_capacity(self.streams.len());
        for i in 0..self.streams.len() {
            match self.streams[i].next(data, at)? {
                Step::Missing => present.push(false),
                Step::Value => present.push(true),
                Step::End if i == 0 && self.streams.iter().all(Stream::is_spent) => {
                    return Ok(None)
                }
                Step::End => return Err(uneven()),
                Step::Section(_) => return Err(Error::malformed()),
            }
        }
        if !self.nodes[0].holds_empty && !present.contains(&true) {
            return Ok(Some(None));
        }
        let leaf = |leaf: usize| {
            let stream = &self.streams[leaf];
            present[leaf].then_some((stream.ty, &stream.payload[..]))
        };
        let mut payload = Vec::new();
        put_together(&self.nodes, &data[self.reference..], leaf, &mut payload);
        Ok(Some(Some(Value {
            ty: self.ty,
            payload,
        })))
    }
}
