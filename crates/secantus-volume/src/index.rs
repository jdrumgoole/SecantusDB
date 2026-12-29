//! The index: which segment holds each range of each file.
//!
//! A file is cut into fixed ranges of [`LEAF`] bytes, each range's extents in
//! one *leaf*. An index object holds the *root* (the files, and where each of
//! their leaves is) and the leaves that changed since the last one, so saving
//! an index costs what changed and opening a volume reads the root alone: a
//! leaf is read when something in its range is.

use std::collections::{BTreeMap, HashMap};

use crate::codec::{put_str, put_u16, put_u32, put_u64, seal, unseal, Reader};
use crate::error::{Error, Result};
use crate::segment::{Op, Place};

const MAGIC: &[u8; 8] = b"SVIDX\x02\r\n";
/// Bytes of a file one leaf covers.
pub(crate) const LEAF: u64 = 64 << 20;

/// Where bytes are: in segment `seg` of the volume at `vol` in the table of
/// ancestors, from `at`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Loc {
    pub vol: u16,
    pub seg: u64,
    pub place: Place,
}

impl Loc {
    /// Where the bytes `n` further on in the same write are.
    fn past(self, n: u32) -> Loc {
        let Place { at, skip } = self.place;
        Loc {
            place: Place { at, skip: skip + n },
            ..self
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Extent {
    pub len: u32,
    pub loc: Loc,
}

/// Where a saved leaf is: in the index object written at `seq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LeafLoc {
    pub vol: u16,
    pub seq: u64,
    pub at: u32,
    pub len: u32,
}

/// The extents of one range of a file, by offset within the range.
pub(crate) type Extents = BTreeMap<u32, Extent>;

#[derive(Debug, Default, Clone)]
pub(crate) struct Leaf {
    /// Where the last saved copy is, if it was ever saved.
    pub saved: Option<LeafLoc>,
    /// The extents, once read or written.
    pub extents: Option<Extents>,
    pub dirty: bool,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct FileMap {
    pub name: String,
    pub size: u64,
    pub leaves: BTreeMap<u32, Leaf>,
}

/// A leaf that has to be read before an operation can go on.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Missing {
    pub file: u32,
    pub leaf: u32,
    pub loc: LeafLoc,
}

/// Every file of a volume at one moment.
#[derive(Debug, Default, Clone)]
pub(crate) struct State {
    pub files: HashMap<u32, FileMap>,
    pub names: BTreeMap<String, u32>,
    pub next_file: u32,
    /// The volume's ancestors, oldest first, and last the volume itself.
    pub volumes: Vec<String>,
}

impl State {
    pub(crate) fn file(&self, file: u32) -> Result<&FileMap> {
        self.files
            .get(&file)
            .ok_or_else(|| Error::NotFound(format!("file {file}")))
    }

    fn file_mut(&mut self, file: u32) -> Result<&mut FileMap> {
        self.files
            .get_mut(&file)
            .ok_or_else(|| Error::NotFound(format!("file {file}")))
    }

    /// The first leaf in `[offset, offset + len)` of `file` that is saved and
    /// not yet read.
    pub(crate) fn missing(&self, file: u32, offset: u64, len: u64) -> Option<Missing> {
        if len == 0 {
            return None;
        }
        let map = self.files.get(&file)?;
        let first = (offset / LEAF) as u32;
        let last = ((offset + len - 1) / LEAF) as u32;
        map.leaves.range(first..=last).find_map(|(n, leaf)| {
            let loc = leaf.saved?;
            leaf.extents.is_none().then_some(Missing {
                file,
                leaf: *n,
                loc,
            })
        })
    }

    /// What `op` needs read before [`State::apply`] can take it.
    pub(crate) fn missing_for(&self, op: &Op) -> Option<Missing> {
        match op {
            Op::Write {
                file, offset, len, ..
            } => self.missing(*file, *offset, *len as u64),
            // Only the leaf the new end falls inside is read; those past it go.
            Op::Truncate { file, size } if size % LEAF != 0 => self.missing(*file, *size, 1),
            _ => None,
        }
    }

    pub(crate) fn install(&mut self, missing: &Missing, extents: Extents) {
        if let Some(leaf) = self
            .files
            .get_mut(&missing.file)
            .and_then(|f| f.leaves.get_mut(&missing.leaf))
        {
            if leaf.extents.is_none() && leaf.saved == Some(missing.loc) {
                leaf.extents = Some(extents);
            }
        }
    }

    /// Take one operation of segment `seg` of this volume. Every leaf it
    /// touches must have been read ([`State::missing_for`]).
    pub(crate) fn apply(&mut self, op: &Op, seg: u64) -> Result<()> {
        match op {
            Op::Create { file, name } => {
                self.drop_name(name);
                self.names.insert(name.clone(), *file);
                self.files.insert(
                    *file,
                    FileMap {
                        name: name.clone(),
                        ..FileMap::default()
                    },
                );
                self.next_file = self.next_file.max(file + 1);
            }
            Op::Remove { file } => {
                let name = self.file(*file)?.name.clone();
                self.drop_name(&name);
            }
            Op::Rename { file, name } => {
                let old = self.file(*file)?.name.clone();
                if old != *name {
                    self.drop_name(name);
                    self.names.remove(&old);
                    self.names.insert(name.clone(), *file);
                    self.file_mut(*file)?.name = name.clone();
                }
            }
            Op::Truncate { file, size } => self.file_mut(*file)?.truncate(*size)?,
            Op::Write {
                file,
                offset,
                len,
                place,
            } => {
                let vol = (self.volumes.len() - 1) as u16;
                let loc = Loc {
                    vol,
                    seg,
                    place: *place,
                };
                self.file_mut(*file)?.write(*offset, *len, loc)?;
            }
        }
        Ok(())
    }

    fn drop_name(&mut self, name: &str) {
        if let Some(file) = self.names.remove(name) {
            self.files.remove(&file);
        }
    }

    /// The root, and after it the leaves that changed since the last save.
    /// The leaves are marked saved in this object.
    pub(crate) fn save(&mut self, seq: u64) -> Result<Vec<u8>> {
        let vol = (self.volumes.len() - 1) as u16;
        let mut leaves = Vec::new();
        let mut root = Vec::new();
        root.extend_from_slice(MAGIC);
        put_u64(&mut root, seq);
        put_u16(&mut root, self.volumes.len() as u16);
        for v in &self.volumes {
            put_str(&mut root, v);
        }
        put_u32(&mut root, self.next_file);
        put_u32(&mut root, self.files.len() as u32);
        let mut ids: Vec<u32> = self.files.keys().copied().collect();
        ids.sort_unstable();
        for id in ids {
            let file = self.file_mut(id)?;
            file.leaves
                .retain(|_, l| l.extents.as_ref().is_none_or(|e| !e.is_empty()));
            put_u32(&mut root, id);
            put_str(&mut root, &file.name);
            put_u64(&mut root, file.size);
            put_u32(&mut root, file.leaves.len() as u32);
            for (n, leaf) in &mut file.leaves {
                if let (true, Some(extents)) = (leaf.dirty, &leaf.extents) {
                    let at = leaves.len() as u32;
                    encode_leaf(&mut leaves, extents);
                    leaf.saved = Some(LeafLoc {
                        vol,
                        seq,
                        at,
                        len: leaves.len() as u32 - at,
                    });
                    leaf.dirty = false;
                }
                let loc = leaf.saved.ok_or_else(|| {
                    Error::Corrupt(format!("leaf {n} of {} was never read or saved", file.name))
                })?;
                put_u32(&mut root, *n);
                put_u16(&mut root, loc.vol);
                put_u64(&mut root, loc.seq);
                put_u32(&mut root, loc.at);
                put_u32(&mut root, loc.len);
            }
        }
        seal(&mut root);
        let mut out = Vec::with_capacity(4 + root.len() + leaves.len());
        put_u32(&mut out, root.len() as u32);
        out.extend_from_slice(&root);
        out.extend_from_slice(&leaves);
        Ok(out)
    }

    /// A save that never reached the store: its leaves have to be saved again.
    pub(crate) fn unsave(&mut self, seq: u64) {
        let vol = (self.volumes.len() - 1) as u16;
        for leaf in self.files.values_mut().flat_map(|f| f.leaves.values_mut()) {
            if leaf.saved.is_some_and(|l| l.vol == vol && l.seq == seq) {
                leaf.dirty = true;
            }
        }
    }

    /// Read a root. `bytes` start at the root's first byte.
    pub(crate) fn load(bytes: &[u8]) -> Result<(State, u64)> {
        let body = unseal(bytes, "an index root")?;
        let mut r = Reader::new(body, "an index root");
        if r.bytes(8)? != MAGIC {
            return Err(Error::Corrupt("not an index".to_string()));
        }
        let seq = r.u64()?;
        let mut state = State::default();
        for _ in 0..r.u16()? {
            state.volumes.push(r.str()?);
        }
        state.next_file = r.u32()?;
        for _ in 0..r.u32()? {
            let id = r.u32()?;
            let name = r.str()?;
            let size = r.u64()?;
            let mut leaves = BTreeMap::new();
            for _ in 0..r.u32()? {
                let n = r.u32()?;
                let saved = Some(LeafLoc {
                    vol: r.u16()?,
                    seq: r.u64()?,
                    at: r.u32()?,
                    len: r.u32()?,
                });
                leaves.insert(
                    n,
                    Leaf {
                        saved,
                        ..Leaf::default()
                    },
                );
            }
            state.names.insert(name.clone(), id);
            state.files.insert(id, FileMap { name, size, leaves });
        }
        Ok((state, seq))
    }
}

fn encode_leaf(out: &mut Vec<u8>, extents: &Extents) {
    let mut leaf = Vec::with_capacity(8 + extents.len() * 26);
    put_u32(&mut leaf, extents.len() as u32);
    for (start, e) in extents {
        put_u32(&mut leaf, *start);
        put_u32(&mut leaf, e.len);
        put_u16(&mut leaf, e.loc.vol);
        put_u64(&mut leaf, e.loc.seg);
        put_u32(&mut leaf, e.loc.place.at);
        put_u32(&mut leaf, e.loc.place.skip);
    }
    seal(&mut leaf);
    out.extend_from_slice(&leaf);
}

pub(crate) fn decode_leaf(bytes: &[u8]) -> Result<Extents> {
    let mut r = Reader::new(unseal(bytes, "an index leaf")?, "an index leaf");
    let mut out = Extents::new();
    for _ in 0..r.u32()? {
        let start = r.u32()?;
        let len = r.u32()?;
        let loc = Loc {
            vol: r.u16()?,
            seg: r.u64()?,
            place: Place {
                at: r.u32()?,
                skip: r.u32()?,
            },
        };
        out.insert(start, Extent { len, loc });
    }
    Ok(out)
}

/// Remove `[start, start + len)` from `extents`, keeping what an extent holds
/// on either side of it.
fn clear(extents: &mut Extents, start: u32, len: u32) {
    let end = start + len;
    // The extent that begins before `start` may reach into the range, or
    // past it.
    if let Some((&s, &e)) = extents.range(..start).next_back() {
        let e_end = s + e.len;
        if e_end > start {
            extents.insert(
                s,
                Extent {
                    len: start - s,
                    loc: e.loc,
                },
            );
            if e_end > end {
                extents.insert(end, tail(&e, end - s));
            }
        }
    }
    let inside: Vec<u32> = extents.range(start..end).map(|(s, _)| *s).collect();
    for s in inside {
        if let Some(e) = extents.remove(&s) {
            if s + e.len > end {
                extents.insert(end, tail(&e, end - s));
            }
        }
    }
}

/// `e` without its first `skip` bytes.
fn tail(e: &Extent, skip: u32) -> Extent {
    Extent {
        len: e.len - skip,
        loc: e.loc.past(skip),
    }
}

impl FileMap {
    fn leaf_mut(&mut self, n: u32) -> Result<&mut Extents> {
        let leaf = self.leaves.entry(n).or_default();
        if leaf.extents.is_none() && leaf.saved.is_some() {
            return Err(Error::Corrupt(format!(
                "leaf {n} of {} was changed before it was read",
                self.name
            )));
        }
        leaf.dirty = true;
        Ok(leaf.extents.get_or_insert_with(Extents::new))
    }

    fn write(&mut self, offset: u64, len: u32, loc: Loc) -> Result<()> {
        let mut done = 0u32;
        while done < len {
            let at = offset + done as u64;
            let start = (at % LEAF) as u32;
            let n = (len - done).min((LEAF - at % LEAF) as u32);
            let extents = self.leaf_mut((at / LEAF) as u32)?;
            clear(extents, start, n);
            extents.insert(
                start,
                Extent {
                    len: n,
                    loc: loc.past(done),
                },
            );
            done += n;
        }
        self.size = self.size.max(offset + len as u64);
        Ok(())
    }

    fn truncate(&mut self, size: u64) -> Result<()> {
        if size < self.size {
            let first_gone = size.div_ceil(LEAF) as u32;
            self.leaves.split_off(&first_gone);
            let within = (size % LEAF) as u32;
            let last = (size / LEAF) as u32;
            if within != 0 && self.leaves.contains_key(&last) {
                clear(self.leaf_mut(last)?, within, LEAF as u32 - within);
            }
        }
        self.size = size;
        Ok(())
    }

    /// Where `[offset, offset + len)` is, in order: `(length, where)`, `None`
    /// for a range never written, which reads as zeros. The leaves must have
    /// been read.
    pub(crate) fn extents(&self, offset: u64, len: usize) -> Vec<(usize, Option<Loc>)> {
        let mut out = Vec::new();
        let end = offset + len as u64;
        let mut at = offset;
        while at < end {
            let within = (at % LEAF) as u32;
            let until = end.min((at / LEAF + 1) * LEAF);
            let want = (until - at) as u32;
            let Some(extents) = self
                .leaves
                .get(&((at / LEAF) as u32))
                .and_then(|l| l.extents.as_ref())
            else {
                out.push((want as usize, None));
                at = until;
                continue;
            };
            let mut pos = within;
            let stop = within + want;
            if let Some((&s, e)) = extents.range(..=within).next_back() {
                if s + e.len > pos {
                    let n = (s + e.len).min(stop) - pos;
                    out.push((n as usize, Some(tail(e, pos - s).loc)));
                    pos += n;
                }
            }
            for (&s, e) in extents.range(within + 1..stop) {
                if s < pos {
                    continue;
                }
                if s > pos {
                    out.push(((s - pos) as usize, None));
                }
                let n = e.len.min(stop - s);
                out.push((n as usize, Some(e.loc)));
                pos = s + n;
            }
            if pos < stop {
                out.push(((stop - pos) as usize, None));
            }
            at = until;
        }
        out
    }
}
