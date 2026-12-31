//! Giving back what a volume no longer needs.
//!
//! Every write adds to a volume and nothing it replaces goes by itself: it is
//! what makes any moment of the past a branch away. Two things keep that from
//! growing without end. [`Volume::rewrite`], run by whoever has the volume
//! open, writes again what is still current in thinly used segments, as
//! ordinary changes. [`clean`], run by whoever may delete, removes the
//! segments and indexes that neither a moment worth keeping nor a branch needs.

use std::collections::{BTreeSet, HashMap};

use crate::error::{Error, Result};
use crate::index::{decode_leaf, Loc, State};
use crate::segment::{header, Op, Place, HEADER};
use crate::store::{ObjectStore, KEYS_AT_ONCE};
use crate::volume::{
    branches, floor, floor_key, floors, index_key, key_number, meta, meta_key, segment_key, Volume,
    SEGMENT_FULL,
};

/// A segment with less than this still current is worth writing again.
const THIN: u64 = SEGMENT_FULL as u64 / 2;
/// How many of them make it worth the work.
const ENOUGH: usize = 32;

/// What of a volume one moment needs: numbers of its own objects.
#[derive(Default)]
struct Needs {
    segments: BTreeSet<u64>,
    indexes: BTreeSet<u64>,
    /// Those of the indexes whose own needs are here too.
    walked: BTreeSet<u64>,
}

impl Needs {
    /// Everything the index at `seq` names, and that index.
    fn index(&mut self, store: &dyn ObjectStore, volume: &str, seq: u64) -> Result<()> {
        // One may be needed for its leaves alone, before it is looked into.
        if !self.walked.insert(seq) {
            return Ok(());
        }
        self.indexes.insert(seq);
        let mut objects: HashMap<u64, Vec<u8>> = HashMap::new();
        let bytes = whole_index(store, volume, seq)?;
        let state = State::load(root(&bytes, volume, seq)?)?.0;
        objects.insert(seq, bytes);
        let own = (state.volumes.len() - 1) as u16;
        for leaf in state.files.values().flat_map(|f| f.leaves.values()) {
            let Some(loc) = leaf.saved else { continue };
            let from = if loc.vol == own {
                self.indexes.insert(loc.seq);
                volume
            } else {
                // A leaf an ancestor saved names nothing of this volume.
                continue;
            };
            if let std::collections::hash_map::Entry::Vacant(e) = objects.entry(loc.seq) {
                e.insert(whole_index(store, from, loc.seq)?);
            }
            let object = &objects[&loc.seq];
            let start = 4 + root(object, from, loc.seq)?.len() + loc.at as usize;
            let leaf = object.get(start..start + loc.len as usize).ok_or_else(|| {
                Error::Corrupt(format!("{} ends early", index_key(from, loc.seq)))
            })?;
            for extent in decode_leaf(leaf)?.values() {
                if extent.loc.vol == own {
                    self.segments.insert(extent.loc.seg);
                }
            }
        }
        Ok(())
    }
}

fn whole_index(store: &dyn ObjectStore, volume: &str, seq: u64) -> Result<Vec<u8>> {
    let key = index_key(volume, seq);
    store
        .get(&key)?
        .ok_or_else(|| Error::Corrupt(format!("{key} is gone")))
}

fn root<'a>(bytes: &'a [u8], volume: &str, seq: u64) -> Result<&'a [u8]> {
    let len = crate::codec::Reader::new(bytes, "an index").u32()? as usize;
    bytes
        .get(4..4 + len)
        .ok_or_else(|| Error::Corrupt(format!("{} ends early", index_key(volume, seq))))
}

/// Every key under `prefix`.
fn all(store: &dyn ObjectStore, prefix: &str) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    loop {
        let page = store.list(prefix, out.last().map(String::as_str), KEYS_AT_ONCE)?;
        let full = page.len() == KEYS_AT_ONCE;
        out.extend(page);
        if !full {
            return Ok(out);
        }
    }
}

/// What [`clean`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cleaned {
    /// How many objects went.
    pub removed: u64,
    /// Whether moments later than the earliest kept are kept as well: there
    /// is then more to remove once they are old.
    pub more: bool,
}

/// Remove what only moments before `before_ms` (milliseconds since 1970) need
/// and no branch does.
///
/// Safe while the volume is open elsewhere: what is open refers to what the
/// newest index does and to segments after it. Those moments are then gone:
/// branching at one is refused.
pub fn clean(store: &dyn ObjectStore, volume: &str, before_ms: u64) -> Result<Cleaned> {
    let base = meta(store, volume)?.parent.map_or(0, |(_, at)| at);
    // The last moment to give up is one that has an index: from it on, every
    // state is what that index names and the segments after it.
    let mut keep_from = None;
    let mut indexes = Vec::new();
    for key in all(store, &format!("{volume}/idx/"))? {
        let n = u64::MAX - key_number(&key)?;
        indexes.push(n);
        if keep_from.is_none() && n > base {
            let head = store.get_range(&segment_key(volume, n), 0, HEADER)?;
            if header(&head)?.time_ms <= before_ms {
                keep_from = Some(n);
            }
        }
    }
    let segments = format!("{volume}/seg/");
    let last = segment_key(volume, keep_from.unwrap_or(base));
    let more = !store.list(&segments, Some(&last), 1)?.is_empty();
    let said = floors(store, volume)?;
    let kept = said.iter().map(|(n, _)| *n).max().unwrap_or(0);
    let Some(keep_from) = keep_from.filter(|n| *n > kept) else {
        return Ok(Cleaned { removed: 0, more });
    };
    // First say that earlier moments are going, then look who still needs
    // one. A branch being made does it the other way round, so one of the
    // two sees the other.
    store.put(&floor_key(volume, keep_from), b"")?;
    for (_, key) in said {
        store.delete(&key)?;
    }
    match give_back(store, volume, base, keep_from, indexes) {
        Ok(removed) => Ok(Cleaned { removed, more }),
        // Another who cleans it has gone further meanwhile.
        Err(_) if floor(store, volume)? > keep_from => Ok(Cleaned { removed: 0, more }),
        Err(e) => Err(e),
    }
}

/// Remove what is before `keep_from` and nobody needs. Returns how many objects
/// went.
fn give_back(
    store: &dyn ObjectStore,
    volume: &str,
    base: u64,
    keep_from: u64,
    indexes: Vec<u64>,
) -> Result<u64> {
    let segments = format!("{volume}/seg/");
    let mut needs = Needs::default();
    needs.index(store, volume, keep_from)?;
    for (at, _) in branches(store, volume)? {
        if at >= keep_from {
            continue;
        }
        let index = indexes.iter().copied().find(|n| *n <= at && *n >= base);
        if let Some(n) = index {
            needs.index(store, volume, n)?;
        }
        needs.segments.extend(index.unwrap_or(base) + 1..=at);
    }
    let mut gone = Vec::new();
    for key in all(store, &segments)? {
        let n = key_number(&key)?;
        if n > keep_from {
            break;
        }
        if n < keep_from && !needs.segments.contains(&n) {
            gone.push(key);
        }
    }
    for n in indexes {
        if n < keep_from && !needs.indexes.contains(&n) {
            gone.push(index_key(volume, n));
        }
    }
    store.remove(&gone)
}

/// Remove a volume that nobody has open and that has no branches. If it is
/// interrupted, call it again.
pub fn delete(store: &dyn ObjectStore, volume: &str) -> Result<()> {
    let nothing = floor_key(volume, u64::MAX);
    let meta = match meta(store, volume) {
        Err(Error::NotFound(why)) => {
            // This may be all an earlier call left.
            store.delete(&nothing)?;
            return Err(Error::NotFound(why));
        }
        meta => meta?,
    };
    // Say that nothing is kept and then look for branches, as `clean` does.
    let said = floors(store, volume)?;
    store.put(&nothing, b"")?;
    if let Some((_, child)) = branches(store, volume)?.first() {
        store.delete(&nothing)?;
        return Err(Error::Store(format!(
            "volume {volume} has a branch, {child}, which needs it"
        )));
    }
    for kind in ["seg", "idx"] {
        store.clear(&format!("{volume}/{kind}/"))?;
    }
    for (_, key) in said.into_iter().filter(|(_, key)| *key != nothing) {
        store.delete(&key)?;
    }
    // The parent's note goes before the last trace of the volume does, so
    // that no interruption leaves a note about nothing.
    if let Some((parent, at)) = meta.parent {
        store.delete(&format!("{parent}/branch/{at:016x}-{volume}"))?;
    }
    store.delete(&meta_key(volume))?;
    // And last this: a branch being made that missed it finds no volume.
    store.delete(&nothing)
}

impl Volume {
    /// Write again what is current in thinly used segments, if there are many.
    /// Returns the bytes written. Reads and writes go on meanwhile.
    pub fn rewrite(&self) -> Result<u64> {
        let mut live: HashMap<u64, u64> = HashMap::new();
        let mut places = Vec::new();
        {
            let durable = self.durable();
            for file in self.every_file() {
                self.each_extent(file, |offset, len, loc, own| {
                    if own && loc.seg <= durable {
                        *live.entry(loc.seg).or_default() += len as u64;
                        places.push((file, offset, len, loc));
                    }
                })?;
            }
        }
        live.retain(|_, bytes| *bytes < THIN);
        if live.len() < ENOUGH {
            return Ok(0);
        }
        let mut written = 0;
        for (file, offset, len, loc) in places {
            if live.contains_key(&loc.seg) && self.write_again(file, offset, len, loc)? {
                written += len as u64;
            }
        }
        Ok(written)
    }

    /// Write the `len` bytes at `loc` again, if they are still what `file`
    /// has at `offset`.
    fn write_again(&self, file: u32, offset: u64, len: u32, loc: Loc) -> Result<bool> {
        let mut bytes = vec![0; len as usize];
        self.read_loc(loc, &mut bytes)?;
        self.change_if(
            Op::Write {
                file,
                offset,
                len,
                place: Place::default(),
            },
            Some(&bytes),
            |state| {
                state.file(file).is_ok_and(|f| {
                    offset + len as u64 <= f.size
                        && f.extents(offset, len as usize) == [(len as usize, Some(loc))]
                })
            },
        )
    }
}
