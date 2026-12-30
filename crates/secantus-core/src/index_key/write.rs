//! From values to keys.

use super::note::NoteWriter;
use super::number::{exponent_note, put_decimal, put_double, put_integer, DecimalParts};
use super::raw::lone_value;
use super::{class, raw_type, record_id, Directions, Edge, KeyError, KeyVersion, Text, MAX_DEPTH};
use bson::spec::BinarySubtype;
use bson::{Binary, Bson, Document};
use std::borrow::Cow;

/// Builds one key, field by field. After an error it holds part of a field: drop it.
pub struct KeyWriter {
    version: KeyVersion,
    dirs: Directions,
    /// How many fields there are so far.
    count: usize,
    pub(super) out: Vec<u8>,
    note: NoteWriter,
}

impl KeyWriter {
    pub fn new(version: KeyVersion, dirs: Directions) -> Self {
        KeyWriter {
            version,
            dirs,
            count: 0,
            // Enough for most keys with their record id.
            out: Vec::with_capacity(48),
            note: NoteWriter::default(),
        }
    }

    /// Append the next field.
    pub fn field(&mut self, v: &Bson, text: &impl Text) -> Result<(), KeyError> {
        let start = self.out.len();
        self.value(v, text, 0)?;
        if self.dirs.flip(self.count) != 0 {
            self.out[start..].iter_mut().for_each(|b| *b = !*b);
        }
        self.count += 1;
        Ok(())
    }

    /// The field codes so far, without an end byte.
    pub fn fields(&self) -> &[u8] {
        &self.out
    }

    /// Fields and end byte, and the stored type note (empty when it is all zero).
    pub fn finish(mut self, edge: Edge) -> (Vec<u8>, Vec<u8>) {
        self.out.push(edge.byte());
        (self.out, self.note.finish())
    }

    /// The same with `Edge::Exact`, then the record id.
    pub fn finish_with_number(self, id: i64) -> Result<(Vec<u8>, Vec<u8>), KeyError> {
        let (mut key, note) = self.finish(Edge::Exact);
        record_id::put_number(&mut key, id)?;
        Ok((key, note))
    }

    /// The same with `Edge::Exact`, then the record id of a clustered collection.
    pub fn finish_with_bytes(self, id: &[u8]) -> Result<(Vec<u8>, Vec<u8>), KeyError> {
        let (mut key, note) = self.finish(Edge::Exact);
        record_id::put_bytes(&mut key, id)?;
        Ok((key, note))
    }

    /// Append a value inside `depth` containers, not inverted.
    pub(super) fn value(
        &mut self,
        v: &Bson,
        text: &impl Text,
        depth: usize,
    ) -> Result<(), KeyError> {
        match v {
            Bson::Int32(n) => {
                self.note.push(0b00, 2);
                put_integer(&mut self.out, self.version, *n as i64);
            }
            Bson::Int64(n) => {
                self.note.push(0b01, 2);
                put_integer(&mut self.out, self.version, *n);
            }
            Bson::Double(d) => {
                match (*d == 0.0 && d.is_sign_negative(), self.version) {
                    (false, _) => self.note.push(0b10, 2),
                    // The bits of a decimal, which version 1 does not have ...
                    (true, KeyVersion::One) => self.note.push(0b11, 2),
                    // ... and version 2 has to tell from a decimal zero.
                    (true, KeyVersion::Two) => self.note.push(0b11_000, 5),
                }
                put_double(&mut self.out, self.version, *d);
            }
            _ => return self.other_value(v, text, depth),
        }
        Ok(())
    }

    fn other_value(&mut self, v: &Bson, text: &impl Text, depth: usize) -> Result<(), KeyError> {
        // Before anything else: the engine's strings may look like documents.
        if let Some(bytes) = text.string_bytes(v) {
            self.string(bytes, text);
            return Ok(());
        }
        match v {
            Bson::Decimal128(d) => {
                if self.version == KeyVersion::One {
                    return Err(KeyError::DecimalInVersionOne);
                }
                self.decimal(DecimalParts::of(d));
            }
            Bson::Symbol(s) => {
                self.symbol(s.as_bytes(), text)?;
            }
            Bson::Document(doc) => match text.raw_value(v) {
                Some((bson_type, bytes)) => self.raw_value(bson_type, bytes, text, depth)?,
                None => {
                    self.out.push(class::DOCUMENT);
                    self.elements(doc, text, depth)?;
                }
            },
            Bson::Array(items) => {
                check_depth(depth)?;
                self.out.push(class::ARRAY);
                for item in items {
                    self.value(item, text, depth + 1)?;
                }
                self.out.push(0);
            }
            Bson::ObjectId(id) => {
                self.out.push(class::OBJECT_ID);
                self.out.extend_from_slice(&id.bytes());
            }
            Bson::DateTime(date) => {
                self.out.push(class::DATE);
                // Moving zero to the middle makes signed numbers sort as unsigned ones.
                let moved = date.timestamp_millis() as u64 ^ 1 << 63;
                self.out.extend_from_slice(&moved.to_be_bytes());
            }
            Bson::Timestamp(t) => {
                self.out.push(class::TIMESTAMP);
                self.out.extend_from_slice(&t.time.to_be_bytes());
                self.out.extend_from_slice(&t.increment.to_be_bytes());
            }
            Bson::Binary(b) => self.binary(b)?,
            Bson::RegularExpression(r) => {
                self.out.push(class::REGEX);
                self.name(r.pattern.as_bytes())?;
                self.name(r.options.as_bytes())?;
            }
            Bson::JavaScriptCode(code) => {
                self.out.push(class::CODE);
                self.text(code.as_bytes());
            }
            Bson::JavaScriptCodeWithScope(code) => {
                self.out.push(class::SCOPED_CODE);
                self.text(code.code.as_bytes());
                self.elements(&code.scope, text, depth)?;
            }
            Bson::DbPointer(_) => self.pointer(v, text, depth)?,
            // The rest have no payload; their class byte is the whole code. (A string that
            // `text` does not recognise is the only other way to get here.)
            Bson::String(_) => return Err(KeyError::Unsupported("string of no known bytes")),
            _ => self.out.push(class_byte(v, text)),
        }
        Ok(())
    }

    fn decimal(&mut self, parts: DecimalParts) {
        self.note.push(0b11, 2);
        match parts {
            // These have the keys of the doubles they equal.
            DecimalParts::Nan => put_double(&mut self.out, self.version, f64::NAN),
            DecimalParts::Infinite { negative } => {
                let sign = if negative { -1.0 } else { 1.0 };
                put_double(&mut self.out, self.version, f64::INFINITY * sign);
            }
            DecimalParts::Finite {
                negative,
                coefficient,
                exponent,
            } => {
                let (bits, count) = exponent_note(negative, coefficient, exponent);
                self.note.push(bits, count);
                put_decimal(&mut self.out, negative, coefficient, exponent);
            }
        }
    }

    /// Text that may hold a NUL. The byte after an escaped one is greater than any that can
    /// follow the closing one, so a longer text still sorts after its beginning.
    pub(super) fn text(&mut self, bytes: &[u8]) {
        let mut pieces = bytes.split(|b| *b == 0);
        self.out.extend_from_slice(pieces.next().unwrap_or(&[]));
        for piece in pieces {
            self.out.extend_from_slice(&[0x00, 0xff]);
            self.out.extend_from_slice(piece);
        }
        self.out.push(0);
    }

    /// Text that BSON itself ends with a NUL, so that it cannot hold one.
    pub(super) fn name(&mut self, name: &[u8]) -> Result<(), KeyError> {
        if name.contains(&0) {
            return Err(KeyError::Unsupported("NUL in a field name or regex"));
        }
        self.out.extend_from_slice(name);
        self.out.push(0);
        Ok(())
    }

    pub(super) fn string(&mut self, bytes: &[u8], text: &impl Text) {
        self.note.push(0, 1);
        self.out.push(class::TEXT);
        match text.collate(bytes) {
            Some(comparison) => self.text(&comparison),
            None => self.text(bytes),
        }
    }

    pub(super) fn symbol(&mut self, bytes: &[u8], text: &impl Text) -> Result<(), KeyError> {
        if text.collate(bytes).is_some() {
            return Err(KeyError::Unsupported("symbol in a collated index"));
        }
        self.note.push(1, 1);
        self.out.push(class::TEXT);
        self.text(bytes);
        Ok(())
    }

    /// The elements of a document or scope, and the byte that ends them.
    fn elements(&mut self, doc: &Document, text: &impl Text, depth: usize) -> Result<(), KeyError> {
        check_depth(depth)?;
        for (name, v) in doc {
            // The class byte belongs before the name too, but is known only when the value is
            // written: keep its place.
            let at = self.out.len();
            self.out.push(0);
            // Taken apart here, ordinary names cost no more than without the hook.
            match text.name_bytes(name) {
                Some(Cow::Borrowed(name)) => self.out.extend_from_slice(name),
                Some(Cow::Owned(name)) => self.out.extend_from_slice(&name),
                None => return Err(KeyError::Unsupported("field name without bytes")),
            }
            debug_assert!(
                !self.out[at + 1..].contains(&0),
                "NUL from Text::name_bytes"
            );
            self.out.push(0);
            let code = self.out.len();
            self.value(v, text, depth + 1)?;
            self.out[at] = class::before_name(self.out[code]);
        }
        self.out.push(0);
        Ok(())
    }

    fn binary(&mut self, b: &Binary) -> Result<(), KeyError> {
        // `bson` takes the inner length of the old subtype off; it is part of the data here.
        let len = b.bytes.len() as u64;
        if b.subtype == BinarySubtype::BinaryOld {
            self.binary_head(len + 4, b.subtype.into())?;
            // It is less than the length just checked.
            self.out.extend_from_slice(&(len as u32).to_le_bytes());
        } else {
            self.binary_head(len, b.subtype.into())?;
        }
        self.out.extend_from_slice(&b.bytes);
        Ok(())
    }

    /// What comes before the `len` bytes of data of a binary.
    pub(super) fn binary_head(&mut self, len: u64, subtype: u8) -> Result<(), KeyError> {
        let len = u32::try_from(len)
            .map_err(|_| KeyError::Unsupported("binary of over four gigabytes"))?;
        self.out.push(class::BINARY);
        match u8::try_from(len) {
            Ok(short) if short < u8::MAX => self.out.push(short),
            _ => {
                self.out.push(u8::MAX);
                self.out.extend_from_slice(&len.to_be_bytes());
            }
        }
        self.out.push(subtype);
        Ok(())
    }

    fn pointer(&mut self, v: &Bson, text: &impl Text, depth: usize) -> Result<(), KeyError> {
        // `bson` keeps the parts of this type to itself, so take them from its BSON.
        let value = lone_value(v)?;
        self.raw_value(raw_type::POINTER, &value, text, depth)
    }
}

pub(super) fn check_depth(depth: usize) -> Result<(), KeyError> {
    if depth >= MAX_DEPTH {
        return Err(KeyError::Unsupported("nested too deep"));
    }
    Ok(())
}

/// The class byte a value's field code starts with, not inverted. For a number that is the
/// byte of its sign and size, not one for all numbers.
pub fn class_byte(v: &Bson, text: &impl Text) -> u8 {
    if text.string_bytes(v).is_some() {
        return class::TEXT;
    }
    match v {
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_) => {
            // The class of a number is the same in both versions.
            let mut writer = KeyWriter::new(KeyVersion::Two, Directions::ASCENDING);
            match writer.value(v, text, 0) {
                Ok(()) => writer.out[0],
                Err(_) => unreachable!("every number has a version 2 key"),
            }
        }
        Bson::String(_) | Bson::Symbol(_) => class::TEXT,
        Bson::Document(_) => match text.raw_value(v) {
            Some((raw_type::REGEX, _)) => class::REGEX,
            Some((raw_type::POINTER, _)) => class::POINTER,
            Some((raw_type::CODE, _)) => class::CODE,
            Some((raw_type::SYMBOL, _)) => class::TEXT,
            Some((raw_type::SCOPED_CODE, _)) => class::SCOPED_CODE,
            // Any other type has no key.
            Some(_) | None => class::DOCUMENT,
        },
        Bson::Array(_) => class::ARRAY,
        Bson::Boolean(false) => class::FALSE,
        Bson::Boolean(true) => class::TRUE,
        Bson::Null => class::NULL,
        Bson::RegularExpression(_) => class::REGEX,
        Bson::JavaScriptCode(_) => class::CODE,
        Bson::JavaScriptCodeWithScope(_) => class::SCOPED_CODE,
        Bson::Timestamp(_) => class::TIMESTAMP,
        Bson::Binary(_) => class::BINARY,
        Bson::ObjectId(_) => class::OBJECT_ID,
        Bson::DateTime(_) => class::DATE,
        Bson::Undefined => class::UNDEFINED,
        Bson::MaxKey => class::MAX_KEY,
        Bson::MinKey => class::MIN_KEY,
        Bson::DbPointer(_) => class::POINTER,
    }
}
