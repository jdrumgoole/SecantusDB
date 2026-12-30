//! What this host keeps of a volume's objects: a bounded file of recently
//! used pieces, thrown away whole whenever it cannot be trusted.
//!
//! Nothing here is the only copy of anything, so nothing is synced, and a
//! piece this host's disk has no room for, or cannot give back, is one that is
//! not here. The file
//! outlives the process that wrote it only through the map a clean close
//! leaves beside it, and a map from before the host last started is ignored:
//! the pages behind it may never have reached the disk.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use crate::codec::{put_str, put_u16, put_u32, put_u64, seal, unseal, Reader};
use crate::error::{Error, Result};

const MAGIC: &[u8; 8] = b"SVMAP\x03\r\n";
const DATA: &str = "cache.dat";
const MAP: &str = "cache.map";
/// An index is fetched and kept in pieces of this size, a segment in frames
/// that hold no more.
pub(crate) const PIECE: u32 = 128 << 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    Segment,
    Index,
}

/// Piece `piece` of the index object numbered `seq` of the volume at `vol` in
/// the table of ancestors, or what the frame at offset `piece` of that segment
/// holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub kind: Kind,
    pub vol: u16,
    pub seq: u64,
    pub piece: u32,
}

/// Where a clean close left the volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Left {
    /// The last segment.
    pub head: u64,
    /// The index object written at the close, by its number.
    pub index: u64,
}

pub(crate) struct Cache {
    dir: PathBuf,
    file: File,
    pieces: HashMap<Key, (u64, u32)>,
    order: VecDeque<Key>,
    /// What is kept lies between these. They only grow: the file holds
    /// `budget` bytes, and what is past its end goes on from its beginning
    /// ([`Cache::place`]), over the oldest pieces.
    start: u64,
    end: u64,
    budget: u64,
    /// The disk failed the last time it was asked for something.
    failing: bool,
}

fn boot_id() -> std::io::Result<String> {
    match fs::read_to_string("/proc/sys/kernel/random/boot_id") {
        Ok(id) => Ok(id.trim().to_string()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e),
    }
}

impl Cache {
    /// Open the cache in `dir`, with what the last clean close left if there
    /// is any and this host has not restarted since.
    pub(crate) fn open(dir: &Path, volume: &str, budget: u64) -> Result<(Cache, Option<Left>)> {
        fs::create_dir_all(dir)?;
        let budget = budget.max(4 * u64::from(PIECE));
        let boot = boot_id()?;
        let map_path = dir.join(MAP);
        let map = match fs::read(&map_path) {
            Ok(bytes) => {
                // Valid once: what this process is about to add is not in it.
                fs::remove_file(&map_path)?;
                Some(bytes)
            }
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        // A host without a boot id cannot tell a restart from a close.
        let restored = map
            .filter(|_| !boot.is_empty())
            .and_then(|bytes| decode_map(&bytes, volume, &boot, budget).ok());
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(restored.is_none())
            .open(dir.join(DATA))?;
        let mut cache = Cache {
            dir: dir.to_path_buf(),
            file,
            pieces: HashMap::new(),
            order: VecDeque::new(),
            start: 0,
            end: 0,
            budget,
            failing: false,
        };
        let Some((left, start, end, pieces)) = restored else {
            return Ok((cache, None));
        };
        cache.start = start;
        cache.end = end;
        for (key, at) in pieces {
            cache.order.push_back(key);
            cache.pieces.insert(key, at);
        }
        Ok((cache, Some(left)))
    }

    pub(crate) fn get(&mut self, key: &Key) -> Option<Vec<u8>> {
        let &(at, len) = self.pieces.get(key)?;
        let mut out = vec![0; len as usize];
        let read = self.read_at(&mut out, at);
        self.did(read).then_some(out)
    }

    /// Copy part of a piece into `out`; false if the piece is not here or is
    /// shorter than that.
    pub(crate) fn read(&mut self, key: &Key, from: u32, out: &mut [u8]) -> bool {
        match self.pieces.get(key) {
            Some(&(at, len)) if from as usize + out.len() <= len as usize => {
                let read = self.read_at(out, at + from as u64);
                self.did(read)
            }
            _ => false,
        }
    }

    pub(crate) fn put(&mut self, key: Key, bytes: &[u8]) {
        let len = bytes.len() as u64;
        if self.pieces.contains_key(&key) || len > self.budget {
            return;
        }
        self.trim(len);
        let written = self.write_at(bytes, self.end);
        if self.did(written) {
            self.pieces.insert(key, (self.end, bytes.len() as u32));
            self.order.push_back(key);
            self.end += len;
        }
    }

    /// Whether the disk did what it was asked. That it stops, and that it
    /// works again, is said once.
    fn did(&mut self, done: std::io::Result<()>) -> bool {
        let failing = done.is_err();
        if failing != self.failing {
            self.failing = failing;
            match &done {
                Err(e) => eprintln!(
                    "secantus-volume: {}: {e}; going on without it",
                    self.dir.join(DATA).display()
                ),
                Ok(()) => eprintln!(
                    "secantus-volume: {}: works again",
                    self.dir.join(DATA).display()
                ),
            }
        }
        !failing
    }

    /// Keep a whole index object.
    pub(crate) fn put_index(&mut self, vol: u16, seq: u64, bytes: &[u8]) {
        for (piece, chunk) in bytes.chunks(PIECE as usize).enumerate() {
            let key = Key {
                kind: Kind::Index,
                vol,
                seq,
                piece: piece as u32,
            };
            self.put(key, chunk);
        }
    }

    /// Keep the root of the index saved at `seq` where an open looks first. The
    /// last piece is always short of [`PIECE`], which is how its end is known.
    pub(crate) fn put_root(&mut self, seq: u64, root: &[u8]) {
        let vol = crate::volume::ROOT;
        self.put_index(vol, seq, root);
        if root.len().is_multiple_of(PIECE as usize) {
            let piece = (root.len() / PIECE as usize) as u32;
            let kind = Kind::Index;
            self.put(
                Key {
                    kind,
                    vol,
                    seq,
                    piece,
                },
                &[],
            );
        }
    }

    /// Drop the oldest pieces until `len` more bytes fit.
    fn trim(&mut self, len: u64) {
        while self.end + len - self.start > self.budget {
            match self.order.pop_front() {
                Some(key) => {
                    if let Some((at, len)) = self.pieces.remove(&key) {
                        self.start = at + u64::from(len);
                    }
                }
                None => self.start = self.end,
            }
        }
    }

    /// Where in the file `len` bytes at `at` are: the first of them, and how
    /// many come before the file goes on from its beginning.
    fn place(&self, at: u64, len: usize) -> (u64, usize) {
        let first = at % self.budget;
        let before = usize::try_from(self.budget - first).unwrap_or(usize::MAX);
        (first, before.min(len))
    }

    fn read_at(&self, out: &mut [u8], at: u64) -> std::io::Result<()> {
        let (first, before) = self.place(at, out.len());
        let (head, tail) = out.split_at_mut(before);
        self.file.read_exact_at(head, first)?;
        self.file.read_exact_at(tail, 0)
    }

    fn write_at(&self, bytes: &[u8], at: u64) -> std::io::Result<()> {
        let (first, before) = self.place(at, bytes.len());
        self.file.write_all_at(&bytes[..before], first)?;
        self.file.write_all_at(&bytes[before..], 0)
    }

    /// Leave the map that makes the file usable by the next open. Without one
    /// it starts from the store.
    pub(crate) fn close(&mut self, volume: &str, left: Left) {
        let mapped = self.write_map(volume, left);
        self.did(mapped);
    }

    fn write_map(&self, volume: &str, left: Left) -> std::io::Result<()> {
        let boot = boot_id()?;
        let mut out = Vec::with_capacity(128 + self.order.len() * 27);
        out.extend_from_slice(MAGIC);
        put_str(&mut out, volume);
        put_str(&mut out, &boot);
        put_u64(&mut out, left.head);
        put_u64(&mut out, left.index);
        put_u64(&mut out, self.budget);
        put_u64(&mut out, self.start);
        put_u64(&mut out, self.end);
        put_u32(&mut out, self.order.len() as u32);
        for key in &self.order {
            let (at, len) = self.pieces[key];
            out.push(match key.kind {
                Kind::Segment => 0,
                Kind::Index => 1,
            });
            put_u16(&mut out, key.vol);
            put_u64(&mut out, key.seq);
            put_u32(&mut out, key.piece);
            put_u64(&mut out, at);
            put_u32(&mut out, len);
        }
        seal(&mut out);
        let tmp = self.dir.join("cache.map.new");
        fs::write(&tmp, &out)?;
        fs::rename(&tmp, self.dir.join(MAP))?;
        Ok(())
    }
}

type Restored = (Left, u64, u64, Vec<(Key, (u64, u32))>);

fn decode_map(bytes: &[u8], volume: &str, boot: &str, budget: u64) -> Result<Restored> {
    let what = "a cache map";
    let mut r = Reader::new(unseal(bytes, what)?, what);
    let stale = || Error::Corrupt("a cache map of another volume, size or boot".into());
    if r.bytes(8)? != MAGIC || r.str()? != volume || r.str()? != boot {
        return Err(stale());
    }
    let left = Left {
        head: r.u64()?,
        index: r.u64()?,
    };
    if r.u64()? != budget {
        return Err(stale());
    }
    let (start, end) = (r.u64()?, r.u64()?);
    let mut pieces = Vec::new();
    for _ in 0..r.u32()? {
        let kind = match r.u8()? {
            0 => Kind::Segment,
            _ => Kind::Index,
        };
        let key = Key {
            kind,
            vol: r.u16()?,
            seq: r.u64()?,
            piece: r.u32()?,
        };
        pieces.push((key, (r.u64()?, r.u32()?)));
    }
    Ok((left, start, end, pieces))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(seq: u64) -> Key {
        Key {
            kind: Kind::Segment,
            vol: 0,
            seq,
            piece: 0,
        }
    }

    fn bytes(seq: u64) -> Vec<u8> {
        let len = PIECE as usize - (seq as usize * 7919) % 100_000;
        (0..len).map(|i| (i as u64 * 31 + seq) as u8).collect()
    }

    /// What is kept reads back however often the file has gone round, and the
    /// file is never larger than its budget, which a limit on the size of one
    /// file may be.
    #[test]
    fn the_file_is_used_again_from_its_beginning() {
        let dir = tempfile::tempdir().unwrap();
        let budget = 5 * u64::from(PIECE) + 12_345;
        let (mut cache, _) = Cache::open(dir.path(), "v", budget).unwrap();
        for seq in 0..200 {
            cache.put(key(seq), &bytes(seq));
            let kept: Vec<u64> = (0..=seq)
                .filter(|s| cache.get(&key(*s)).is_some())
                .collect();
            assert!(kept.len() >= 5.min(seq as usize + 1), "{seq}: {kept:?}");
            assert!(kept.windows(2).all(|w| w[0] + 1 == w[1]), "{seq}: {kept:?}");
            for s in kept {
                assert_eq!(cache.get(&key(s)).unwrap(), bytes(s), "{s} after {seq}");
                let mut some = [0; 1000];
                assert!(cache.read(&key(s), 20_000, &mut some));
                assert_eq!(some, bytes(s)[20_000..21_000]);
            }
            let size = fs::metadata(dir.path().join(DATA)).unwrap().len();
            assert!(size <= budget, "{size}");
        }
        let left = Left { head: 7, index: 8 };
        cache.close("v", left);
        drop(cache);
        if boot_id().unwrap().is_empty() {
            return;
        }
        let (mut cache, found) = Cache::open(dir.path(), "v", budget).unwrap();
        assert_eq!(found, Some(left));
        assert_eq!(cache.get(&key(199)).unwrap(), bytes(199));
        cache.close("v", left);
        // Of another size, its pieces are elsewhere.
        let (mut cache, found) = Cache::open(dir.path(), "v", budget + 1).unwrap();
        assert_eq!((found, cache.get(&key(199))), (None, None));
    }
}
