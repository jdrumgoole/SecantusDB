//! A keeper's disk, stopped between any two things it does to it.
//!
//! Every short history of requests is gone through, and at each step a keeper takes
//! the power fails, its process is killed, or the disk refuses to sync. A file
//! system keeps what was synced. Of the rest it keeps nothing, all, or some, in any
//! order; of the last write perhaps half; and a name in a directory that was
//! not synced may be there or not, whatever is in the file.
//!
//! What must be true of a keeper that starts again: it holds what it held after
//! one of the requests it was given, and no earlier one than the last it was to
//! sync for and has answered (`Host::before` in the protocol's model is this).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use super::*;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Op {
    Create(PathBuf),
    Write(PathBuf, u64, Vec<u8>),
    SetLen(PathBuf, u64),
    Sync(PathBuf),
    SyncDir(PathBuf),
    Rename(PathBuf, PathBuf),
    Remove(PathBuf),
}

impl Op {
    /// The same, with its paths as they are in the keeper's directory `dir`.
    fn below(&self, dir: &Path) -> Op {
        // What it stands in was there before it.
        let cut = |path: &PathBuf| path.strip_prefix(dir).unwrap_or(path).to_owned();
        match self {
            Op::Create(path) => Op::Create(cut(path)),
            Op::Write(path, at, bytes) => Op::Write(cut(path), *at, bytes.clone()),
            Op::SetLen(path, len) => Op::SetLen(cut(path), *len),
            Op::Sync(path) => Op::Sync(cut(path)),
            Op::SyncDir(path) => Op::SyncDir(cut(path)),
            Op::Rename(from, to) => Op::Rename(cut(from), cut(to)),
            Op::Remove(path) => Op::Remove(cut(path)),
        }
    }

    fn name(&self) -> String {
        match self {
            Op::Write(path, at, bytes) => format!("Write({path:?}, {at}, {})", bytes.len()),
            other => format!("{other:?}"),
        }
    }
}

#[derive(Default)]
struct Watch {
    on: bool,
    ops: Vec<Op>,
    /// The process ends, or the sync fails, instead of this one.
    stop: Option<usize>,
}

thread_local! {
    static WATCH: RefCell<Watch> = RefCell::default();
}

/// Something is about to be done to the disk.
pub(super) fn about_to(op: Op) -> io::Result<()> {
    WATCH.with_borrow_mut(|w| {
        if !w.on {
            return Ok(());
        }
        if w.stop.is_some_and(|stop| w.ops.len() >= stop) {
            return Err(io::Error::other("stopped"));
        }
        w.ops.push(op);
        Ok(())
    })
}

pub(super) fn watches() -> bool {
    WATCH.with_borrow(|w| w.on)
}

/// Do something, and return what was done to the disk. Before step `stop` it
/// fails.
fn watched<T>(stop: Option<usize>, run: impl FnOnce() -> T) -> (T, Vec<Op>) {
    WATCH.set(Watch {
        on: true,
        ops: Vec::new(),
        stop,
    });
    let done = run();
    (done, WATCH.take().ops)
}

/// A file system: what a running process sees, and what is on the disk.
#[derive(Clone, Default)]
struct Files {
    /// Names, relative to the keeper's directory, and which file each is.
    seen: BTreeMap<PathBuf, usize>,
    kept: BTreeMap<PathBuf, usize>,
    /// Changes of names since their directory was synced.
    names: Vec<Name>,
    inodes: Vec<Inode>,
}

#[derive(Clone)]
enum Name {
    Add(PathBuf, usize),
    Gone(PathBuf),
    Moved(PathBuf, PathBuf, usize),
}

#[derive(Clone, Default)]
struct Inode {
    seen: Vec<u8>,
    kept: Vec<u8>,
    /// What was written and not synced.
    left: Vec<Change>,
}

#[derive(Clone)]
enum Change {
    Write(u64, Vec<u8>),
    SetLen(u64),
}

impl Change {
    fn to(&self, bytes: &mut Vec<u8>) {
        match self {
            Change::Write(at, new) => {
                let at = *at as usize;
                bytes.resize(bytes.len().max(at + new.len()), 0);
                bytes[at..at + new.len()].copy_from_slice(new);
            }
            Change::SetLen(len) => bytes.resize(*len as usize, 0),
        }
    }
}

impl Files {
    fn inode(&mut self, path: &Path) -> &mut Inode {
        let i = self.seen[path];
        &mut self.inodes[i]
    }

    fn change(&mut self, path: &Path, change: Change) {
        let inode = self.inode(path);
        change.to(&mut inode.seen);
        inode.left.push(change);
    }

    fn done(&mut self, op: &Op) {
        match op {
            Op::Create(path) if self.seen.contains_key(path) => {
                self.change(path, Change::SetLen(0));
            }
            Op::Create(path) => {
                self.inodes.push(Inode::default());
                let i = self.inodes.len() - 1;
                self.seen.insert(path.clone(), i);
                self.names.push(Name::Add(path.clone(), i));
            }
            Op::Write(path, at, bytes) => self.change(path, Change::Write(*at, bytes.clone())),
            Op::SetLen(path, len) => self.change(path, Change::SetLen(*len)),
            Op::Sync(path) => {
                let inode = self.inode(path);
                for change in std::mem::take(&mut inode.left) {
                    change.to(&mut inode.kept);
                }
            }
            Op::SyncDir(dir) => {
                let (now, left) = std::mem::take(&mut self.names)
                    .into_iter()
                    .partition(|name| name.dir() == dir);
                self.names = left;
                let now: Vec<Name> = now;
                now.iter().for_each(|name| name.to(&mut self.kept));
            }
            Op::Rename(from, to) => {
                let i = self.seen.remove(from).unwrap();
                self.seen.insert(to.clone(), i);
                self.names.push(Name::Moved(from.clone(), to.clone(), i));
            }
            Op::Remove(path) => {
                self.seen.remove(path).unwrap();
                self.names.push(Name::Gone(path.clone()));
            }
        }
    }

    /// The disk does not take it: the system says so once, keeps showing what
    /// was written, and does not try again.
    ///
    /// Not so for names: a file system that cannot write those stops there, and
    /// says that it has to whoever syncs next.
    fn refused(&mut self, path: &Path) {
        self.inode(path).left.clear();
    }

    /// Everything the disk may have after the power failed.
    fn after_a_crash(&self) -> Vec<BTreeMap<PathBuf, Vec<u8>>> {
        let mut names = Vec::new();
        assert!(self.names.len() <= 6);
        for some in 0..1u32 << self.names.len() {
            let mut kept = self.kept.clone();
            for (i, name) in self.names.iter().enumerate() {
                if some & 1 << i != 0 {
                    name.to(&mut kept);
                }
            }
            names.push(kept);
        }
        let mut out: Vec<BTreeMap<PathBuf, Vec<u8>>> = Vec::new();
        for names in names {
            let mut all = vec![BTreeMap::new()];
            for (path, i) in names {
                let contents = self.inodes[i].after_a_crash();
                all = all
                    .iter()
                    .flat_map(|so_far| {
                        contents.iter().map(|bytes| {
                            let mut one = so_far.clone();
                            one.insert(path.clone(), bytes.clone());
                            one
                        })
                    })
                    .collect();
            }
            out.extend(all);
        }
        out.sort();
        out.dedup();
        out
    }

    /// What a process sees, when nothing but the one before it has ended.
    fn now(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let one = |(path, i): (&PathBuf, &usize)| (path.clone(), self.inodes[*i].seen.clone());
        self.seen.iter().map(one).collect()
    }

    /// A disk with just this on it.
    fn of(all: &BTreeMap<PathBuf, Vec<u8>>) -> Files {
        let mut files = Files::default();
        for (path, bytes) in all {
            files.seen.insert(path.clone(), files.inodes.len());
            files.inodes.push(Inode {
                seen: bytes.clone(),
                kept: bytes.clone(),
                left: Vec::new(),
            });
        }
        files.kept = files.seen.clone();
        files
    }
}

impl Name {
    fn dir(&self) -> &Path {
        let (Name::Add(path, _) | Name::Gone(path) | Name::Moved(path, ..)) = self;
        path.parent().unwrap()
    }

    fn to(&self, names: &mut BTreeMap<PathBuf, usize>) {
        match self {
            Name::Add(path, i) => {
                names.insert(path.clone(), *i);
            }
            Name::Gone(path) => {
                names.remove(path);
            }
            Name::Moved(from, to, i) => {
                names.remove(from);
                names.insert(to.clone(), *i);
            }
        }
    }
}

impl Inode {
    fn after_a_crash(&self) -> BTreeSet<Vec<u8>> {
        let with = |changes: &[Change]| {
            let mut bytes = self.kept.clone();
            changes.iter().for_each(|change| change.to(&mut bytes));
            bytes
        };
        let mut out = BTreeSet::from([with(&[])]);
        for n in 0..self.left.len() {
            // Those up to one, that one alone, and half of it, either half.
            out.insert(with(&self.left[..=n]));
            out.insert(with(&self.left[n..=n]));
            if let Change::Write(at, bytes) = &self.left[n] {
                let half = bytes.len() / 2;
                let mut some = self.left[..n].to_vec();
                some.push(Change::Write(*at, bytes[..half].to_vec()));
                out.insert(with(&some));
                some.pop();
                some.push(Change::Write(at + half as u64, bytes[half..].to_vec()));
                out.insert(with(&some));
            }
        }
        out
    }
}

/// What a keeper holds, whatever its files look like: by volume the ballot, the
/// base and the segments.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Holds {
    /// Who it is: none if it need not be anybody yet.
    id: Option<KeeperId>,
    promised: Ballot,
    store: StoreId,
    volumes: BTreeMap<String, (Ballot, u64, Vec<Segment>)>,
}

fn holds(disk: &Disk) -> io::Result<Holds> {
    let all = disk.volumes.iter().map(|(name, held)| {
        let log = &held.log;
        Ok((name.clone(), (log.ballot, log.base, disk.segments(held)?)))
    });
    Ok(Holds {
        id: Some(disk.id),
        promised: disk.promised,
        store: disk.store,
        volumes: all.collect::<io::Result<_>>()?,
    })
}

impl Holds {
    /// The same after `request`, by what the log says and without a disk.
    fn after(&self, request: &Request) -> Holds {
        let mut out = self.clone();
        let name = request.volume().unwrap_or_default().to_owned();
        let mut log = self.volumes.get(&name).map(|(ballot, base, segments)| Log {
            ballot: *ballot,
            base: *base,
            segments: segments.iter().cloned().collect(),
        });
        let extent = log.as_ref().map(Log::extent);
        let (takes, does, _) = decide(self.promised, self.store, extent, request);
        if let (true, Some(ballot)) = (takes, request.ballot()) {
            out.promised = ballot;
            if let Request::Promise { store, .. } = request {
                out.store = *store;
            }
        }
        let anew = |ballot: &Ballot, base: u64, segments: &[Segment]| {
            Some(Log {
                ballot: *ballot,
                base,
                segments: segments.iter().cloned().collect(),
            })
        };
        match (does, request) {
            (
                Does::Start,
                Request::Start {
                    ballot,
                    base,
                    segments,
                    ..
                },
            ) => log = anew(ballot, *base, segments),
            (
                Does::Append,
                Request::Append {
                    ballot,
                    seq,
                    segment,
                    ..
                },
            ) => {
                let left = match &mut log {
                    Some(log) => log.append(*ballot, *seq, segment.clone()).err(),
                    None => Some(segment.clone()),
                };
                if let Some(segment) = left {
                    log = anew(ballot, seq - 1, &[segment]);
                }
            }
            (Does::Trim, Request::Trim { ballot, upto, .. }) => {
                let gone = log.as_mut().and_then(|log| log.trim(*ballot, *upto));
                if gone.is_none() {
                    log = anew(ballot, *upto, &[]);
                }
            }
            (Does::Forget, _) => log = None,
            _ => {}
        }
        match log {
            Some(log) => {
                let held = (log.ballot, log.base, log.segments.into());
                out.volumes.insert(name, held);
            }
            None => drop(out.volumes.remove(&name)),
        }
        out
    }
}

/// A segment with a record in it, whose writer does not know the keeper's name.
fn forged() -> Segment {
    let id = [0; 16];
    let mut sealed = Writer(Vec::new());
    sealed.u64(u64::MAX / 2).u8(FORGET).str("a");
    let mut w = Writer(vec![b'x'; 24]);
    w.0.extend_from_slice(magic(&id));
    w.u32(sealed.0.len() as u32).u32(seal(&id, &sealed.0));
    w.0.extend_from_slice(&sealed.0);
    Arc::new(w.0)
}

/// What a gateway may ask of a keeper that holds this, with a letter for each.
fn letters(held: &Holds) -> Vec<(&'static str, Vec<Request>)> {
    let ballot = held.promised;
    let next = Ballot {
        round: ballot.round + 1,
        id: [9; 16],
    };
    let promise = Request::Promise {
        ballot: next,
        store: [7; 16],
    };
    if ballot == Ballot::default() {
        return vec![("P", vec![promise])];
    }
    let end = |v: &str| {
        held.volumes
            .get(v)
            .map_or((0, 0), |(_, base, all)| (*base, base + all.len() as u64))
    };
    let segment = |seq: u64, len: usize| match len {
        // Somebody writes what looks like a record, as far as he can know.
        60 => forged(),
        _ => Arc::new(vec![seq as u8 + 64; len]),
    };
    let start = |v: &str, len: usize| Request::Start {
        ballot,
        volume: v.into(),
        base: end(v).0,
        segments: vec![segment(end(v).0 + 1, len)],
    };
    let append = |v: &str, len: usize| Request::Append {
        ballot,
        volume: v.into(),
        base: end(v).0,
        seq: end(v).1 + 1,
        segment: segment(end(v).1 + 1, len),
    };
    let trim = |v: &str| Request::Trim {
        ballot,
        volume: v.into(),
        upto: end(v).1,
    };
    let forget = |v: &str| Request::Forget {
        ballot,
        volume: v.into(),
    };
    vec![
        ("P", vec![promise]),
        ("Sa", vec![start("a", 10)]),
        ("Aa", vec![append("a", 10)]),
        ("AA", vec![append("a", 60)]),
        ("Ab", vec![append("b", 10)]),
        ("Ta", vec![trim("a")]),
        ("Tb", vec![trim("b")]),
        ("Fa", vec![trim("a"), forget("a")]),
        ("Fb", vec![trim("b"), forget("b")]),
        ("TaAb", vec![trim("a"), append("b", 10)]),
    ]
}

/// Files so short that every second or third record begins another.
const SHORT: u64 = 230;

struct Bench {
    dir: tempfile::TempDir,
    count: u64,
    /// What was tried: a disk, and what a keeper may hold that starts on it.
    tried: HashSet<u64>,
    starts: u64,
}

/// What a keeper did so far.
#[derive(Clone)]
struct Past {
    files: Files,
    /// What it held after each request, the last the one it was asked last.
    held: Vec<Holds>,
    /// The first of these it may hold when it starts again.
    least: usize,
}

impl Bench {
    /// Put these files somewhere.
    fn lay(&mut self, all: &BTreeMap<PathBuf, Vec<u8>>) -> PathBuf {
        self.count += 1;
        let dir = self.dir.path().join(format!("{}", self.count));
        fs::create_dir_all(dir.join("wal")).unwrap();
        for (path, bytes) in all {
            fs::write(dir.join(path), bytes).unwrap();
        }
        dir
    }

    /// Start a keeper on `files`, up to step `stop`. What it did is done to them.
    fn start(&mut self, files: &mut Files, stop: Option<usize>) -> (io::Result<Disk>, Vec<Op>) {
        let dir = self.lay(&files.now());
        self.starts += 1;
        let (disk, ops) = watched(stop, || Disk::open_with(&dir, SHORT));
        let ops: Vec<Op> = ops.iter().map(|op| op.below(&dir)).collect();
        ops.iter().for_each(|op| files.done(op));
        if disk.is_err() {
            fs::remove_dir_all(&dir).unwrap();
        }
        (disk, ops)
    }

    fn end(&mut self, disk: Disk) {
        let dir = disk.dir.clone();
        drop(disk);
        fs::remove_dir_all(dir).unwrap();
    }

    /// The keeper ends here, in each way it can, and starts again. `deep`: how
    /// often that happens to it as it starts.
    fn stops(&mut self, past: &Past, deep: u32, how: &str) {
        for all in past.files.after_a_crash() {
            self.starts_again(past, Files::of(&all), deep, &format!("{how}, power"));
        }
        self.starts_again(past, past.files.clone(), deep, &format!("{how}, killed"));
    }

    fn starts_again(&mut self, past: &Past, files: Files, deep: u32, how: &str) {
        let tried = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            let crashes = files.after_a_crash();
            (files.now(), crashes, &past.held[past.least..], deep).hash(&mut h);
            h.finish()
        };
        if !self.tried.insert(tried) {
            return;
        }
        let mut after = files.clone();
        let (disk, ops) = self.start(&mut after, None);
        let mut disk = disk.unwrap_or_else(|e| panic!("{how}: {e}"));
        let held = holds(&disk).unwrap_or_else(|e| panic!("{how}: {e}"));
        let may = &past.held[past.least..];
        let fits = |may: &Holds| match may.id {
            Some(_) => *may == held,
            None => may.promised == held.promised && may.volumes == held.volumes,
        };
        assert!(
            may.iter().any(fits),
            "{how}: it holds {held:?}\nand not one of {may:?}"
        );
        // What it says now stays so.
        let past = Past {
            files: after,
            held: vec![held.clone()],
            least: 0,
        };
        if deep == 0 {
            self.stays(&past, &format!("{how}, and again"));
            // It takes one more thing, and the power fails.
            let (_, requests) = letters(&held).swap_remove(match held.promised.round {
                0 => 0,
                _ => 4,
            });
            let dir = disk.dir.clone();
            let ((), ops) = watched(None, || {
                disk.handle(&requests[0]).unwrap();
                disk.commit().unwrap();
            });
            let mut past = past;
            ops.iter().for_each(|op| past.files.done(&op.below(&dir)));
            past.held = vec![holds(&disk).unwrap()];
            self.end(disk);
            self.stays(&past, &format!("{how}, one more, and again"));
            return;
        }
        self.end(disk);
        let past = Past {
            held: may.to_vec(),
            ..past
        };
        for n in 0..=ops.len() {
            let mut some = files.clone();
            ops[..n].iter().for_each(|op| some.done(op));
            let how = format!("{how}, start stops at {n} {:?}", ops.get(n).map(Op::name));
            let done = Past {
                files: some,
                held: if n == ops.len() {
                    vec![held.clone()]
                } else {
                    past.held.clone()
                },
                least: 0,
            };
            self.stops(&done, deep - 1, &how);
        }
    }

    /// Whatever is left when the power fails, it holds what it held.
    fn stays(&mut self, past: &Past, how: &str) {
        for all in past.files.after_a_crash() {
            let (disk, _) = self.start(&mut Files::of(&all), None);
            let disk = disk.unwrap_or_else(|e| panic!("{how}: {e}"));
            assert_eq!(holds(&disk).unwrap(), past.held[0], "{how}");
            self.end(disk);
        }
    }

    /// Whatever may be asked next, `more` times.
    fn go_on(&mut self, past: &Past, how: &str, more: u32, deep: u32) {
        if more == 0 {
            return;
        }
        for (name, requests) in letters(past.held.last().unwrap()) {
            let how = format!("{how} {name}");
            let mut files = past.files.clone();
            let (disk, _) = self.start(&mut files, None);
            let mut disk = disk.unwrap();
            let dir = disk.dir.clone();
            let mut next = past.clone();
            next.files = files;
            // Starting syncs whatever there was.
            next.least = next.held.len() - 1;
            let ((), ops) = watched(None, || {
                for request in &requests {
                    disk.handle(request).unwrap();
                }
            });
            assert!(ops.is_empty());
            for request in &requests {
                let held = next.held.last().unwrap().after(request);
                next.held.push(held);
            }
            let syncs = disk.must_sync;
            let (done, ops) = watched(None, || disk.commit());
            done.unwrap();
            let ops: Vec<Op> = ops.iter().map(|op| op.below(&dir)).collect();
            assert_eq!(*next.held.last().unwrap(), holds(&disk).unwrap(), "{how}");
            for (n, op) in ops.iter().enumerate() {
                let how = format!("{how}, stops at {n} of {}", ops.len());
                self.stops(&next, deep, &how);
                if let Op::Sync(path) = op {
                    let mut refused = next.clone();
                    refused.files.refused(path);
                    let how = format!("{how}, refused");
                    self.stops(&refused, deep, &how);
                }
                next.files.done(op);
            }
            if syncs {
                next.least = next.held.len() - 1;
            }
            self.stops(&next, deep, &format!("{how}, stops after"));
            self.end(disk);
            if !ops.is_empty() {
                self.go_on(&next, &how, more - 1, deep);
            }
        }
    }
}

/// From an empty directory on.
fn all_histories(more: u32, deep: u32) {
    let mut bench = Bench {
        dir: tempfile::tempdir().unwrap(),
        count: 0,
        tried: HashSet::new(),
        starts: 0,
    };
    // A keeper that has only just been made may be made again.
    let none = Past {
        files: Files::default(),
        held: vec![Holds::default()],
        least: 0,
    };
    bench.starts_again(&none, Files::default(), deep.max(1), "new");
    let mut files = Files::default();
    let (disk, _) = bench.start(&mut files, None);
    let disk = disk.unwrap();
    let held = vec![holds(&disk).unwrap()];
    bench.end(disk);
    let past = Past {
        files,
        held,
        least: 0,
    };
    bench.go_on(&past, "", more, deep);
    println!("{} disks, {} starts", bench.tried.len(), bench.starts);
}

#[test]
fn a_keeper_that_stops_anywhere() {
    let env = |name| std::env::var(name).ok().map(|n| n.parse().unwrap());
    match env("SECANTUS_FAULTS_STEPS") {
        Some(steps) => all_histories(steps, env("SECANTUS_FAULTS_DEEP").unwrap_or(0)),
        None => {
            all_histories(4, 0);
            all_histories(3, 1);
        }
    }
}
