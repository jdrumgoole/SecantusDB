//! What mongod says of BSON it cannot read.
//!
//! mongod validates every document of a message before it runs the command,
//! so a malformed one is never stored, and nothing of its batch is.
//! [`describe`] walks the bytes as that validator does and gives the fault it
//! stops at (22, `InvalidBSON`; 378, `NonConformantBSON`, for a compressed
//! column that is not one), with the path of the element. The checks,
//! their order and the messages follow mongod 8.2.11, compared on 2026-12-28
//! over single elements of every kind and random corruptions.
//!
//! The walk is made for every request: it allocates only for a nested
//! container or a fault.

use crate::depth::object_text;
use crate::rd_i32_checked;

/// A document mongod's validator refuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Malformed {
    fault: String,
    /// The dotted path of the element at fault, `None` before the first.
    path: Option<String>,
    /// As [`crate::depth::TooDeep::id`].
    pub id: Option<Vec<u8>>,
}

impl Malformed {
    /// mongod's code for it, and the code's name.
    pub fn code(&self) -> (i32, &'static str) {
        match self.fault.as_str() {
            BAD_COLUMN => (378, "NonConformantBSON"),
            _ => (22, "InvalidBSON"),
        }
    }

    /// mongod's message, given the `_id` as mongod prints it.
    pub fn message(&self, id: Option<&str>) -> String {
        format!(
            "{} in element with field name '{}' in {}",
            self.fault,
            self.path.as_deref().unwrap_or("?"),
            object_text(id)
        )
    }
}

const PAST_END: &str = "BSON size is larger than buffer size";
const NO_NUL: &str = "Not null terminated string";
const BAD_LENGTH: &str = "incorrect BSON length";
const BAD_COLUMN: &str = "Invalid BSON column";

/// The binary subtype of a compressed column.
const COLUMN: u8 = 7;

/// The validator's cursor. It is held to the end of the document, not of the
/// container it is in: that is compared where the container ends.
struct Reader<'a> {
    doc: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn skip(&mut self, n: usize) -> Result<&'a [u8], String> {
        if n > self.doc.len() - self.at {
            return Err(PAST_END.into());
        }
        let read = &self.doc[self.at..self.at + n];
        self.at += n;
        Ok(read)
    }

    fn length(&mut self) -> Result<i32, String> {
        let at = self.at;
        self.skip(4)?;
        Ok(rd_i32_checked(self.doc, at).unwrap_or_default())
    }

    /// A length mongod reads as unsigned, so a negative one is past the end.
    fn sized(&mut self, more: usize) -> Result<&'a [u8], String> {
        let n = self.length()? as u32 as usize;
        self.skip(n.saturating_add(more))
    }

    fn c_string(&mut self) -> Result<&'a [u8], String> {
        let left = &self.doc[self.at..];
        let n = left.iter().position(|b| *b == 0).unwrap_or(left.len());
        let s = self.skip(n)?;
        self.skip(1)?;
        Ok(s)
    }

    fn string(&mut self) -> Result<(), String> {
        match self.sized(0)?.last() {
            Some(0) => Ok(()),
            _ => Err(NO_NUL.into()),
        }
    }
}

/// A container being read.
struct Open<'a> {
    name: &'a [u8],
    /// Where its declared length says it ends.
    end: usize,
    /// A code with scope, which ends with its scope and has no terminator.
    code: bool,
}

#[derive(Default)]
struct State<'a> {
    open: Vec<Open<'a>>,
    /// The name last kept at each level, which mongod still prints for a
    /// container it has not yet named.
    kept: Vec<&'a [u8]>,
    /// The element last begun.
    name: &'a [u8],
    /// The top-level `_id`, its element whole.
    id: Option<&'a [u8]>,
    /// A value held in a compressed column is being read.
    in_column: bool,
}

impl<'a> State<'a> {
    fn enter(&mut self, r: &mut Reader<'a>, name: &'a [u8], code: bool) -> Result<(), String> {
        let start = r.at;
        // Counted in before its length is read, and named after.
        let level = self.open.len();
        if self.kept.len() == level {
            self.kept.push(b"");
        }
        self.open.push(Open {
            name: self.kept[level],
            end: 0,
            code,
        });
        let len = r.length()?;
        if len < 5 {
            return Err(format!(
                "Nested BSON object has to be at least 5 bytes (decoded length: {len})"
            ));
        }
        if let Some(entered) = self.open.last_mut() {
            entered.name = name;
            entered.end = start + len as usize;
        }
        self.kept[level] = name;
        // A document's own nesting was checked before this walk.
        if self.in_column && level > crate::depth::MAX_BSON_DEPTH {
            return Err(BAD_COLUMN.into());
        }
        Ok(())
    }
}

/// The fault mongod's validator stops at in `doc`, whose first bytes declare
/// its length; `room` is how many bytes the message has left for it. `None`
/// when it finds none.
pub fn describe(doc: &[u8], room: usize) -> Option<Malformed> {
    let bare = |fault: String| {
        Some(Malformed {
            fault,
            path: None,
            id: None,
        })
    };
    let len = rd_i32_checked(doc, 0).unwrap_or_default();
    if len < 5 {
        return bare("BSON data has to be at least 5 bytes".into());
    }
    if len as usize > room {
        return bare(format!(
            "Incorrect BSON length {len} should be less or equal to {room}"
        ));
    }
    let doc = doc.get(..len as usize)?;
    if doc.last() != Some(&0) {
        return bare("BSON object not terminated with EOO".into());
    }
    let mut r = Reader { doc, at: 4 };
    let mut state = State::default();
    let fault = walk(&mut r, &mut state).err()?;
    let mut path: Vec<&[u8]> = state.open.iter().map(|o| o.name).collect();
    path.push(state.name);
    Some(Malformed {
        fault,
        path: Some(String::from_utf8_lossy(&path.join(&b'.')).into_owned()),
        id: state.id.map(crate::depth::only_field),
    })
}

fn walk<'a>(r: &mut Reader<'a>, state: &mut State<'a>) -> Result<(), String> {
    loop {
        let element = r.at;
        let kind = r.skip(1)?[0];
        if kind == 0 {
            loop {
                let end = state.open.last().map_or(r.doc.len(), |o| o.end);
                if r.at != end {
                    return Err(BAD_LENGTH.into());
                }
                match state.open.pop() {
                    None => return Ok(()),
                    // The code around a scope ends with it.
                    Some(_) if state.open.last().is_some_and(|o| o.code) => {}
                    // The value a column holds is whole: the walk is over it
                    // alone.
                    Some(_) if state.in_column && state.open.is_empty() => return Ok(()),
                    Some(_) => break,
                }
            }
            continue;
        }
        state.name = r.c_string()?;
        let open = state.open.len();
        value(r, state, kind)?;
        if state.open.len() > open {
            continue;
        }
        if state.open.is_empty() && state.name == b"_id" {
            state.id = Some(&r.doc[element..r.at]);
        }
    }
}

/// The value of an element of type `kind`; a container is only entered.
fn value<'a>(r: &mut Reader<'a>, state: &mut State<'a>, kind: u8) -> Result<(), String> {
    match kind {
        0x03 | 0x04 => {
            state.enter(r, state.name, false)?;
        }
        0x0F => {
            state.enter(r, state.name, true)?;
            r.string()?;
            // The scope has no name: mongod prints the bytes that stand
            // where one would.
            let rest = &r.doc[r.at..];
            state.name = rest.split(|b| *b == 0).next().unwrap_or_default();
            state.enter(r, b"", false)?;
        }
        0x02 | 0x0D | 0x0E => r.string()?,
        0x05 => {
            let len = r.length()? as u32 as usize;
            let subtype = r.skip(len.saturating_add(1))?;
            if subtype[0] == COLUMN && (state.in_column || !column_is_valid(&subtype[1..])) {
                return Err(BAD_COLUMN.into());
            }
        }
        0x06 | 0x0A | 0x7F | 0xFF => {}
        0x07 => {
            r.skip(12)?;
        }
        0x08 => {
            if r.skip(1)?[0] > 1 {
                return Err("BSON bool is neither false nor true".into());
            }
        }
        0x01 | 0x09 | 0x11 | 0x12 => {
            r.skip(8)?;
        }
        0x0B => {
            r.c_string()?;
            r.c_string()?;
        }
        0x0C => {
            r.string()?;
            r.skip(12)?;
        }
        0x10 => {
            r.skip(4)?;
        }
        0x13 => {
            r.skip(16)?;
        }
        _ => return Err(format!("Unrecognized BSON type {kind}")),
    }
    Ok(())
}

/// Whether `bytes`, a binary of the column subtype, are laid out as a
/// compressed column: literals whose bytes are BSON and blocks of deltas that
/// are all there, up to a terminator that is the last byte. What the deltas
/// say is not looked at, no column holds another, and a value nests no deeper
/// than a document may (measured 8.2.11, 2026-12-29).
fn column_is_valid(bytes: &[u8]) -> bool {
    let mut r = Reader { doc: bytes, at: 0 };
    let mut interleaved = false;
    loop {
        let Ok(&[control]) = r.skip(1) else {
            return false;
        };
        let literal = control & 0xE0 == 0 || control == 0x7F || control == 0xFF;
        let read = match control {
            0 if interleaved => {
                interleaved = false;
                true
            }
            0 => return r.at == bytes.len(),
            0xF0..=0xF2 if interleaved => false,
            0xF0..=0xF2 => {
                interleaved = true;
                one_value(&mut r, 0x03)
            }
            // Nor code with scope, since mongod 8.2.12.
            0x0F => false,
            _ if literal => r.c_string().is_ok_and(<[u8]>::is_empty) && one_value(&mut r, control),
            // The low bits are how many blocks follow, less one.
            _ => r.skip(8 * (usize::from(control & 0x0F) + 1)).is_ok(),
        };
        if !read {
            return false;
        }
    }
}

/// Read one value of type `kind` whole, as a column holds it.
fn one_value(r: &mut Reader<'_>, kind: u8) -> bool {
    let mut state = State {
        in_column: true,
        ..State::default()
    };
    value(r, &mut state, kind).is_ok() && (state.open.is_empty() || walk(r, &mut state).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(elements: &[u8]) -> Vec<u8> {
        crate::depth::only_field(elements)
    }

    fn said(d: &[u8]) -> Option<String> {
        describe(d, d.len()).map(|m| m.message(None))
    }

    #[test]
    fn a_document_of_every_kind_is_read() {
        let nested = doc(b"\x10v\0\x01\0\0\0");
        let mut d = Vec::new();
        for (kind, value) in [
            (0x01, &[0; 8][..]),
            (0x02, b"\x02\0\0\0s\0"),
            (0x03, &nested),
            (0x04, &nested),
            (0x05, b"\x01\0\0\0\0b"),
            (0x06, b""),
            (0x07, &[1; 12]),
            (0x08, b"\x01"),
            (0x09, &[0; 8]),
            (0x0A, b""),
            (0x0B, b"a\0i\0"),
            (0x0C, b"\x02\0\0\0s\0............"),
            (0x0D, b"\x02\0\0\0s\0"),
            (0x0E, b"\x02\0\0\0s\0"),
            (
                0x0F,
                b"\x16\0\0\0\x02\0\0\0f\0\x0c\0\0\0\x10v\0\x01\0\0\0\0",
            ),
            (0x10, &[0; 4]),
            (0x11, &[0; 8]),
            (0x12, &[0; 8]),
            (0x13, &[0; 16]),
            (0x7F, b""),
            (0xFF, b""),
        ] {
            let mut one = vec![kind, b'a', 0];
            one.extend_from_slice(value);
            assert_eq!(said(&doc(&one)), None, "{kind:#x}");
            d.extend_from_slice(&one);
        }
        assert_eq!(said(&doc(&d)), None);
    }

    #[test]
    fn a_fault_is_named_as_mongod_names_it() {
        // Measured 8.2.11, 2026-12-28.
        let at = |fault: &str, path: &str| {
            Some(format!(
                "{fault} in element with field name '{path}' in object with unknown _id"
            ))
        };
        for (elements, fault, path) in [
            (&b"\x63a\0"[..], "Unrecognized BSON type 99", "a"),
            (b"\x08a\0\x02", "BSON bool is neither false nor true", "a"),
            (b"\x02a\0\0\0\0\0", NO_NUL, "a"),
            (b"\x0Da\0\x02\0\0\0xy", NO_NUL, "a"),
            (b"\x02a\0\xff\xff\xff\xff\0", PAST_END, "a"),
            (b"\x05a\0\xff\xff\xff\xff\0", PAST_END, "a"),
            (
                b"\x03a\0\x04\0\0\0\0",
                "Nested BSON object has to be at least 5 bytes (decoded length: 4)",
                ".a",
            ),
            (b"\x03a\0\x09\0\0\0\0", BAD_LENGTH, "a.a"),
        ] {
            assert_eq!(said(&doc(elements)), at(fault, path), "{elements:?}");
        }
        let mut unended = doc(b"\x0Aa\0");
        *unended.last_mut().unwrap() = 1;
        assert_eq!(
            said(&unended),
            at("BSON object not terminated with EOO", "?")
        );
        assert_eq!(
            describe(&doc(b""), 4).map(|m| m.message(None)),
            at("Incorrect BSON length 5 should be less or equal to 4", "?")
        );
    }

    #[test]
    fn any_bytes_are_walked_to_an_answer() {
        let whole = doc(b"\x03a\0\x0c\0\0\0\x10v\0\x01\0\0\0\0\x02s\0\x02\0\0\0t\0");
        for at in 0..whole.len() {
            assert!(describe(&whole[..at], at).is_some());
            for byte in 0..=255 {
                let mut one = whole.clone();
                one[at] = byte;
                let _ = describe(&one, one.len());
            }
        }
    }
}
