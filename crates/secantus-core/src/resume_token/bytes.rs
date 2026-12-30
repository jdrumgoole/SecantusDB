//! Walking the bytes of a token. Every value is checked as the server checks it, and nothing is
//! kept of one but what a token's field can be.

use super::{column, number, Refused};
use crate::index_key::class;
use crate::index_key::note::NoteReader;
use bson::Timestamp;

/// The depth at which no value is read any more.
const DEPTH_LIMIT: usize = 200;

/// A field, as far as the meaning of a token depends on it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Field {
    Time(Timestamp),
    /// Only a number whose note says int.
    Int(i32),
    Bool(bool),
    Null,
    Uuid([u8; 16]),
    Document,
    Other,
}

/// The first fields of a token. One more than any token has is enough to know it has too many;
/// a hostile one may have millions.
pub struct Fields {
    kept: [Field; 9],
    count: usize,
}

impl Fields {
    fn push(&mut self, field: Field) {
        if let Some(place) = self.kept.get_mut(self.count) {
            *place = field;
            self.count += 1;
        }
    }

    pub fn iter(&self) -> std::slice::Iter<'_, Field> {
        self.kept[..self.count].iter()
    }
}

/// Read all fields of a key.
pub fn read(key: &[u8], note: &[u8]) -> Result<Fields, Refused> {
    let mut walk = Walk {
        left: key,
        note: NoteReader::of_bits(note),
    };
    let mut fields = Fields {
        kept: [Field::Other; 9],
        count: 0,
    };
    while !walk.left.is_empty() {
        let mut class = walk.byte()?;
        // The end bytes of search positions are passed over, once, before any field.
        if matches!(class, 0x01 | 0xfe) {
            class = walk.byte()?;
        }
        if class == 0x04 {
            break;
        }
        fields.push(walk.value(class, 0)?);
    }
    Ok(fields)
}

/// What is left of the key and its note.
pub struct Walk<'a> {
    left: &'a [u8],
    note: NoteReader<'a>,
}

impl<'a> Walk<'a> {
    pub fn take(&mut self, count: usize) -> Result<&'a [u8], Refused> {
        let taken = self.left.get(..count);
        let taken = taken.ok_or_else(|| Refused::past_end(count, self.left.len()))?;
        self.left = &self.left[count..];
        Ok(taken)
    }

    pub fn array<const N: usize>(&mut self) -> Result<[u8; N], Refused> {
        let mut bytes = [0; N];
        bytes.copy_from_slice(self.take(N)?);
        Ok(bytes)
    }

    pub fn byte(&mut self) -> Result<u8, Refused> {
        Ok(self.array::<1>()?[0])
    }

    /// The next bits of the type note.
    pub fn bits(&mut self, count: u32) -> Result<u16, Refused> {
        let bits = self.note.take(count);
        bits.map_err(|_| Refused::key(50615, "Invalid size byte(s)."))
    }

    /// Pass over a name: up to the first NUL.
    fn name(&mut self) -> Result<(), Refused> {
        let end = self.left.iter().position(|b| *b == 0);
        let end =
            end.ok_or_else(|| Refused::key(50816, "Failed to find null terminator in string."))?;
        self.left = &self.left[end + 1..];
        Ok(())
    }

    /// Pass over text: up to the first NUL that is not escaped.
    fn text(&mut self) -> Result<(), Refused> {
        self.name()?;
        while let Some((0xff, rest)) = self.left.split_first() {
            self.left = rest;
            self.name()?;
        }
        Ok(())
    }

    /// Read the value whose class byte has been taken, inside containers that count `depth`.
    fn value(&mut self, class: u8, depth: usize) -> Result<Field, Refused> {
        if depth >= DEPTH_LIMIT {
            let message = "KeyString encoding exceeded maximum allowable BSON nesting depth";
            return Err(Refused::key(15, message));
        }
        Ok(match class {
            class::MIN_KEY | class::UNDEFINED | class::MAX_KEY => Field::Other,
            class::NULL => Field::Null,
            class::FALSE => Field::Bool(false),
            class::TRUE => Field::Bool(true),
            class::NAN..=class::OVER_LONG => number::read(self, class)?,
            class::TEXT => {
                self.bits(1)?;
                self.text()?;
                Field::Other
            }
            class::CODE => {
                self.text()?;
                Field::Other
            }
            class::SCOPED_CODE => {
                self.text()?;
                // The scope counts as a container of its own.
                self.elements(depth + 2)?;
                Field::Other
            }
            class::REGEX => {
                self.name()?;
                self.name()?;
                Field::Other
            }
            class::DOCUMENT => {
                self.elements(depth + 1)?;
                Field::Document
            }
            class::ARRAY => {
                loop {
                    match self.byte()? {
                        0 => break,
                        class => self.value(class, depth + 1)?,
                    };
                }
                Field::Other
            }
            class::BINARY => self.binary()?,
            class::OBJECT_ID => {
                self.take(12)?;
                Field::Other
            }
            class::DATE => {
                self.take(8)?;
                Field::Other
            }
            class::TIMESTAMP => {
                let whole = u64::from_be_bytes(self.array()?);
                Field::Time(Timestamp {
                    time: (whole >> 32) as u32,
                    increment: whole as u32,
                })
            }
            class::POINTER => {
                let len = u32::from_be_bytes(self.array()?);
                self.take(len as usize)?;
                self.take(12)?;
                Field::Other
            }
            _ => return Err(Refused::key(50811, format_args!("Unknown type: {class}"))),
        })
    }

    /// The elements of a document or scope, their values at `depth`.
    fn elements(&mut self, depth: usize) -> Result<(), Refused> {
        // The byte before a name stands for its type, but nobody compares the two.
        while self.byte()? != 0 {
            self.name()?;
            let class = self.byte()?;
            self.value(class, depth)?;
        }
        Ok(())
    }

    fn binary(&mut self) -> Result<Field, Refused> {
        let len = match self.byte()? {
            u8::MAX => u32::from_be_bytes(self.array()?),
            short => short as u32,
        };
        let subtype = self.byte()?;
        let data = self.take(len as usize)?;
        if subtype == 7 && !column::is_sound(data) {
            return Err(Refused::key(50833, "Expected valid BSONColumn data"));
        }
        Ok(match data.try_into() {
            Ok(id) if subtype == 4 => Field::Uuid(id),
            _ => Field::Other,
        })
    }
}
