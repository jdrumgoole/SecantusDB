//! Several segments in one object.
//!
//! What log keepers make durable reaches the store later, and then several
//! small segments go in one object: `<volume>/seg/<last>-<first>`, holding the
//! segments `first..=last` whole behind a table of their lengths. To whoever
//! reads the volume through a [`JoinedStore`] each is still the object
//! `<volume>/seg/<n>`. A volume without such objects costs it no request more.
//!
//! ```text
//! magic(8) count(4) length(4) of each, crc32(4), the segments
//! ```
//!
//! Every object is made when all segments before its first are in the store
//! already, so the first name at or after `n` holds segment `n`, even where
//! two hosts joined the same segments differently.
//!
//! Beside the segments may lie marks, `seg/z<place>-<n>-<writer>` and
//! `seg/z<place>d`: a host whose log keepers hold later segments than the store
//! does made them, and one without keepers must not write the volume
//! (`tasks/plan-agent-cloud.md`, "Log keepers").

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::codec::{put_u32, seal, unseal, Reader};
use crate::error::{Error, Result};
use crate::segment::{writer, Writer, HEADER};
use crate::store::{Created, ObjectStore};
use crate::volume::segment_key;

const MAGIC: &[u8; 8] = b"SVJOIN\x01\n";
/// Names asked for at once, looking for the object that holds a segment.
const LOOK: usize = 256;
/// Whole objects kept while their segments are read one after another.
const KEPT: usize = 4;
/// Joined objects remembered, and tables of them.
const REMEMBERED: usize = 200_000;
const TABLES: usize = 5_000;

/// The object that holds the segments `first..=last` of `volume`.
fn joined_key(volume: &str, first: u64, last: u64) -> String {
    format!("{}-{first:016x}", segment_key(volume, last))
}

/// The key and bytes of the object to put segments in, the first of which is
/// number `first`. One alone is itself.
pub fn join(volume: &str, first: u64, segments: &[Arc<Vec<u8>>]) -> (String, Vec<u8>) {
    if let [one] = segments {
        return (segment_key(volume, first), one.to_vec());
    }
    let held: usize = segments.iter().map(|s| s.len()).sum();
    let mut out = Vec::with_capacity(table_len(segments.len()) + held);
    out.extend_from_slice(MAGIC);
    put_u32(&mut out, segments.len() as u32);
    for segment in segments {
        put_u32(&mut out, segment.len() as u32);
    }
    seal(&mut out);
    for segment in segments {
        out.extend_from_slice(segment);
    }
    let last = first + segments.len() as u64 - 1;
    (joined_key(volume, first, last), out)
}

fn table_len(count: usize) -> usize {
    16 + 4 * count
}

/// Where each segment of an object lies in it, and where the last ends.
fn table(bytes: &[u8], key: &str, count: usize) -> Result<Vec<u64>> {
    let len = table_len(count);
    let bytes = bytes
        .get(..len)
        .ok_or_else(|| Error::Corrupt(format!("{key} ends early")))?;
    let mut r = Reader::new(unseal(bytes, key)?, key);
    if r.bytes(8)? != MAGIC || r.u32()? as usize != count {
        return Err(Error::Corrupt(format!("{key} is not what it is named")));
    }
    let mut at = len as u64;
    let mut out = vec![at];
    for _ in 0..count {
        at += r.u32()? as u64;
        out.push(at);
    }
    Ok(out)
}

/// What lies under `<volume>/seg/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Name {
    One(u64),
    Joined {
        first: u64,
        last: u64,
    },
    /// With the segment it is about and its writer, or `None`: it is done.
    Mark {
        place: u64,
        by: Option<(u64, Writer)>,
    },
}

fn number(hex: &str) -> Option<u64> {
    let digits = hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit());
    digits.then(|| u64::from_str_radix(hex, 16).ok()).flatten()
}

fn name(key: &str) -> Result<Name> {
    let last = key.rsplit('/').next().unwrap_or_default();
    let read = || {
        if let Some(mark) = last.strip_prefix('z') {
            let place = number(mark.get(..16)?)?;
            let by = match &mark[16..] {
                "d" => None,
                by => {
                    let (n, by) = by.strip_prefix('-')?.split_once('-')?;
                    let digits = by.len() == 32 && by.bytes().all(|b| b.is_ascii_hexdigit());
                    let by = digits
                        .then(|| u128::from_str_radix(by, 16).ok())
                        .flatten()?;
                    Some((number(n)?, by.to_be_bytes()))
                }
            };
            return Some(Name::Mark { place, by });
        }
        match last.split_once('-') {
            None => Some(Name::One(number(last)?)),
            Some((last, first)) => {
                let (first, last) = (number(first)?, number(last)?);
                (first < last).then_some(Name::Joined { first, last })
            }
        }
    };
    read().ok_or_else(|| Error::Corrupt(format!("{key} is not a numbered object")))
}

/// `(volume, number)` of a segment's key.
fn segment_of(key: &str) -> Option<(&str, u64)> {
    let (volume, n) = key.rsplit_once("/seg/")?;
    Some((volume, number(n)?))
}

/// The volume whose segments are under `prefix`, if that is what it names.
fn segments_of(prefix: &str) -> Option<&str> {
    prefix.strip_suffix("/seg/")
}

type Whole = Arc<Mutex<Option<Arc<Vec<u8>>>>>;

#[derive(Default)]
struct Known {
    /// `(last, first)` of the joined objects of each volume.
    joined: HashMap<String, BTreeSet<(u64, u64)>>,
    count: usize,
    /// Segments that also have an object of their own, by its key.
    twice: HashSet<String>,
    tables: HashMap<String, Arc<Vec<u64>>>,
    whole: VecDeque<(String, Whole)>,
}

/// A store in which every segment is an object of its own.
pub struct JoinedStore {
    inner: Arc<dyn ObjectStore>,
    /// Marks of a later place than this belong to a host this one must not
    /// write beside.
    upto: u64,
    known: Mutex<Known>,
}

impl JoinedStore {
    /// `upto`: up to which place marks mean nothing.
    pub fn new(inner: Arc<dyn ObjectStore>, upto: u64) -> JoinedStore {
        JoinedStore {
            inner,
            upto,
            known: Mutex::default(),
        }
    }

    /// The store itself.
    pub fn inner(&self) -> &Arc<dyn ObjectStore> {
        &self.inner
    }

    /// Say that nobody without log keepers can write `volume` any more, as of
    /// the host with them that has this `place` among all there have been.
    pub fn mark_done(&self, volume: &str, place: u64) -> Result<()> {
        self.inner.put(&format!("{volume}/seg/z{place:016x}d"), b"")
    }

    /// Say, before it is stored, that segment `n` as in `bytes` is written by a
    /// host with log keepers.
    pub fn mark_segment(&self, volume: &str, place: u64, n: u64, bytes: &[u8]) -> Result<()> {
        let writer: String = writer(bytes)?.iter().map(|b| format!("{b:02x}")).collect();
        self.inner.put(
            &format!("{volume}/seg/z{place:016x}-{n:016x}-{writer}"),
            b"",
        )
    }

    /// Whether `volume`, whose segments up to `head` are in the store, is out
    /// of reach of every host without log keepers; `None` if it is and `head`
    /// was looked up too early to go by. Marks from before `since` prove
    /// nothing.
    ///
    /// The segment that stopped them is known by its writer. Everybody who
    /// can see it can see the mark that was made before it, so all who ask
    /// about one state of the volume are told the same.
    pub fn is_marked(&self, volume: &str, since: u64, head: Option<u64>) -> Result<Option<bool>> {
        let prefix = format!("{volume}/seg/");
        let mut after = format!("{prefix}z");
        let mut segments = Vec::new();
        loop {
            let page = self.inner.list(&prefix, Some(&after), LOOK)?;
            for key in &page {
                match name(key)? {
                    Name::Mark { place, .. } if place < since => {}
                    Name::Mark { by: None, .. } => return Ok(head.is_none().then_some(true)),
                    Name::Mark { by: Some(by), .. } => segments.push(by),
                    _ => return Err(Error::Corrupt(format!("{key} is out of order"))),
                }
            }
            match page.last() {
                Some(last) if page.len() == LOOK => after = last.clone(),
                _ => break,
            }
        }
        for (n, by) in segments {
            if head.is_some_and(|head| n <= head) {
                match self.get_range(&segment_key(volume, n), 0, HEADER) {
                    Ok(bytes) if writer(&bytes)? == by => return Ok(Some(true)),
                    // Given up since by whoever did write it.
                    Ok(_) | Err(Error::NotFound(_)) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(Some(false))
    }

    fn known(&self) -> MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn remember(&self, volume: &str, first: u64, last: u64) {
        let mut known = self.known();
        if known.count >= REMEMBERED {
            // They are in the store's names, to be read again.
            known.joined.clear();
            known.twice.clear();
            known.count = 0;
        }
        let new = known
            .joined
            .entry(volume.to_string())
            .or_default()
            .insert((last, first));
        known.count += usize::from(new);
    }

    /// `(first, last)` of a joined object known to hold segment `n`.
    fn remembered(&self, volume: &str, n: u64) -> Option<(u64, u64)> {
        let known = self.known();
        let mut after = known.joined.get(volume)?.range((n, 0)..);
        after
            .next()
            .filter(|(_, first)| *first <= n)
            .map(|(last, first)| (*first, *last))
    }

    /// The same, asking the store.
    fn look(&self, volume: &str, n: u64) -> Result<Option<(u64, u64)>> {
        let after = segment_key(volume, n);
        let mut found = None;
        for key in self
            .inner
            .list(&format!("{volume}/seg/"), Some(&after), LOOK)?
        {
            if let Name::Joined { first, last } = name(&key)? {
                self.remember(volume, first, last);
                if found.is_none() && (first..=last).contains(&n) {
                    found = Some((first, last));
                }
            }
        }
        Ok(found)
    }

    fn forget(&self, volume: &str, first: u64, last: u64) {
        let key = joined_key(volume, first, last);
        let mut known = self.known();
        let gone = known
            .joined
            .get_mut(volume)
            .is_some_and(|all| all.remove(&(last, first)));
        known.count -= usize::from(gone);
        known.tables.remove(&key);
        known.whole.retain(|(k, _)| *k != key);
    }

    /// Ask the joined object that holds segment `n`, wherever it is by now:
    /// `ask` answers `None` if the object is gone.
    fn ask_joined<T>(
        &self,
        volume: &str,
        n: u64,
        ask: impl Fn(&str, u64, u64) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        if let Some((first, last)) = self.remembered(volume, n) {
            if let Some(out) = ask(&joined_key(volume, first, last), first, last)? {
                return Ok(Some(out));
            }
            self.forget(volume, first, last);
        }
        match self.look(volume, n)? {
            Some((first, last)) => ask(&joined_key(volume, first, last), first, last),
            None => Ok(None),
        }
    }

    /// A whole joined object, read once for all who want its segments.
    fn whole(&self, key: &str) -> Result<Option<Arc<Vec<u8>>>> {
        let place = {
            let mut known = self.known();
            let held = known.whole.iter().find(|(k, _)| k == key);
            match held.map(|(_, place)| place.clone()) {
                Some(place) => place,
                None => {
                    let place = Whole::default();
                    if known.whole.len() == KEPT {
                        known.whole.pop_front();
                    }
                    known.whole.push_back((key.to_string(), place.clone()));
                    place
                }
            }
        };
        let mut held = place.lock().unwrap_or_else(PoisonError::into_inner);
        if held.is_none() {
            *held = self.inner.get(key)?.map(Arc::new);
        }
        Ok(held.clone())
    }

    fn segment(&self, key: &str, first: u64, last: u64, n: u64) -> Result<Option<Vec<u8>>> {
        let Some(bytes) = self.whole(key)? else {
            return Ok(None);
        };
        let table = table(&bytes, key, (last - first + 1) as usize)?;
        let i = (n - first) as usize;
        let out = bytes
            .get(table[i] as usize..table[i + 1] as usize)
            .ok_or_else(|| Error::Corrupt(format!("{key} ends early")))?
            .to_vec();
        if n == last {
            // They are read in order: this was the last use of it.
            self.known().whole.retain(|(k, _)| k != key);
        }
        Ok(Some(out))
    }

    fn part(&self, key: &str, count: usize, i: usize, offset: u64, len: usize) -> Result<Vec<u8>> {
        let held = self.known().tables.get(key).cloned();
        let table = match held {
            Some(table) => table,
            None => {
                let bytes = self.inner.get_range(key, 0, table_len(count))?;
                let table = Arc::new(table(&bytes, key, count)?);
                let mut known = self.known();
                if known.tables.len() >= TABLES {
                    known.tables.clear();
                }
                known.tables.insert(key.to_string(), table.clone());
                table
            }
        };
        let (from, to) = (table[i] + offset, table[i + 1]);
        let len = (len as u64).min(to.saturating_sub(from)) as usize;
        if len == 0 {
            return Ok(Vec::new());
        }
        self.inner.get_range(key, from, len)
    }
}

impl ObjectStore for JoinedStore {
    fn create(&self, key: &str, data: &[u8]) -> Result<Created> {
        self.inner.create(key, data)
    }

    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        self.inner.put(key, data)
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let Some((volume, n)) = segment_of(key) else {
            return self.inner.get(key);
        };
        if self.remembered(volume, n).is_none() {
            if let Some(bytes) = self.inner.get(key)? {
                return Ok(Some(bytes));
            }
        }
        self.ask_joined(volume, n, |key, first, last| {
            self.segment(key, first, last, n)
        })
    }

    fn get_range(&self, key: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        let Some((volume, n)) = segment_of(key) else {
            return self.inner.get_range(key, offset, len);
        };
        if self.remembered(volume, n).is_none() {
            match self.inner.get_range(key, offset, len) {
                Err(Error::NotFound(_)) => {}
                other => return other,
            }
        }
        self.ask_joined(volume, n, |key, first, last| {
            let (count, i) = ((last - first + 1) as usize, (n - first) as usize);
            match self.part(key, count, i, offset, len) {
                Err(Error::NotFound(_)) => Ok(None),
                other => other.map(Some),
            }
        })?
        .ok_or_else(|| Error::NotFound(format!("object {key}")))
    }

    fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        let Some(volume) = segments_of(prefix) else {
            return self.inner.list(prefix, after, limit);
        };
        let mut out = Vec::new();
        let mut done = after.and_then(segment_of).map(|(_, n)| n);
        let mut after = after.map(str::to_string);
        while out.len() < limit {
            let asked = limit - out.len();
            let page = self.inner.list(prefix, after.as_deref(), asked)?;
            for key in &page {
                let (first, last) = match name(key)? {
                    Name::One(n) => (n, n),
                    Name::Joined { first, last } => {
                        self.remember(volume, first, last);
                        // What was named already has an object besides.
                        let mut known = self.known();
                        for n in first..=done.unwrap_or(0).min(last) {
                            let own = segment_key(volume, n);
                            if out.contains(&own) && !known.twice.contains(&own) {
                                known.twice.insert(own);
                            }
                        }
                        (first, last)
                    }
                    Name::Mark { place, .. } if place <= self.upto => continue,
                    Name::Mark { .. } => {
                        return Err(Error::Store(format!(
                            "volume {volume} is written by a host with log keepers"
                        )))
                    }
                };
                let from = done.map_or(first, |d| first.max(d + 1));
                for n in (from..=last).take(limit - out.len()) {
                    out.push(segment_key(volume, n));
                    done = Some(n);
                }
            }
            if page.len() < asked {
                break;
            }
            after = page.last().cloned();
        }
        Ok(out)
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.inner.delete(key)
    }

    /// A joined object goes with the last of its segments: those named here
    /// must be all of them.
    fn remove(&self, keys: &[String]) -> Result<u64> {
        let asked: HashSet<&str> = keys.iter().map(String::as_str).collect();
        let mut own = Vec::new();
        let mut joined: BTreeSet<(&str, u64, u64)> = BTreeSet::new();
        for key in keys {
            let holder = segment_of(key).and_then(|(volume, n)| {
                let known = self.known();
                let all = known.joined.get(volume)?;
                // Joined twice, differently, it may be in more than one.
                let holders = all.range((n, 0)..).take_while(|(_, first)| *first <= n);
                let holders: Vec<_> = holders.map(|(l, f)| (volume, *f, *l)).collect();
                (!holders.is_empty()).then_some((holders, known.twice.contains(key)))
            });
            match holder {
                None => own.push(key.clone()),
                Some((holders, twice)) => {
                    joined.extend(holders);
                    if twice {
                        own.push(key.clone());
                    }
                }
            }
        }
        joined.retain(|(volume, first, last)| {
            (*first..=*last).all(|n| asked.contains(segment_key(volume, n).as_str()))
        });
        own.extend(
            joined
                .iter()
                .map(|(volume, first, last)| joined_key(volume, *first, *last)),
        );
        let removed = self.inner.remove(&own)?;
        for (volume, first, last) in joined {
            self.forget(volume, first, last);
        }
        Ok(removed)
    }

    fn clear(&self, prefix: &str) -> Result<()> {
        if let Some(volume) = segments_of(prefix) {
            let mut known = self.known();
            let gone = known.joined.remove(volume).map_or(0, |all| all.len());
            known.count -= gone;
        }
        self.inner.clear(prefix)
    }
}
