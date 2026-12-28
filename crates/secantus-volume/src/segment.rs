//! A segment: one immutable object holding, in order, what was done to the
//! volume's files between two syncs.
//!
//! ```text
//! header   magic(8) time_ms(8) seq(8) writer(16)
//! data     the bytes written, back to back
//! ops      what was done, in order; a write names its bytes by their offset
//!          in this object
//! trailer  ops_len(4) crc32(4)
//! ```

use crate::codec::{put_str, put_u32, put_u64, seal, unseal, Reader};
use crate::error::{Error, Result};

const MAGIC: &[u8; 8] = b"SVSEG\x01\r\n";
pub(crate) const HEADER: usize = 40;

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
        at: u32,
    },
}

pub(crate) struct Header {
    pub time_ms: u64,
    pub seq: u64,
}

/// The segment being filled.
pub(crate) struct Builder {
    pub seq: u64,
    /// The header's place, then the data so far.
    pub data: Vec<u8>,
    pub ops: Vec<Op>,
}

impl Builder {
    pub(crate) fn new(seq: u64) -> Builder {
        Builder {
            seq,
            data: vec![0; HEADER],
            ops: Vec::new(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// Append `bytes`, returning where in the object they are.
    pub(crate) fn append(&mut self, bytes: &[u8]) -> u32 {
        let at = self.data.len() as u32;
        self.data.extend_from_slice(bytes);
        at
    }

    pub(crate) fn finish(self, time_ms: u64, writer: &Writer) -> Vec<u8> {
        let mut out = self.data;
        out[..8].copy_from_slice(MAGIC);
        out[8..16].copy_from_slice(&time_ms.to_le_bytes());
        out[16..24].copy_from_slice(&self.seq.to_le_bytes());
        out[24..40].copy_from_slice(writer);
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
                    at,
                } => {
                    out.push(5);
                    put_u32(&mut out, *file);
                    put_u64(&mut out, *offset);
                    put_u32(&mut out, *len);
                    put_u32(&mut out, *at);
                }
            }
        }
        let ops_len = (out.len() - ops_at) as u32;
        put_u32(&mut out, ops_len);
        seal(&mut out);
        out
    }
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
                    at: r.u32()?,
                },
                21,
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
