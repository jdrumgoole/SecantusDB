use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::cache::{Cache, Key, Kind, Left, PIECE};
use crate::error::{Error, Result};
use crate::index::{decode_leaf, Loc, Missing, State, LEAF};
use crate::segment::{self, Builder, Op, Place, Writer, FRAME, FRAME_HEAD, HEADER};
use crate::store::{Created, ObjectStore};

/// A file of a volume. It stays the same through a rename.
pub type FileId = u32;

/// A segment is sent once this much was written to it, sync or no sync.
pub(crate) const SEGMENT_FULL: usize = 8 << 20;
/// Full segments waiting to be sent before a writer waits.
const WAITING: usize = 4;
/// How long a put is retried before the volume gives up on its store.
const RETRY_FOR: Duration = Duration::from_secs(30);
/// Segments read at once when a volume opens without a recent index.
const READERS: usize = 16;
/// An index is saved once this many segments, or this many bytes in them,
/// follow the last one, so an open after a crash never reads more than about
/// that.
const INDEX_EVERY: u64 = 512;
const INDEX_EVERY_BYTES: u64 = 64 << 20;

pub(crate) fn meta_key(volume: &str) -> String {
    format!("{volume}/meta")
}
pub(crate) fn segment_key(volume: &str, seq: u64) -> String {
    format!("{volume}/seg/{seq:016x}")
}
/// Newest first: listings go up, so the number is counted down.
pub(crate) fn index_key(volume: &str, seq: u64) -> String {
    format!("{volume}/idx/{:016x}", u64::MAX - seq)
}
/// Where the first segment is noted from which every moment is still kept.
pub(crate) fn floor_key(volume: &str, n: u64) -> String {
    format!("{volume}/kept/{n:016x}")
}
pub(crate) fn key_number(key: &str) -> Result<u64> {
    key.rsplit('/')
        .next()
        .and_then(|n| u64::from_str_radix(n, 16).ok())
        .ok_or_else(|| Error::Corrupt(format!("{key} is not a numbered object")))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Where a volume came from.
pub(crate) struct Meta {
    pub parent: Option<(String, u64)>,
}

fn check_name(volume: &str) -> Result<()> {
    let fine = !volume.is_empty()
        && volume.len() <= 200
        && volume
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    if fine {
        Ok(())
    } else {
        Err(Error::NotFound(format!(
            "{volume:?} is not a volume name (letters, digits, - and _)"
        )))
    }
}

/// Make an empty volume.
pub fn create(store: &dyn ObjectStore, volume: &str) -> Result<()> {
    make(store, volume, "volume 1\n")
}

fn make(store: &dyn ObjectStore, volume: &str, meta: &str) -> Result<()> {
    check_name(volume)?;
    match store.create(&meta_key(volume), meta.as_bytes())? {
        Created::Yes => Ok(()),
        Created::Exists => Err(Error::Store(format!("volume {volume} already exists"))),
    }
}

/// Make `child` a branch of `parent` as it was after segment `at`, or as it is
/// now. Returns the segment. The parent may be open, here or elsewhere; the
/// branch holds what was durable in it.
pub fn branch(store: &dyn ObjectStore, parent: &str, at: Option<u64>, child: &str) -> Result<u64> {
    check_name(child)?;
    let newest = head(store, parent)?;
    let at = match at {
        None => newest,
        Some(n) if n <= newest => n,
        Some(n) => {
            return Err(Error::NotFound(format!(
                "segment {n} of volume {parent}, whose last is {newest}"
            )))
        }
    };
    // First the parent's note that something depends on this segment, so
    // that whatever cleans the parent up can never miss a branch that exists;
    // then whether the segment is still there to depend on.
    let note = format!("{parent}/branch/{at:016x}-{child}");
    store.put(&note, b"")?;
    let kept = floor(store, parent)?;
    // Nor is it if the parent has been deleted since: what says that it keeps
    // nothing goes after the parent itself.
    if let Err(gone) = meta(store, parent) {
        store.delete(&note)?;
        return Err(gone);
    }
    if at < kept {
        store.delete(&note)?;
        return Err(Error::NotFound(format!(
            "segment {at} of volume {parent}, which keeps none before {kept}"
        )));
    }
    make(
        store,
        child,
        &format!("volume 1\nparent {parent}\nat {at}\n"),
    )?;
    Ok(at)
}

pub(crate) fn meta(store: &dyn ObjectStore, volume: &str) -> Result<Meta> {
    let bytes = store
        .get(&meta_key(volume))?
        .ok_or_else(|| Error::NotFound(format!("volume {volume}")))?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines();
    if lines.next() != Some("volume 1") {
        return Err(Error::Corrupt(format!(
            "volume {volume} is of a kind this build does not read"
        )));
    }
    let (mut parent, mut at) = (None, None);
    for line in lines {
        match line.split_once(' ') {
            Some(("parent", p)) => parent = Some(p.to_string()),
            Some(("at", n)) => at = n.parse().ok(),
            _ => {}
        }
    }
    Ok(Meta {
        parent: parent.zip(at),
    })
}

/// The first segment from which `volume` keeps every moment.
pub(crate) fn floor(store: &dyn ObjectStore, volume: &str) -> Result<u64> {
    let floors = floors(store, volume)?;
    Ok(floors.iter().map(|(n, _)| *n).max().unwrap_or(0))
}

/// Everybody who ever cleaned the volume says for himself what he keeps, and
/// the last of it counts: one who is slower than another cannot take back what
/// that one said.
pub(crate) fn floors(store: &dyn ObjectStore, volume: &str) -> Result<Vec<(u64, String)>> {
    let not = |key: &str| Error::Corrupt(format!("{key} is not a number"));
    let mut out = Vec::new();
    for key in store.list(&format!("{volume}/kept/"), None, 1000)? {
        let n = key.rsplit('/').next().unwrap_or_default();
        out.push((u64::from_str_radix(n, 16).map_err(|_| not(&key))?, key));
    }
    // As it was said when there was one for all.
    let key = format!("{volume}/floor");
    if let Some(n) = store.get(&key)? {
        let n = String::from_utf8_lossy(&n).parse();
        out.push((n.map_err(|_| not(&key))?, key));
    }
    Ok(out)
}

/// The branches made of `volume`: the segment each was made at, and its name.
pub(crate) fn branches(store: &dyn ObjectStore, volume: &str) -> Result<Vec<(u64, String)>> {
    let prefix = format!("{volume}/branch/");
    let mut out = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = store.list(&prefix, after.as_deref(), 1000)?;
        for key in &page {
            let (at, child) = key
                .strip_prefix(&prefix)
                .and_then(|k| k.split_once('-'))
                .and_then(|(at, c)| Some((u64::from_str_radix(at, 16).ok()?, c.to_string())))
                .ok_or_else(|| Error::Corrupt(format!("{key} does not name a branch")))?;
            out.push((at, child));
        }
        if page.len() < 1000 {
            return Ok(out);
        }
        after = page.last().cloned();
    }
}

/// The last durable segment of `volume`: 0 if it has never been written.
pub fn head(store: &dyn ObjectStore, volume: &str) -> Result<u64> {
    let meta = meta(store, volume)?;
    let from = match newest_index(store, volume, u64::MAX)? {
        Some(n) => n,
        None => meta.parent.map_or(0, |(_, at)| at),
    };
    Ok(tail(store, volume, from, u64::MAX)?
        .last()
        .copied()
        .unwrap_or(from))
}

/// The last segment of `volume` written no later than `time_ms` (milliseconds
/// since 1970), its ancestors' included.
pub fn segment_at_time(store: &dyn ObjectStore, volume: &str, time_ms: u64) -> Result<u64> {
    let time_of = |seq: u64| -> Result<u64> {
        let bytes = store.get_range(&segment_key(volume, seq), 0, HEADER)?;
        Ok(segment::header(&bytes)?.time_ms)
    };
    let parent = meta(store, volume)?.parent;
    let base = parent.as_ref().map_or(0, |(_, at)| *at);
    let newest = head(store, volume)?;
    let first = floor(store, volume)?.max(base + 1);
    if first > base + 1 && time_of(first)? > time_ms {
        return Err(Error::NotFound(format!(
            "volume {volume} no longer keeps that moment"
        )));
    }
    if newest == base || time_of(first)? > time_ms {
        return match parent {
            Some((parent, at)) => Ok(segment_at_time(store, &parent, time_ms)?.min(at)),
            None => Err(Error::NotFound(format!(
                "volume {volume} did not exist yet at that time"
            ))),
        };
    }
    // The first segment is early enough: find the last that is.
    let (mut good, mut bad) = (first, newest + 1);
    while bad - good > 1 {
        let mid = good + (bad - good) / 2;
        if time_of(mid)? <= time_ms {
            good = mid;
        } else {
            bad = mid;
        }
    }
    Ok(good)
}

/// The number of the newest index no later than `upto`.
fn newest_index(store: &dyn ObjectStore, volume: &str, upto: u64) -> Result<Option<u64>> {
    let after = (upto < u64::MAX).then(|| index_key(volume, upto + 1));
    let found = store.list(&format!("{volume}/idx/"), after.as_deref(), 1)?;
    found
        .first()
        .map(|k| Ok(u64::MAX - key_number(k)?))
        .transpose()
}

/// The segments after `from`, up to `upto`: consecutive numbers.
///
/// A listing is not taken at one moment. Made while a writer creates N and
/// then N+1, it may have passed N's place before N was there and still name
/// N+1. A number it leaves out is asked for by name: a segment is created only
/// once the one before it is durable, so it is there by now or it is gone.
fn tail(store: &dyn ObjectStore, volume: &str, from: u64, upto: u64) -> Result<Vec<u64>> {
    let mut out: Vec<u64> = Vec::new();
    let mut next = from;
    while next < upto {
        let page = store.list(
            &format!("{volume}/seg/"),
            Some(&segment_key(volume, next)),
            1000,
        )?;
        let full = page.len() == 1000;
        for key in &page {
            let n = key_number(key)?;
            if n > upto {
                return Ok(out);
            }
            for skipped in next + 1..n {
                match store.get_range(&segment_key(volume, skipped), 0, 1) {
                    Ok(_) => out.push(skipped),
                    Err(Error::NotFound(_)) => {
                        return Err(Error::Corrupt(format!(
                            "volume {volume} has segment {n} but not {skipped}"
                        )))
                    }
                    Err(e) => return Err(e),
                }
            }
            out.push(n);
            next = n;
        }
        if !full {
            break;
        }
    }
    Ok(out)
}

/// How to open a volume.
#[derive(Debug, Clone)]
pub struct Options {
    /// Where this host keeps recently used pieces of the volume.
    pub cache_dir: PathBuf,
    /// How much of it, in bytes.
    pub cache_bytes: u64,
    /// The last segment, if the caller knows it (it was told when the volume
    /// was last closed, and nobody else can have opened it since). With it, an
    /// open on the host that last closed the volume asks the store nothing.
    pub head: Option<u64>,
}

/// What a volume has done since it was opened.
#[derive(Debug, Default, Clone, Copy)]
pub struct Stats {
    pub segments_written: u64,
    pub bytes_written: u64,
    pub store_reads: u64,
    pub store_bytes_read: u64,
}

struct Inner {
    state: State,
    open: Builder,
    /// Finished segments not yet durable, oldest first.
    sealed: std::collections::VecDeque<(u64, Arc<Vec<u8>>)>,
    /// The last durable segment.
    durable: u64,
    /// Somebody waits for this segment.
    wanted: u64,
    /// The segment the last saved index was taken at.
    indexed: u64,
    /// Bytes in the segments finished since an index was last taken.
    unindexed: u64,
    /// An index taken as a segment was finished, saved once that segment is
    /// durable.
    index_ready: Option<(u64, Vec<u8>)>,
    /// An index is on its way to the store. The state already names the leaves
    /// in it, so no other is taken until it is known to have arrived.
    index_sending: bool,
    failed: Option<Error>,
    stop: bool,
}

struct Shared {
    name: String,
    store: Arc<dyn ObjectStore>,
    writer: Writer,
    inner: Mutex<Inner>,
    /// The sender has something to do.
    work: Condvar,
    /// `durable`, `failed` or `index_sending` changed.
    done: Condvar,
    cache: Mutex<Cache>,
    /// Nobody is waiting on this volume's promises yet: `sync` returns at once.
    lazy: AtomicBool,
    segments_written: AtomicU64,
    bytes_written: AtomicU64,
    store_reads: AtomicU64,
    store_bytes_read: AtomicU64,
}

/// An open volume. Every method takes `&self` and may be called from any
/// thread.
pub struct Volume {
    shared: Arc<Shared>,
    sender: Mutex<Option<JoinHandle<()>>>,
}

fn random_writer() -> Result<Writer> {
    let mut out = [0; 16];
    std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut out)?;
    Ok(out)
}

impl Volume {
    /// Open `volume` at its last durable segment.
    pub fn open(store: Arc<dyn ObjectStore>, volume: &str, options: &Options) -> Result<Volume> {
        check_name(volume)?;
        let (cache, left) = Cache::open(&options.cache_dir, volume, options.cache_bytes)?;
        let left = left.filter(|l| options.head == Some(l.head));
        let shared = Shared {
            name: volume.to_string(),
            store,
            writer: random_writer()?,
            inner: Mutex::new(Inner {
                state: State::default(),
                open: Builder::new(1),
                sealed: Default::default(),
                durable: 0,
                wanted: 0,
                indexed: 0,
                unindexed: 0,
                index_ready: None,
                index_sending: false,
                failed: None,
                stop: false,
            }),
            work: Condvar::new(),
            done: Condvar::new(),
            cache: Mutex::new(cache),
            lazy: AtomicBool::new(false),
            segments_written: AtomicU64::new(0),
            bytes_written: AtomicU64::new(0),
            store_reads: AtomicU64::new(0),
            store_bytes_read: AtomicU64::new(0),
        };
        let (state, head, indexed) = match left.and_then(|l| shared.state_in_cache(l).transpose()) {
            Some(found) => {
                let (state, seq) = found?;
                (state, seq, seq)
            }
            None => shared.load(volume, options.head.unwrap_or(u64::MAX), 0)?,
        };
        if let Some(expected) = options.head.filter(|h| *h != head) {
            return Err(Error::Corrupt(format!(
                "volume {volume} ends at segment {head}, not {expected}"
            )));
        }
        {
            let mut inner = shared.lock();
            inner.state = state;
            inner.open = Builder::new(head + 1);
            inner.durable = head;
            inner.wanted = head;
            inner.indexed = indexed;
        }
        Ok(Volume {
            shared: Arc::new(shared),
            sender: Mutex::new(None),
        })
    }

    /// The volume's name.
    pub fn name(&self) -> &str {
        &self.shared.name
    }

    /// The last durable segment.
    pub fn durable(&self) -> u64 {
        self.shared.lock().durable
    }

    pub fn stats(&self) -> Stats {
        let of = |a: &AtomicU64| a.load(Ordering::Relaxed);
        Stats {
            segments_written: of(&self.shared.segments_written),
            bytes_written: of(&self.shared.bytes_written),
            store_reads: of(&self.shared.store_reads),
            store_bytes_read: of(&self.shared.store_bytes_read),
        }
    }

    /// While set, `sync` returns without waiting. For the time an engine
    /// recovers and before it has answered anybody: nothing has been promised
    /// yet, and the order of the stream holds whatever becomes durable. The
    /// first `sync` after it is cleared covers everything before it.
    pub fn set_lazy(&self, lazy: bool) {
        self.shared.lazy.store(lazy, Ordering::SeqCst);
    }

    /// The names of the files whose name starts with `prefix`, in order.
    pub fn list(&self, prefix: &str) -> Vec<String> {
        let inner = self.shared.lock();
        inner
            .state
            .names
            .range(prefix.to_string()..)
            .take_while(|(n, _)| n.starts_with(prefix))
            .map(|(n, _)| n.clone())
            .collect()
    }

    pub fn find(&self, name: &str) -> Option<FileId> {
        self.shared.lock().state.names.get(name).copied()
    }

    /// Make an empty file, replacing one of that name.
    pub fn create_file(&self, name: &str) -> Result<FileId> {
        let mut inner = self.shared.usable()?;
        let file = inner.state.next_file;
        inner.record(Op::Create {
            file,
            name: name.to_string(),
        })?;
        Ok(file)
    }

    pub fn remove(&self, name: &str) -> Result<()> {
        let mut inner = self.shared.usable()?;
        let file = inner.named(name)?;
        inner.record(Op::Remove { file })
    }

    /// Give a file another name, replacing one that has it.
    pub fn rename(&self, from: &str, to: &str) -> Result<()> {
        let mut inner = self.shared.usable()?;
        let file = inner.named(from)?;
        inner.record(Op::Rename {
            file,
            name: to.to_string(),
        })
    }

    pub fn size(&self, file: FileId) -> Result<u64> {
        Ok(self.shared.lock().state.file(file)?.size)
    }

    /// Set a file's size: what lies beyond it goes, what it adds is zeros.
    pub fn truncate(&self, file: FileId, size: u64) -> Result<()> {
        self.change(Op::Truncate { file, size }, None)
    }

    pub fn write_at(&self, file: FileId, offset: u64, bytes: &[u8]) -> Result<()> {
        for (n, chunk) in bytes.chunks(FRAME).enumerate() {
            let op = Op::Write {
                file,
                offset: offset + (n * FRAME) as u64,
                len: chunk.len() as u32,
                place: Place::default(),
            };
            self.change(op, Some(chunk))?;
        }
        Ok(())
    }

    fn change(&self, op: Op, data: Option<&[u8]>) -> Result<()> {
        self.change_if(op, data, |_| true).map(|_| ())
    }

    /// Make a change if, as it is made, the state is one `wanted` takes.
    pub(crate) fn change_if(
        &self,
        mut op: Op,
        data: Option<&[u8]>,
        wanted: impl Fn(&State) -> bool,
    ) -> Result<bool> {
        let mut inner = self.shared.usable()?;
        loop {
            if let Some(missing) = inner.state.missing_for(&op) {
                drop(inner);
                self.shared.load_leaf(&missing)?;
                inner = self.shared.usable()?;
            } else if inner.sealed.len() >= WAITING {
                inner = self.shared.wait_done(inner);
                if let Some(e) = &inner.failed {
                    return Err(e.clone());
                }
            } else {
                break;
            }
        }
        if !wanted(&inner.state) {
            return Ok(false);
        }
        if let (Op::Write { place, .. }, Some(data)) = (&mut op, data) {
            *place = inner.open.append(data);
        }
        inner.record(op)?;
        if inner.open.written >= SEGMENT_FULL {
            inner.seal(&self.shared.writer)?;
            drop(inner);
            self.send()?;
        }
        Ok(true)
    }

    pub(crate) fn every_file(&self) -> Vec<FileId> {
        self.shared.lock().state.files.keys().copied().collect()
    }

    /// Hand `each` every extent of `file` as it is now: offset, length, where,
    /// and whether that is in this volume rather than an ancestor.
    pub(crate) fn each_extent(
        &self,
        file: FileId,
        mut each: impl FnMut(u64, u32, Loc, bool),
    ) -> Result<()> {
        let mut inner = self.shared.lock();
        loop {
            // The file may have gone meanwhile: then it has no extents.
            let Some(map) = inner.state.files.get(&file) else {
                return Ok(());
            };
            let Some(missing) = inner.state.missing(file, 0, map.size) else {
                break;
            };
            drop(inner);
            self.shared.load_leaf(&missing)?;
            inner = self.shared.lock();
        }
        let own = (inner.state.volumes.len() - 1) as u16;
        for (n, leaf) in &inner.state.file(file)?.leaves {
            for (start, e) in leaf.extents.iter().flatten() {
                let offset = *n as u64 * LEAF + *start as u64;
                each(offset, e.len, e.loc, e.loc.vol == own);
            }
        }
        Ok(())
    }

    /// Fill `out` from a durable place in a segment.
    pub(crate) fn read_loc(&self, loc: Loc, out: &mut [u8]) -> Result<()> {
        self.shared.read_object(loc, out)
    }

    /// Fill `out` from `offset`. Every byte asked for must be inside the file.
    pub fn read_at(&self, file: FileId, offset: u64, out: &mut [u8]) -> Result<()> {
        let mut left = Vec::new();
        {
            let mut inner = self.shared.lock();
            while let Some(missing) = inner.state.missing(file, offset, out.len() as u64) {
                drop(inner);
                self.shared.load_leaf(&missing)?;
                inner = self.shared.lock();
            }
            let map = inner.state.file(file)?;
            if offset + out.len() as u64 > map.size {
                return Err(Error::Io(format!(
                    "read of {} bytes at {offset} of {}, which has {}",
                    out.len(),
                    map.name,
                    map.size
                )));
            }
            let own = (inner.state.volumes.len() - 1) as u16;
            let mut done = 0;
            for (len, loc) in map.extents(offset, out.len()) {
                let part = done..done + len;
                done += len;
                match loc {
                    None => out[part].fill(0),
                    // Not durable yet, so in memory and nowhere else.
                    Some(loc) if loc.vol == own && loc.seg > inner.durable => {
                        inner.read_in_memory(loc, &mut out[part])?;
                    }
                    Some(loc) => left.push((part, loc)),
                }
            }
        }
        for (part, loc) in left {
            self.shared.read_object(loc, &mut out[part])?;
        }
        Ok(())
    }

    /// Return once everything done to the volume before the call is durable.
    pub fn sync(&self) -> Result<()> {
        let mut inner = self.shared.usable()?;
        if self.shared.lazy.load(Ordering::SeqCst) {
            return Ok(());
        }
        let target = if inner.open.is_empty() {
            inner.open.seq - 1
        } else {
            inner.open.seq
        };
        if inner.durable >= target {
            return Ok(());
        }
        inner.wanted = inner.wanted.max(target);
        drop(inner);
        self.send()?;
        let mut inner = self.shared.lock();
        loop {
            if inner.durable >= target {
                return Ok(());
            }
            if let Some(e) = &inner.failed {
                return Err(e.clone());
            }
            inner = self.shared.wait_done(inner);
        }
    }

    /// Why this volume can keep nothing more, if it cannot: the store did not
    /// take a segment for too long, or another writer has the volume. It does
    /// not get better, and one closed on purpose is not lost.
    pub fn lost(&self) -> Option<Error> {
        let inner = self.shared.lock();
        inner.failed.clone().filter(|_| !inner.stop)
    }

    /// Wake the sending thread, starting it the first time: a volume that is
    /// only read never has one.
    fn send(&self) -> Result<()> {
        let mut sender = self.sender.lock().unwrap_or_else(|e| e.into_inner());
        if sender.is_none() {
            let shared = self.shared.clone();
            *sender = Some(
                std::thread::Builder::new()
                    .name("volume-send".to_string())
                    .spawn(move || shared.send_segments())?,
            );
        }
        self.shared.work.notify_one();
        Ok(())
    }

    /// Forget every change since the last durable segment. For an engine that
    /// opened the volume, changed nothing anybody asked for, and is done.
    /// The volume can only be dropped after it.
    pub fn abandon(&self) -> Result<u64> {
        let mut inner = self.shared.lock();
        inner.stop = true;
        inner.failed = Some(Error::Io("the volume was closed".to_string()));
        let left = Left {
            head: inner.durable,
            index: inner.indexed,
        };
        drop(inner);
        self.stop();
        if left.head == left.index {
            self.shared.cache().close(&self.shared.name, left);
        }
        Ok(left.head)
    }

    /// Make everything durable, save an index, and leave this host's cache for
    /// the next open. Returns the last segment, for [`Options::head`].
    pub fn close(&self) -> Result<u64> {
        self.set_lazy(false);
        self.sync()?;
        self.shared.save_index()?;
        let head = self.shared.lock().durable;
        self.stop();
        self.shared
            .cache()
            .close(&self.shared.name, Left { head, index: head });
        Ok(head)
    }

    fn stop(&self) {
        let mut inner = self.shared.lock();
        inner.stop = true;
        if inner.failed.is_none() {
            inner.failed = Some(Error::Io("the volume was closed".to_string()));
        }
        drop(inner);
        self.shared.work.notify_all();
        self.shared.done.notify_all();
        let sender = self.sender.lock().unwrap_or_else(|e| e.into_inner()).take();
        joined(sender);
    }
}

fn joined(thread: Option<JoinHandle<()>>) {
    if thread.is_some_and(|t| t.join().is_err()) {
        eprintln!("secantus-volume: a sending thread panicked");
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Inner {
    fn named(&self, name: &str) -> Result<FileId> {
        self.state
            .names
            .get(name)
            .copied()
            .ok_or_else(|| Error::NotFound(format!("file {name}")))
    }

    fn record(&mut self, op: Op) -> Result<()> {
        self.state.apply(&op, self.open.seq)?;
        self.open.ops.push(op);
        Ok(())
    }

    fn seal(&mut self, writer: &Writer) -> Result<()> {
        let next = Builder::new(self.open.seq + 1);
        let full = std::mem::replace(&mut self.open, next);
        let seq = full.seq;
        let bytes = full.finish(now_ms(), writer);
        self.unindexed += bytes.len() as u64;
        self.sealed.push_back((seq, Arc::new(bytes)));
        // The state is now exactly what the segments up to `seq` say.
        let last = self.index_ready.as_ref().map_or(self.indexed, |(n, _)| *n);
        if self.index_ready.is_none()
            && !self.index_sending
            && (seq - last >= INDEX_EVERY || self.unindexed >= INDEX_EVERY_BYTES)
        {
            self.unindexed = 0;
            self.index_ready = Some((seq, self.state.save(seq)?));
        }
        Ok(())
    }

    fn read_in_memory(&self, loc: Loc, out: &mut [u8]) -> Result<()> {
        let seg = loc.seg;
        if seg == self.open.seq {
            return self.open.read(loc.place, out);
        }
        match self.sealed.iter().find(|(n, _)| *n == seg) {
            Some((_, bytes)) => segment::read(bytes, loc.place, out),
            None => Err(Error::Corrupt(format!(
                "segment {seg} is neither durable nor here"
            ))),
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cache(&self) -> MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait_done<'a>(&self, inner: MutexGuard<'a, Inner>) -> MutexGuard<'a, Inner> {
        self.done.wait(inner).unwrap_or_else(|e| e.into_inner())
    }

    /// The state, unless the volume has failed: then no change is taken.
    fn usable(&self) -> Result<MutexGuard<'_, Inner>> {
        let inner = self.lock();
        match &inner.failed {
            Some(e) => Err(e.clone()),
            None => Ok(inner),
        }
    }

    /// The state a clean close left, from this host's cache alone.
    fn state_in_cache(&self, left: Left) -> Result<Option<(State, u64)>> {
        if left.head != left.index {
            return Ok(None);
        }
        // The volume's own place in the table of ancestors is in the root, so
        // the close keeps the root under a fixed one.
        let mut cache = self.cache();
        let mut bytes = Vec::new();
        for piece in 0.. {
            let key = Key {
                kind: Kind::Index,
                vol: ROOT,
                seq: left.index,
                piece,
            };
            match cache.get(&key) {
                Some(part) => {
                    let last = part.len() < PIECE as usize;
                    bytes.extend_from_slice(&part);
                    if last {
                        break;
                    }
                }
                None => return Ok(None),
            }
        }
        drop(cache);
        match State::load(&bytes) {
            Ok((state, seq)) if seq == left.index => Ok(Some((state, seq))),
            // The cache is a copy: the store has the answer.
            _ => Ok(None),
        }
    }

    /// The state of `volume` after segment `upto` or its last, from the store:
    /// `(state, last segment, segment of the index it began from)`. The table
    /// of ancestors ends with `volume`.
    fn load(&self, volume: &str, upto: u64, depth: usize) -> Result<(State, u64, u64)> {
        if depth > 1000 {
            return Err(Error::Corrupt(format!("{volume} is its own ancestor")));
        }
        let (mut state, base) = match newest_index(&*self.store, volume, upto)? {
            Some(seq) => (self.load_root(volume, seq)?, seq),
            None => match meta(&*self.store, volume)?.parent {
                Some((parent, at)) => {
                    let from = at.min(upto);
                    let (mut state, head, _) = self.load(&parent, from, depth + 1)?;
                    if head != from {
                        // Begun on less than it was, its own segments would
                        // mean something else.
                        return Err(Error::Corrupt(format!(
                            "volume {volume} begins at segment {from} of {parent}, which ends \
                             at {head}"
                        )));
                    }
                    state.volumes.push(volume.to_string());
                    (state, head)
                }
                None => {
                    let state = State {
                        volumes: vec![volume.to_string()],
                        ..State::default()
                    };
                    (state, 0)
                }
            },
        };
        let own = (state.volumes.len() - 1) as u16;
        let tail = tail(&*self.store, volume, base, upto)?;
        for batch in tail.chunks(READERS) {
            let read: Vec<Result<Vec<u8>>> = std::thread::scope(|s| {
                let readers: Vec<_> = batch
                    .iter()
                    .map(|n| s.spawn(|| self.whole_segment(volume, *n)))
                    .collect();
                readers
                    .into_iter()
                    .map(|r| {
                        r.join()
                            .unwrap_or_else(|_| Err(Error::Store("a reader panicked".into())))
                    })
                    .collect()
            });
            for (seq, bytes) in batch.iter().zip(read) {
                let bytes = bytes?;
                let (_, ops) = segment::decode(&bytes, *seq)?;
                for op in &ops {
                    while let Some(missing) = state.missing_for(op) {
                        let extents = self.read_leaf(&state.volumes, &missing)?;
                        state.install(&missing, extents);
                    }
                    state.apply(op, *seq)?;
                }
                self.keep_frames(own, *seq, HEADER as u32, &bytes[HEADER..]);
            }
        }
        let head = tail.last().copied().unwrap_or(base);
        Ok((state, head, base))
    }

    fn whole_segment(&self, volume: &str, seq: u64) -> Result<Vec<u8>> {
        let key = segment_key(volume, seq);
        let bytes = self
            .store
            .get(&key)?
            .ok_or_else(|| Error::Corrupt(format!("{key} is gone")))?;
        self.count_read(bytes.len());
        Ok(bytes)
    }

    fn load_root(&self, volume: &str, seq: u64) -> Result<State> {
        let key = index_key(volume, seq);
        // Most roots, and all of a small volume's leaves, fit in the first
        // request.
        let mut bytes = self.store.get_range(&key, 0, 4 * PIECE as usize)?;
        self.count_read(bytes.len());
        let len = crate::codec::Reader::new(&bytes, &key).u32()? as usize;
        if bytes.len() < 4 + len {
            let had = bytes.len();
            let rest = self.store.get_range(&key, had as u64, 4 + len - had)?;
            self.count_read(rest.len());
            bytes.extend_from_slice(&rest);
        }
        let root = bytes
            .get(4..4 + len)
            .ok_or_else(|| Error::Corrupt(format!("{key} ends early")))?;
        let (state, held) = State::load(root)?;
        if held != seq || state.volumes.last().map(String::as_str) != Some(volume) {
            return Err(Error::Corrupt(format!("{key} is another index")));
        }
        // The leaves that came with it, for the reads about to want them.
        let own = (state.volumes.len() - 1) as u16;
        let whole = bytes.len() < 4 * PIECE as usize;
        let mut cache = self.cache();
        for (piece, part) in bytes.chunks(PIECE as usize).enumerate() {
            if whole || part.len() == PIECE as usize {
                let key = Key {
                    kind: Kind::Index,
                    vol: own,
                    seq,
                    piece: piece as u32,
                };
                cache.put(key, part);
            }
        }
        Ok(state)
    }

    fn count_read(&self, bytes: usize) {
        self.store_reads.fetch_add(1, Ordering::Relaxed);
        self.store_bytes_read
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    fn load_leaf(&self, missing: &Missing) -> Result<()> {
        let volumes = self.lock().state.volumes.clone();
        let extents = self.read_leaf(&volumes, missing)?;
        self.lock().state.install(missing, extents);
        Ok(())
    }

    fn read_leaf(&self, volumes: &[String], missing: &Missing) -> Result<crate::index::Extents> {
        let loc = missing.loc;
        let volume = volumes
            .get(loc.vol as usize)
            .ok_or_else(|| Error::Corrupt("a leaf of an unknown volume".to_string()))?;
        let key = index_key(volume, loc.seq);
        // Leaves are counted from the end of the root, whose length the
        // object starts with.
        let mut root_len = [0; 4];
        self.read_piecewise(loc.vol, loc.seq, &key, 0, &mut root_len)?;
        let from = 4 + u32::from_le_bytes(root_len) as u64 + loc.at as u64;
        let mut bytes = vec![0; loc.len as usize];
        self.read_piecewise(loc.vol, loc.seq, &key, from, &mut bytes)?;
        decode_leaf(&bytes)
    }

    fn read_object(&self, loc: Loc, out: &mut [u8]) -> Result<()> {
        let key = {
            let inner = self.lock();
            let volume = inner
                .state
                .volumes
                .get(loc.vol as usize)
                .ok_or_else(|| Error::Corrupt("bytes of an unknown volume".to_string()))?;
            segment_key(volume, loc.seg)
        };
        let Place { at, skip } = loc.place;
        let cached = Key {
            kind: Kind::Segment,
            vol: loc.vol,
            seq: loc.seg,
            piece: at,
        };
        if self.cache().read(&cached, skip, out) {
            return Ok(());
        }
        // As much as the largest frame takes. A smaller one comes with some of
        // those after it, which were written with it and are kept as well.
        let bytes = self.store.get_range(&key, at as u64, FRAME_HEAD + FRAME)?;
        self.count_read(bytes.len());
        segment::read(&bytes, Place { at: 0, skip }, out).map_err(|e| match e {
            Error::Corrupt(why) => Error::Corrupt(format!("{key}: {why}")),
            other => other,
        })?;
        self.keep_frames(loc.vol, loc.seg, at, &bytes);
        Ok(())
    }

    /// Keep what the frames hold that `bytes` of a segment, from its offset
    /// `from`, begin with.
    fn keep_frames(&self, vol: u16, seq: u64, from: u32, bytes: &[u8]) {
        for (at, held) in segment::frames(bytes) {
            // One that does not unpack is for the read that wants it to say.
            let Ok(held) = held else { return };
            let key = Key {
                kind: Kind::Segment,
                vol,
                seq,
                piece: from + at,
            };
            self.cache().put(key, &held);
        }
    }

    /// Read part of an index through the cache, a piece at a time.
    fn read_piecewise(
        &self,
        vol: u16,
        seq: u64,
        object: &str,
        from: u64,
        out: &mut [u8],
    ) -> Result<()> {
        let mut done = 0;
        while done < out.len() {
            let at = from + done as u64;
            let piece = (at / PIECE as u64) as u32;
            let within = (at % PIECE as u64) as u32;
            let n = (out.len() - done).min((PIECE - within) as usize);
            let part = &mut out[done..done + n];
            let key = Key {
                kind: Kind::Index,
                vol,
                seq,
                piece,
            };
            if !self.cache().read(&key, within, part) {
                let bytes =
                    self.store
                        .get_range(object, piece as u64 * PIECE as u64, PIECE as usize)?;
                self.count_read(bytes.len());
                let found = bytes
                    .get(within as usize..within as usize + n)
                    .ok_or_else(|| Error::Corrupt(format!("{object} ends early")))?;
                part.copy_from_slice(found);
                self.cache().put(key, &bytes);
            }
            done += n;
        }
        Ok(())
    }

    /// The sending thread: finished segments go out one at a time, in order,
    /// so what is durable never has a gap. Syncs that arrive while one is on
    /// its way share the next. An index goes beside them: no commit waits for
    /// what only saves reading.
    fn send_segments(self: &Arc<Self>) {
        let mut indexing = None;
        self.send_until_stopped(&mut indexing);
        joined(indexing);
    }

    fn send_until_stopped(self: &Arc<Self>, indexing: &mut Option<JoinHandle<()>>) {
        loop {
            let (seq, bytes) = {
                let mut inner = self.lock();
                loop {
                    if inner.failed.is_some() || inner.stop {
                        return;
                    }
                    if let Some((seq, bytes)) = inner.sealed.front() {
                        break (*seq, bytes.clone());
                    }
                    if inner.wanted >= inner.open.seq && !inner.open.is_empty() {
                        if let Err(e) = inner.seal(&self.writer) {
                            inner.failed = Some(e);
                            drop(inner);
                            self.done.notify_all();
                            return;
                        }
                        continue;
                    }
                    inner = self.work.wait(inner).unwrap_or_else(|e| e.into_inner());
                }
            };
            let sent = self.send_one(seq, &bytes);
            let own = (self.lock().state.volumes.len() - 1) as u16;
            // Into the cache before it can leave memory.
            if sent.is_ok() {
                self.keep_frames(own, seq, HEADER as u32, &bytes[HEADER..]);
            }
            let mut inner = self.lock();
            let index = match sent {
                Ok(()) => {
                    inner.durable = seq;
                    inner.sealed.pop_front();
                    self.segments_written.fetch_add(1, Ordering::Relaxed);
                    self.bytes_written
                        .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                    match &inner.index_ready {
                        Some((at, _)) if *at == seq => inner.index_ready.take(),
                        _ => None,
                    }
                }
                Err(e) => {
                    inner.failed = Some(e);
                    None
                }
            };
            inner.index_sending |= index.is_some();
            drop(inner);
            self.done.notify_all();
            if let Some((seq, bytes)) = index {
                // None is taken while one is on its way, so this one's thread
                // has nothing left to do.
                joined(indexing.take());
                let shared = self.clone();
                let bytes = Arc::new(bytes);
                let held = bytes.clone();
                let spawned = std::thread::Builder::new()
                    .name("volume-index".to_string())
                    .spawn(move || shared.send_index(seq, &held));
                match spawned {
                    Ok(thread) => *indexing = Some(thread),
                    Err(_) => self.send_index(seq, &bytes),
                }
            }
        }
    }

    /// An index only saves reading; without one the next open reads more
    /// segments.
    fn send_index(&self, seq: u64, bytes: &[u8]) {
        if let Err(e) = self.put_index(seq, bytes) {
            eprintln!("secantus-volume: {}: saving an index: {e}", self.name);
        }
        self.lock().index_sending = false;
        self.done.notify_all();
    }

    fn send_one(&self, seq: u64, bytes: &[u8]) -> Result<()> {
        match self.create_once(&segment_key(&self.name, seq), seq, bytes)? {
            None => Ok(()),
            Some(_) => Err(Error::Fenced { segment: seq }),
        }
    }

    /// Create an object, trying again for a while if the store fails. What
    /// another writer made under that name is returned and left as it is. With
    /// nothing in it, it is how a store says that it takes no more from this
    /// writer.
    fn create_once(&self, key: &str, seq: u64, bytes: &[u8]) -> Result<Option<Vec<u8>>> {
        let started = Instant::now();
        let mut pause = Duration::from_millis(20);
        loop {
            match self.store.create(key, bytes) {
                Ok(Created::Yes) => return Ok(None),
                Ok(Created::Exists) => {
                    // An earlier attempt whose answer was lost, or another
                    // writer.
                    let held = self
                        .store
                        .get(key)?
                        .ok_or_else(|| Error::Store(format!("{key} was there and is gone")))?;
                    if held.is_empty() {
                        return Err(Error::Fenced { segment: seq });
                    }
                    return Ok((held != bytes).then_some(held));
                }
                Err(e) if started.elapsed() < RETRY_FOR => {
                    eprintln!("secantus-volume: {key}: {e}; trying again");
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_secs(2));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Save an index of a volume with nothing left to send.
    fn save_index(&self) -> Result<()> {
        let mut inner = self.lock();
        while inner.index_sending {
            inner = self.wait_done(inner);
        }
        let seq = inner.durable;
        if inner.indexed == seq && inner.index_ready.is_none() {
            return Ok(());
        }
        if !inner.open.is_empty() || !inner.sealed.is_empty() {
            return Err(Error::Io(format!(
                "volume {} was written while it was being closed",
                self.name
            )));
        }
        let bytes = inner.state.save(seq)?;
        drop(inner);
        self.put_index(seq, &bytes)
    }

    /// Save the index taken at `seq`. One that is there already says the same
    /// of the volume, perhaps with its leaves elsewhere, and somebody may have
    /// read its root and not yet its leaves: it stays, and this one goes.
    fn put_index(&self, seq: u64, bytes: &[u8]) -> Result<()> {
        let own = (self.lock().state.volumes.len() - 1) as u16;
        let key = index_key(&self.name, seq);
        let saved = self.create_once(&key, seq, bytes).and_then(|held| {
            let bytes = held.as_deref().unwrap_or(bytes);
            let root = crate::codec::Reader::new(bytes, &key).u32()? as usize;
            let root = bytes
                .get(4..4 + root)
                .ok_or_else(|| Error::Corrupt(format!("{key} ends early")))?;
            let mut cache = self.cache();
            cache.put_index(own, seq, bytes);
            cache.put_root(seq, root);
            Ok(held.is_some())
        });
        let mut inner = self.lock();
        if !matches!(saved, Ok(false)) {
            // The leaves are not where the state now says.
            inner.state.unsave(seq);
        }
        saved?;
        inner.indexed = inner.indexed.max(seq);
        Ok(())
    }
}

/// The place in the table of ancestors a closed volume's own root is cached
/// under.
pub(crate) const ROOT: u16 = u16::MAX;
