//! A segment: one immutable object holding, in order, what was done to the
//! volume's files between two syncs.
//!
//! ```text
//! header   magic(8) time_ms(8) seq(8) writer(16)
//! frames   the bytes written, back to back, in frames of up to 128 KB, each
//!          raw_len(4) held_len(4) crc32(4) and held_len bytes: zstd, or the
//!          bytes themselves where that would be no shorter
//! end      twelve zero bytes
//! ops      what was done, in order; a write names its bytes by the offset of
//!          their frame in this object and their offset in what the frame holds
//! trailer  ops_len(4) crc32(4)
//! ```
//!
//! A frame is what is read at once, so a write lies in one whole. A segment is
//! mostly pages and journal records that say the same things several times
//! over, and every byte of it is paid for as long as it is kept.

use crate::codec::{put_str, put_u32, put_u64, seal, unseal, Reader};
use crate::error::{Error, Result};

const MAGIC: &[u8; 8] = b"SVSEG\x02\r\n";
pub(crate) const HEADER: usize = 40;

/// The most a frame holds, and so the most one write brings.
pub(crate) const FRAME: usize = crate::cache::PIECE as usize;
/// What a frame begins with: the length it holds, the length it takes, and the
/// checksum of what it holds.
pub(crate) const FRAME_HEAD: usize = 12;
/// zstd's fastest ordinary level: a commit waits for it.
const LEVEL: i32 = 1;

/// Where a write's bytes are in a segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Place {
    /// Their frame's offset in the object.
    pub at: u32,
    /// Their offset in what the frame holds.
    pub skip: u32,
}

/// Who wrote a segment: random per open volume, so a writer whose request was
/// answered "exists" can tell its own earlier attempt from another writer.
pub(crate) type Writer = [u8; 16];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Op {
    Create {
        file: u32,
        name: String,
    },
    Remove {
        file: u32,
    },
    Rename {
        file: u32,
        name: String,
    },
    /// Set the size, dropping what lies beyond it.
    Truncate {
        file: u32,
        size: u64,
    },
    Write {
        file: u32,
        offset: u64,
        len: u32,
        place: Place,
    },
}

pub(crate) struct Header {
    pub time_ms: u64,
    pub seq: u64,
}

/// The segment being filled.
pub(crate) struct Builder {
    pub seq: u64,
    /// The header's place, then the finished frames.
    data: Vec<u8>,
    /// What the frame being filled holds. It will begin where `data` ends.
    frame: Vec<u8>,
    /// How many bytes were written, which is what a volume counts in: how
    /// short they become is the store's gain alone.
    pub written: usize,
    pub ops: Vec<Op>,
}

impl Builder {
    pub(crate) fn new(seq: u64) -> Builder {
        Builder {
            seq,
            data: vec![0; HEADER],
            frame: Vec::new(),
            written: 0,
            ops: Vec::new(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// Append `bytes`, at most a [`FRAME`], returning where they are.
    pub(crate) fn append(&mut self, bytes: &[u8]) -> Place {
        if self.frame.len() + bytes.len() > FRAME {
            self.close_frame();
        }
        let place = Place {
            at: self.data.len() as u32,
            skip: self.frame.len() as u32,
        };
        self.frame.extend_from_slice(bytes);
        self.written += bytes.len();
        place
    }

    fn close_frame(&mut self) {
        if self.frame.is_empty() {
            return;
        }
        let raw = &self.frame;
        // What will not become shorter, for whatever reason, is held as it is.
        let short = zstd::bulk::compress(raw, LEVEL).ok();
        let short = short.filter(|short| short.len() < raw.len());
        let held = short.as_ref().unwrap_or(raw);
        put_u32(&mut self.data, raw.len() as u32);
        put_u32(&mut self.data, held.len() as u32);
        put_u32(&mut self.data, crc32fast::hash(raw));
        self.data.extend_from_slice(held);
        self.frame.clear();
    }

    /// Fill `out` from `place`.
    pub(crate) fn read(&self, place: Place, out: &mut [u8]) -> Result<()> {
        if place.at as usize == self.data.len() {
            return part(&self.frame, place.skip, out);
        }
        read(&self.data, place, out)
    }

    pub(crate) fn finish(mut self, time_ms: u64, writer: &Writer) -> Vec<u8> {
        self.close_frame();
        let mut out = self.data;
        out[..8].copy_from_slice(MAGIC);
        out[8..16].copy_from_slice(&time_ms.to_le_bytes());
        out[16..24].copy_from_slice(&self.seq.to_le_bytes());
        out[24..40].copy_from_slice(writer);
        out.extend_from_slice(&[0; FRAME_HEAD]);
        let ops_at = out.len();
        for op in &self.ops {
            match op {
                Op::Create { file, name } => {
                    out.push(1);
                    put_u32(&mut out, *file);
                    put_str(&mut out, name);
                }
                Op::Remove { file } => {
                    out.push(2);
                    put_u32(&mut out, *file);
                }
                Op::Rename { file, name } => {
                    out.push(3);
                    put_u32(&mut out, *file);
                    put_str(&mut out, name);
                }
                Op::Truncate { file, size } => {
                    out.push(4);
                    put_u32(&mut out, *file);
                    put_u64(&mut out, *size);
                }
                Op::Write {
                    file,
                    offset,
                    len,
                    place,
                } => {
                    out.push(5);
                    put_u32(&mut out, *file);
                    put_u64(&mut out, *offset);
                    put_u32(&mut out, *len);
                    put_u32(&mut out, place.at);
                    put_u32(&mut out, place.skip);
                }
            }
        }
        let ops_len = (out.len() - ops_at) as u32;
        put_u32(&mut out, ops_len);
        seal(&mut out);
        out
    }
}

fn part(held: &[u8], skip: u32, out: &mut [u8]) -> Result<()> {
    let from = skip as usize;
    let found = held
        .get(from..from + out.len())
        .ok_or_else(|| Error::Corrupt("a frame ends early".to_string()))?;
    out.copy_from_slice(found);
    Ok(())
}

/// Fill `out` from `place` in a segment, whole or up to its operations.
pub(crate) fn read(segment: &[u8], place: Place, out: &mut [u8]) -> Result<()> {
    let from = segment.get(place.at as usize..).unwrap_or_default();
    match frames(from).next() {
        Some((_, held)) => part(&held?, place.skip, out),
        None => Err(Error::Corrupt("no frame where one was written".to_string())),
    }
}

/// What the frames that `bytes` begin with hold, each with its offset, up to
/// the segment's last or the last that is there whole.
pub(crate) fn frames(bytes: &[u8]) -> impl Iterator<Item = (u32, Result<Vec<u8>>)> + '_ {
    let mut at = 0;
    std::iter::from_fn(move || {
        let mut r = Reader::new(bytes.get(at..)?, "a frame");
        let (raw, held) = (r.u32().ok()? as usize, r.u32().ok()? as usize);
        let crc = r.u32().ok()?;
        if raw == 0 {
            return None;
        }
        let held = r.bytes(held).ok()?;
        let from = at as u32;
        at += FRAME_HEAD + held.len();
        Some((from, unpack(held, raw, crc)))
    })
}

fn unpack(held: &[u8], raw: usize, crc: u32) -> Result<Vec<u8>> {
    if raw > FRAME {
        return Err(Error::Corrupt(format!("a frame of {raw} bytes")));
    }
    let out = if held.len() == raw {
        held.to_vec()
    } else {
        zstd::bulk::decompress(held, raw)
            .map_err(|e| Error::Corrupt(format!("a frame does not unpack: {e}")))?
    };
    if crc32fast::hash(&out) != crc {
        return Err(Error::Corrupt("a frame fails its checksum".to_string()));
    }
    if out.len() != raw {
        return Err(Error::Corrupt(
            "a frame holds less than it says".to_string(),
        ));
    }
    Ok(out)
}

pub(crate) fn header(bytes: &[u8]) -> Result<Header> {
    let mut r = Reader::new(bytes, "a segment header");
    if r.bytes(8)? != MAGIC {
        return Err(Error::Corrupt("not a segment".to_string()));
    }
    let time_ms = r.u64()?;
    let seq = r.u64()?;
    Ok(Header { time_ms, seq })
}

pub(crate) fn writer(bytes: &[u8]) -> Result<Writer> {
    header(bytes)?;
    let mut out = Writer::default();
    out.copy_from_slice(
        bytes
            .get(24..HEADER)
            .ok_or_else(|| Error::Corrupt("a segment header ends early".to_string()))?,
    );
    Ok(out)
}

/// A whole segment's header and operations, its checksum verified.
pub(crate) fn decode(bytes: &[u8], seq: u64) -> Result<(Header, Vec<Op>)> {
    let what = format!("segment {seq}");
    let body = unseal(bytes, &what)?;
    let head = header(body)?;
    if head.seq != seq {
        return Err(Error::Corrupt(format!(
            "{what} says it is segment {}",
            head.seq
        )));
    }
    let short = || Error::Corrupt(format!("{what} ends early"));
    let len_at = body.len().checked_sub(4).ok_or_else(short)?;
    let ops_len = Reader::new(&body[len_at..], &what).u32()? as usize;
    let ops_at = len_at.checked_sub(ops_len).ok_or_else(short)?;
    let mut r = Reader::new(&body[ops_at..len_at], &what);
    let mut ops = Vec::new();
    let mut left = ops_len;
    while left > 0 {
        let (op, used) = match r.u8()? {
            1 => {
                let (file, name) = (r.u32()?, r.str()?);
                let used = 7 + name.len();
                (Op::Create { file, name }, used)
            }
            2 => (Op::Remove { file: r.u32()? }, 5),
            3 => {
                let (file, name) = (r.u32()?, r.str()?);
                let used = 7 + name.len();
                (Op::Rename { file, name }, used)
            }
            4 => (
                Op::Truncate {
                    file: r.u32()?,
                    size: r.u64()?,
                },
                13,
            ),
            5 => (
                Op::Write {
                    file: r.u32()?,
                    offset: r.u64()?,
                    len: r.u32()?,
                    place: Place {
                        at: r.u32()?,
                        skip: r.u32()?,
                    },
                },
                25,
            ),
            other => {
                return Err(Error::Corrupt(format!(
                    "{what} holds an operation of kind {other}"
                )))
            }
        };
        left = left.checked_sub(used).ok_or_else(short)?;
        ops.push(op);
    }
    Ok((head, ops))
}
