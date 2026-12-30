//! From keys back to values. The bytes may come from a damaged file or from a client: nothing
//! here trusts a length, and nothing is allocated before the bytes for it are seen to exist.

use super::note::NoteReader;
use super::number::{read_number, zero_from_note, Number};
use super::raw::{close, put_bson_text, put_document};
use super::{class, raw_type, Directions, Edge, KeyError, KeyVersion, Text, MAX_DEPTH};
use bson::oid::ObjectId;
use bson::spec::BinarySubtype;
use bson::{
    Array, Binary, Bson, DateTime, Decimal128, Document, JavaScriptCodeWithScope, Regex, Timestamp,
};
use std::cell::Cell;

const CUT_SHORT: KeyError = KeyError::Malformed("key is cut short");
const UNKNOWN_CLASS: KeyError = KeyError::Malformed("no value starts with this byte");
const TOO_DEEP: KeyError = KeyError::Malformed("nested too deep");
const BAD_NAME: KeyError =
    KeyError::Malformed("byte before a field name does not match the value after it");

/// A position in a key, and what undoes the inversion there.
pub struct Cursor<'a> {
    key: &'a [u8],
    at: usize,
    flip: u8,
}

impl<'a> Cursor<'a> {
    /// Read inverted from here on, or straight again.
    pub fn invert(&mut self) {
        self.flip = !self.flip;
    }

    /// The next bytes as they are in the key.
    fn raw(&mut self, count: usize) -> Result<&'a [u8], KeyError> {
        let taken = self.key[self.at..].get(..count).ok_or(CUT_SHORT)?;
        self.at += count;
        Ok(taken)
    }

    fn byte(&mut self) -> Result<u8, KeyError> {
        Ok(self.raw(1)?[0] ^ self.flip)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], KeyError> {
        let mut bytes = [0; N];
        bytes.copy_from_slice(self.raw(N)?);
        bytes.iter_mut().for_each(|b| *b ^= self.flip);
        Ok(bytes)
    }

    fn vec(&mut self, count: usize) -> Result<Vec<u8>, KeyError> {
        let raw = self.raw(count)?;
        Ok(raw.iter().map(|b| b ^ self.flip).collect())
    }

    /// An unsigned number of up to eight bytes.
    pub fn word(&mut self, width: usize) -> Result<u64, KeyError> {
        let raw = self.raw(width)?;
        Ok(raw.iter().fold(0, |n, b| n << 8 | (b ^ self.flip) as u64))
    }

    /// Whether the innermost container ends here; takes its end if so.
    fn at_end(&mut self) -> Result<bool, KeyError> {
        let next = *self.key.get(self.at).ok_or(CUT_SHORT)?;
        let end = next == self.flip;
        self.at += end as usize;
        Ok(end)
    }

    /// The bytes up to the next NUL, as they are in the key, and past it.
    fn until_nul(&mut self) -> Result<&'a [u8], KeyError> {
        let rest = &self.key[self.at..];
        let len = rest.iter().position(|b| *b == self.flip).ok_or(CUT_SHORT)?;
        self.at += len + 1;
        Ok(&rest[..len])
    }

    /// Text with escaped NULs, given to `piece` between them, still inverted if the key is.
    fn text(&mut self, mut piece: impl FnMut(&'a [u8], bool)) -> Result<(), KeyError> {
        loop {
            let bytes = self.until_nul()?;
            // Nothing that can follow the end of a text is ff before the inversion.
            let escaped = self.key.get(self.at) == Some(&!self.flip);
            piece(bytes, escaped);
            if !escaped {
                return Ok(());
            }
            self.at += 1;
        }
    }

    fn text_bytes(&mut self) -> Result<Vec<u8>, KeyError> {
        let flip = self.flip;
        let mut bytes = Vec::new();
        self.text(|piece, escaped| {
            bytes.extend(piece.iter().map(|b| b ^ flip));
            if escaped {
                bytes.push(0);
            }
        })?;
        Ok(bytes)
    }

    fn name(&mut self) -> Result<Vec<u8>, KeyError> {
        let flip = self.flip;
        Ok(self.until_nul()?.iter().map(|b| b ^ flip).collect())
    }

    fn binary_len(&mut self) -> Result<usize, KeyError> {
        match self.byte()? {
            u8::MAX => {}
            short => return Ok(short as usize),
        }
        match self.word(4)? as usize {
            long if long >= u8::MAX as usize => Ok(long),
            _ => Err(KeyError::Malformed("binary length is longer than needed")),
        }
    }
}

/// Reads the scope of a code that the engine will get as BSON. That BSON is made from ordinary
/// values, so the engine's own must not be among them.
#[derive(Default)]
struct OnlyUtf8 {
    failed: Cell<bool>,
}

impl Text for OnlyUtf8 {
    fn string_value(&self, bytes: Vec<u8>) -> Bson {
        String::from_utf8(bytes).map_or_else(
            |_| {
                self.failed.set(true);
                Bson::Null
            },
            Bson::String,
        )
    }
}

/// Call `field` at the start of every field up to the end byte or the end of the key. Whether
/// there was an end byte; the cursor is after it.
fn each_field(
    cur: &mut Cursor,
    dirs: Directions,
    mut field: impl FnMut(&mut Cursor) -> Result<(), KeyError>,
) -> Result<bool, KeyError> {
    for i in 0.. {
        match cur.key.get(cur.at) {
            None => return Ok(false),
            Some(b) if Edge::is_end(*b) => break,
            Some(_) => {}
        }
        cur.flip = dirs.flip(i);
        field(cur)?;
    }
    cur.at += 1;
    Ok(true)
}

/// Rebuild the fields of a key that ends at (or without) its end byte, no record id.
pub fn read_fields(
    key: &[u8],
    version: KeyVersion,
    dirs: Directions,
    note: &[u8],
    text: &impl Text,
) -> Result<Vec<Bson>, KeyError> {
    let mut cur = Cursor {
        key,
        at: 0,
        flip: 0,
    };
    let mut reader = Reader {
        version,
        note: NoteReader::new(note)?,
        text,
    };
    let mut fields = Vec::new();
    each_field(&mut cur, dirs, |cur| {
        let class = cur.byte()?;
        fields.push(reader.value(cur, class, 0)?);
        Ok(())
    })?;
    if cur.at != key.len() {
        return Err(KeyError::Malformed("bytes after the end byte"));
    }
    reader.note.finish()?;
    Ok(fields)
}

/// Length of the fields and end byte, found by walking the fields.
pub fn fields_len(key: &[u8], version: KeyVersion, dirs: Directions) -> Result<usize, KeyError> {
    let mut cur = Cursor {
        key,
        at: 0,
        flip: 0,
    };
    let ended = each_field(&mut cur, dirs, |cur| {
        let class = cur.byte()?;
        skip(cur, class, version, 0)
    })?;
    if !ended {
        return Err(KeyError::Malformed("key has no end byte"));
    }
    Ok(cur.at)
}

/// Pass over a value whose class byte has been taken.
fn skip(cur: &mut Cursor, class: u8, version: KeyVersion, depth: usize) -> Result<(), KeyError> {
    if depth > MAX_DEPTH {
        return Err(TOO_DEEP);
    }
    match class {
        class::NAN..=class::OVER_LONG => drop(read_number(cur, class, version)?),
        class::MIN_KEY
        | class::UNDEFINED
        | class::NULL
        | class::FALSE
        | class::TRUE
        | class::MAX_KEY => {}
        class::TEXT | class::CODE => cur.text(|_, _| ())?,
        class::DOCUMENT => skip_elements(cur, version, depth)?,
        class::SCOPED_CODE => {
            cur.text(|_, _| ())?;
            skip_elements(cur, version, depth)?;
        }
        class::ARRAY => {
            while !cur.at_end()? {
                let class = cur.byte()?;
                skip(cur, class, version, depth + 1)?;
            }
        }
        class::BINARY => {
            let len = cur.binary_len()?;
            cur.byte()?;
            cur.raw(len)?;
        }
        class::OBJECT_ID => drop(cur.raw(12)?),
        class::DATE | class::TIMESTAMP => drop(cur.raw(8)?),
        class::REGEX => {
            cur.until_nul()?;
            cur.until_nul()?;
        }
        class::POINTER => {
            let len = cur.word(4)? as usize;
            cur.raw(len)?;
            cur.raw(12)?;
        }
        _ => return Err(UNKNOWN_CLASS),
    }
    Ok(())
}

fn skip_elements(cur: &mut Cursor, version: KeyVersion, depth: usize) -> Result<(), KeyError> {
    while !cur.at_end()? {
        let before = cur.byte()?;
        cur.until_nul()?;
        let class = cur.byte()?;
        if class::before_name(class) != before {
            return Err(BAD_NAME);
        }
        skip(cur, class, version, depth + 1)?;
    }
    Ok(())
}

struct Reader<'n, 't, T> {
    version: KeyVersion,
    note: NoteReader<'n>,
    text: &'t T,
}

impl<T: Text> Reader<'_, '_, T> {
    /// The value whose class byte has been taken, inside `depth` containers.
    fn value(&mut self, cur: &mut Cursor, class: u8, depth: usize) -> Result<Bson, KeyError> {
        if depth > MAX_DEPTH {
            return Err(TOO_DEEP);
        }
        // Containers call back here; keeping the other types out keeps the stack small.
        match class {
            class::DOCUMENT => self.elements(cur, depth).map(Bson::Document),
            class::ARRAY => {
                let mut items = Array::new();
                while !cur.at_end()? {
                    let class = cur.byte()?;
                    items.push(self.value(cur, class, depth + 1)?);
                }
                Ok(Bson::Array(items))
            }
            class::SCOPED_CODE => match String::from_utf8(cur.text_bytes()?) {
                Ok(code) => {
                    let scope = self.elements(cur, depth)?;
                    let scoped = JavaScriptCodeWithScope { code, scope };
                    Ok(Bson::JavaScriptCodeWithScope(scoped))
                }
                Err(e) => self.raw_scoped_code(cur, e.as_bytes(), depth),
            },
            _ => self.simple(cur, class),
        }
    }

    fn elements(&mut self, cur: &mut Cursor, depth: usize) -> Result<Document, KeyError> {
        let mut doc = Document::new();
        while !cur.at_end()? {
            let before = cur.byte()?;
            let name = self.text.name_value(cur.name()?);
            let name = name.ok_or(KeyError::Unsupported("field name is not UTF-8"))?;
            let class = cur.byte()?;
            if class::before_name(class) != before {
                return Err(BAD_NAME);
            }
            let value = self.value(cur, class, depth + 1)?;
            // BSON allows this, and the server indexes it, but `Document` keeps only one.
            if doc.insert(name, value).is_some() {
                return Err(KeyError::Unsupported("document with a repeated field name"));
            }
        }
        Ok(doc)
    }

    /// The engine's value for one whose text is not UTF-8.
    fn engine_value(&self, bson_type: u8, bytes: Vec<u8>) -> Result<Bson, KeyError> {
        let value = self.text.from_raw_value(bson_type, bytes);
        value.ok_or(KeyError::Unsupported(
            "text of a regex, DBPointer, code or symbol is not UTF-8",
        ))
    }

    /// Code or a symbol: `value` if the text is UTF-8, else the engine's value.
    fn text_value(
        &self,
        bytes: Vec<u8>,
        value: fn(String) -> Bson,
        bson_type: u8,
    ) -> Result<Bson, KeyError> {
        String::from_utf8(bytes).map(value).or_else(|e| {
            let mut raw = Vec::new();
            put_bson_text(&mut raw, e.as_bytes())?;
            self.engine_value(bson_type, raw)
        })
    }

    /// The rest of a code with scope whose code is not UTF-8.
    #[inline(never)]
    fn raw_scoped_code(
        &mut self,
        cur: &mut Cursor,
        code: &[u8],
        depth: usize,
    ) -> Result<Bson, KeyError> {
        let text = OnlyUtf8::default();
        let mut inner = Reader {
            version: self.version,
            note: self.note,
            text: &text,
        };
        let scope = inner.elements(cur, depth)?;
        self.note = inner.note;
        if text.failed.get() {
            return Err(KeyError::Unsupported(
                "code and its scope are both not UTF-8",
            ));
        }
        let mut raw = vec![0; 4];
        put_bson_text(&mut raw, code)?;
        put_document(&mut raw, &scope)?;
        close(&mut raw, 0)?;
        self.engine_value(raw_type::SCOPED_CODE, raw)
    }

    fn regex(&self, cur: &mut Cursor) -> Result<Bson, KeyError> {
        let (pattern, options) = (cur.name()?, cur.name()?);
        match (std::str::from_utf8(&pattern), std::str::from_utf8(&options)) {
            (Ok(pattern), Ok(options)) => Ok(Bson::RegularExpression(Regex {
                pattern: pattern.into(),
                options: options.into(),
            })),
            _ => {
                let raw = [&pattern[..], &[0], &options, &[0]].concat();
                self.engine_value(raw_type::REGEX, raw)
            }
        }
    }

    fn pointer(&self, cur: &mut Cursor) -> Result<Bson, KeyError> {
        let len = cur.word(4)? as usize;
        let namespace = cur.vec(len)?;
        let id: [u8; 12] = cur.array()?;
        let mut value = Vec::new();
        put_bson_text(&mut value, &namespace)?;
        value.extend(id);
        if std::str::from_utf8(&namespace).is_err() {
            return self.engine_value(raw_type::POINTER, value);
        }
        // `bson` has no way to build this type but to read it.
        let total = i32::try_from(4 + 2 + value.len() + 1);
        let total = total.map_err(|_| KeyError::Malformed("DBPointer is too long"))?;
        let mut raw = total.to_le_bytes().to_vec();
        raw.extend([raw_type::POINTER, 0]);
        raw.extend(value);
        raw.push(0);
        let doc = Document::from_reader(raw.as_slice());
        let pointer = doc.ok().and_then(|mut doc| doc.remove(""));
        pointer.ok_or(KeyError::Unsupported("DBPointer that `bson` does not read"))
    }

    #[inline(never)]
    fn simple(&mut self, cur: &mut Cursor, class: u8) -> Result<Bson, KeyError> {
        Ok(match class {
            class::NAN..=class::OVER_LONG => {
                let number = read_number(cur, class, self.version)?;
                self.number(number)?
            }
            class::MIN_KEY => Bson::MinKey,
            class::UNDEFINED => Bson::Undefined,
            class::NULL => Bson::Null,
            class::FALSE => Bson::Boolean(false),
            class::TRUE => Bson::Boolean(true),
            class::MAX_KEY => Bson::MaxKey,
            class::TEXT => {
                let bytes = cur.text_bytes()?;
                match self.note.take(1)? {
                    0 => self.text.string_value(bytes),
                    _ => self.text_value(bytes, Bson::Symbol, raw_type::SYMBOL)?,
                }
            }
            class::CODE => {
                self.text_value(cur.text_bytes()?, Bson::JavaScriptCode, raw_type::CODE)?
            }
            class::BINARY => binary(cur)?,
            class::OBJECT_ID => Bson::ObjectId(ObjectId::from_bytes(cur.array()?)),
            class::DATE => {
                let millis = (cur.word(8)? ^ 1 << 63) as i64;
                Bson::DateTime(DateTime::from_millis(millis))
            }
            class::TIMESTAMP => Bson::Timestamp(Timestamp {
                time: cur.word(4)? as u32,
                increment: cur.word(4)? as u32,
            }),
            class::REGEX => self.regex(cur)?,
            class::POINTER => self.pointer(cur)?,
            _ => return Err(UNKNOWN_CLASS),
        })
    }

    /// Give a number the type that the note says it had.
    fn number(&mut self, n: Number) -> Result<Bson, KeyError> {
        Ok(match self.note.take(2)? {
            0b00 => {
                let n = i32::try_from(n.to_integer()?);
                Bson::Int32(n.map_err(|_| KeyError::Malformed("int is over 32 bits"))?)
            }
            0b01 => Bson::Int64(n.to_integer()?),
            0b10 => Bson::Double(n.to_double()?),
            _ if self.version == KeyVersion::One => {
                if !n.is_zero() {
                    return Err(KeyError::Malformed("decimal in a version 1 key"));
                }
                Bson::Double(-0.0)
            }
            _ if n.is_zero() => match self.note.take(3)? {
                0 => Bson::Double(-0.0),
                first => Bson::Decimal128(zero_from_note(first << 12 | self.note.take(12)?)?),
            },
            _ => Bson::Decimal128(self.decimal(n)?),
        })
    }

    fn decimal(&mut self, n: Number) -> Result<Decimal128, KeyError> {
        match n.to_special_decimal() {
            Some(d) => Ok(d),
            None => n.to_decimal(self.note.take(6)?),
        }
    }
}

fn binary(cur: &mut Cursor) -> Result<Bson, KeyError> {
    let mut len = cur.binary_len()?;
    let subtype = BinarySubtype::from(cur.byte()?);
    if subtype == BinarySubtype::BinaryOld {
        // `bson` leaves the inner length out of the data and writes it back itself.
        let inner = len.checked_sub(4);
        if inner.is_none() || inner != Some(u32::from_le_bytes(cur.array()?) as usize) {
            return Err(KeyError::Unsupported("old binary without its inner length"));
        }
        len -= 4;
    }
    let bytes = cur.vec(len)?;
    Ok(Bson::Binary(Binary { subtype, bytes }))
}
