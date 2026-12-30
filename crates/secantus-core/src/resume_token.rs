//! Change stream resume tokens that a client sends back: what they hold, or the error a server
//! gives for one it cannot use.
//!
//! A token is an index key in hex, but it is judged by its own rules. The answer is the error
//! of the first check that fails, so what matters here is the order of the checks and their
//! messages, and that forged bytes are read as far as the server reads them. That is why this
//! does not use the reader in `index_key`, which refuses all bytes no writer makes. It shares
//! the class bytes, the type notes and the exact arithmetic.
//!
//! - `resume_token/bytes.rs` walks the key; `number.rs` and `column.rs` do the two kinds of
//!   value that are checked closely.
//! - `resume_token/print.rs` prints a token inside a message.

mod bytes;
mod column;
mod number;
mod print;

#[cfg(test)]
mod tests;

use crate::index_key::class;
use bson::spec::BinarySubtype;
use bson::{Bson, Document, Timestamp};
use bytes::{Field, Fields};
use std::borrow::Cow;

/// The fields of a token that is read.
#[derive(Clone, Debug, PartialEq)]
pub struct Token {
    pub time: Timestamp,
    pub version: i32,
    /// An event's token, not a mark.
    pub event: bool,
    pub position: i32,
    pub from_invalidate: bool,
    /// Field 6, as the 16 bytes it holds.
    pub collection: Option<[u8; 16]>,
    /// Whether the token says which event it is; old versions may leave that out.
    pub identified: bool,
    /// Which part of a split event this is.
    pub fragment: Option<i32>,
}

/// The server's answer to a token it cannot use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused {
    pub code: i32,
    pub name: Cow<'static, str>,
    pub message: String,
}

impl Refused {
    fn new(code: i32, message: impl Into<String>) -> Self {
        let name = match code {
            9 => "FailedToParse".into(),
            15 => "Overflow".into(),
            207 => "InvalidUUID".into(),
            260 => "InvalidResumeToken".into(),
            280 => "ChangeStreamFatalError".into(),
            10334 => "BSONObjectTooLarge".into(),
            _ => format!("Location{code}").into(),
        };
        Refused {
            code,
            name,
            message: message.into(),
        }
    }

    /// An error in the bytes of the key.
    fn key(code: i32, message: impl std::fmt::Display) -> Self {
        Self::new(code, format!("KeyString format error: {message}"))
    }

    /// `needed` bytes were asked for where only `left` are.
    fn past_end(needed: usize, left: usize) -> Self {
        let message = format!("Invalid advance ({needed}) past end of buffer[{left}] at offset: 0");
        Self::new(15, message)
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({}): {}", self.name, self.code, self.message)
    }
}

impl std::error::Error for Refused {}

/// Read the value of `resumeAfter` or `startAfter`. `print` may print a value of the engine's
/// own, for the messages that show the token; `None` for all others.
pub fn read(token: &Document, print: &dyn Fn(&Bson) -> Option<String>) -> Result<Token, Refused> {
    let shown = |code, text| {
        let token = print::document(token, print);
        Err(Refused::new(
            code,
            format!("Bad resume token: {text}{token}"),
        ))
    };
    let Some(Bson::String(data)) = token.get("_data") else {
        let text = "_data of missing or of wrong type. Expected string, got ";
        return shown(40647, text);
    };
    const DATA_LIMIT: usize = 1 << 24;
    if data.len() >= DATA_LIMIT {
        let size = data.len();
        let message = format!("RCString too large. Requires size={size} < limit={DATA_LIMIT}");
        return Err(Refused::new(10334, message));
    }
    let note = match token.get("_typeBits") {
        None => &[][..],
        Some(Bson::Binary(b)) if b.subtype == BinarySubtype::Generic => &b.bytes,
        Some(_) => return shown(40648, "_typeBits of wrong type "),
    };
    // All of these are finished before the next one starts: an error in the note hides one in
    // the hex, and an error in the last field one in the meaning of the first.
    let note = open_note(note)?;
    let key = unhex(data)?;
    let fields = bytes::read(&key, note)?;
    understand(&fields)
}

/// The bits of a stored type note. More lenient than reading an index's: what follows the bits
/// is ignored.
fn open_note(stored: &[u8]) -> Result<&[u8], Refused> {
    /// The length from which a copy of the note no longer fits the server's buffers.
    const COPY_LIMIT: u32 = 131_071_996;
    let Some((&first, rest)) = stored.split_first() else {
        return Ok(&[]);
    };
    let (len, bits) = match first {
        0 => return Ok(&[]),
        1..=0x7f => return Ok(&stored[..1]),
        0x80 => {
            let Some((len, bits)) = rest.split_first_chunk() else {
                let left = rest.len();
                let message = format!(
                    "buffer size too small to read (4) bytes out of buffer[{left}] at offset: 0"
                );
                return Err(Refused::new(15, message));
            };
            let len = u32::from_le_bytes(*len);
            if len < 0x80 {
                return Err(Refused::key(50910, "Invalid overlong encoding."));
            }
            if (COPY_LIMIT..1 << 31).contains(&len) {
                let size = len + 5;
                let message = format!(
                    "BufBuilder attempted to grow() to {size} bytes, past the 125MB limit."
                );
                return Err(Refused::new(13548, message));
            }
            (len as usize, bits)
        }
        _ => ((first - 0x80) as usize, rest),
    };
    bits.get(..len)
        .ok_or_else(|| Refused::past_end(len, bits.len()))
}

fn unhex(text: &str) -> Result<Vec<u8>, Refused> {
    let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let pairs = text.as_bytes().chunks(2);
    pairs
        .map(|pair| match *pair {
            [high, low] => Some(digit(high)? << 4 | digit(low)?),
            _ => None,
        })
        .collect::<Option<_>>()
        .ok_or_else(|| Refused::new(9, "resume token string was not a valid hex string"))
}

/// Give the fields their meaning, first to last.
fn understand(fields: &Fields) -> Result<Token, Refused> {
    let refuse = |code, message: &str| Err(Refused::new(code, message));
    let mut next = fields.iter();

    let time = match next.next() {
        None => return refuse(40649, "invalid empty resume token"),
        Some(Field::Time(time)) => *time,
        // Nothing checks this one.
        Some(_) => Timestamp {
            time: 0,
            increment: 0,
        },
    };
    let version = match next.next() {
        None => return refuse(50796, "Resume Token does not contain version"),
        Some(Field::Int(v @ 0..=2)) => *v,
        Some(Field::Int(_)) => {
            let message = "Invalid Resume Token: only supports version 0, 1 and 2";
            return refuse(50795, message);
        }
        Some(_) => return refuse(50854, "Invalid resume token: wrong type for version"),
    };
    // Version 0 knew only events, and did not say so.
    let event = version == 0
        || match next.next() {
            None => return refuse(51055, "Resume Token does not contain tokenType"),
            Some(Field::Int(0)) => false,
            Some(Field::Int(128)) => true,
            Some(Field::Int(n)) => return refuse(51057, &format!("Token type {n} not recognized")),
            Some(_) => return refuse(51056, "Resume Token tokenType is not an int."),
        };
    let position = match next.next() {
        None => return refuse(50793, "Resume Token does not contain txnOpIndex"),
        Some(Field::Int(n @ 0..)) => *n,
        Some(Field::Int(_)) => {
            let message = "Invalid Resume Token: txnOpIndex should be non-negative";
            return refuse(50794, message);
        }
        Some(_) => return refuse(50855, "Resume Token txnOpIndex is not an integer"),
    };
    let from_invalidate = version > 0
        && match next.next() {
            None => return refuse(50872, "Resume Token does not contain fromInvalidate"),
            Some(Field::Bool(b)) => *b,
            Some(_) => return refuse(50870, "Resume Token fromInvalidate is not a boolean."),
        };
    let collection = match next.next() {
        None if version == 2 => return refuse(6189500, "Expected UUID or null"),
        None | Some(Field::Null) => None,
        Some(Field::Uuid(id)) => Some(*id),
        Some(_) => {
            let message = "uuid must be a 16-byte binary field with UUID (4) subtype";
            return refuse(207, message);
        }
    };
    let identified = match next.next() {
        None if version == 2 && event => {
            let message = "Expected an eventIdentifier for an event resume token";
            return refuse(6189501, message);
        }
        None => false,
        Some(_) if !event => return refuse(6189504, "Invalid high water mark token"),
        Some(Field::Document) => true,
        Some(_) => return refuse(6189503, "Resume Token eventIdentifier is not an object"),
    };
    let fragment = match next.next() {
        None => None,
        Some(_) if version < 2 => return refuse(40646, OVERSIZED),
        Some(Field::Int(n @ 0..)) => Some(*n),
        Some(_) => {
            let message = "Resume token 'fragmentNum' must be a non-negative integer.";
            return refuse(7182501, message);
        }
    };
    if next.next().is_some() {
        return refuse(40646, OVERSIZED);
    }
    Ok(Token {
        time,
        version,
        event,
        position,
        from_invalidate,
        collection,
        identified,
        fragment,
    })
}

const OVERSIZED: &str = "invalid oversized resume token";

/// The time a token starts with, for a token that need not be read further. `None` when it
/// does not start with one.
pub fn leading_time(token: &Document) -> Option<Timestamp> {
    let hex = token.get_str("_data").ok()?.get(..18)?;
    let first = u8::from_str_radix(&hex[..2], 16).ok()?;
    let word = |at: usize| u32::from_str_radix(hex.get(at..at + 8)?, 16).ok();
    (first == class::TIMESTAMP).then_some(Timestamp {
        time: word(2)?,
        increment: word(10)?,
    })
}

/// Check a token against the stream it is given to: whether that is on `one_collection`,
/// whether the option is `resumeAfter` (not `startAfter`), and whether its pipeline splits
/// large events.
pub fn for_stream(
    token: &Token,
    one_collection: bool,
    resume_after: bool,
    splits: bool,
) -> Result<(), Refused> {
    let refuse = |code, message: &str| Err(Refused::new(code, message));
    let unnamed = token.collection.is_none();
    let plain_mark = !token.event && token.position == 0 && !token.from_invalidate && unnamed;

    if token.from_invalidate && resume_after {
        let message = "Attempting to resume a change stream using 'resumeAfter' is not allowed \
                       from an invalidate notification";
        return refuse(260, message);
    }
    if one_collection && unnamed && !plain_mark {
        let message = "Attempted to resume a single-collection stream, but the resume token \
                       does not include a UUID";
        return refuse(260, message);
    }
    if !token.event && !plain_mark {
        return refuse(6189505, "Invalid high water mark token");
    }
    if token.version < 2 && token.identified && unnamed {
        let message = "Unexpected resume token with a eventIdentifier but no UUID";
        return refuse(50788, message);
    }
    if token.fragment.is_some() && !splits {
        let message = "To resume from a split event, the $changeStream pipeline must include a \
                       $changeStreamSplitLargeEvent stage";
        return refuse(280, message);
    }
    Ok(())
}
