//! The type note: bits in the order the values are met, first bit lowest in the first byte.

use super::KeyError;

/// A single byte below this is stored as it is; from here on the first byte is a header.
const HEADER: u8 = 0x80;

#[derive(Default)]
pub struct NoteWriter {
    /// Only as far as the last bit that is 1. Most keys hold nothing but ints and strings,
    /// whose bits are 0, and never allocate this.
    bytes: Vec<u8>,
    bits: usize,
}

impl NoteWriter {
    /// Append the low `count` bits of `value`, highest first.
    pub fn push(&mut self, value: u16, count: u32) {
        if value != 0 {
            for i in (0..count).rev().filter(|i| value >> i & 1 == 1) {
                let at = self.bits + (count - 1 - i) as usize;
                if self.bytes.len() <= at / 8 {
                    self.bytes.resize(at / 8 + 1, 0);
                }
                self.bytes[at / 8] |= 1 << (at % 8);
            }
        }
        self.bits += count as usize;
    }

    pub fn finish(mut self) -> Vec<u8> {
        if self.bytes.is_empty() {
            return self.bytes;
        }
        // Zero bytes at the end count once any bit is set.
        self.bytes.resize(self.bits.div_ceil(8), 0);
        let len = self.bytes.len();
        if len == 1 && self.bytes[0] < HEADER {
            return self.bytes;
        }
        let mut stored = Vec::with_capacity(len + 5);
        if len < HEADER as usize {
            stored.push(HEADER + len as u8);
        } else {
            stored.push(HEADER);
            // Every bit comes from a value held in memory: four bytes of length are enough
            // for a key of more than eight thousand million values.
            stored.extend((len as u32).to_le_bytes());
        }
        stored.append(&mut self.bytes);
        stored
    }
}

/// Lengths of the header and of the bits at the start of `bytes`.
fn extent(bytes: &[u8]) -> Result<(usize, usize), KeyError> {
    let (header, len) = match bytes.first() {
        None => (0, 0),
        Some(&HEADER) => {
            let len = bytes
                .get(1..5)
                .ok_or(KeyError::Malformed("type note length is cut short"))?;
            let len = u32::from_le_bytes(len.try_into().expect("four bytes"));
            (5, len as usize)
        }
        Some(&first) if first > HEADER => (1, (first - HEADER) as usize),
        Some(_) => (0, 1),
    };
    if bytes.len() - header < len {
        return Err(KeyError::Malformed("type note is cut short"));
    }
    Ok((header, len))
}

/// The length of the stored type note at the start of `bytes`, for a caller that has something
/// after it. Nothing at all is the note whose bits are all 0.
pub fn note_len(bytes: &[u8]) -> Result<usize, KeyError> {
    extent(bytes).map(|(header, len)| header + len)
}

#[derive(Clone, Copy)]
pub struct NoteReader<'a> {
    bits: &'a [u8],
    at: usize,
}

impl<'a> NoteReader<'a> {
    pub fn new(note: &'a [u8]) -> Result<Self, KeyError> {
        let (header, len) = extent(note)?;
        if note.len() != header + len {
            return Err(KeyError::Malformed("bytes after the type note"));
        }
        let bits = &note[header..];
        Ok(NoteReader { bits, at: 0 })
    }

    /// The bits of a note without its header; no bytes at all is the note of zeros.
    pub fn of_bits(bits: &'a [u8]) -> Self {
        NoteReader { bits, at: 0 }
    }

    /// The next `count` bits, first bit highest.
    pub fn take(&mut self, count: u32) -> Result<u16, KeyError> {
        if self.bits.is_empty() {
            return Ok(0);
        }
        let mut value = 0;
        for _ in 0..count {
            let byte = self
                .bits
                .get(self.at / 8)
                .ok_or(KeyError::Malformed("type note is too short for the key"))?;
            value = value << 1 | (byte >> (self.at % 8) & 1) as u16;
            self.at += 1;
        }
        Ok(value)
    }

    /// Check that the note belongs to a key with no more values than were read.
    pub fn finish(self) -> Result<(), KeyError> {
        let unused = match self.bits.get(self.at / 8) {
            _ if self.bits.len() != self.at.div_ceil(8) => true,
            Some(last) => last >> (self.at % 8) != 0,
            None => false,
        };
        if unused {
            return Err(KeyError::Malformed("type note is too long for the key"));
        }
        Ok(())
    }
}
