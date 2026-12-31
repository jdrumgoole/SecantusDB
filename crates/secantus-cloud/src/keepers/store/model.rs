//! A model of the log keepers' protocol whose every state can be visited.
//!
//! What decides is the code itself: the gateway's `Quorum` and `Core`, how one
//! takes over (`course`, `entries`, `members`, `without_keepers`), a keeper's
//! `decide` and `Log`, and `JoinedStore` over a store in memory. What is said again
//! here, because in the code it waits for a clock, a thread, a disk or the network,
//! names what it mirrors.
//!
//! A [`World`] is keepers, gateways, the store, everything on its way between them,
//! and what somebody has been told so far. An [`Act`] is one thing that can happen
//! next; `search` visits every world that acts lead to, up to how often a mishap
//! may happen ([`Left`]). Not here: bytes on a disk (`disk`), time, and what lies in
//! a segment.

mod search;
mod worlds;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use super::super::quorum::Tail;
use super::*;
use crate::keepers::log::{decide, Does, Log, Says};
use crate::keepers::wire::Request;

thread_local! {
    /// Whether what happens is printed.
    static TOLD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// What must never be, and is.
type Wrong = String;
/// Whether something could be done.
type Fine = std::result::Result<bool, Wrong>;

/// How often each thing may still happen.
#[derive(Clone, Copy, Debug, Default, Hash)]
struct Left {
    /// Gateways that start.
    gates: u8,
    /// Segments clients write.
    writes: u8,
    /// A keeper stops, and what it had not synced goes.
    crash: u8,
    /// A keeper's disk is lost; it is back with another.
    lose: u8,
    /// A connection breaks with what is on it.
    cut: u8,
    /// Two keepers that are down are back at each other's address.
    swap: u8,
    /// A database's process is killed and what it asked for goes on.
    kill: u8,
    /// A request of a database's process is given up and made again.
    late: u8,
    /// The store does not answer. It may do what was asked, later too.
    err: u8,
    /// Gateways that end as they should.
    end: u8,
    /// Gateways without keepers.
    plain: u8,
    /// Somebody says by hand that the keepers are lost.
    by_hand: u8,
    /// A volume is deleted.
    delete: u8,
    /// A gateway's host stops.
    die: u8,
}

/// What a world is made of.
#[derive(Clone)]
struct Rules {
    name: &'static str,
    /// The addresses keepers are at.
    hosts: usize,
    /// Which of them the first gateway is given, the second, and so on; the last
    /// of these goes for all after it.
    given: Vec<Vec<usize>>,
    /// To which store each gateway belongs, likewise, and each volume.
    gate_home: Vec<usize>,
    home: Vec<usize>,
    /// Whether the volumes were made by a gateway with keepers.
    adopted: bool,
    /// Whether the first gateway serves as the world begins.
    served: bool,
    /// What a keeper answers takes time too. Without it only questions do.
    delays: bool,
    /// Time passes: keepers are told to forget.
    idle: bool,
    /// Steps of looking a volume up are apart.
    fine: bool,
    /// Nothing else happens while a gateway starts: with that a world of many
    /// gateways is small enough. How they start beside others is seen in those
    /// with fewer.
    at_once: bool,
    /// And one starts only when those before it are gone, but for what they had
    /// sent.
    alone: bool,
    left: Left,
}

impl Rules {
    fn new(name: &'static str, hosts: usize, left: Left) -> Rules {
        Rules {
            name,
            hosts,
            given: vec![(0..hosts).collect()],
            gate_home: vec![0],
            home: vec![0],
            adopted: true,
            served: true,
            delays: false,
            idle: false,
            fine: false,
            at_once: false,
            alone: false,
            left,
        }
    }
}

fn of<T>(list: &[T], n: usize) -> &T {
    &list[n.min(list.len() - 1)]
}

fn volume_name(v: usize) -> String {
    ["v0", "v1", "v2"][v].to_owned()
}

fn volume_number(name: &str) -> usize {
    name[1..].parse().unwrap()
}

// Segments, as `segment.rs` begins them, and then which one they follow.

fn segment(writer: u32, seq: u64, after: u32) -> Segment {
    let mut bytes = b"SVSEG\x02\r\n".to_vec();
    bytes.extend_from_slice(&[0; 8]);
    bytes.extend_from_slice(&seq.to_le_bytes());
    bytes.extend_from_slice(&u128::from(writer).to_le_bytes());
    bytes.extend_from_slice(&after.to_le_bytes());
    Arc::new(bytes)
}

fn four(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

/// Who wrote it.
fn writer_of(segment: &[u8]) -> u32 {
    four(segment, 24)
}

fn after_of(segment: &[u8]) -> u32 {
    four(segment, 40)
}

fn show(all: &[Segment]) -> String {
    let all: Vec<String> = all.iter().map(|s| format!("{:x}", writer_of(s))).collect();
    all.join(" ")
}

// The store.

#[derive(Clone, Default, Hash)]
struct Bucket {
    /// `(last, first)`, or `(n, 0)` for one alone: in the order of their names.
    objects: BTreeMap<(u64, u64), Vec<Segment>>,
    /// `(place, segment and its writer)`, or `None`: done.
    marks: BTreeSet<(u64, Option<(u64, u32)>)>,
    gone: bool,
}

#[derive(Clone, Default)]
struct Bin {
    log: BTreeMap<u64, Members>,
    /// Whether it says that everything is there.
    drained: BTreeMap<u64, bool>,
    volumes: BTreeMap<usize, Bucket>,
}

impl Bucket {
    /// The segments, as whoever reads the store finds them.
    fn segments(&self) -> Vec<Segment> {
        let mut out: Vec<Segment> = Vec::new();
        for ((last, first), all) in &self.objects {
            let first = if *first == 0 { *last } else { *first };
            for (n, segment) in (first..).zip(all) {
                if n == out.len() as u64 + 1 {
                    out.push(segment.clone());
                }
            }
        }
        out
    }

    /// Create an object, unless there is one of its name.
    fn create(&mut self, first: u64, all: &[Segment]) -> bool {
        let last = first + all.len() as u64 - 1;
        let key = (last, if all.len() == 1 { 0 } else { first });
        let free = !self.objects.contains_key(&key);
        if free {
            self.objects.insert(key, all.to_vec());
        }
        free
    }

    /// The object `create` would have made.
    fn has(&self, first: u64, all: &[Segment]) -> bool {
        let last = first + all.len() as u64 - 1;
        let key = (last, if all.len() == 1 { 0 } else { first });
        self.objects.get(&key).is_some_and(|held| held == all)
    }
}

/// A store at one moment, for the code that reads one.
impl ObjectStore for Bin {
    fn create(&self, _: &str, _: &[u8]) -> Result<Created> {
        unreachable!("the model writes")
    }
    fn put(&self, _: &str, _: &[u8]) -> Result<()> {
        unreachable!("the model writes")
    }
    fn delete(&self, _: &str) -> Result<()> {
        unreachable!("the model writes")
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        if let Some(place) = key.strip_prefix(LOG) {
            return Ok(match place_of(place) {
                (at, true) => self.drained.get(&at).map(|all| match all {
                    true => EVERYTHING.to_vec(),
                    false => Vec::new(),
                }),
                (at, false) => self.log.get(&at).map(|members| {
                    let named = Named {
                        keepers: members.ids.iter().map(|id| hex(id)).collect(),
                        from: members.from,
                        round: members.round,
                    };
                    serde_json::to_vec(&named).unwrap()
                }),
            });
        }
        let (volume, rest) = key.split_once('/').unwrap();
        let Some(bucket) = self.volumes.get(&volume_number(volume)) else {
            return Ok(None);
        };
        if bucket.gone {
            return Ok(None);
        }
        if rest == "meta" {
            return Ok(Some(b"volume 1\n".to_vec()));
        }
        let found = bucket.objects.iter().find_map(|((last, first), all)| {
            let first = if *first == 0 { *last } else { *first };
            let (name, bytes) = join(volume, first, all);
            (name == key).then_some(bytes)
        });
        Ok(found)
    }

    fn get_range(&self, key: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        let whole = self.get(key)?;
        let whole = whole.ok_or_else(|| Error::NotFound(key.to_owned()))?;
        let from = (offset as usize).min(whole.len());
        Ok(whole[from..(from + len).min(whole.len())].to_vec())
    }

    fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        let mut out = BTreeSet::new();
        if prefix == LOG {
            out.insert(STORE.to_owned());
            out.extend(self.log.keys().map(|p| entry_key(*p)));
            let drained = self.drained.keys();
            out.extend(drained.map(|p| format!("{}{DRAINED}", entry_key(*p))));
        } else if let Some(volume) = prefix.strip_suffix("/seg/") {
            let bucket = &self.volumes[&volume_number(volume)];
            for ((last, first), all) in &bucket.objects {
                let first = if *first == 0 { *last } else { *first };
                out.insert(join(volume, first, all).0);
            }
            for (place, by) in &bucket.marks {
                out.insert(match by {
                    None => format!("{prefix}z{place:016x}d"),
                    Some((n, writer)) => {
                        let writer = hex(&u128::from(*writer).to_le_bytes());
                        format!("{prefix}z{place:016x}-{n:016x}-{writer}")
                    }
                });
            }
        }
        let later = |key: &String| after.is_none_or(|after| key.as_str() > after);
        Ok(out.into_iter().filter(later).take(limit).collect())
    }
}

/// The same for whoever takes a place in the log.
struct Desk(Mutex<Bin>);

impl ObjectStore for Desk {
    fn create(&self, key: &str, data: &[u8]) -> Result<Created> {
        let (place, _) = place_of(key.strip_prefix(LOG).unwrap());
        let mut bin = self.0.lock().unwrap();
        if bin.log.contains_key(&place) {
            return Ok(Created::Exists);
        }
        let named: Named = serde_json::from_slice(data).unwrap();
        assert!(named.keepers.is_empty());
        let none = Members {
            round: named.round,
            ..Members::default()
        };
        bin.log.insert(place, none);
        Ok(Created::Yes)
    }
    fn put(&self, _: &str, _: &[u8]) -> Result<()> {
        unreachable!("the model writes")
    }
    fn delete(&self, _: &str) -> Result<()> {
        unreachable!("the model writes")
    }
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.0.lock().unwrap().get(key)
    }
    fn get_range(&self, key: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.0.lock().unwrap().get_range(key, offset, len)
    }
    fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        self.0.lock().unwrap().list(prefix, after, limit)
    }
}

/// The place an object of the log is about, and whether it is the second of it.
fn place_of(name: &str) -> (u64, bool) {
    let place = name.strip_suffix(DRAINED).unwrap_or(name);
    let drained = place.len() < name.len();
    (u64::from_str_radix(place, 16).unwrap(), drained)
}

// A keeper.

/// What one has, on its disk or about to be.
#[derive(Clone, Hash)]
struct Book {
    id: u8,
    promised: Ballot,
    store: StoreId,
    logs: BTreeMap<usize, Log<Segment>>,
}

#[derive(Clone)]
struct Host {
    up: bool,
    /// What it hangs with: it takes everything and answers nothing.
    hangs: bool,
    book: Book,
    /// What its disk may still say instead, the oldest first: what was done
    /// since was answered and not synced.
    before: Vec<Book>,
}

fn keeper_id(id: u8) -> KeeperId {
    let mut out = [0; 16];
    out[0] = id;
    out
}

impl Host {
    fn new(id: u8) -> Host {
        Host {
            up: true,
            hangs: false,
            book: Book {
                id,
                promised: Ballot::default(),
                store: NO_STORE,
                logs: BTreeMap::new(),
            },
            before: Vec::new(),
        }
    }

    /// `Disk::handle` and then `Disk::commit`.
    fn handle(&mut self, request: &Request) -> Reply {
        let volume = request.volume().map(volume_number);
        let held = volume.and_then(|v| self.book.logs.get(&v));
        let held = held.map(Log::extent);
        let (takes, does, says) = decide(self.book.promised, self.book.store, held, request);
        let was = self.book.clone();
        if let (true, Some(ballot)) = (takes, request.ballot()) {
            if let Request::Promise { store, .. } = request {
                self.book.store = *store;
            }
            self.book.promised = ballot;
        }
        let logs = &mut self.book.logs;
        match (does, request) {
            (
                Does::Start,
                Request::Start {
                    ballot,
                    base,
                    segments,
                    ..
                },
            ) => {
                let log = Log {
                    ballot: *ballot,
                    base: *base,
                    segments: segments.iter().cloned().collect(),
                };
                logs.insert(volume.unwrap(), log);
            }
            (
                Does::Append,
                Request::Append {
                    ballot,
                    seq,
                    segment,
                    ..
                },
            ) => {
                let v = volume.unwrap();
                let log = logs.get_mut(&v);
                let left = match log {
                    Some(log) => log.append(*ballot, *seq, segment.clone()).err(),
                    None => Some(segment.clone()),
                };
                if let Some(segment) = left {
                    let log = Log {
                        ballot: *ballot,
                        base: seq - 1,
                        segments: [segment].into(),
                    };
                    logs.insert(v, log);
                }
            }
            (Does::Trim, Request::Trim { ballot, upto, .. }) => {
                logs.get_mut(&volume.unwrap()).unwrap().trim(*ballot, *upto);
            }
            (Does::Forget, _) => {
                logs.remove(&volume.unwrap());
            }
            _ => {}
        }
        match (takes, does) {
            (true, _) | (_, Does::Start | Does::Append) => self.before.clear(),
            (_, Does::Trim | Does::Forget) => self.before.push(was),
            _ => {}
        }
        let name = request.volume().unwrap_or_default().to_owned();
        let held = volume.and_then(|v| self.book.logs.get(&v));
        let own = held.filter(|h| Some(h.ballot) == request.ballot());
        let (ballot, store) = (self.book.promised, self.book.store);
        match says {
            Says::Seen => Reply::Seen { ballot, store },
            Says::Other => Reply::Other { store },
            Says::Refused => Reply::Refused { ballot },
            Says::Promised => {
                let all = self.book.logs.iter();
                let volumes = all.map(|(v, log)| (volume_name(*v), log.extent()));
                Reply::Promised {
                    volumes: volumes.collect(),
                }
            }
            Says::Fetched => Reply::Fetched {
                volume: name,
                held: held.map(|h| (h.ballot, h.base, h.segments.iter().cloned().collect())),
            },
            Says::Holds => match own {
                Some(held) => Reply::Holds {
                    volume: name,
                    base: held.base,
                    end: held.end(),
                },
                None => Reply::Behind { volume: name },
            },
            Says::Behind => Reply::Behind { volume: name },
            Says::Forgotten => Reply::Forgotten { volume: name },
        }
    }
}

// A gateway.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Stand {
    Down,
    Up(u64),
    /// It is gone and the gateway has not noticed.
    Broken(u64),
}

/// Requests of different volumes go one behind the other in the code. Here any
/// volume's next may be done first, which is more than can happen and makes no
/// difference to a keeper.
type Queue = Vec<Request>;

#[derive(Clone)]
struct Wire {
    /// The address at its other end.
    host: usize,
    /// Who was there when it was made.
    id: KeeperId,
    stand: Stand,
    there: Queue,
    back: VecDeque<Reply>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Phase {
    /// Waits for a majority's promise.
    Promise,
    /// Has it, and is to take its place in the log.
    Promised,
    /// The keepers change: everything goes to the store.
    Drain,
    /// It is there.
    Empty,
    /// The log is on others, who are to promise.
    Changed,
    Serve,
    /// It stops: nothing more is written.
    Ends,
    /// Everything is in the store, and it is to say so.
    Drained,
}

/// Where `Shared::look_up` is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Look {
    No,
    /// To look for marks.
    Marks,
    /// To look where the store's copy ends. Whether it was marked.
    Head(bool),
    /// To look for marks again.
    Again(u64),
    Found(u64, bool),
}

/// Where `Shared::create_segment` is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum At {
    Make,
    /// Waits until a majority has it.
    Commit,
    /// `Shared::adopt`: to be marked, to be put in the store, on its way
    /// there, to be marked for good, and to be known to a majority.
    Mark,
    Put,
    Sent,
    Done,
    Trimmed,
    /// `Shared::adopt`: made, and it was learnt already.
    Learn,
    /// There is one of its number in the store: to be known to a majority.
    Sure,
    /// Is it the same?
    Exists,
}

#[derive(Clone, Hash)]
struct Op {
    seq: u64,
    segment: Segment,
    at: At,
    /// Whoever asked for it has gone.
    orphan: bool,
    looked: bool,
}

/// What a gateway is doing about a volume, beside what its `Core` knows.
#[derive(Clone, Hash)]
struct Doing {
    /// `Shared::settle`: what it has looked up, how often, and whether it is to
    /// look again.
    stored: Option<u64>,
    looked: u8,
    head: bool,
    /// The store said that a gateway after this one has written it, as it will
    /// say to whoever asks again.
    over: bool,
    look: Look,
    /// `Shared::learn` looked it up and it was behind.
    behind: bool,
    /// What the database's process that has it open found there, or wrote.
    open: Option<Vec<Segment>>,
    ops: Vec<Op>,
}

#[derive(Clone)]
struct Gate {
    core: Core,
    home: usize,
    course: Course,
    members: Members,
    place: u64,
    phase: Phase,
    wires: Vec<Wire>,
    doing: Vec<Doing>,
    /// How many segments were written here: each is told apart.
    wrote: u32,
}

impl Gate {
    fn serves(&self) -> bool {
        self.phase == Phase::Serve
    }
}

/// A gateway without keepers.
#[derive(Clone, Hash)]
struct Plain {
    home: usize,
    upto: u64,
    /// What each volume's process has open, and a segment it is putting there.
    open: Vec<Option<Vec<Segment>>>,
    puts: Vec<Option<Segment>>,
    wrote: u32,
}

/// Something the store was asked to create.
#[derive(Clone, Hash)]
struct Order {
    kind: Kind,
    volume: usize,
    first: u64,
    segments: Vec<Segment>,
    /// Whether it was done, and made something.
    done: Option<bool>,
}

/// Who waits for the answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Kind {
    Nobody,
    Upload(usize),
    Adopt(usize),
    Plain(usize),
}

/// What somebody was told of a volume, or can have seen.
#[derive(Clone, Default, Hash)]
struct Told {
    known: Vec<Segment>,
    /// The latest gateway that served it, and how much of it was there then or
    /// came from it since.
    owner: u64,
    saw: u64,
    deleted: bool,
    /// Who made each write of a gateway, as `owner`.
    makers: BTreeMap<u32, u64>,
}

#[derive(Clone)]
struct World {
    rules: Arc<Rules>,
    left: Left,
    hosts: Vec<Host>,
    ids: u8,
    gates: Vec<Option<Gate>>,
    plains: Vec<Option<Plain>>,
    bins: Vec<Bin>,
    /// What was sent on connections that are gone, and may still arrive.
    late: Vec<(usize, Queue)>,
    orders: Vec<Order>,
    told: Vec<Told>,
}

/// Whether what `op` waits for has come.
fn waited(quorum: &Quorum, volume: &str, op: &Op) -> bool {
    match op.at {
        At::Commit => quorum.committed(volume).is_some_and(|c| c >= op.seq),
        At::Trimmed | At::Sure => quorum.trimmed(volume, op.seq),
        _ => false,
    }
}

/// The first of the requests of each volume in a queue.
fn firsts(queue: &Queue) -> Vec<usize> {
    let mut seen: Vec<Option<&str>> = Vec::new();
    let mut out = Vec::new();
    for (i, request) in queue.iter().enumerate() {
        let volume = request.volume();
        // Before a promise nothing is sent, and after it nothing waits for it.
        if volume.is_none() && i > 0 {
            break;
        }
        if !seen.contains(&volume) {
            seen.push(volume);
            out.push(i);
        }
        if volume.is_none() {
            break;
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Act {
    // Between a gateway and a keeper: `n` is which volume's request is next.
    Arrive { g: usize, l: usize, n: usize },
    Hear { g: usize, l: usize },
    Late { i: usize, n: usize },
    Cut { g: usize, l: usize },
    Notice { g: usize, l: usize },
    // Keepers. `back`: how many of the changes it had not synced are lost.
    Crash { h: usize, back: usize },
    Rise { h: usize },
    Lose { h: usize },
    Swap { a: usize, b: usize },
    // Gateways.
    Start { high: bool },
    Take { g: usize },
    Emptied { g: usize },
    Settle { g: usize, v: usize },
    Head { g: usize, v: usize },
    GiveUp { g: usize, v: usize },
    PassOver { g: usize, v: usize },
    Look { g: usize, v: usize },
    Open { g: usize, v: usize },
    Write { g: usize, v: usize },
    Op { g: usize, v: usize, n: usize },
    Again { g: usize, v: usize },
    Kill { g: usize, v: usize },
    Upload { g: usize, v: usize, count: usize },
    Idle { g: usize },
    Delete { g: usize, v: usize },
    End { g: usize },
    Die { g: usize },
    // The store.
    Land { i: usize },
    Told { i: usize },
    Fail { i: usize },
    // Gateways without keepers.
    StartPlain,
    DiePlain { p: usize },
    OpenPlain { p: usize, v: usize },
    WritePlain { p: usize, v: usize },
    ByHand,
}

impl World {
    fn new(rules: Rules) -> std::result::Result<World, Wrong> {
        let volumes = rules.home.len();
        let homes = 1 + rules.home.iter().chain(&rules.gate_home).max().unwrap();
        let mut bins = vec![Bin::default(); homes];
        for (v, home) in rules.home.iter().enumerate() {
            bins[*home].volumes.insert(v, Bucket::default());
        }
        let mut world = World {
            left: rules.left,
            hosts: (0..rules.hosts).map(|h| Host::new(h as u8 + 1)).collect(),
            ids: rules.hosts as u8,
            gates: Vec::new(),
            plains: Vec::new(),
            bins,
            late: Vec::new(),
            orders: Vec::new(),
            told: vec![Told::default(); volumes],
            rules: Arc::new(rules),
        };
        if world.rules.served {
            world.begin()?;
        }
        Ok(world)
    }

    /// The first gateway serves, and has every volume open.
    fn begin(&mut self) -> std::result::Result<(), Wrong> {
        let left = self.left;
        self.left.gates = 1;
        assert!(self.act(Act::Start { high: false })?);
        self.go_on(0)?;
        assert_eq!(self.gate(0).phase, Phase::Serve);
        for v in 0..self.rules.home.len() {
            if self.rules.home[v] == self.gate(0).home {
                if self.rules.adopted {
                    // `Shared::make`.
                    let gate = self.gates[0].as_mut().unwrap();
                    gate.core.made(&volume_name(v), 0);
                    let mark = (gate.place, None);
                    self.bucket(v).marks.insert(mark);
                }
                self.calm()?;
                assert!(self.gate(0).doing[v].open.is_some());
            }
        }
        self.left = Left {
            gates: left.gates - 1,
            ..left
        };
        Ok(())
    }

    /// Do what gateway `g` does until it serves, or can go no further.
    fn go_on(&mut self, g: usize) -> std::result::Result<(), Wrong> {
        let its = |act: &Act| match act {
            Act::Arrive { g: of, .. }
            | Act::Hear { g: of, .. }
            | Act::Take { g: of }
            | Act::Emptied { g: of }
            | Act::Settle { g: of, .. }
            | Act::Head { g: of, .. }
            | Act::Look { g: of, .. }
            | Act::Upload { g: of, .. } => *of == g,
            Act::Land { .. } => true,
            _ => false,
        };
        'on: while self.gates[g]
            .as_ref()
            .is_some_and(|gate| gate.phase != Phase::Serve)
        {
            for act in self.acts().into_iter().filter(its) {
                if self.try_act(act)? {
                    continue 'on;
                }
            }
            break;
        }
        Ok(())
    }

    fn gate(&self, g: usize) -> &Gate {
        self.gates[g].as_ref().unwrap()
    }

    fn bucket(&mut self, v: usize) -> &mut Bucket {
        let home = self.rules.home[v];
        self.bins[home].volumes.get_mut(&v).unwrap()
    }

    fn view(&self, home: usize, upto: u64) -> JoinedStore {
        JoinedStore::new(Arc::new(self.bins[home].clone()), upto)
    }

    // The network.

    /// `Core::post`, `Shared::up`: hand over what is to be sent, and connect
    /// whatever can be.
    fn post(&mut self, g: usize) {
        let Some(gate) = &mut self.gates[g] else {
            return;
        };
        for l in 0..gate.wires.len() {
            if gate.wires[l].stand != Stand::Down {
                continue;
            }
            let host = &self.hosts[gate.wires[l].host];
            let id = keeper_id(host.book.id);
            if !host.up || !gate.members.ids.contains(&id) {
                continue;
            }
            let taken = |other: &Wire| other.stand != Stand::Down && other.id == id;
            if gate.wires.iter().any(taken) {
                continue;
            }
            let epoch = gate.core.quorum.connected(l, id);
            gate.wires[l].stand = Stand::Up(epoch);
            gate.wires[l].id = id;
        }
        for (l, request) in gate.core.quorum.take_out() {
            let wire = &mut gate.wires[l];
            // To be told twice to forget is as to be told once, and time could
            // pass for ever.
            let same = |r: &&Request| r.volume() == request.volume();
            let again = matches!(request, Request::Forget { .. })
                && wire.there.iter().rfind(same) == Some(&request);
            if matches!(wire.stand, Stand::Up(_)) && !again {
                wire.there.push(request);
            }
        }
    }

    fn post_all(&mut self) {
        (0..self.gates.len()).for_each(|g| self.post(g));
    }

    /// A connection is gone, with or without what was sent on it.
    fn break_wire(&mut self, g: usize, l: usize, late: bool) {
        let wire = &mut self.gates[g].as_mut().unwrap().wires[l];
        let there = std::mem::take(&mut wire.there);
        wire.back.clear();
        if let Stand::Up(epoch) = wire.stand {
            wire.stand = Stand::Broken(epoch);
        }
        if late && !there.is_empty() {
            self.late.push((wire.host, there));
        }
    }

    fn host_down(&mut self, h: usize) {
        self.hosts[h].up = false;
        for g in 0..self.gates.len() {
            let Some(gate) = &self.gates[g] else { continue };
            let of: Vec<usize> = (0..gate.wires.len())
                .filter(|l| gate.wires[*l].host == h)
                .collect();
            for l in of {
                self.break_wire(g, l, false);
            }
        }
        self.late.retain(|(host, _)| *host != h);
    }

    fn hear(&mut self, g: usize, l: usize, reply: Reply) {
        let gate = self.gates[g].as_mut().unwrap();
        let Stand::Up(epoch) = gate.wires[l].stand else {
            return;
        };
        gate.core.quorum.reply(l, epoch, reply);
        // `LogStore::promised`.
        if gate.core.quorum.has_majority() && gate.core.quorum.refused().is_none() {
            match gate.phase {
                Phase::Promise => gate.phase = Phase::Promised,
                Phase::Changed => {
                    gate.phase = Phase::Serve;
                    gate.core.begun = true;
                }
                _ => {}
            }
        }
        self.post(g);
    }

    // Starting: `try_start`.

    /// With the keepers it is given, or, where these cannot be, those before.
    fn start(&mut self, high: bool) -> Fine {
        for with in (0..self.rules.given.len()).rev() {
            if with <= self.gates.len() && self.start_with(high, with)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn start_with(&mut self, high: bool, with: usize) -> Fine {
        let n = self.gates.len();
        let given = self.rules.given[with].clone();
        let home = *of(&self.rules.gate_home, n);
        let bin = &self.bins[home];
        let failed = |e: Error| format!("a start fails: {e}");
        let Chain { before, last, said } = chain(bin).map_err(failed)?;
        let there = given.iter().map(|h| &self.hosts[*h]);
        let there = there.map(|h| (h.up && !h.hangs).then_some(&h.book));
        let there: Vec<Option<&Book>> = there.collect();
        // `look`: every keeper is asked, and a majority of those the log is on
        // must answer; and none may have the log of another store.
        let store = store_of(home);
        if there
            .iter()
            .flatten()
            .any(|b| ![NO_STORE, store].contains(&b.store))
        {
            return Ok(false);
        }
        let found: Vec<_> = there
            .iter()
            .map(|b| b.map(|b| (keeper_id(b.id), b.promised.round)))
            .collect();
        // Of one that ended with everything in the store they may be any, if
        // all answer.
        let undrained = before.last().is_some_and(|e| !e.drained);
        let same = undrained || said.as_deref() == Some(EVERYTHING);
        let most = last.as_ref().filter(|last| same && !last.ids.is_empty());
        let most = most.is_some_and(|last| {
            let known = found.iter().flatten();
            known.filter(|(id, _)| last.ids.contains(id)).count() > last.ids.len() / 2
        });
        if !most && (undrained || found.contains(&None)) {
            return Ok(false);
        }
        let Ok(course) = course(&before, last.as_ref(), said.as_deref(), &found) else {
            return Ok(false);
        };
        let ballot = Ballot {
            round: course.round,
            id: [if high { 0x80 + n as u8 } else { 0x7f - n as u8 }; 16],
        };
        // The other way round says the same unless somebody has that round.
        let same = |b: &Ballot| b.round == ballot.round;
        let same = self.hosts.iter().any(|h| same(&h.book.promised))
            || self
                .gates
                .iter()
                .flatten()
                .any(|g| same(&g.core.quorum.ballot()));
        if high && !same {
            return Ok(false);
        }
        let known = course.known.clone();
        let quorum = Quorum::new(ballot, given.len(), known.ids.len());
        let doing = Doing {
            stored: None,
            looked: 0,
            head: false,
            over: false,
            look: Look::No,
            behind: false,
            open: None,
            ops: Vec::new(),
        };
        self.gates.push(Some(Gate {
            core: Core::new(quorum.of(store, known.from), 0),
            home,
            place: course.place,
            members: known,
            course,
            phase: Phase::Promise,
            wires: given.iter().map(|h| wire(*h)).collect(),
            doing: vec![doing; self.rules.home.len()],
            wrote: 0,
        }));
        self.post(n);
        Ok(true)
    }

    /// `take`, and what a gateway does once it has or has not.
    fn take(&mut self, g: usize) -> Fine {
        let gate = self.gates[g].as_mut().unwrap();
        if gate.phase == Phase::Drained {
            return self.say_drained(g);
        }
        let log = &mut self.bins[gate.home].log;
        let (place, members) = match gate.phase {
            Phase::Promised => (gate.place, gate.members.clone()),
            Phase::Empty => (gate.place + 1, gate.course.next.clone()),
            _ => return Ok(false),
        };
        if log.contains_key(&place) {
            self.end_gate(g);
            return Ok(true);
        }
        log.insert(place, members.clone());
        if gate.phase == Phase::Promised {
            gate.core.begun = true;
            gate.phase = match gate.course.changes {
                true => Phase::Drain,
                false => Phase::Serve,
            };
            gate.core.closing = gate.course.changes;
        } else {
            // On with the others, at the same ballot.
            let quorum = Quorum::new(
                gate.core.quorum.ballot(),
                gate.wires.len(),
                members.ids.len(),
            );
            let store = store_of(gate.home);
            gate.core = Core::new(quorum.of(store, members.from), 0);
            gate.place = place;
            gate.members = members;
            gate.phase = Phase::Changed;
            let hosts: Vec<usize> = gate.wires.iter().map(|w| w.host).collect();
            for l in 0..hosts.len() {
                self.break_wire(g, l, true);
            }
            let gate = self.gates[g].as_mut().unwrap();
            gate.wires = hosts.into_iter().map(wire).collect();
            self.all_stored(g, "the keepers change")?;
        }
        self.post(g);
        Ok(true)
    }

    /// Everything anybody was told of is in the store, as is about to be relied
    /// on.
    fn all_stored(&mut self, g: usize, why: &str) -> std::result::Result<(), Wrong> {
        let home = self.gate(g).home;
        for v in 0..self.told.len() {
            if self.rules.home[v] == home && !self.told[v].deleted {
                let (stored, known) = (self.bucket(v).segments(), &self.told[v].known);
                if !stored.starts_with(known) {
                    return Err(format!(
                        "{why}, and the store has {} of v{v} where {} is known",
                        show(&stored),
                        show(known)
                    ));
                }
            }
        }
        Ok(())
    }

    fn end_gate(&mut self, g: usize) {
        for l in 0..self.gate(g).wires.len() {
            self.break_wire(g, l, true);
        }
        self.gates[g] = None;
        for order in &mut self.orders {
            if matches!(order.kind, Kind::Upload(by) | Kind::Adopt(by) if by == g) {
                order.kind = Kind::Nobody;
            }
        }
        self.orders
            .retain(|o| o.kind != Kind::Nobody || o.done.is_none());
    }

    // Volumes.

    /// One turn of the loop in `Shared::settle`, for whoever asks: a client, or
    /// `Shared::settle_others`. Returns whether it changed anything.
    fn settle(&mut self, g: usize, v: usize) -> bool {
        let gate = self.gates[g].as_mut().unwrap();
        let doing = &mut gate.doing[v];
        if !gate.core.begun || doing.head || doing.over || gate.core.fenced(0).is_err() {
            return false;
        }
        let name = volume_name(v);
        let how = |core: &Core| {
            let settled = core.quorum.tail(&name).map(Tail::settled);
            (settled, core.quorum.is_fetching(&name))
        };
        let was = how(&gate.core);
        if was.0 == Some(true) {
            return false;
        }
        if gate.core.quorum.is_found(&name) {
            gate.core.settling.insert(name.clone());
        }
        let (next, _) = gate.core.settle(&name, doing.stored);
        doing.head = matches!(next, Settle::Stored | Settle::Lost { .. });
        let changed = doing.head || was != how(&gate.core);
        self.post(g);
        changed
    }

    /// A volume that has been settled is no longer being settled.
    fn settled(&mut self, g: usize, v: usize) {
        let gate = self.gates[g].as_mut().unwrap();
        let name = volume_name(v);
        if gate.core.quorum.tail(&name).is_some_and(Tail::settled) {
            gate.core.settling.remove(&name);
            let doing = &mut gate.doing[v];
            (doing.stored, doing.looked, doing.head) = (None, 0, false);
        }
    }

    /// `Shared::settle` asks where the store's copy ends.
    fn head(&mut self, g: usize, v: usize) -> Fine {
        let gate = self.gate(g);
        if !gate.doing[v].head {
            return Ok(false);
        }
        let name = volume_name(v);
        let head = volume::head(&self.view(gate.home, gate.place), &name);
        let gate = self.gates[g].as_mut().unwrap();
        let doing = &mut gate.doing[v];
        doing.head = false;
        match head {
            Ok(head) => {
                if doing.looked >= 2 && doing.stored == Some(head) {
                    return Err(format!(
                        "v{v}: what the keepers gave up is not in the store"
                    ));
                }
                doing.looked = (doing.looked + 1).min(2);
                doing.stored = Some(head);
            }
            // `Shared::settle_one`.
            Err(Error::NotFound(_)) => {
                gate.core.quorum.discard(&name);
                gate.core.settling.remove(&name);
                self.post(g);
            }
            // A gateway after this one has written it.
            Err(_) => (doing.stored, doing.looked, doing.over) = (None, 0, true),
        }
        Ok(true)
    }

    /// The next step of `Shared::learn` and `Shared::look_up`.
    fn look(&mut self, g: usize, v: usize) -> Fine {
        let gate = self.gate(g);
        if gate.doing[v].look == Look::No {
            return Ok(false);
        }
        let store = self.view(gate.home, gate.place);
        let (place, since) = (gate.place, gate.course.since);
        let name = volume_name(v);
        let mut look = gate.doing[v].look;
        loop {
            let next = match look {
                Look::No => return Ok(false),
                Look::Marks => store
                    .is_marked(&name, since, None)
                    .map(|m| Look::Head(m == Some(true))),
                Look::Head(marked) => volume::head(&store, &name).map(|head| match marked {
                    true => Look::Found(head, true),
                    false => Look::Again(head),
                }),
                Look::Again(head) => {
                    store
                        .is_marked(&name, since, Some(head))
                        .map(|adopted| match adopted {
                            None => Look::Marks,
                            Some(adopted) => {
                                if adopted {
                                    self.bucket(v).marks.insert((place, None));
                                }
                                Look::Found(head, adopted)
                            }
                        })
                }
                Look::Found(head, adopted) => {
                    let gate = self.gates[g].as_mut().unwrap();
                    let doing = &mut gate.doing[v];
                    let was = std::mem::take(&mut doing.behind);
                    doing.look = Look::No;
                    match gate.core.learnt(&name, head, adopted) {
                        Learnt::Behind(base) if was => {
                            return Err(format!("v{v} is at {head} in the store, and had {base}"));
                        }
                        Learnt::Behind(_) => {
                            doing.behind = true;
                            doing.look = Look::Marks;
                        }
                        // The second looks again once they are there.
                        Learnt::Known | Learnt::First(_) => {}
                    }
                    return Ok(true);
                }
            };
            match next {
                Ok(next) => look = next,
                // A gateway after this one has it.
                Err(_) => {
                    let gate = self.gates[g].as_mut().unwrap();
                    gate.doing[v].look = Look::No;
                    gate.doing[v].open = None;
                    gate.doing[v].ops.clear();
                    return Ok(true);
                }
            }
            if self.rules.fine {
                self.gates[g].as_mut().unwrap().doing[v].look = look;
                return Ok(true);
            }
        }
    }

    /// `LogStore::list` and then `get` of each, as whoever opens a volume does.
    fn open(&mut self, g: usize, v: usize) -> Fine {
        let gate = self.gate(g);
        let name = volume_name(v);
        let quorum = &gate.core.quorum;
        let Some(tail) = quorum.tail(&name).filter(|t| t.settled()) else {
            return Ok(false);
        };
        let committed = quorum.committed(&name).unwrap_or(0);
        if gate.phase != Phase::Serve
            || gate.doing[v].open.is_some()
            || committed < tail.last()
            || self.told[v].deleted
            || gate.core.fenced(0).is_err()
        {
            return Ok(false);
        }
        let store = self.view(gate.home, gate.place);
        let Ok(there) = store.list(&format!("{name}/seg/"), None, 1000) else {
            // A gateway after this one has written it.
            return Ok(false);
        };
        if (there.len() as u64) < tail.stored() {
            return Err(format!("v{v}: the store lacks what it had"));
        }
        let mut all: Vec<Segment> = Vec::new();
        for n in 1..=committed.max(there.len() as u64) {
            all.push(match tail.segment(n) {
                Some(segment) => segment.clone(),
                None => Arc::new(read(&store, v, n)?),
            });
        }
        let who = 2 * gate.place;
        self.gates[g].as_mut().unwrap().doing[v].open = Some(all.clone());
        self.seen(v, who, all)?;
        Ok(true)
    }

    /// Somebody serves this of a volume: whoever has read it may have seen all of
    /// it.
    fn seen(&mut self, v: usize, who: u64, all: Vec<Segment>) -> std::result::Result<(), Wrong> {
        let mut before = 0;
        for segment in &all {
            if after_of(segment) != before {
                return Err(format!("v{v} is a mixture: {}", show(&all)));
            }
            before = writer_of(segment);
        }
        let told = &mut self.told[v];
        if who < told.owner {
            // Replaced, and not told so. It may be behind and not ahead.
            if !told.known.starts_with(&all) {
                return Err(format!(
                    "v{v}: one that was replaced serves {} where {} is known",
                    show(&all),
                    show(&told.known)
                ));
            }
            return Ok(());
        }
        if !all.starts_with(&told.known) {
            return Err(format!(
                "v{v} is served as {} where {} is known",
                show(&all),
                show(&told.known)
            ));
        }
        // What nobody was told of, and one who served the volume did without, is
        // not to appear after that.
        for segment in &all[told.known.len()..] {
            let maker = told.makers.get(&writer_of(segment));
            if maker.is_some_and(|maker| *maker < told.owner) {
                return Err(format!(
                    "v{v}: {:x} comes back, and somebody has served the volume without",
                    writer_of(segment)
                ));
            }
        }
        told.owner = who;
        told.saw = all.len() as u64;
        told.known = all;
        Ok(())
    }

    /// Whoever wrote it is told that segment `seq` is there for good. `strict`:
    /// nobody who began to serve before may be without it.
    fn acknowledge(
        &mut self,
        v: usize,
        who: u64,
        seq: u64,
        segment: &Segment,
        strict: bool,
    ) -> std::result::Result<(), Wrong> {
        let told = &mut self.told[v];
        if strict && told.owner > who && seq > told.saw {
            return Err(format!(
                "v{v}: one that was replaced acknowledges {seq}, and the one after it has served \
                 the volume without"
            ));
        }
        let i = seq as usize - 1;
        if i == told.known.len() {
            told.known.push(segment.clone());
        }
        if told.known.get(i) != Some(segment) {
            return Err(format!(
                "v{v}: {:x} is acknowledged as {seq} of {}",
                writer_of(segment),
                show(&told.known)
            ));
        }
        if who == told.owner {
            told.saw = told.saw.max(seq);
        }
        Ok(())
    }

    fn write(&mut self, g: usize, v: usize) -> bool {
        let gate = self.gates[g].as_mut().unwrap();
        let doing = &mut gate.doing[v];
        let Some(open) = &doing.open else {
            return false;
        };
        if doing.ops.iter().any(|op| !op.orphan) {
            return false;
        }
        gate.wrote += 1;
        let writer = (g as u32 + 1) << 4 | gate.wrote;
        self.told[v].makers.insert(writer, 2 * gate.place);
        let seq = open.len() as u64 + 1;
        let after = open.last().map_or(0, |s| writer_of(s));
        doing.ops.push(Op {
            seq,
            segment: segment(writer, seq, after),
            at: At::Make,
            orphan: false,
            looked: false,
        });
        true
    }

    /// The process that has a volume open is told that somebody else writes it,
    /// or gets an error for too long.
    fn fence(&mut self, g: usize, v: usize, n: usize) {
        let doing = &mut self.gates[g].as_mut().unwrap().doing[v];
        if !doing.ops.remove(n).orphan {
            doing.open = None;
        }
    }

    /// The next step of `Shared::create_segment`, and of whoever called it.
    fn op(&mut self, g: usize, v: usize, n: usize) -> Fine {
        let name = volume_name(v);
        let mut gate = self.gates[g].as_mut().unwrap();
        let (home, place) = (gate.home, gate.place);
        let Some(op) = gate.doing[v].ops.get(n).cloned() else {
            return Ok(false);
        };
        let fenced = gate.core.fenced(0).is_err();
        let at;
        match op.at {
            At::Make => {
                if fenced {
                    self.fence(g, v, n);
                    return Ok(true);
                }
                let doing = &mut gate.doing[v];
                let settled = gate.core.quorum.tail(&name).is_some_and(Tail::settled);
                if !settled || doing.look != Look::No {
                    return Ok(false);
                }
                let next = match gate.core.knows(&name) {
                    false => Ok(Next::Learn),
                    true => gate.core.make(&name, op.seq, &op.segment),
                };
                match next {
                    Ok(Next::Learn) => {
                        doing.look = Look::Marks;
                        return match self.rules.fine {
                            true => Ok(true),
                            false => self.look(g, v),
                        };
                    }
                    Ok(Next::Adopt) => at = At::Mark,
                    Ok(Next::Sent(_)) => at = At::Commit,
                    Ok(Next::Taken) => {
                        at = match gate.core.stored(&name) >= op.seq {
                            true => At::Sure,
                            false => At::Exists,
                        };
                        gate.core.confirm(&name, op.seq);
                    }
                    Ok(Next::Full | Next::Wait) => return Ok(false),
                    Ok(Next::Gap(_)) if !op.looked => {
                        gate.core.quorum.doubt(&name);
                        doing.ops[n].looked = true;
                        return Ok(true);
                    }
                    Ok(Next::Gap(last)) => {
                        return Err(format!("v{v}: {} follows {last}", op.seq));
                    }
                    Err(Error::Corrupt(why)) => return Err(why),
                    Err(_) => {
                        self.fence(g, v, n);
                        return Ok(true);
                    }
                }
            }
            At::Sure if waited(&gate.core.quorum, &name, &op) => at = At::Exists,
            At::Commit | At::Trimmed | At::Sure => {
                if waited(&gate.core.quorum, &name, &op) {
                    return self.done(g, v, n);
                }
                if fenced {
                    self.fence(g, v, n);
                    return Ok(true);
                }
                if op.at == At::Commit {
                    return Ok(false);
                }
                if gate.core.stored(&name) >= op.seq {
                    let again = gate.core.quorum.remind(&name);
                    self.post(g);
                    return Ok(again);
                }
                match op.at {
                    At::Sure => at = At::Make,
                    _ => at = At::Learn,
                }
            }
            At::Mark => {
                let mark = (place, Some((op.seq, writer_of(&op.segment))));
                self.bucket(v).marks.insert(mark);
                at = At::Put;
            }
            At::Put => {
                self.orders.push(Order {
                    kind: Kind::Adopt(g),
                    volume: v,
                    first: op.seq,
                    segments: vec![op.segment],
                    done: None,
                });
                at = At::Sent;
            }
            At::Sent => return Ok(false),
            At::Done => {
                let known = gate.core.adopted(&name, op.seq, &Ok(Created::Yes));
                self.bucket(v).marks.insert((place, None));
                if !known && fenced {
                    self.fence(g, v, n);
                    return Ok(true);
                }
                gate = self.gates[g].as_mut().unwrap();
                gate.core.confirm(&name, op.seq);
                at = if known { At::Trimmed } else { At::Learn };
            }
            At::Learn => {
                let doing = &mut gate.doing[v];
                if fenced {
                    self.fence(g, v, n);
                    return Ok(true);
                }
                let tail = gate.core.quorum.tail(&name);
                if tail.is_none_or(|t| !t.settled()) {
                    return Ok(false);
                }
                if !gate.core.knows(&name) {
                    let looks = doing.look != Look::No;
                    doing.look = if looks { doing.look } else { Look::Marks };
                    return match (looks, self.rules.fine) {
                        (true, _) => Ok(false),
                        (_, true) => Ok(true),
                        (_, false) => self.look(g, v),
                    };
                }
                gate.core.confirm(&name, op.seq);
                at = At::Trimmed;
            }
            At::Exists => {
                // `Volume::create_once` asks what is there: `Shared::held`, and
                // then the store.
                let tail = gate.core.quorum.tail(&name);
                if tail.is_none_or(|t| !t.settled()) {
                    return Ok(false);
                }
                let held = tail.and_then(|t| t.segment(op.seq)).cloned();
                let there = match held {
                    Some(held) => {
                        if gate.core.quorum.committed(&name) < Some(op.seq) {
                            if fenced {
                                self.fence(g, v, n);
                            }
                            return Ok(fenced);
                        }
                        held
                    }
                    None => Arc::new(read(&self.view(home, place), v, op.seq)?),
                };
                if there == op.segment {
                    return self.done(g, v, n);
                }
                self.fence(g, v, n);
                return Ok(true);
            }
        }
        self.gates[g].as_mut().unwrap().doing[v].ops[n].at = at;
        self.post(g);
        Ok(true)
    }

    /// A segment is made, and whoever asked for it is told.
    fn done(&mut self, g: usize, v: usize, n: usize) -> Fine {
        let gate = self.gates[g].as_mut().unwrap();
        let op = gate.doing[v].ops.remove(n);
        if !op.orphan {
            gate.doing[v]
                .open
                .as_mut()
                .unwrap()
                .push(op.segment.clone());
            let who = 2 * gate.place;
            self.acknowledge(v, who, op.seq, &op.segment, true)?;
        }
        Ok(true)
    }

    /// `Shared::start_uploads`: an object with `count` segments.
    fn upload(&mut self, g: usize, v: usize, count: usize) -> Fine {
        let gate = self.gates[g].as_mut().unwrap();
        let name = volume_name(v);
        let state = gate.core.states.get(&name);
        if state.is_some_and(|s| s.uploading || s.broken.is_some()) {
            return Ok(false);
        }
        let one = segment(0, 0, 0).len();
        let Some((first, segments)) = gate.core.quorum.to_upload(&name, one * count) else {
            return Ok(false);
        };
        if segments.len() != count {
            return Ok(false);
        }
        gate.core.state(&name).uploading = true;
        gate.core.uploads += 1;
        let who = 2 * gate.place;
        // They are committed: nobody can be without them.
        let known = self.told[v].known.len() as u64;
        if !self.told[v].deleted {
            for (seq, segment) in (first..).zip(&segments).filter(|(seq, _)| *seq > known) {
                self.acknowledge(v, who, seq, segment, true)?;
            }
        }
        self.orders.push(Order {
            kind: Kind::Upload(g),
            volume: v,
            first,
            segments,
            done: None,
        });
        Ok(true)
    }

    /// The store does what it was asked.
    fn land(&mut self, i: usize) -> Fine {
        let Some(order) = self.orders.get(i).filter(|o| o.done.is_none()).cloned() else {
            return Ok(false);
        };
        let v = order.volume;
        let deleted = self.told[v].deleted;
        let bucket = self.bucket(v);
        let there = bucket.segments().len() as u64;
        if order.first > there + 1 && !deleted {
            return Err(format!(
                "v{v} has {there} in the store, and gets {}",
                order.first
            ));
        }
        let made = bucket.create(order.first, &order.segments);
        let all = bucket.segments();
        for ((last, first), held) in &bucket.objects {
            let first = if *first == 0 { *last } else { *first };
            if !deleted && all[first as usize - 1..*last as usize] != held[..] {
                return Err(format!(
                    "v{v} has two kinds of {first} to {last} in the store"
                ));
            }
        }
        if !deleted {
            let known = &mut self.told[v].known;
            if all.starts_with(known) {
                // One nobody was told of: whoever looks sees it.
                *known = all;
            } else if !known.starts_with(&all) {
                return Err(format!(
                    "v{v} is {} in the store where {} is known",
                    show(&all),
                    show(known)
                ));
            }
        }
        match order.kind {
            Kind::Nobody => {
                self.orders.remove(i);
            }
            _ => self.orders[i].done = Some(made),
        }
        Ok(true)
    }

    /// Whoever asked the store is answered; with `failed`, by an error.
    fn answer(&mut self, i: usize, failed: bool) -> Fine {
        let Some(order) = self.orders.get(i).cloned() else {
            return Ok(false);
        };
        if order.kind == Kind::Nobody || order.done.is_none() != failed {
            return Ok(false);
        }
        match failed {
            true => self.orders[i].kind = Kind::Nobody,
            false => drop(self.orders.remove(i)),
        }
        let v = order.volume;
        let name = volume_name(v);
        let home = self.rules.home[v];
        let bucket = &self.bins[home].volumes[&v];
        let same = order.done == Some(true) || bucket.has(order.first, &order.segments);
        let lost = || Error::Store("no answer".into());
        match order.kind {
            Kind::Nobody => {}
            // `Shared::upload`.
            Kind::Upload(g) => {
                let last = order.first + order.segments.len() as u64 - 1;
                let gate = self.gates[g].as_mut().unwrap();
                let done = if failed { Err(lost()) } else { Ok(same) };
                if !failed && !same && !self.told[v].deleted {
                    return Err(format!("v{v}: something else is in the store as {last}"));
                }
                gate.core.uploaded(&name, last, &name, done);
                self.post(g);
            }
            // `Shared::adopt`.
            Kind::Adopt(g) => {
                let gate = self.gates[g].as_mut().unwrap();
                let segment = &order.segments[0];
                let mut ops = gate.doing[v].ops.iter();
                let n = ops.position(|op| op.segment == *segment).unwrap();
                gate.doing[v].ops[n].at = match (failed, same) {
                    (true, _) => {
                        gate.core.adopted(&name, order.first, &Err(lost()));
                        At::Make
                    }
                    (false, true) => At::Done,
                    (false, false) => {
                        let exists = Ok(Created::Exists);
                        gate.core.adopted(&name, order.first, &exists);
                        At::Exists
                    }
                };
            }
            // `Volume::create_once`, on the store itself.
            Kind::Plain(p) => {
                let plain = self.plains[p].as_mut().unwrap();
                if failed {
                    return Ok(true);
                }
                plain.puts[v] = None;
                if !same {
                    plain.open[v] = None;
                    return Ok(true);
                }
                let segment = &order.segments[0];
                plain.open[v].as_mut().unwrap().push(segment.clone());
                let who = 2 * plain.upto + 1;
                self.acknowledge(v, who, order.first, segment, false)?;
            }
        }
        Ok(true)
    }

    // Gateways without keepers.

    fn end_plain(&mut self, p: usize) {
        self.plains[p] = None;
        for order in &mut self.orders {
            if order.kind == Kind::Plain(p) {
                order.kind = Kind::Nobody;
            }
        }
        let gone = |o: &Order| o.kind == Kind::Nobody && o.done.is_some();
        self.orders.retain(|o| !gone(o));
    }

    fn open_plain(&mut self, p: usize, v: usize) -> Fine {
        let plain = self.plains[p].as_ref().unwrap();
        if plain.open[v].is_some() || self.rules.home[v] != plain.home {
            return Ok(false);
        }
        let store = self.view(plain.home, plain.upto);
        let Ok(there) = store.list(&format!("{}/seg/", volume_name(v)), None, 1000) else {
            return Ok(false);
        };
        let all = (1..=there.len() as u64).map(|n| read(&store, v, n).map(Arc::new));
        let all: Vec<Segment> = all.collect::<std::result::Result<_, _>>()?;
        let who = 2 * plain.upto + 1;
        self.plains[p].as_mut().unwrap().open[v] = Some(all.clone());
        self.seen(v, who, all)?;
        Ok(true)
    }

    /// A client writes there, or what was not answered is asked again.
    fn write_plain(&mut self, p: usize, v: usize) -> bool {
        let plain = self.plains[p].as_mut().unwrap();
        let Some(open) = &plain.open[v] else {
            return false;
        };
        let seq = open.len() as u64 + 1;
        let sent = |o: &Order| o.kind == Kind::Plain(p) && o.volume == v;
        let one = match &plain.puts[v] {
            Some(_) if self.orders.iter().any(sent) => return false,
            Some(one) => one.clone(),
            None if self.left.writes == 0 => return false,
            None => {
                self.left.writes -= 1;
                plain.wrote += 1;
                let writer = (p as u32 + 9) << 4 | plain.wrote;
                segment(writer, seq, open.last().map_or(0, |s| writer_of(s)))
            }
        };
        plain.puts[v] = Some(one.clone());
        self.orders.push(Order {
            kind: Kind::Plain(p),
            volume: v,
            first: seq,
            segments: vec![one],
            done: None,
        });
        true
    }

    /// Whether one more disk can be lost: a majority of those the log is on
    /// must stay, or somebody has to say that they are lost.
    fn spare(&self, h: usize) -> bool {
        self.left.by_hand > 0 || self.most_without(self.hosts.len()) && self.most_without(h)
    }

    /// Whether, but for keeper `h`, a majority of those the log is on is there.
    fn most_without(&self, h: usize) -> bool {
        self.bins.iter().all(|bin| {
            let Some((place, last)) = bin.log.last_key_value() else {
                return true;
            };
            let others = self.hosts.iter().enumerate().filter(|(i, _)| *i != h);
            let there = others.filter(|(_, k)| last.ids.contains(&keeper_id(k.book.id)));
            let most = last.ids.is_empty() || there.count() > last.ids.len() / 2;
            most || bin.drained.contains_key(place)
        })
    }

    /// Whether a gateway can be started while keeper `h` says nothing. One that
    /// is the first with its keepers needs each of them.
    fn starts_without(&self, h: usize) -> bool {
        self.most_without(h)
            && self.bins.iter().all(|bin| {
                bin.log.last_key_value().is_some_and(|(place, last)| {
                    let others = self.hosts.iter().enumerate().filter(|(i, _)| *i != h);
                    let there = others.filter(|(_, k)| last.ids.contains(&keeper_id(k.book.id)));
                    let said = bin.drained.get(place);
                    there.count() > last.ids.len() / 2 && said.is_none_or(|all| *all)
                })
            })
    }

    /// One of the things that may happen so often happens, if it still may.
    fn spend(&mut self, what: fn(&mut Left) -> &mut u8) -> bool {
        let left = what(&mut self.left);
        let some = *left > 0;
        *left -= u8::from(some);
        some
    }

    /// Do one thing. Returns whether it could be done.
    fn act(&mut self, act: Act) -> Fine {
        let done = self.try_act(act);
        if TOLD.get() && !matches!(done, Ok(false)) {
            println!("{act:?}: {}", self.brief());
        }
        done
    }

    /// What of each volume is where, to read how it came about.
    fn brief(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        for (v, told) in self.told.iter().enumerate() {
            let bucket = &self.bins[self.rules.home[v]].volumes[&v];
            let marks: Vec<String> = bucket.marks.iter().map(|m| format!("{m:?}")).collect();
            let _ = write!(
                out,
                "v{v} known [{}] by {}, store [{}] marks {}",
                show(&told.known),
                told.owner,
                show(&bucket.segments()),
                marks.concat()
            );
            for (h, host) in self.hosts.iter().enumerate() {
                if let Some(log) = host.book.logs.get(&v) {
                    let all: Vec<Segment> = log.segments.iter().cloned().collect();
                    let _ = write!(out, "; k{h} {}+[{}]", log.base, show(&all));
                }
            }
            for (g, gate) in self.gates.iter().enumerate() {
                let Some(gate) = gate else { continue };
                let doing = &gate.doing[v];
                let ops: Vec<String> = doing
                    .ops
                    .iter()
                    .map(|op| format!("{:x} as {} {:?}", writer_of(&op.segment), op.seq, op.at))
                    .collect();
                let tail = gate.core.quorum.tail(&volume_name(v));
                let tail = tail.map(|t| (t.stored(), t.base(), t.last(), t.settled()));
                let _ = write!(
                    out,
                    "; g{g} {:?} at {} {tail:?} {ops:?}",
                    gate.phase, gate.place
                );
            }
        }
        out
    }

    fn try_act(&mut self, act: Act) -> Fine {
        match act {
            Act::Arrive { g, l, n } => {
                let wire = &mut self.gates[g].as_mut().unwrap().wires[l];
                let host = &mut self.hosts[wire.host];
                let next = firsts(&wire.there).get(n).copied();
                let (Some(i), Stand::Up(_), false) = (next, wire.stand, host.hangs) else {
                    return Ok(false);
                };
                let reply = host.handle(&wire.there.remove(i));
                match self.rules.delays {
                    true => wire.back.push_back(reply),
                    false => self.hear(g, l, reply),
                }
                (0..self.told.len()).for_each(|v| self.settled(g, v));
            }
            Act::Hear { g, l } => {
                let wire = &mut self.gates[g].as_mut().unwrap().wires[l];
                let Some(reply) = wire.back.pop_front() else {
                    return Ok(false);
                };
                self.hear(g, l, reply);
                (0..self.told.len()).for_each(|v| self.settled(g, v));
            }
            Act::Late { i, n } => {
                let (h, queue) = &mut self.late[i];
                let Some(next) = firsts(queue).get(n).copied() else {
                    return Ok(false);
                };
                if self.hosts[*h].hangs {
                    return Ok(false);
                }
                self.hosts[*h].handle(&queue.remove(next));
                if queue.is_empty() {
                    self.late.swap_remove(i);
                }
            }
            Act::Cut { g, l } => {
                let stand = self.gate(g).wires[l].stand;
                if !matches!(stand, Stand::Up(_)) || !self.spend(|l| &mut l.cut) {
                    return Ok(false);
                }
                self.break_wire(g, l, true);
            }
            Act::Notice { g, l } => {
                let gate = self.gates[g].as_mut().unwrap();
                let Stand::Broken(epoch) = gate.wires[l].stand else {
                    return Ok(false);
                };
                gate.wires[l].stand = Stand::Down;
                gate.core.quorum.disconnected(l, epoch);
                self.post(g);
            }
            Act::Crash { h, back } => {
                let host = &self.hosts[h];
                if !host.up || back > host.before.len() || !self.spend(|l| &mut l.crash) {
                    return Ok(false);
                }
                let host = &mut self.hosts[h];
                if back > 0 {
                    host.book = host.before[host.before.len() - back].clone();
                }
                host.before.clear();
                self.host_down(h);
            }
            Act::Rise { h } => {
                if self.hosts[h].up {
                    return Ok(false);
                }
                self.hosts[h].up = true;
                self.post_all();
            }
            Act::Lose { h } => {
                if !self.spare(h) || !self.spend(|l| &mut l.lose) {
                    return Ok(false);
                }
                self.host_down(h);
                self.ids += 1;
                self.hosts[h] = Host::new(self.ids);
                self.post_all();
            }
            Act::Swap { a, b } => {
                if self.hosts[a].up || self.hosts[b].up || !self.spend(|l| &mut l.swap) {
                    return Ok(false);
                }
                self.hosts.swap(a, b);
            }
            Act::Start { high } => {
                if self.left.gates == 0 || !self.start(high)? {
                    return Ok(false);
                }
                self.left.gates -= 1;
                if self.rules.alone {
                    for g in 0..self.gates.len() - 1 {
                        if self.gates[g].is_some() {
                            self.end_gate(g);
                        }
                    }
                }
                if self.rules.at_once {
                    self.go_on(self.gates.len() - 1)?;
                }
            }
            Act::Take { g } => return self.take(g),
            Act::Emptied { g } => {
                let gate = self.gates[g].as_mut().unwrap();
                let next = match gate.phase {
                    Phase::Drain => Phase::Empty,
                    Phase::Ends => Phase::Drained,
                    _ => return Ok(false),
                };
                if !gate.core.is_empty() || gate.core.fenced(0).is_err() {
                    return Ok(false);
                }
                gate.phase = next;
                gate.core.begun = false;
            }
            Act::Settle { g, v } => {
                if self.rules.home[v] != self.gate(g).home
                    && !self.gate(g).core.quorum.is_found(&volume_name(v))
                {
                    return Ok(false);
                }
                let changed = self.settle(g, v);
                self.settled(g, v);
                return Ok(changed);
            }
            Act::Head { g, v } => return self.head(g, v),
            Act::GiveUp { g, v } => {
                let name = volume_name(v);
                let settling = self.gate(g).core.settling.contains(&name);
                if !settling || !self.spend(|l| &mut l.late) {
                    return Ok(false);
                }
                let gate = self.gates[g].as_mut().unwrap();
                gate.core.settling.remove(&name);
                let doing = &mut gate.doing[v];
                (doing.stored, doing.looked, doing.head) = (None, 0, false);
            }
            Act::PassOver { g, v } => {
                let fetching = self.gate(g).core.quorum.is_fetching(&volume_name(v));
                if !fetching || !self.spend(|l| &mut l.late) {
                    return Ok(false);
                }
                let gate = self.gates[g].as_mut().unwrap();
                gate.core.quorum.pass_over(&volume_name(v));
            }
            Act::Look { g, v } => return self.look(g, v),
            Act::Open { g, v } => return self.open(g, v),
            Act::Write { g, v } => {
                if self.left.writes == 0 || !self.write(g, v) {
                    return Ok(false);
                }
                self.left.writes -= 1;
            }
            Act::Op { g, v, n } => return self.op(g, v, n),
            Act::Again { g, v } => {
                let ops = &self.gate(g).doing[v].ops;
                let waits = |op: &Op| matches!(op.at, At::Commit | At::Trimmed | At::Sure);
                let Some(n) = ops.iter().position(waits) else {
                    return Ok(false);
                };
                if !self.spend(|l| &mut l.late) {
                    return Ok(false);
                }
                self.gates[g].as_mut().unwrap().doing[v].ops[n].at = At::Make;
            }
            Act::Kill { g, v } => {
                let open = self.gate(g).doing[v].open.is_some();
                if !open || !self.spend(|l| &mut l.kill) {
                    return Ok(false);
                }
                let doing = &mut self.gates[g].as_mut().unwrap().doing[v];
                doing.open = None;
                doing.ops.iter_mut().for_each(|op| op.orphan = true);
            }
            Act::Upload { g, v, count } => return self.upload(g, v, count),
            // `Shared::run` every second or so, and `link.rs`, which asks a keeper
            // that has not been heard for as long.
            Act::Idle { g } => {
                let gate = self.gate(g);
                // That is long enough for whoever waits to see that he need not.
                let goes = |(v, op)| waited(&gate.core.quorum, &volume_name(v), op);
                let ops = gate.doing.iter().enumerate();
                if ops
                    .flat_map(|(v, d)| d.ops.iter().map(move |op| (v, op)))
                    .any(goes)
                {
                    return Ok(false);
                }
                let gate = self.gates[g].as_mut().unwrap();
                for l in 0..gate.wires.len() {
                    let (stand, host) = (gate.wires[l].stand, &mut self.hosts[gate.wires[l].host]);
                    if let (Stand::Up(epoch), false) = (stand, host.hangs) {
                        let seen = host.handle(&Request::Look);
                        gate.core.quorum.reply(l, epoch, seen);
                    }
                }
                (0..3).for_each(|_| gate.core.quorum.forget_idle());
                gate.core.quorum.shrink(0);
                self.post(g);
            }
            Act::Delete { g, v } => {
                let gate = self.gate(g);
                let name = volume_name(v);
                let state = gate.core.states.get(&name);
                if gate.phase != Phase::Serve
                    || gate.home != self.rules.home[v]
                    || !gate.doing[v].ops.is_empty()
                    || state.is_some_and(|s| s.uploading)
                    || self.told[v].deleted
                    || !self.spend(|l| &mut l.delete)
                {
                    return Ok(false);
                }
                // `Shared::discard`, and `delete`.
                let gate = self.gates[g].as_mut().unwrap();
                gate.core.quorum.discard(&name);
                gate.core.busy.remove(&name);
                gate.core.states.remove(&name);
                gate.doing[v].open = None;
                *self.bucket(v) = Bucket {
                    gone: true,
                    ..Bucket::default()
                };
                self.told[v].deleted = true;
                self.post(g);
            }
            Act::End { g } => {
                let gate = self.gate(g);
                let mut ops = gate.doing.iter().flat_map(|d| &d.ops);
                if gate.phase != Phase::Serve
                    || ops.any(|op| !op.orphan)
                    || !self.spend(|l| &mut l.end)
                {
                    return Ok(false);
                }
                let gate = self.gates[g].as_mut().unwrap();
                gate.doing.iter_mut().for_each(|d| d.open = None);
                gate.core.ended = true;
                gate.core.closing = true;
                gate.phase = Phase::Ends;
            }
            Act::Die { g } => {
                let over = self.gate(g).core.fenced(0).is_err();
                if !over && !self.spend(|l| &mut l.die) {
                    return Ok(false);
                }
                self.end_gate(g);
            }
            Act::Land { i } => {
                let done = self.land(i)?;
                if done && !self.rules.fine && self.orders.get(i).is_some_and(|o| o.done.is_some())
                {
                    return self.answer(i, false);
                }
                return Ok(done);
            }
            Act::Told { i } => return self.answer(i, false),
            Act::Fail { i } => {
                if self.left.err == 0 || !self.answer(i, true)? {
                    return Ok(false);
                }
                self.left.err -= 1;
            }
            Act::StartPlain => {
                let desk = Desk(Mutex::new(self.bins[0].clone()));
                let Ok(upto) = without_keepers(&desk) else {
                    return Ok(false);
                };
                if !self.spend(|l| &mut l.plain) {
                    return Ok(false);
                }
                self.bins[0] = desk.0.into_inner().unwrap();
                let volumes = self.told.len();
                self.plains.push(Some(Plain {
                    home: 0,
                    upto,
                    open: vec![None; volumes],
                    puts: vec![None; volumes],
                    wrote: 0,
                }));
            }
            Act::DiePlain { p } => {
                if !self.spend(|l| &mut l.die) {
                    return Ok(false);
                }
                self.end_plain(p);
            }
            Act::OpenPlain { p, v } => return self.open_plain(p, v),
            Act::WritePlain { p, v } => return Ok(self.write_plain(p, v)),
            Act::ByHand => {
                let Some((place, last)) = self.bins[0].log.last_key_value() else {
                    return Ok(false);
                };
                let place = *place;
                let there = self.hosts.iter();
                let there = there.filter(|k| last.ids.contains(&keeper_id(k.book.id)));
                if last.ids.is_empty()
                    || there.count() > last.ids.len() / 2
                    || self.bins[0].drained.contains_key(&place)
                    || self.gates.iter().any(Option::is_some)
                    || !self.spend(|l| &mut l.by_hand)
                {
                    return Ok(false);
                }
                self.bins[0].drained.insert(place, false);
                // What only the keepers had is given up.
                for v in 0..self.told.len() {
                    self.told[v].known = self.bucket(v).segments();
                }
            }
        }
        Ok(true)
    }

    /// `LogStore::finish` says that everything is in the store.
    fn say_drained(&mut self, g: usize) -> Fine {
        let (home, place) = (self.gate(g).home, self.gate(g).place);
        let last = self.bins[home].log.last_key_value().map(|(p, _)| *p);
        self.bins[home].drained.entry(place).or_insert(true);
        if last == Some(place) {
            self.all_stored(g, "a gateway says that everything is in the store")?;
        }
        self.end_gate(g);
        Ok(true)
    }

    /// Everything that may happen next. Some of it cannot: [`World::act`] says so.
    fn acts(&self) -> Vec<Act> {
        let mut out = Vec::new();
        let left = &self.left;
        let volumes = self.told.len();
        for (g, gate) in self.gates.iter().enumerate() {
            let Some(gate) = gate else { continue };
            for (l, wire) in gate.wires.iter().enumerate() {
                let up = matches!(wire.stand, Stand::Up(_));
                if up {
                    let next = 0..firsts(&wire.there).len();
                    out.extend(next.map(|n| Act::Arrive { g, l, n }));
                    if !wire.back.is_empty() {
                        out.push(Act::Hear { g, l });
                    }
                    if left.cut > 0 {
                        out.push(Act::Cut { g, l });
                    }
                }
                if matches!(wire.stand, Stand::Broken(_)) {
                    out.push(Act::Notice { g, l });
                }
            }
            match gate.phase {
                Phase::Promised | Phase::Empty | Phase::Drained => out.push(Act::Take { g }),
                Phase::Drain | Phase::Ends => out.push(Act::Emptied { g }),
                _ => {}
            }
            if left.die > 0 || gate.core.quorum.refused().is_some() {
                out.push(Act::Die { g });
            }
            if gate.phase == Phase::Serve && left.end > 0 {
                out.push(Act::End { g });
            }
            if self.rules.idle && gate.core.begun {
                out.push(Act::Idle { g });
            }
            if !gate.core.begun {
                continue;
            }
            for v in 0..volumes {
                let doing = &gate.doing[v];
                out.push(Act::Settle { g, v });
                if doing.head {
                    out.push(Act::Head { g, v });
                }
                if doing.look != Look::No {
                    out.push(Act::Look { g, v });
                }
                if doing.open.is_none() {
                    out.push(Act::Open { g, v });
                } else if left.writes > 0 {
                    out.push(Act::Write { g, v });
                }
                out.extend((0..doing.ops.len()).map(|n| Act::Op { g, v, n }));
                if left.late > 0 {
                    out.push(Act::GiveUp { g, v });
                    out.push(Act::PassOver { g, v });
                    out.push(Act::Again { g, v });
                }
                if left.kill > 0 {
                    out.push(Act::Kill { g, v });
                }
                if left.delete > 0 {
                    out.push(Act::Delete { g, v });
                }
                let waits = gate.core.quorum.tail(&volume_name(v));
                let waits = waits.map_or(0, |t| (t.last() - t.stored()) as usize);
                out.extend((1..=waits).map(|count| Act::Upload { g, v, count }));
            }
        }
        for (i, (_, queue)) in self.late.iter().enumerate() {
            out.extend((0..firsts(queue).len()).map(|n| Act::Late { i, n }));
        }
        for (i, order) in self.orders.iter().enumerate() {
            out.push(match order.done {
                None => Act::Land { i },
                Some(_) => Act::Told { i },
            });
            if left.err > 0 {
                out.push(Act::Fail { i });
            }
        }
        for (h, host) in self.hosts.iter().enumerate() {
            if !host.up {
                out.push(Act::Rise { h });
            } else if left.crash > 0 {
                out.extend((0..=host.before.len()).map(|back| Act::Crash { h, back }));
            }
            if left.lose > 0 {
                out.push(Act::Lose { h });
            }
            if left.swap > 0 {
                out.extend((0..h).map(|a| Act::Swap { a, b: h }));
            }
        }
        if left.gates > 0 {
            out.extend([Act::Start { high: false }, Act::Start { high: true }]);
        }
        if left.plain > 0 {
            out.push(Act::StartPlain);
        }
        if left.by_hand > 0 {
            out.push(Act::ByHand);
        }
        for (p, plain) in self.plains.iter().enumerate() {
            if plain.is_none() {
                continue;
            }
            if left.die > 0 {
                out.push(Act::DiePlain { p });
            }
            for v in 0..volumes {
                out.extend([Act::OpenPlain { p, v }, Act::WritePlain { p, v }]);
            }
        }
        out
    }
}

/// One segment, from the store.
fn read(store: &JoinedStore, v: usize, n: u64) -> std::result::Result<Vec<u8>, Wrong> {
    let there = store.get(&segment_key(&volume_name(v), n));
    let there = there.map_err(|e| format!("v{v}: reading {n}: {e}"))?;
    there.ok_or_else(|| format!("v{v}: {n} is not in the store"))
}

fn wire(host: usize) -> Wire {
    Wire {
        host,
        id: KeeperId::default(),
        stand: Stand::Down,
        there: Vec::new(),
        back: VecDeque::new(),
    }
}

fn store_of(home: usize) -> StoreId {
    [home as u8 + 1; 16]
}
