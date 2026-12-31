//! What one keeper holds, on its own disk.
//!
//! ```text
//! lock          held by the process that has the directory open
//! keeper        who this is; written last, when the directory is first used
//! wal/<n>       records, in files of 64 MB
//!
//! file          magic(8) keeper(16) number(8) ballot(24) store(16) crc32(4), records
//! record        magic(4) length(4) crc32(4) synced(8) kind(1) body
//! ```
//!
//! A record's magic is how the keeper's name begins, and its checksum is of
//! the name and what follows. A tenant chooses what is in a segment, and does
//! not know the name: nothing he writes looks like a record.
//!
//! What is held is what the records say, read in order. Each kind but a
//! promise says enough about its volume to be the first one read of it, so the
//! oldest files go once nothing in them is needed; a little that is, is
//! written again.
//!
//! A crash may leave the last file's end torn: it is cut there. `synced` is how
//! far that file was on the disk when a record was written. A record damaged
//! below what a later one gives is not what a crash leaves: this keeper has
//! then lost what it said it holds, and does not start.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::wire::{
    damaged, hex, Ballot, Extent, KeeperId, Reader, Reply, Request, Segment, StoreId, Writer,
    NO_STORE,
};

const FILE_MAGIC: &[u8; 8] = b"SVKEEP\x02\n";
const FILE_HEAD: usize = 76;
const RECORD_HEAD: usize = 12;
const NAME: &str = "secantus log keeper 1";

const PROMISE: u8 = 1;
const START: u8 = 2;
const ENTRY: u8 = 3;
const TRIM: u8 = 4;
const FORGET: u8 = 5;

/// A file is closed once it is this long.
const FILE_FULL: u64 = 64 << 20;
/// The oldest file is emptied by writing again what is needed of it, if that
/// is no more than this.
const LITTLE: u64 = 4 << 20;
/// With more files than this it is emptied whatever is needed of it: what one
/// volume needs for long must not keep every file after it.
const MANY: usize = 32;

/// Where a segment lies.
#[derive(Clone, Copy, Debug)]
struct Place {
    file: u64,
    at: u64,
    len: u32,
    crc: u32,
}

#[derive(Debug)]
struct Held {
    ballot: Ballot,
    base: u64,
    segments: VecDeque<Place>,
    /// The file with the last record about the volume.
    noted: u64,
}

impl Held {
    fn end(&self) -> u64 {
        self.base + self.segments.len() as u64
    }
}

/// How much of a file is needed.
#[derive(Default, Debug)]
struct Use {
    count: usize,
    bytes: u64,
}

pub struct Disk {
    dir: PathBuf,
    id: KeeperId,
    promised: Ballot,
    /// The store whose log this is, once a gateway has said so.
    store: StoreId,
    volumes: HashMap<String, Held>,
    files: BTreeMap<u64, Use>,
    /// The file being written, its number, and how long it is.
    file: File,
    number: u64,
    len: u64,
    synced: u64,
    full: u64,
    /// Records not yet written.
    waiting: Vec<u8>,
    /// Some reply says that these are on the disk.
    must_sync: bool,
    _lock: File,
}

fn at(path: &Path, e: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("{}: {e}", path.display()))
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// One record found in a file.
struct Record<'a> {
    synced: u64,
    kind: u8,
    body: &'a [u8],
    /// Where the body and the next record begin.
    body_at: usize,
    next: usize,
}

/// What a record begins with.
fn magic(id: &KeeperId) -> &[u8] {
    &id[..4]
}

fn seal(id: &KeeperId, sealed: &[u8]) -> u32 {
    let mut crc = crc32fast::Hasher::new();
    crc.update(id);
    crc.update(sealed);
    crc.finalize()
}

fn record<'a>(bytes: &'a [u8], id: &KeeperId, from: usize) -> Option<Record<'a>> {
    let mut r = Reader::new(bytes.get(from..)?);
    if r.take(4).ok()? != magic(id) {
        return None;
    }
    let (len, crc) = (r.u32().ok()? as usize, r.u32().ok()?);
    let sealed = r.take(len).ok()?;
    if seal(id, sealed) != crc {
        return None;
    }
    let mut r = Reader::new(sealed);
    let (synced, kind) = (r.u64().ok()?, r.u8().ok()?);
    let body = r.take(r.left()).ok()?;
    Some(Record {
        synced,
        kind,
        body,
        body_at: from + RECORD_HEAD + 9,
        next: from + RECORD_HEAD + len,
    })
}

/// Any whole record after `from`, up to which nothing can be read, that was
/// written once more than `from` was on the disk.
fn vouched_for(bytes: &[u8], id: &KeeperId, from: usize) -> bool {
    let rest = &bytes[from..];
    rest.windows(4).enumerate().any(|(i, w)| {
        w == magic(id) && record(bytes, id, from + i).is_some_and(|r| r.synced > from as u64)
    })
}

fn file_head(id: &KeeperId, number: u64, promised: &Ballot, store: &StoreId) -> Vec<u8> {
    let mut w = Writer(FILE_MAGIC.to_vec());
    w.0.extend_from_slice(id);
    w.u64(number).ballot(promised);
    w.0.extend_from_slice(store);
    let crc = crc32fast::hash(&w.0);
    w.u32(crc);
    w.0
}

/// The promise a file begins with, and to whom, if its head is whole.
fn read_head(bytes: &[u8], id: &KeeperId, number: u64) -> Option<(Ballot, StoreId)> {
    let mut r = Reader::new(bytes.get(32..FILE_HEAD)?);
    let (ballot, store) = (r.ballot().ok()?, r.array().ok()?);
    let head = file_head(id, number, &ballot, &store);
    (bytes[..FILE_HEAD] == head[..]).then_some((ballot, store))
}

impl Disk {
    /// Open the keeper in `dir`, making a new one if the directory is empty or
    /// not there.
    pub fn open(dir: &Path) -> io::Result<Disk> {
        Disk::open_with(dir, FILE_FULL)
    }

    /// With files of another length.
    pub fn open_with(dir: &Path, full: u64) -> io::Result<Disk> {
        let wal = dir.join("wal");
        // A directory that is new is a name in the one above it.
        let new: Vec<&Path> = dir.ancestors().take_while(|d| !d.exists()).collect();
        fs::create_dir_all(&wal).map_err(|e| at(&wal, e))?;
        for above in new.iter().filter_map(|d| d.parent()) {
            let above = match above.as_os_str().is_empty() {
                true => Path::new("."),
                false => above,
            };
            sync_dir(above).map_err(|e| at(above, e))?;
        }
        let lock = File::create(dir.join("lock")).map_err(|e| at(dir, e))?;
        // SAFETY: the descriptor is open for the length of the call.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(at(dir, "another process has it open"));
        }
        let mut numbers = Vec::new();
        for entry in fs::read_dir(&wal)? {
            let name = entry?.file_name();
            let number = name
                .to_str()
                .filter(|n| n.len() == 16)
                .and_then(|n| u64::from_str_radix(n, 16).ok());
            numbers.push(number.ok_or_else(|| at(&wal, format!("{name:?} is not a log file")))?);
        }
        numbers.sort_unstable();
        let id = match read_id(dir)? {
            Some(id) => id,
            None => {
                make(dir, &wal, &numbers)?;
                numbers = vec![1];
                read_id(dir)?.ok_or_else(|| at(dir, "what was written is not there"))?
            }
        };
        Disk::read(dir, &wal, id, numbers, lock, full)
    }

    fn read(
        dir: &Path,
        wal: &Path,
        id: KeeperId,
        mut numbers: Vec<u64>,
        lock: File,
        full: u64,
    ) -> io::Result<Disk> {
        let path = |number: u64| wal.join(format!("{number:016x}"));
        let lost = |number: u64, why: &str| {
            at(
                &path(number),
                format!("{why}: this keeper has lost what it had said it holds. Give the gateway a new one in its place, with an empty directory"),
            )
        };
        let (Some(&first), Some(&last)) = (numbers.first(), numbers.last()) else {
            return Err(at(wal, "its log is gone; give the gateway a new keeper"));
        };
        if last - first + 1 != numbers.len() as u64 {
            return Err(lost(first, "a file after it is missing"));
        }
        // One whose making a crash interrupted holds nothing.
        let bytes = fs::read(path(last))?;
        if last > first && read_head(&bytes, &id, last).is_none() {
            if vouched_for(&bytes, &id, 0) {
                return Err(lost(last, "its beginning is damaged"));
            }
            fs::remove_file(path(last))?;
            sync_dir(wal)?;
            numbers.pop();
        }
        let last = numbers[numbers.len() - 1];
        let file = OpenOptions::new().read(true).write(true).open(path(last))?;
        let mut disk = Disk {
            dir: dir.to_owned(),
            id,
            promised: Ballot::default(),
            store: NO_STORE,
            volumes: HashMap::new(),
            files: BTreeMap::new(),
            file,
            number: last,
            len: 0,
            synced: 0,
            full,
            waiting: Vec::new(),
            must_sync: false,
            _lock: lock,
        };
        for number in numbers {
            let bytes = fs::read(path(number))?;
            let (promised, store) = read_head(&bytes, &id, number)
                .ok_or_else(|| lost(number, "its beginning is damaged"))?;
            disk.promised = disk.promised.max(promised);
            disk.store = store;
            disk.files.insert(number, Use::default());
            let mut from = FILE_HEAD;
            while let Some(found) = record(&bytes, &id, from) {
                disk.replay(number, &found)
                    .map_err(|e| lost(number, &e.to_string()))?;
                from = found.next;
            }
            if from < bytes.len() {
                if number != last || vouched_for(&bytes, &id, from) {
                    return Err(lost(number, &format!("a record at {from} is damaged")));
                }
                log::warn!(
                    "{}: its last {} bytes were not written whole and go",
                    path(number).display(),
                    bytes.len() - from
                );
                disk.file.set_len(from as u64)?;
            }
            disk.len = from as u64;
            // What was read may never have reached the disk, and is about to
            // be said to be there. Syncing is not enough: after a sync that
            // failed the system holds the bytes, does not write them, and
            // says that the next one succeeded. So they are written again.
            // Each file before the last was synced before the next was made.
            if number == last {
                disk.file.write_all_at(&bytes[..from], 0)?;
            }
        }
        disk.file.sync_all()?;
        disk.synced = disk.len;
        Ok(disk)
    }

    pub fn id(&self) -> KeeperId {
        self.id
    }

    pub fn promised(&self) -> Ballot {
        self.promised
    }

    /// The store whose log this is, or [`NO_STORE`].
    pub fn store(&self) -> StoreId {
        self.store
    }

    /// The file being written, and how much of it is on the disk.
    pub fn durable(&self) -> (PathBuf, u64) {
        (self.path(self.number), self.synced)
    }

    /// How many files there are, and how many volumes are held.
    pub fn held(&self) -> (usize, usize) {
        (self.files.len(), self.volumes.len())
    }

    fn path(&self, number: u64) -> PathBuf {
        self.dir.join("wal").join(format!("{number:016x}"))
    }

    fn replay(&mut self, file: u64, found: &Record<'_>) -> io::Result<()> {
        let mut r = Reader::new(found.body);
        let place = |r: &mut Reader<'_>| -> io::Result<Place> {
            let bytes = r.bytes()?;
            let at = found.body_at + found.body.len() - r.left() - bytes.len();
            Ok(Place {
                file,
                at: at as u64,
                len: bytes.len() as u32,
                crc: crc32fast::hash(bytes),
            })
        };
        match found.kind {
            PROMISE => {
                self.promised = self.promised.max(r.ballot()?);
                self.store = r.array()?;
            }
            START => {
                let (volume, ballot, base) = (r.str()?, r.ballot()?, r.u64()?);
                let segments = (0..r.u32()?)
                    .map(|_| place(&mut r))
                    .collect::<io::Result<_>>()?;
                self.started(volume, ballot, base, segments, file);
            }
            ENTRY => {
                let (volume, ballot, seq) = (r.str()?, r.ballot()?, r.u64()?);
                let segment = place(&mut r)?;
                self.appended(volume, ballot, seq, segment);
            }
            TRIM => {
                let (volume, ballot, upto) = (r.str()?, r.ballot()?, r.u64()?);
                self.trimmed(volume, ballot, upto, file);
            }
            FORGET => {
                let volume = r.str()?;
                self.drop_volume(&volume);
            }
            _ => return Err(damaged("a record of an unknown kind")),
        }
        r.end()
    }

    // What each record does, as it is made and as it is read again.

    fn used(&mut self, place: &Place, by: i64) {
        self.noted(place.file, by);
        let used = self.files.entry(place.file).or_default();
        used.bytes = used.bytes.wrapping_add_signed(by * i64::from(place.len));
    }

    fn noted(&mut self, file: u64, by: i64) {
        let used = self.files.entry(file).or_default();
        used.count = used.count.wrapping_add_signed(by as isize);
    }

    fn drop_volume(&mut self, volume: &str) {
        if let Some(held) = self.volumes.remove(volume) {
            self.noted(held.noted, -1);
            for place in &held.segments {
                self.used(place, -1);
            }
        }
    }

    fn started(
        &mut self,
        volume: String,
        ballot: Ballot,
        base: u64,
        segments: VecDeque<Place>,
        noted: u64,
    ) {
        self.drop_volume(&volume);
        self.noted(noted, 1);
        for place in &segments {
            self.used(place, 1);
        }
        self.volumes.insert(
            volume,
            Held {
                ballot,
                base,
                segments,
                noted,
            },
        );
    }

    fn appended(&mut self, volume: String, ballot: Ballot, seq: u64, place: Place) {
        let held = self.volumes.get_mut(&volume);
        match held.filter(|h| h.ballot == ballot && h.end() + 1 == seq) {
            Some(held) => {
                held.segments.push_back(place);
                let before = std::mem::replace(&mut held.noted, place.file);
                self.used(&place, 1);
                self.noted(before, -1);
                self.noted(place.file, 1);
            }
            // All before it is in the store.
            None => self.started(volume, ballot, seq - 1, [place].into(), place.file),
        }
    }

    fn trimmed(&mut self, volume: String, ballot: Ballot, upto: u64, noted: u64) {
        let Some(held) = self.volumes.get_mut(&volume).filter(|h| h.ballot == ballot) else {
            return self.started(volume, ballot, upto, VecDeque::new(), noted);
        };
        let gone = upto
            .saturating_sub(held.base)
            .min(held.segments.len() as u64);
        let gone: Vec<Place> = held.segments.drain(..gone as usize).collect();
        held.base = held.base.max(upto);
        let before = std::mem::replace(&mut held.noted, noted);
        for place in &gone {
            self.used(place, -1);
        }
        self.noted(before, -1);
        self.noted(noted, 1);
    }

    /// Queue a record. Returns where its body will be.
    fn write_record(&mut self, kind: u8, body: impl FnOnce(&mut Writer)) -> u64 {
        let from = self.waiting.len();
        let mut w = Writer(std::mem::take(&mut self.waiting));
        w.0.extend_from_slice(magic(&self.id));
        w.u32(0).u32(0).u64(self.synced).u8(kind);
        body(&mut w);
        let sealed = from + RECORD_HEAD;
        let len = (w.0.len() - sealed) as u32;
        let crc = seal(&self.id, &w.0[sealed..]);
        w.0[from + 4..from + 8].copy_from_slice(&len.to_le_bytes());
        w.0[from + 8..from + 12].copy_from_slice(&crc.to_le_bytes());
        self.waiting = w.0;
        self.len + (sealed + 9) as u64
    }

    fn write_start(&mut self, volume: &str, ballot: Ballot, base: u64, segments: &[Segment]) {
        let body = self.write_record(START, |w| {
            w.str(volume).ballot(&ballot).u64(base).segments(segments);
        });
        // name, ballot, base, count; then each behind its length.
        let mut at = body + (4 + volume.len() + 24 + 8 + 4) as u64;
        let places = segments
            .iter()
            .map(|s| {
                let place = Place {
                    file: self.number,
                    at: at + 4,
                    len: s.len() as u32,
                    crc: crc32fast::hash(s),
                };
                at += 4 + s.len() as u64;
                place
            })
            .collect();
        self.started(volume.to_owned(), ballot, base, places, self.number);
    }

    /// Do what is asked. The reply may be given once [`Disk::commit`] has
    /// returned, and not before.
    pub fn handle(&mut self, request: &Request) -> io::Result<Reply> {
        let ballot = match request {
            Request::Look => {
                return Ok(Reply::Seen {
                    ballot: self.promised,
                    store: self.store,
                })
            }
            Request::Promise { store, .. } if self.store != NO_STORE && self.store != *store => {
                return Ok(Reply::Other { store: self.store })
            }
            Request::Promise { ballot, .. }
            | Request::Fetch { ballot, .. }
            | Request::Start { ballot, .. }
            | Request::Append { ballot, .. }
            | Request::Trim { ballot, .. }
            | Request::Forget { ballot, .. } => *ballot,
        };
        if ballot < self.promised {
            return Ok(Reply::Refused {
                ballot: self.promised,
            });
        }
        let store = match request {
            Request::Promise { store, .. } => *store,
            _ => self.store,
        };
        if ballot > self.promised || store != self.store {
            self.write_record(PROMISE, |w| {
                w.ballot(&ballot).0.extend_from_slice(&store);
            });
            self.promised = ballot;
            self.store = store;
            self.must_sync = true;
        }
        let holds = |disk: &Disk, volume: &str| match disk.volumes.get(volume) {
            Some(held) if held.ballot == ballot => Reply::Holds {
                volume: volume.to_owned(),
                base: held.base,
                end: held.end(),
            },
            _ => Reply::Behind {
                volume: volume.to_owned(),
            },
        };
        let own = |disk: &Disk, volume: &str| {
            let held = disk.volumes.get(volume).filter(|h| h.ballot == ballot);
            held.map(|h| (h.base, h.end()))
        };
        Ok(match request {
            Request::Look => unreachable!("answered above"),
            Request::Promise { .. } => Reply::Promised {
                volumes: self
                    .volumes
                    .iter()
                    .map(|(name, held)| {
                        let extent = Extent {
                            ballot: held.ballot,
                            base: held.base,
                            end: held.end(),
                        };
                        (name.clone(), extent)
                    })
                    .collect(),
            },
            Request::Fetch { volume, .. } => {
                self.commit()?;
                Reply::Fetched {
                    volume: volume.clone(),
                    held: match self.volumes.get(volume) {
                        None => None,
                        Some(held) => Some((held.ballot, held.base, self.segments(held)?)),
                    },
                }
            }
            Request::Start {
                volume,
                base,
                segments,
                ..
            } => {
                let end = base + segments.len() as u64;
                // One sent before what is held was, and overtaken by it.
                if !own(self, volume).is_some_and(|(_, held)| end <= held) {
                    self.write_start(volume, ballot, *base, segments);
                    self.must_sync = true;
                }
                holds(self, volume)
            }
            Request::Append {
                volume,
                base,
                seq,
                segment,
                ..
            } => {
                let follows = match self.volumes.get(volume) {
                    None => *seq == base + 1,
                    Some(held) if held.ballot != ballot => false,
                    Some(held) => {
                        *seq == held.end() + 1 || (*base >= held.end() && *seq == base + 1)
                    }
                };
                if follows {
                    let body = self.write_record(ENTRY, |w| {
                        w.str(volume).ballot(&ballot).u64(*seq).bytes(segment);
                    });
                    let place = Place {
                        file: self.number,
                        at: body + (4 + volume.len() + 24 + 8 + 4) as u64,
                        len: segment.len() as u32,
                        crc: crc32fast::hash(segment),
                    };
                    self.appended(volume.clone(), ballot, *seq, place);
                    self.must_sync = true;
                } else if own(self, volume).is_none_or(|(_, end)| end < *seq) {
                    return Ok(Reply::Behind {
                        volume: volume.clone(),
                    });
                }
                holds(self, volume)
            }
            Request::Trim { volume, upto, .. } => {
                if own(self, volume).is_some_and(|(base, _)| base < *upto) {
                    self.write_record(TRIM, |w| {
                        w.str(volume).ballot(&ballot).u64(*upto);
                    });
                    self.trimmed(volume.clone(), ballot, *upto, self.number);
                }
                holds(self, volume)
            }
            Request::Forget { volume, .. } => match self.volumes.get(volume) {
                Some(held) if held.ballot != ballot || !held.segments.is_empty() => {
                    holds(self, volume)
                }
                held => {
                    if held.is_some() {
                        self.write_record(FORGET, |w| {
                            w.str(volume);
                        });
                        self.drop_volume(volume);
                    }
                    Reply::Forgotten {
                        volume: volume.clone(),
                    }
                }
            },
        })
    }

    fn segments(&self, held: &Held) -> io::Result<Vec<Segment>> {
        let mut open: Option<(u64, File)> = None;
        held.segments
            .iter()
            .map(|place| {
                if open.as_ref().is_none_or(|(n, _)| *n != place.file) {
                    open = Some((place.file, File::open(self.path(place.file))?));
                }
                let mut bytes = vec![0; place.len as usize];
                if let Some((_, file)) = &open {
                    file.read_exact_at(&mut bytes, place.at)?;
                }
                if crc32fast::hash(&bytes) != place.crc {
                    let why = format!("the segment at {} is not what was written", place.at);
                    return Err(at(&self.path(place.file), why));
                }
                Ok(Arc::new(bytes))
            })
            .collect()
    }

    /// Hand what is queued to the file system.
    pub fn write(&mut self) -> io::Result<()> {
        self.file.write_all_at(&self.waiting, self.len)?;
        self.len += self.waiting.len() as u64;
        self.waiting.clear();
        // One long batch is no reason to keep the room for it.
        self.waiting.shrink_to(1 << 20);
        Ok(())
    }

    /// Make every reply given so far true. After an error nothing is known
    /// any more: the keeper must end, and read its disk again.
    pub fn commit(&mut self) -> io::Result<()> {
        if !self.waiting.is_empty() {
            self.write()?;
        }
        if self.must_sync {
            self.sync()?;
        }
        if self.len >= self.full {
            self.next_file()?;
            self.empty_the_oldest()?;
        }
        self.remove_unused()
    }

    fn sync(&mut self) -> io::Result<()> {
        self.file.sync_data()?;
        self.synced = self.len;
        self.must_sync = false;
        Ok(())
    }

    fn next_file(&mut self) -> io::Result<()> {
        self.sync()?;
        let number = self.number + 1;
        self.file = new_file(
            &self.dir.join("wal"),
            &self.id,
            number,
            &self.promised,
            &self.store,
        )?;
        self.number = number;
        self.files.insert(number, Use::default());
        self.len = FILE_HEAD as u64;
        self.synced = self.len;
        Ok(())
    }

    /// Write again what little is needed of the oldest files, so that they
    /// can go.
    fn empty_the_oldest(&mut self) -> io::Result<()> {
        while let Some((&oldest, used)) = self.files.first_key_value() {
            let little = used.bytes <= LITTLE.min(self.full / 4);
            if oldest + 1 >= self.number || !(little || self.files.len() > MANY) {
                break;
            }
            let needed: Vec<String> = self
                .volumes
                .iter()
                .filter(|(_, h)| h.noted == oldest || h.segments.iter().any(|p| p.file == oldest))
                .map(|(name, _)| name.clone())
                .collect();
            for volume in needed {
                if let Some(held) = self.volumes.get(&volume) {
                    let (ballot, base, segments) = (held.ballot, held.base, self.segments(held)?);
                    self.write_start(&volume, ballot, base, &segments);
                }
            }
            if !self.waiting.is_empty() {
                self.write()?;
                self.sync()?;
            }
            self.remove_unused()?;
        }
        Ok(())
    }

    /// Oldest first: a record that undoes another must not go before it.
    fn remove_unused(&mut self) -> io::Result<()> {
        while let Some((&oldest, used)) = self.files.first_key_value() {
            if used.count > 0 || oldest == self.number {
                break;
            }
            // What made it needless is on the disk before it goes.
            if self.synced < self.len {
                self.sync()?;
            }
            fs::remove_file(self.path(oldest))?;
            self.files.remove(&oldest);
        }
        Ok(())
    }
}

fn new_file(
    wal: &Path,
    id: &KeeperId,
    number: u64,
    promised: &Ballot,
    store: &StoreId,
) -> io::Result<File> {
    let path = wal.join(format!("{number:016x}"));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .map_err(|e| at(&path, e))?;
    file.write_all_at(&file_head(id, number, promised, store), 0)?;
    file.sync_all()?;
    sync_dir(wal)?;
    Ok(file)
}

fn read_id(dir: &Path) -> io::Result<Option<KeeperId>> {
    let path = dir.join("keeper");
    let text = match fs::read_to_string(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        text => text?,
    };
    let mut lines = text.lines();
    let id = (lines.next() == Some(NAME))
        .then(|| u128::from_str_radix(lines.next()?, 16).ok())
        .flatten();
    id.map(|id| Some(id.to_be_bytes()))
        .ok_or_else(|| at(&path, "not what this version writes"))
}

/// Begin a keeper in a directory without one.
fn make(dir: &Path, wal: &Path, there: &[u64]) -> io::Result<()> {
    // The name is written last: a first file without records is what an
    // interrupted beginning leaves. Anything else is somebody's log.
    let first = wal.join(format!("{:016x}", 1));
    match there {
        [] => {}
        [1] if fs::metadata(&first)?.len() <= FILE_HEAD as u64 => {}
        _ => return Err(at(dir, "there is a log and nothing that says whose")),
    }
    let id: KeeperId = rand::random();
    new_file(wal, &id, 1, &Ballot::default(), &NO_STORE)?;
    sync_dir(dir)?;
    let tmp = dir.join("keeper.new");
    let mut file = File::create(&tmp)?;
    writeln!(file, "{NAME}\n{}", hex(&id))?;
    file.sync_all()?;
    fs::rename(&tmp, dir.join("keeper"))?;
    sync_dir(dir)
}
