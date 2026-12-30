//! Writing values that are still BSON: the engine keeps a value like that when `bson` cannot
//! hold its text. The bytes give the same key as the same value would as [`Bson`], and their
//! lengths are not trusted. At the end, the small part of the way back that `bson` cannot do.

use super::write::check_depth;
use super::{class, raw_type, KeyError, KeyWriter, Text};
use bson::{Bson, Decimal128, Document};

const DAMAGED: KeyError = KeyError::Unsupported("raw value is not valid BSON");

/// What is left of some BSON.
struct Bytes<'a>(&'a [u8]);

impl<'a> Bytes<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8], KeyError> {
        let taken = self.0.get(..count).ok_or(DAMAGED)?;
        self.0 = &self.0[count..];
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], KeyError> {
        self.take(N)?.try_into().map_err(|_| DAMAGED)
    }

    fn byte(&mut self) -> Result<u8, KeyError> {
        Ok(self.array::<1>()?[0])
    }

    fn len(&mut self) -> Result<usize, KeyError> {
        usize::try_from(i32::from_le_bytes(self.array()?)).map_err(|_| DAMAGED)
    }

    /// Text up to a NUL.
    fn name(&mut self) -> Result<&'a [u8], KeyError> {
        let len = self.0.iter().position(|b| *b == 0).ok_or(DAMAGED)?;
        Ok(&self.take(len + 1)?[..len])
    }

    /// Text with a length, which counts the NUL after it.
    fn text(&mut self) -> Result<&'a [u8], KeyError> {
        let len = self.len()?;
        match self.take(len)?.split_last() {
            Some((0, text)) => Ok(text),
            _ => Err(DAMAGED),
        }
    }

    /// The inside of something whose length counts its own four bytes.
    fn sized(&mut self) -> Result<Self, KeyError> {
        let len = self.len()?.checked_sub(4).ok_or(DAMAGED)?;
        self.take(len).map(Bytes)
    }

    fn finish(self) -> Result<(), KeyError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(DAMAGED)
        }
    }
}

impl KeyWriter {
    /// Append a value that [`Text::raw_value`] gave.
    pub(super) fn raw_value(
        &mut self,
        bson_type: u8,
        bytes: &[u8],
        text: &impl Text,
        depth: usize,
    ) -> Result<(), KeyError> {
        if !(raw_type::REGEX..=raw_type::SCOPED_CODE).contains(&bson_type) {
            return Err(KeyError::Unsupported("raw value of a type without text"));
        }
        let mut bytes = Bytes(bytes);
        self.raw(bson_type, &mut bytes, text, depth)?;
        bytes.finish()
    }

    /// Append the value of any type at the start of `bytes`, inside `depth` containers.
    fn raw(
        &mut self,
        bson_type: u8,
        bytes: &mut Bytes,
        text: &impl Text,
        depth: usize,
    ) -> Result<(), KeyError> {
        match bson_type {
            0x02 => self.string(bytes.text()?, text),
            0x03 => {
                self.out.push(class::DOCUMENT);
                self.raw_elements(bytes, text, depth)?;
            }
            0x04 => {
                check_depth(depth)?;
                self.out.push(class::ARRAY);
                each_element(bytes, |bson_type, _, bytes| {
                    self.raw(bson_type, bytes, text, depth + 1)
                })?;
                self.out.push(0);
            }
            0x05 => {
                let len = bytes.len()?;
                let subtype = bytes.byte()?;
                let data = bytes.take(len)?;
                self.binary_head(len as u64, subtype)?;
                self.out.extend_from_slice(data);
            }
            raw_type::REGEX => {
                self.out.push(class::REGEX);
                self.name(bytes.name()?)?;
                self.name(bytes.name()?)?;
            }
            raw_type::POINTER => {
                // The server cuts a namespace at its first NUL.
                let namespace = Bytes(bytes.text()?);
                let namespace = namespace.0.split(|b| *b == 0).next().unwrap_or(&[]);
                self.out.push(class::POINTER);
                // BSON lengths have 31 bits.
                let len = namespace.len() as u32;
                self.out.extend_from_slice(&len.to_be_bytes());
                self.out.extend_from_slice(namespace);
                self.out.extend_from_slice(bytes.take(12)?);
            }
            raw_type::CODE => {
                self.out.push(class::CODE);
                self.text(bytes.text()?);
            }
            raw_type::SYMBOL => self.symbol(bytes.text()?, text)?,
            raw_type::SCOPED_CODE => {
                let mut inside = bytes.sized()?;
                self.out.push(class::SCOPED_CODE);
                self.text(inside.text()?);
                self.raw_elements(&mut inside, text, depth)?;
                inside.finish()?;
            }
            _ => self.value(&without_text(bson_type, bytes)?, text, depth)?,
        }
        Ok(())
    }

    fn raw_elements(
        &mut self,
        bytes: &mut Bytes,
        text: &impl Text,
        depth: usize,
    ) -> Result<(), KeyError> {
        check_depth(depth)?;
        each_element(bytes, |bson_type, name, bytes| {
            let at = self.out.len();
            self.out.push(0);
            self.name(name)?;
            let code = self.out.len();
            self.raw(bson_type, bytes, text, depth + 1)?;
            self.out[at] = class::before_name(self.out[code]);
            Ok(())
        })?;
        self.out.push(0);
        Ok(())
    }
}

/// Call `element` with the type, name and value of each element of the document or array at
/// the start of `bytes`. It has to take the value.
fn each_element<'a>(
    bytes: &mut Bytes<'a>,
    mut element: impl FnMut(u8, &'a [u8], &mut Bytes<'a>) -> Result<(), KeyError>,
) -> Result<(), KeyError> {
    let mut inside = bytes.sized()?;
    loop {
        match inside.byte()? {
            0 => return inside.finish(),
            bson_type => {
                let name = inside.name()?;
                element(bson_type, name, &mut inside)?;
            }
        }
    }
}

/// The value of a type that has no text and no elements.
fn without_text(bson_type: u8, bytes: &mut Bytes) -> Result<Bson, KeyError> {
    Ok(match bson_type {
        0x01 => Bson::Double(f64::from_le_bytes(bytes.array()?)),
        0x06 => Bson::Undefined,
        0x07 => Bson::ObjectId(bytes.array::<12>()?.into()),
        0x08 => match bytes.byte()? {
            0 => Bson::Boolean(false),
            1 => Bson::Boolean(true),
            _ => return Err(DAMAGED),
        },
        0x09 => {
            let millis = i64::from_le_bytes(bytes.array()?);
            Bson::DateTime(bson::DateTime::from_millis(millis))
        }
        0x0a => Bson::Null,
        0x10 => Bson::Int32(i32::from_le_bytes(bytes.array()?)),
        // The increment comes first in BSON.
        0x11 => {
            let increment = u32::from_le_bytes(bytes.array()?);
            let time = u32::from_le_bytes(bytes.array()?);
            Bson::Timestamp(bson::Timestamp { time, increment })
        }
        0x12 => Bson::Int64(i64::from_le_bytes(bytes.array()?)),
        0x13 => Bson::Decimal128(Decimal128::from_bytes(bytes.array()?)),
        0x7f => Bson::MaxKey,
        0xff => Bson::MinKey,
        _ => return Err(DAMAGED),
    })
}

/// Append text as BSON has it: with a length that counts the NUL after it.
pub fn put_bson_text(out: &mut Vec<u8>, text: &[u8]) -> Result<(), KeyError> {
    out.extend(bson_len(text.len() + 1)?);
    out.extend(text);
    out.push(0);
    Ok(())
}

fn bson_len(len: usize) -> Result<[u8; 4], KeyError> {
    let len = i32::try_from(len);
    let len = len.map_err(|_| KeyError::Unsupported("longer than BSON allows"))?;
    Ok(len.to_le_bytes())
}

/// Fill in the length, counting itself, that was left open at `start`.
pub fn close(out: &mut [u8], start: usize) -> Result<(), KeyError> {
    let len = bson_len(out.len() - start)?;
    out[start..start + 4].copy_from_slice(&len);
    Ok(())
}

/// Append a document as BSON. `bson` would sort the options of the regexes in it, and the
/// server indexes them as they were sent.
pub fn put_document(out: &mut Vec<u8>, doc: &Document) -> Result<(), KeyError> {
    let start = out.len();
    out.extend([0; 4]);
    for (name, v) in doc {
        put_element(out, name, v)?;
    }
    out.push(0);
    close(out, start)
}

fn put_element(out: &mut Vec<u8>, name: &str, v: &Bson) -> Result<(), KeyError> {
    out.push(v.element_type() as u8);
    out.extend(name.as_bytes());
    out.push(0);
    match v {
        Bson::Document(doc) => put_document(out, doc)?,
        Bson::Array(items) => {
            let start = out.len();
            out.extend([0; 4]);
            for (i, item) in items.iter().enumerate() {
                put_element(out, &i.to_string(), item)?;
            }
            out.push(0);
            close(out, start)?;
        }
        Bson::JavaScriptCodeWithScope(code) => {
            let start = out.len();
            out.extend([0; 4]);
            put_bson_text(out, code.code.as_bytes())?;
            put_document(out, &code.scope)?;
            close(out, start)?;
        }
        Bson::RegularExpression(r) => {
            for text in [&r.pattern, &r.options] {
                out.extend(text.as_bytes());
                out.push(0);
            }
        }
        _ => out.extend(lone_value(v)?),
    }
    Ok(())
}

/// The BSON of one value without elements, from `bson` itself.
pub fn lone_value(v: &Bson) -> Result<Vec<u8>, KeyError> {
    // In a document of its own, a length, its type and an empty name are before it and one
    // byte is after it.
    let mut doc = Document::new();
    doc.insert("", v.clone());
    let raw = crate::bsondoc::to_vec(&doc).unwrap_or_default();
    let value = raw.get(6..raw.len().saturating_sub(1));
    value.map(<[u8]>::to_vec).ok_or(DAMAGED)
}
