//! Record ids at the end of a key (or at the start of an `_id` index's value).
//!
//! They must keep the order of the entries and be readable from the last byte backwards, so
//! that an id is found without walking the fields.

use super::{Edge, KeyError};

/// Bits of the id in the shortest form, two bytes; each further byte adds eight.
const SHORTEST_BITS: u32 = 10;

const CUT_SHORT: KeyError = KeyError::Malformed("record id is cut short");

/// Append an integer id: the number of extra bytes in three bits at both ends, so that longer
/// is greater and the length shows from either side, and the id between them.
pub fn put_number(out: &mut Vec<u8>, id: i64) -> Result<(), KeyError> {
    let id = u64::try_from(id).map_err(|_| KeyError::Unsupported("negative record id"))?;
    let bits = 64 - id.leading_zeros();
    let extra = bits.saturating_sub(SHORTEST_BITS).div_ceil(8);
    let len = extra + 2;
    let code = (extra as u128) << (len * 8 - 3) | (id as u128) << 3 | extra as u128;
    out.extend_from_slice(&code.to_be_bytes()[16 - len as usize..]);
    Ok(())
}

/// The integer record id at the start of `bytes` and its length.
pub fn read_number_id(bytes: &[u8]) -> Result<(i64, usize), KeyError> {
    let extra = (*bytes.first().ok_or(CUT_SHORT)? >> 5) as u32;
    let len = extra as usize + 2;
    let mut code = [0; 16];
    code[16 - len..].copy_from_slice(bytes.get(..len).ok_or(CUT_SHORT)?);
    let code = u128::from_be_bytes(code);
    if code as u32 & 7 != extra {
        return Err(KeyError::Malformed("record id lengths disagree"));
    }
    let id = code >> 3 & ((1 << (SHORTEST_BITS + 8 * extra)) - 1);
    if extra > 0 && id >> (SHORTEST_BITS + 8 * (extra - 1)) == 0 {
        return Err(KeyError::Malformed("record id is longer than needed"));
    }
    let id = i64::try_from(id).map_err(|_| KeyError::Malformed("record id is over 63 bits"))?;
    Ok((id, len))
}

/// Append a byte string id and its length, seven bits at a time, lowest first. All groups but
/// the first are marked: reading backwards, the first unmarked byte is the last one to read.
pub fn put_bytes(out: &mut Vec<u8>, id: &[u8]) -> Result<(), KeyError> {
    if id.is_empty() {
        return Err(KeyError::Unsupported("empty record id"));
    }
    out.extend_from_slice(id);
    out.push(id.len() as u8 & 0x7f);
    let mut rest = id.len() >> 7;
    while rest > 0 {
        out.push(rest as u8 | 0x80);
        rest >>= 7;
    }
    Ok(())
}

/// Split a key before its last `id_len` bytes, which must follow an end byte.
fn split(key: &[u8], id_len: usize) -> Result<(&[u8], &[u8]), KeyError> {
    let at = key.len().checked_sub(id_len).ok_or(CUT_SHORT)?;
    let (fields, id) = key.split_at(at);
    if fields.last() != Some(&Edge::Exact.byte()) {
        return Err(KeyError::Malformed("no end byte before the record id"));
    }
    Ok((fields, id))
}

/// Split a whole key into (fields and end byte, record id).
pub fn split_number_id(key: &[u8]) -> Result<(&[u8], i64), KeyError> {
    let last = *key.last().ok_or(CUT_SHORT)?;
    let (fields, id) = split(key, (last & 7) as usize + 2)?;
    let (number, len) = read_number_id(id)?;
    if len != id.len() {
        return Err(KeyError::Malformed("record id lengths disagree"));
    }
    Ok((fields, number))
}

/// Split a whole key of a clustered collection's index into (fields and end byte, record id).
pub fn split_bytes_id(key: &[u8]) -> Result<(&[u8], &[u8]), KeyError> {
    // Four marked groups are 35 bits, far over the longest id; the bound also stops overflow.
    let groups = key.iter().rev().take_while(|b| **b & 0x80 != 0).count();
    if groups > 4 || (groups > 0 && key[key.len() - 1] == 0x80) {
        return Err(KeyError::Malformed("record id length is not one"));
    }
    let at = key.len().checked_sub(groups + 1).ok_or(CUT_SHORT)?;
    let len = key[at..]
        .iter()
        .rev()
        .fold(0u64, |len, b| len << 7 | (b & 0x7f) as u64) as usize;
    if len == 0 {
        return Err(KeyError::Malformed("empty record id"));
    }
    split(&key[..at], len)
}
