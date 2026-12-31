//! The log keepers' protocol, with every interleaving a test can choose: the
//! gateway's side as it is, the keepers' disks as they are, and between them a
//! network and a clock that do what the test says.
//!
//! A keeper that crashes loses what it had not synced, or keeps some of it, or
//! some of it scrambled. A gateway that is replaced is not told so: it goes on
//! for as long as it finds a majority. The store takes what it is given at any
//! time later, also from a gateway replaced long ago.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rand::rngs::StdRng;
use rand::seq::IndexedRandom;
use rand::{Rng, SeedableRng};

use secantus_cloud::keepers::disk::Disk;
use secantus_cloud::keepers::quorum::{Propose, Quorum, Settle};
use secantus_cloud::keepers::wire::{Ballot, KeeperId, Reply, Request, Segment};

/// Log files in these tests are this long, so that there are many.
const FULL: u64 = 3000;

struct Keeper {
    dir: PathBuf,
    /// `None` while it is down.
    disk: Option<Disk>,
    /// Counts its starts and its disks.
    life: u64,
    /// What it has done and not said yet: it says it once it is on the disk.
    unsaid: Vec<(usize, u64, Reply)>,
}

#[derive(Default)]
struct Wire {
    /// The gateway's number for the connection, and the keeper's life at its
    /// other end.
    up: Option<(u64, u64)>,
    there: VecDeque<Request>,
    back: VecDeque<Reply>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Phase {
    /// Waiting for a majority's promise.
    Promise,
    /// Bringing everything to the store: a keeper is replaced.
    Drain,
    /// The log is on others now, who are to promise.
    Changed,
    Serve,
    Gone,
}

struct Upload {
    volume: String,
    first: u64,
    segments: Vec<Segment>,
}

struct Gateway {
    quorum: Quorum,
    /// Which keeper's disk each of its links is for.
    members: Vec<KeeperId>,
    next_members: Vec<KeeperId>,
    phase: Phase,
    /// The newest `log/` object it knew when it began.
    knew: usize,
    wires: Vec<Wire>,
    settled: HashSet<String>,
    stored: HashMap<String, u64>,
    /// What a client waits for: `(volume, number, bytes)`.
    asked: Vec<(String, u64, Vec<u8>)>,
    uploads: Vec<Upload>,
    uploading: HashSet<String>,
}

#[derive(Default)]
struct Volume {
    store: BTreeMap<u64, Vec<u8>>,
    /// Every segment that anybody was told of, or could have read.
    known: Vec<Vec<u8>>,
    /// The gateway that settled it last.
    owner: usize,
    /// `(number, bytes)` -> who asked for it.
    proposed: HashMap<(u64, Vec<u8>), usize>,
}

struct World {
    _dir: tempfile::TempDir,
    rng: StdRng,
    keepers: Vec<Keeper>,
    gateways: Vec<Gateway>,
    volumes: BTreeMap<String, Volume>,
    /// The members each `log/` object in the store names.
    log: Vec<Vec<KeeperId>>,
    /// How many keepers there are.
    n: usize,
    /// What was sent on connections that are gone, and may still arrive: at
    /// which life of which keeper.
    late: Vec<(usize, u64, VecDeque<Request>)>,
    round: u64,
    /// Of ten mishaps, how many do not happen.
    peace: u32,
    counter: u64,
    done: BTreeMap<&'static str, u64>,
}

impl World {
    /// Of `n` keepers the log is on the `first` ones at first; a gateway takes
    /// in the others.
    fn new(seed: u64, volumes: usize, n: usize, first: usize) -> World {
        let dir = tempfile::tempdir().unwrap();
        let keepers: Vec<Keeper> = (0..n)
            .map(|k| {
                let dir = dir.path().join(format!("k{k}"));
                Keeper {
                    disk: Some(Disk::open_with(&dir, FULL).unwrap()),
                    dir,
                    life: 0,
                    unsaid: Vec::new(),
                }
            })
            .collect();
        let ids = keepers.iter().map(|k| k.disk.as_ref().unwrap().id());
        let mut world = World {
            log: vec![ids.take(first).collect()],
            _dir: dir,
            rng: StdRng::seed_from_u64(seed),
            keepers,
            gateways: Vec::new(),
            volumes: (0..volumes)
                .map(|v| (format!("v{v}"), Volume::default()))
                .collect(),
            n,
            late: Vec::new(),
            round: 0,
            peace: [0, 5, 9][seed as usize % 3],
            counter: 0,
            done: BTreeMap::new(),
        };
        world.start_gateway(false);
        world
    }

    fn did(&mut self, what: &'static str) {
        *self.done.entry(what).or_default() += 1;
    }

    fn last(&self) -> usize {
        self.gateways.len() - 1
    }

    // The network.

    fn connect(&mut self, g: usize, k: usize) {
        let keeper = &self.keepers[k];
        let gateway = &mut self.gateways[g];
        let Some(disk) = &keeper.disk else { return };
        if !gateway.members.contains(&disk.id()) || gateway.phase == Phase::Gone {
            return;
        }
        self.cut(g, k);
        let gateway = &mut self.gateways[g];
        let epoch = gateway.quorum.connected(k);
        gateway.wires[k].up = Some((epoch, self.keepers[k].life));
        self.post(g);
    }

    /// The gateway hears that a connection is gone. What it sent there is still
    /// on its way.
    fn cut(&mut self, g: usize, k: usize) {
        let wire = std::mem::take(&mut self.gateways[g].wires[k]);
        if let Some((epoch, life)) = wire.up {
            self.gateways[g].quorum.disconnected(k, epoch);
            self.late.push((k, life, wire.there));
        }
    }

    /// Some of that arrives, or the rest of it never does.
    fn arrive_late(&mut self) {
        if self.late.is_empty() {
            return;
        }
        let i = self.rng.random_range(0..self.late.len());
        let gone = self.rng.random_bool(0.1);
        let (k, life, requests) = &mut self.late[i];
        let keeper = &mut self.keepers[*k];
        let disk = keeper.disk.as_mut().filter(|_| keeper.life == *life);
        match (disk, requests.pop_front()) {
            (Some(disk), Some(request)) if !gone => {
                disk.handle(&request).unwrap();
            }
            _ => {
                self.late.swap_remove(i);
            }
        }
    }

    fn post(&mut self, g: usize) {
        let gateway = &mut self.gateways[g];
        for (k, request) in gateway.quorum.take_out() {
            if gateway.wires[k].up.is_some() {
                // As it is on the wire.
                let bytes = request.encode();
                let request = Request::decode(&bytes[8..]).unwrap();
                gateway.wires[k].there.push_back(request);
            }
        }
    }

    /// A keeper does the next thing a gateway asked of it.
    fn arrive(&mut self, g: usize, k: usize) -> bool {
        let wire = &mut self.gateways[g].wires[k];
        let Some((epoch, life)) = wire.up else {
            return false;
        };
        let keeper = &mut self.keepers[k];
        let (Some(disk), true) = (&mut keeper.disk, keeper.life == life) else {
            self.cut(g, k);
            return true;
        };
        let Some(request) = wire.there.pop_front() else {
            return false;
        };
        let reply = disk.handle(&request).unwrap();
        keeper.unsaid.push((g, epoch, reply));
        true
    }

    fn commit(&mut self, k: usize) -> bool {
        let keeper = &mut self.keepers[k];
        let Some(disk) = &mut keeper.disk else {
            return false;
        };
        if keeper.unsaid.is_empty() {
            return false;
        }
        disk.commit().unwrap();
        for (g, epoch, reply) in std::mem::take(&mut keeper.unsaid) {
            let wire = &mut self.gateways[g].wires[k];
            if wire.up.is_some_and(|(now, _)| now == epoch) {
                wire.back.push_back(reply);
            }
        }
        true
    }

    fn hear(&mut self, g: usize, k: usize) -> bool {
        let gateway = &mut self.gateways[g];
        let Some((epoch, _)) = gateway.wires[k].up else {
            return false;
        };
        let Some(reply) = gateway.wires[k].back.pop_front() else {
            return false;
        };
        gateway.quorum.reply(k, epoch, reply);
        self.post(g);
        self.look(g);
        true
    }

    // The keepers.

    /// A power cut: of what was not synced, some may be there, and right.
    fn crash(&mut self, k: usize) {
        let keeper = &mut self.keepers[k];
        let Some(mut disk) = keeper.disk.take() else {
            return;
        };
        keeper.unsaid.clear();
        keeper.life += 1;
        if self.rng.random_bool(0.7) {
            disk.write().unwrap();
        }
        let (path, synced) = disk.durable();
        drop(disk);
        let mut bytes = std::fs::read(&path).unwrap();
        assert!(bytes.len() as u64 >= synced);
        let keep = self.rng.random_range(synced as usize..=bytes.len());
        match self.rng.random_range(0..3) {
            // Torn.
            0 => bytes.truncate(keep),
            // The length got there and not all of the bytes.
            1 => bytes[keep..].fill(0),
            _ => {
                for byte in &mut bytes[keep..] {
                    if self.rng.random_bool(0.2) {
                        *byte = self.rng.random();
                    }
                }
            }
        }
        std::fs::write(&path, bytes).unwrap();
        self.did("keeper crashes");
    }

    fn restart(&mut self, k: usize) {
        let keeper = &mut self.keepers[k];
        if keeper.disk.is_none() {
            keeper.disk = Some(Disk::open_with(&keeper.dir, FULL).unwrap());
        }
    }

    /// Its host is lost for good; another takes its place.
    fn replace(&mut self, k: usize) {
        let keeper = &mut self.keepers[k];
        keeper.disk = None;
        keeper.unsaid.clear();
        keeper.life += 1;
        std::fs::remove_dir_all(&keeper.dir).unwrap();
        self.restart(k);
        self.did("keepers replaced");
    }

    /// Whether one more keeper can be lost, of those the store's log is on.
    fn spare(&self) -> bool {
        let members = self.log.last().unwrap();
        let there = self.keepers.iter().filter_map(|k| k.disk.as_ref());
        let there = there.filter(|d| members.contains(&d.id()));
        there.count() > members.len() / 2 + 1
    }

    // The gateways: what `store::try_start` does, one step at a time.

    fn start_gateway(&mut self, racing: bool) {
        let members = self.log.last().unwrap().clone();
        let there = self.keepers.iter().map(|k| k.disk.as_ref());
        let found: Vec<_> = there.map(|d| d.map(|d| (d.id(), d.promised()))).collect();
        let answers = found.iter().flatten();
        let majority = answers.clone().filter(|(id, _)| members.contains(id));
        if majority.count() <= members.len() / 2 {
            return;
        }
        let changed = answers.clone().any(|(id, _)| !members.contains(id));
        if changed && found.iter().any(Option::is_none) {
            // One is new: all must be there.
            return;
        }
        let next_members = match changed {
            true => found.iter().map(|f| f.unwrap().0).collect(),
            false => members.clone(),
        };
        self.round = answers.map(|(_, b)| b.round).max().unwrap().max(self.round);
        // Two may take the same round at the same time.
        if !(racing && self.rng.random_bool(0.3)) {
            self.round += 1;
        }
        let ballot = Ballot {
            round: self.round.max(1),
            id: self.rng.random(),
        };
        self.gateways.push(Gateway {
            quorum: Quorum::new(ballot, self.n, members.len()),
            members,
            next_members,
            phase: Phase::Promise,
            knew: self.log.len(),
            wires: (0..self.n).map(|_| Wire::default()).collect(),
            settled: HashSet::new(),
            stored: HashMap::new(),
            asked: Vec::new(),
            uploads: Vec::new(),
            uploading: HashSet::new(),
        });
        self.did("gateways");
        let g = self.last();
        for k in 0..self.n {
            self.connect(g, k);
        }
    }

    /// Take a gateway that is starting a step further, if it can go.
    fn step(&mut self, g: usize) {
        let gateway = &mut self.gateways[g];
        if gateway.quorum.refused().is_some() {
            gateway.phase = Phase::Gone;
        }
        match gateway.phase {
            Phase::Promise if gateway.quorum.has_majority() => {
                let next = match gateway.members == gateway.next_members {
                    true => Phase::Serve,
                    false => Phase::Drain,
                };
                let members = gateway.members.clone();
                self.take(g, members, next);
            }
            Phase::Drain => {
                let empty = gateway.quorum.found().is_empty()
                    && gateway.quorum.tails().all(|(_, t)| t.is_empty());
                if empty {
                    let members = gateway.next_members.clone();
                    if self.take(g, members, Phase::Changed) {
                        self.change(g);
                    }
                    return;
                }
                let tails = gateway.quorum.tails().map(|(name, _)| name.clone());
                let all: Vec<String> = tails.chain(gateway.quorum.found()).collect();
                for volume in all {
                    self.settle(g, &volume);
                    self.upload(g, &volume);
                }
            }
            Phase::Changed if gateway.quorum.has_majority() => {
                gateway.phase = Phase::Serve;
                self.did("keepers taken in");
            }
            _ => {}
        }
    }

    /// Make the next `log/` object, unless somebody has.
    fn take(&mut self, g: usize, members: Vec<KeeperId>, next: Phase) -> bool {
        let gateway = &mut self.gateways[g];
        let free = gateway.knew == self.log.len();
        gateway.phase = if free { next } else { Phase::Gone };
        if free {
            gateway.knew += 1;
            self.log.push(members);
        }
        free
    }

    /// On with the new keepers, at the same ballot.
    fn change(&mut self, g: usize) {
        for k in 0..self.n {
            self.cut(g, k);
        }
        let gateway = &mut self.gateways[g];
        gateway.members = gateway.next_members.clone();
        gateway.quorum = Quorum::new(gateway.quorum.ballot(), self.n, gateway.members.len());
        gateway.settled.clear();
        gateway.stored.clear();
        gateway.uploads.clear();
        gateway.uploading.clear();
        for k in 0..self.n {
            self.connect(g, k);
        }
    }

    /// Settle a volume for whoever wants to open it, and check what he sees.
    fn settle(&mut self, g: usize, volume: &str) -> bool {
        let gateway = &mut self.gateways[g];
        if !matches!(gateway.phase, Phase::Serve | Phase::Drain) {
            return false;
        }
        let stored = gateway.stored.get(volume).copied();
        let next = gateway.quorum.settle(volume, stored);
        self.post(g);
        let gateway = &mut self.gateways[g];
        let v = self.volumes.get_mut(volume).unwrap();
        let end = v.store.keys().next_back().copied().unwrap_or(0);
        assert_eq!(end as usize, v.store.len(), "the store's copy has a gap");
        match next {
            Settle::Wait => return false,
            Settle::Stored => {
                gateway.stored.insert(volume.into(), end);
                return false;
            }
            Settle::Lost { stored, base } => {
                assert!(
                    stored < end,
                    "{volume}: the store has {end}, not {stored}, of {base}"
                );
                gateway.stored.insert(volume.into(), end);
                return false;
            }
            Settle::Ready => {}
        }
        if gateway.quorum.refused().is_some() || !gateway.settled.insert(volume.into()) {
            return true;
        }
        // Somebody may read it from here on.
        gateway.quorum.learned(volume, end);
        let tail = gateway.quorum.tail(volume).unwrap();
        let all = (1..=tail.last().max(end)).map(|n| match tail.segment(n) {
            Some(segment) => segment.to_vec(),
            None => v.store[&n].clone(),
        });
        let all: Vec<Vec<u8>> = all.collect();
        if g < v.owner {
            // One replaced long ago, whose majority was the last to hear it
            // before it was: it may be behind and must not be ahead.
            assert!(v.known.starts_with(&all), "{volume}: {g} sees too much");
            return true;
        }
        assert!(
            all.starts_with(&v.known),
            "{volume}: gateway {g} sees {} segments and lacks some of {}",
            all.len(),
            v.known.len()
        );
        // One nobody was told of may turn out to be there: the last, by the
        // last gateway that could write.
        assert!(all.len() <= v.known.len() + 1);
        if let Some(more) = all.get(v.known.len()) {
            let by = v.proposed.get(&(all.len() as u64, more.clone()));
            assert_eq!(by, Some(&v.owner), "{volume}: a segment comes from nowhere");
        }
        v.known = all;
        v.owner = g;
        true
    }

    /// A client writes.
    fn write(&mut self, g: usize, volume: &str) -> Option<u64> {
        if self.gateways[g].phase != Phase::Serve || !self.settle(g, volume) {
            return None;
        }
        self.counter += 1;
        let mut bytes = format!("{g} {volume} {}", self.counter).into_bytes();
        bytes.resize(self.rng.random_range(bytes.len()..400), b'.');
        let gateway = &mut self.gateways[g];
        let seq = gateway.quorum.tail(volume).unwrap().last() + 1;
        match gateway.quorum.propose(volume, seq, &bytes) {
            Propose::Sent => {}
            Propose::Wait => return None,
            other => panic!("{other:?}"),
        }
        let v = self.volumes.get_mut(volume).unwrap();
        v.proposed.insert((seq, bytes.clone()), g);
        gateway.asked.push((volume.into(), seq, bytes));
        self.post(g);
        self.did("writes");
        Some(seq)
    }

    /// Answer the clients whose segments are durable.
    fn look(&mut self, g: usize) {
        let gateway = &mut self.gateways[g];
        let mut answered = 0;
        gateway.asked.retain(|(volume, seq, bytes)| {
            if gateway.quorum.committed(volume).is_none_or(|c| c < *seq) {
                return true;
            }
            let v = self.volumes.get_mut(volume).unwrap();
            let i = *seq as usize - 1;
            if i == v.known.len() {
                assert_eq!(
                    v.owner, g,
                    "{volume}: a replaced gateway acknowledged {seq}"
                );
                v.known.push(bytes.clone());
            }
            assert!(v.known[i] == *bytes, "{volume}: {seq} is something else");
            answered += 1;
            false
        });
        *self.done.entry("acknowledged").or_default() += answered;
    }

    /// An object leaves for the store.
    fn upload(&mut self, g: usize, volume: &str) {
        let gateway = &mut self.gateways[g];
        if gateway.uploading.contains(volume) {
            return;
        }
        let most = self.rng.random_range(1..1500);
        if let Some((first, segments)) = gateway.quorum.to_upload(volume, most) {
            gateway.uploading.insert(volume.into());
            gateway.uploads.push(Upload {
                volume: volume.into(),
                first,
                segments,
            });
        }
    }

    /// One arrives there.
    fn stored(&mut self, g: usize) {
        let gateway = &mut self.gateways[g];
        if gateway.uploads.is_empty() {
            return;
        }
        let i = self.rng.random_range(0..gateway.uploads.len());
        let upload = gateway.uploads.swap_remove(i);
        let v = self.volumes.get_mut(&upload.volume).unwrap();
        for (n, segment) in (upload.first..).zip(&upload.segments) {
            assert!(n <= v.store.len() as u64 + 1, "the store gets a gap");
            let there = v.store.entry(n).or_insert_with(|| segment.to_vec());
            assert!(*there == **segment, "{}: two kinds of {n}", upload.volume);
        }
        let last = upload.first + upload.segments.len() as u64 - 1;
        if gateway.uploading.remove(&upload.volume) && self.rng.random_bool(0.9) {
            gateway.quorum.uploaded(&upload.volume, last);
        }
        self.post(g);
        self.did("uploads");
    }

    /// Everything that can happen without anything new failing, until nothing
    /// does.
    fn quiet(&mut self) {
        loop {
            let mut any = false;
            for g in 0..self.gateways.len() {
                for k in 0..self.n {
                    while self.arrive(g, k) {
                        any = true;
                    }
                }
            }
            for k in 0..self.n {
                any |= self.commit(k);
            }
            for g in 0..self.gateways.len() {
                for k in 0..self.n {
                    while self.hear(g, k) {
                        any = true;
                    }
                }
                self.step(g);
                any |= self.gateways[g].wires.iter().any(|w| !w.there.is_empty());
            }
            if !any {
                return;
            }
        }
    }

    /// Mend everything, start a new gateway, and see what it finds.
    fn check(&mut self) {
        for k in 0..self.n {
            self.restart(k);
        }
        for tries in 0.. {
            assert!(
                tries < 20,
                "no gateway starts: {:?}",
                self.gateways[self.last()].phase
            );
            let g = self.last();
            if self.gateways[g].phase == Phase::Gone {
                self.start_gateway(false);
            }
            let g = self.last();
            for k in 0..self.n {
                self.connect(g, k);
            }
            for _ in 0..20 {
                self.quiet();
                while !self.gateways[g].uploads.is_empty() {
                    self.stored(g);
                }
            }
            if self.gateways[g].phase == Phase::Serve {
                break;
            }
        }
        let g = self.last();
        for volume in self.volumes.keys().cloned().collect::<Vec<_>>() {
            for _ in 0..10 {
                if self.settle(g, &volume) {
                    break;
                }
                self.quiet();
            }
            assert!(self.settle(g, &volume), "{volume} does not settle");
            // And it can be written.
            let before = self.volumes[&volume].known.len();
            self.write(g, &volume).unwrap();
            self.quiet();
            assert_eq!(self.volumes[&volume].known.len(), before + 1);
        }
    }

    fn anything(&mut self) {
        let volumes: Vec<String> = self.volumes.keys().cloned().collect();
        let volume = volumes.choose(&mut self.rng).unwrap().clone();
        let k = self.rng.random_range(0..self.n);
        // Mostly the newest, and one before it as if nobody had told it.
        let back = [0, 0, 0, 0, 0, 1, 1, 2].choose(&mut self.rng).unwrap();
        let g = self.last().saturating_sub(*back);
        // Some worlds have more peace than others.
        let peace = self.rng.random_range(0..10) < self.peace;
        match self.rng.random_range(0..1000) {
            945..950 | 968..976 | 994..998 if peace => {}
            0..300 => {
                self.arrive(g, k);
            }
            300..450 => {
                self.commit(k);
            }
            450..700 => {
                self.hear(g, k);
            }
            700..850 => {
                self.write(g, &volume);
            }
            850..880 => self.upload(g, &volume),
            880..910 => self.stored(g),
            910..930 => self.step(g),
            930..945 => self.connect(g, k),
            945..950 => self.cut(g, k),
            950..956 => self.arrive_late(),
            956..965 => {
                for _ in 0..self.rng.random_range(1..5) {
                    self.gateways[g].quorum.forget_idle();
                }
            }
            965..968 => {
                let most = self.rng.random_range(0..3);
                let gateway = &mut self.gateways[g];
                gateway.quorum.shrink(most);
                let quorum = &gateway.quorum;
                gateway.settled.retain(|v| quorum.tail(v).is_some());
                gateway.stored.clear();
            }
            968..976 => self.crash(k),
            976..994 => self.restart(k),
            994..997 => self.start_gateway(true),
            997 if self.spare() => self.replace(k),
            _ => {
                self.settle(g, &volume);
            }
        }
        self.post(g);
    }
}

/// Everything at random, from seeds: what fails once fails again.
#[test]
fn nothing_acknowledged_is_lost_and_nothing_is_invented() {
    let seed = std::env::var("KEEPERS_SEED")
        .ok()
        .map(|s| s.parse().unwrap());
    let worlds = std::env::var("KEEPERS_WORLDS").map_or(60, |s| s.parse().unwrap());
    let mut done: BTreeMap<&str, u64> = BTreeMap::new();
    for seed in seed.map_or(0..worlds, |s| s..s + 1) {
        println!("seed {seed}");
        let (n, first) = [(3, 3), (3, 3), (5, 5), (5, 3)][seed as usize % 4];
        let mut world = World::new(seed, 3, n, first);
        for _ in 0..4000 {
            world.anything();
        }
        world.check();
        for (what, n) in &world.done {
            *done.entry(what).or_default() += n;
        }
    }
    println!("{done:?}");
    for what in [
        "acknowledged",
        "keeper crashes",
        "gateways",
        "keepers taken in",
        "uploads",
    ] {
        assert!(
            done.get(what).is_some_and(|n| *n > 20) || seed.is_some(),
            "{what}: {done:?}"
        );
    }
}

/// Bring a world to where its first gateway serves, with `writes` in v0.
fn serving(writes: usize) -> World {
    let mut w = World::new(1, 1, 3, 3);
    w.quiet();
    w.quiet();
    assert_eq!(w.gateways[0].phase, Phase::Serve);
    for _ in 0..3 {
        w.settle(0, "v0");
        w.quiet();
    }
    for _ in 0..writes {
        w.write(0, "v0").unwrap();
        w.quiet();
    }
    assert_eq!(w.volumes["v0"].known.len(), writes);
    w
}

fn open(w: &mut World, g: usize) {
    for _ in 0..5 {
        if w.settle(g, "v0") {
            return;
        }
        w.quiet();
    }
    panic!("it does not settle");
}

/// A segment only one keeper has is in nobody's way once a gateway that did
/// not see it has served the volume, and that keeper does not bring it back.
#[test]
fn a_segment_of_one_keeper_does_not_come_back() {
    let mut w = serving(1);
    w.write(0, "v0").unwrap();
    // Keeper 0 has it, and is away before it can say so.
    assert!(w.arrive(0, 0));
    w.keepers[0].disk.as_mut().unwrap().commit().unwrap();
    w.keepers[0].disk = None;
    w.keepers[0].life += 1;
    w.keepers[0].unsaid.clear();
    for k in 1..w.n {
        w.gateways[0].wires[k].there.clear();
    }
    w.start_gateway(false);
    w.quiet();
    open(&mut w, 1);
    assert_eq!(w.volumes["v0"].known.len(), 1);
    while !w.gateways[1].quorum.tail("v0").unwrap().is_empty() {
        w.upload(1, "v0");
        w.stored(1);
    }
    // Nothing waits, and nobody is told to forget the volume: a keeper with
    // something of it, once the others knew nothing, would be believed.
    for _ in 0..5 {
        w.gateways[1].quorum.forget_idle();
        w.gateways[1].quorum.shrink(0);
        w.post(1);
        w.quiet();
    }
    // Back, as the only one with something later. A third gateway sees it.
    w.restart(0);
    w.start_gateway(false);
    w.quiet();
    assert_eq!(w.gateways[2].phase, Phase::Serve);
    open(&mut w, 2);
    assert_eq!(w.volumes["v0"].known.len(), 1);
}

/// Two gateways take in two more keepers at once. The majorities of three and
/// of five need have nobody in common, so only one of them may do anything.
#[test]
fn two_gateways_take_in_keepers_at_once() {
    let mut w = World::new(1, 1, 5, 3);
    // As it was while there were three.
    w.gateways[0].next_members = w.gateways[0].members.clone();
    w.quiet();
    assert_eq!(w.gateways[0].phase, Phase::Serve);
    open(&mut w, 0);
    w.write(0, "v0").unwrap();
    w.quiet();
    // One is in doubt, and only keeper 0 has it.
    w.write(0, "v0").unwrap();
    assert!(w.arrive(0, 0));
    w.commit(0);
    for g in 1..=2 {
        for k in 0..3 {
            w.cut(g - 1, k);
        }
        w.start_gateway(false);
    }
    w.late.clear();
    // Keepers 1 and 2 promise the first of them; 0 and 1 the second, later,
    // which the first has not heard.
    let promise = |w: &mut World, g: usize, k: usize| {
        w.connect(g, k);
        assert!(w.arrive(g, k));
        w.commit(k);
        assert!(w.hear(g, k));
    };
    promise(&mut w, 1, 1);
    promise(&mut w, 1, 2);
    promise(&mut w, 2, 1);
    promise(&mut w, 2, 0);
    // The second is as good as done when the first carries on.
    w.step(2);
    w.step(1);
    assert_eq!(w.gateways[1].phase, Phase::Gone);
    assert_eq!(w.gateways[2].phase, Phase::Drain);
    w.check();
}

/// What a majority has is there, though nobody was told so.
#[test]
fn a_segment_a_majority_has_is_there() {
    let mut w = serving(1);
    w.write(0, "v0").unwrap();
    for k in 0..2 {
        assert!(w.arrive(0, k));
        w.commit(k);
        // The answer is lost.
        w.gateways[0].wires[k].back.clear();
    }
    w.crash(2);
    w.start_gateway(false);
    w.quiet();
    open(&mut w, 1);
    assert_eq!(w.volumes["v0"].known.len(), 2);
}

/// A replaced gateway that knows nothing of it cannot acknowledge a write.
#[test]
fn a_replaced_gateway_acknowledges_nothing() {
    let mut w = serving(1);
    w.start_gateway(false);
    // The new one is promised by two; the old one still has the third.
    for k in 0..2 {
        assert!(w.arrive(1, k));
        w.commit(k);
        assert!(w.hear(1, k));
    }
    w.write(0, "v0").unwrap();
    for k in 0..w.n {
        while w.arrive(0, k) {}
        w.commit(k);
        while w.hear(0, k) {}
    }
    assert_eq!(w.gateways[0].asked.len(), 1);
    assert!(w.gateways[0].quorum.refused().is_some());
    // It was in doubt, and the new one has decided: it is there.
    w.quiet();
    open(&mut w, 1);
    assert_eq!(w.volumes["v0"].known.len(), 2);
    assert_eq!(w.gateways[0].asked.len(), 1);
}

/// A keeper that was away is brought up to date before it counts.
#[test]
fn a_keeper_that_was_away_counts_once_it_has_everything() {
    let mut w = serving(2);
    w.crash(0);
    w.cut(0, 0);
    for _ in 0..3 {
        w.write(0, "v0").unwrap();
        w.quiet();
    }
    w.restart(0);
    w.connect(0, 0);
    w.quiet();
    // Now it and one other are all there is.
    w.crash(1);
    w.start_gateway(false);
    w.quiet();
    open(&mut w, 1);
    assert_eq!(w.volumes["v0"].known.len(), 5);
    w.write(1, "v0").unwrap();
    w.quiet();
    assert_eq!(w.volumes["v0"].known.len(), 6);
}

/// A gateway replaced while its last object is on the way to the store: the
/// object arrives after the next has made another of the same segments.
#[test]
fn an_upload_of_a_replaced_gateway_arrives_late() {
    let mut w = serving(6);
    w.upload(0, "v0");
    w.start_gateway(false);
    w.quiet();
    open(&mut w, 1);
    while w.volumes["v0"].store.len() < 6 {
        w.upload(1, "v0");
        w.stored(1);
    }
    w.quiet();
    w.stored(0);
    w.write(1, "v0").unwrap();
    w.quiet();
    w.check();
}

fn ballot(round: u64) -> Ballot {
    Ballot { round, id: [1; 16] }
}

fn append(volume: &str, seq: u64, len: usize) -> Request {
    Request::Append {
        ballot: ballot(1),
        volume: volume.into(),
        base: 0,
        seq,
        segment: Arc::new(vec![seq as u8; len]),
    }
}

/// `(base, segments)` a keeper has of a volume.
fn held(disk: &mut Disk, volume: &str) -> Option<(u64, Vec<Segment>)> {
    let ballot = disk.promised();
    let volume = volume.into();
    match disk.handle(&Request::Fetch { ballot, volume }).unwrap() {
        Reply::Fetched { held, .. } => held.map(|(_, base, segments)| (base, segments)),
        other => panic!("{other:?}"),
    }
}

fn newest_file(dir: &Path) -> PathBuf {
    let files = std::fs::read_dir(dir.join("wal")).unwrap();
    files.map(|f| f.unwrap().path()).max().unwrap()
}

/// Cut or damaged at every byte, a keeper's last file gives what was whole
/// before that, or the keeper says what it lost: never less in silence.
#[test]
fn a_file_damaged_anywhere() {
    let dir = tempfile::tempdir().unwrap();
    let at = dir.path().join("k");
    let mut disk = Disk::open(&at).unwrap();
    let mut ends = Vec::new();
    for seq in 1..=5 {
        let reply = disk.handle(&append("v", seq, 20)).unwrap();
        assert!(matches!(reply, Reply::Holds { end, .. } if end == seq));
        // The last one's sync never returned.
        if seq < 5 {
            disk.commit().unwrap();
        } else {
            disk.write().unwrap();
        }
        ends.push(newest_file(&at).metadata().unwrap().len() as usize);
    }
    drop(disk);
    let file = newest_file(&at);
    let whole = std::fs::read(&file).unwrap();
    let count = |disk: &mut Disk| held(disk, "v").map_or(0, |(_, all)| all.len());
    for cut in ends[0]..=whole.len() {
        std::fs::write(&file, &whole[..cut]).unwrap();
        let mut disk = Disk::open(&at).unwrap();
        let expected = ends.iter().filter(|end| **end <= cut).count();
        assert_eq!(count(&mut disk), expected, "cut at {cut}");
        // And it goes on from there.
        let next = append("v", expected as u64 + 1, 5);
        assert!(matches!(disk.handle(&next).unwrap(), Reply::Holds { .. }));
        disk.commit().unwrap();
        drop(disk);
        let mut disk = Disk::open(&at).unwrap();
        assert_eq!(count(&mut disk), expected + 1);
    }
    for damaged in 0..whole.len() {
        let mut bytes = whole.clone();
        bytes[damaged] ^= 0x40;
        std::fs::write(&file, &bytes).unwrap();
        match Disk::open(&at) {
            // Below what the last record says was synced.
            Err(e) => {
                assert!(damaged < ends[3], "damaged at {damaged}: {e}");
                assert!(e.to_string().contains("lost"), "{e}");
            }
            // The last two: nothing says that they had been synced.
            Ok(mut disk) => {
                assert!(damaged >= ends[2], "damaged at {damaged}");
                assert!(count(&mut disk) >= 3);
            }
        }
    }
    // A file that is gone is noticed too.
    std::fs::remove_file(&file).unwrap();
    assert!(Disk::open(&at).is_err());
}

/// Files go when nothing in them is needed, and a volume that is hardly
/// written keeps none of them.
#[test]
fn a_keeper_keeps_only_what_is_needed() {
    let dir = tempfile::tempdir().unwrap();
    let mut disk = Disk::open_with(dir.path(), 10_000).unwrap();
    disk.handle(&append("still", 1, 100)).unwrap();
    for seq in 1..=3000 {
        disk.handle(&append("busy", seq, 500)).unwrap();
        if seq % 10 == 0 {
            let trim = Request::Trim {
                ballot: ballot(1),
                volume: "busy".into(),
                upto: seq,
            };
            disk.handle(&trim).unwrap();
        }
        disk.commit().unwrap();
        assert!(disk.held().0 <= 4, "{:?} files at {seq}", disk.held());
    }
    drop(disk);
    let mut disk = Disk::open_with(dir.path(), 10_000).unwrap();
    assert_eq!(held(&mut disk, "busy"), Some((3000, Vec::new())));
    assert_eq!(held(&mut disk, "still").unwrap().1[0].len(), 100);
    // One process at a time.
    assert!(Disk::open(dir.path()).is_err());
    let forget = |volume: &str| Request::Forget {
        ballot: ballot(1),
        volume: volume.into(),
    };
    assert!(matches!(
        disk.handle(&forget("busy")).unwrap(),
        Reply::Forgotten { .. }
    ));
    assert!(matches!(
        disk.handle(&forget("still")).unwrap(),
        Reply::Holds { end: 1, .. }
    ));
    disk.commit().unwrap();
    drop(disk);
    let mut disk = Disk::open_with(dir.path(), 10_000).unwrap();
    assert_eq!(held(&mut disk, "busy"), None);
    assert!(held(&mut disk, "still").is_some());
}
