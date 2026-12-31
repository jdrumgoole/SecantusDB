//! The gateway's side of the log keepers' protocol, as a state machine: what
//! a keeper answered goes in, what to send to which keeper comes out. It has
//! no network, thread or clock, so that a test can choose what happens in
//! which order (`tests/keepers.rs`).
//!
//! `tasks/plan-agent-cloud.md`, "Log keepers", says what it does and why.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar};

use super::wire::{Ballot, Extent, KeeperId, Reply, Request, Segment, StoreId, NO_STORE};

/// How often a volume must be found with nothing waiting before the keepers
/// are told to forget it.
const IDLE: u8 = 3;

/// One keeper, as the gateway knows it.
#[derive(Clone, Default)]
struct Link {
    /// Counts its connections: what an earlier one still says is not heard.
    epoch: u64,
    /// Who was last at its other end.
    id: Option<KeeperId>,
    up: bool,
    /// It has promised on this connection.
    ready: bool,
    /// It was asked for segments and took long. Until it says something
    /// another that has the same is asked first.
    slow: bool,
}

/// What one keeper has of one volume.
#[derive(Clone, Debug, Default)]
struct At {
    /// The last segment sent to it at this ballot; `None` if it is to be sent a
    /// `Start`.
    sent: Option<u64>,
    /// `(base, end)` it says it holds, at this ballot.
    held: Option<(u64, u64)>,
    /// It was told to forget the volume and has.
    absent: bool,
    /// What `sent` was when it was last told to.
    told: Option<u64>,
}

/// The end of one volume: what the store may not have.
#[derive(Clone)]
pub struct Tail {
    /// Everything up to here is in the store.
    base: u64,
    /// Whether `base` is where the store's copy ends, or only no more than that.
    known: bool,
    segments: VecDeque<Segment>,
    bytes: usize,
    at: Vec<At>,
    settled: bool,
    idle: u8,
    /// Whoever waits for something about this volume.
    pub changed: Arc<Condvar>,
}

impl Tail {
    pub fn last(&self) -> u64 {
        self.base + self.segments.len() as u64
    }

    /// The number of the first segment that waits, or would.
    pub fn first(&self) -> u64 {
        self.base + 1
    }

    /// Up to where the store is known to have the volume, at least.
    pub fn stored(&self) -> u64 {
        self.base
    }

    /// Where the store's copy ends, once that has been looked up.
    pub fn base(&self) -> Option<u64> {
        self.known.then_some(self.base)
    }

    pub fn settled(&self) -> bool {
        self.settled
    }

    /// Bytes waiting for the store.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    pub fn segment(&self, seq: u64) -> Option<&Segment> {
        let i = seq.checked_sub(self.base + 1)?;
        self.segments.get(i as usize)
    }

    /// The last segment a majority holds, or the store does.
    fn committed(&self, need: usize) -> u64 {
        let mut ends: Vec<u64> = self.at.iter().filter_map(|a| Some(a.held?.1)).collect();
        ends.sort_unstable_by(|a, b| b.cmp(a));
        let end = ends.get(need - 1).copied().unwrap_or(0);
        end.max(self.base).min(self.last())
    }

    fn is_settled(&self, need: usize) -> bool {
        let last = self.last();
        let ends = self.at.iter().filter_map(|a| a.held);
        ends.filter(|(_, end)| self.segments.is_empty() || *end >= last)
            .count()
            >= need
    }
}

/// What a volume needs before it may be read.
#[derive(Debug, PartialEq, Eq)]
pub enum Settle {
    Ready,
    /// For what keepers have been asked.
    Wait,
    /// To be told where the store's copy ends.
    Stored,
    /// The store lacks what the keepers gave up because the store had it:
    /// segments after `stored` and up to `base`.
    Lost {
        stored: u64,
        base: u64,
    },
}

/// What becomes of a segment somebody wants to write.
#[derive(Debug, PartialEq, Eq)]
pub enum Propose {
    /// It was sent. It is durable once `committed` reaches it.
    Sent,
    /// It is there, the same: durable as above.
    Same,
    /// There is another of its number.
    Taken,
    /// One before it is still in doubt.
    Wait,
    /// Those before it do not exist: the last that does.
    Gap(u64),
}

#[derive(Clone)]
pub struct Quorum {
    ballot: Ballot,
    store: StoreId,
    /// What a keeper holds of a round before this is from before the log was
    /// last on these keepers. The store had everything then.
    from: u64,
    /// How many keepers hold the log.
    keepers: usize,
    need: usize,
    links: Vec<Link>,
    tails: HashMap<String, Tail>,
    /// What keepers hold of volumes nobody has settled, from their promises.
    found: HashMap<String, Vec<(usize, Extent)>>,
    /// Which keeper was asked for a volume's segments.
    fetching: HashMap<String, usize>,
    fetched: HashMap<String, (Ballot, u64, Vec<Segment>)>,
    out: Vec<(usize, Request)>,
    refused: Option<Ballot>,
    bytes: usize,
}

impl Quorum {
    /// `keepers` hold the log; there may be more `links`, to some that are
    /// none of them and never connect here.
    pub fn new(ballot: Ballot, links: usize, keepers: usize) -> Quorum {
        Quorum {
            ballot,
            store: NO_STORE,
            from: 0,
            keepers,
            need: keepers / 2 + 1,
            links: (0..links).map(|_| Link::default()).collect(),
            tails: HashMap::new(),
            found: HashMap::new(),
            fetching: HashMap::new(),
            fetched: HashMap::new(),
            out: Vec::new(),
            refused: None,
            bytes: 0,
        }
    }

    /// The log is that of `store`, and on these keepers since round `from`.
    pub fn of(self, store: StoreId, from: u64) -> Quorum {
        Quorum {
            store,
            from,
            ..self
        }
    }

    pub fn ballot(&self) -> Ballot {
        self.ballot
    }

    /// What is to be sent, and to which keeper, in this order.
    pub fn take_out(&mut self) -> Vec<(usize, Request)> {
        std::mem::take(&mut self.out)
    }

    /// The ballot of the gateway that has taken over, if one has.
    pub fn refused(&self) -> Option<Ballot> {
        self.refused
    }

    pub fn ready(&self) -> usize {
        self.links.iter().filter(|l| l.ready).count()
    }

    /// Whether a majority has promised, on connections that still stand.
    pub fn has_majority(&self) -> bool {
        self.ready() >= self.need
    }

    pub fn need(&self) -> usize {
        self.need
    }

    pub fn tail(&self, volume: &str) -> Option<&Tail> {
        self.tails.get(volume)
    }

    pub fn tails(&self) -> impl Iterator<Item = (&String, &Tail)> {
        self.tails.iter()
    }

    /// Whether keepers hold something of a volume that nobody has settled.
    pub fn is_found(&self, volume: &str) -> bool {
        self.found.contains_key(volume)
    }

    pub fn found(&self) -> Vec<String> {
        self.found.keys().cloned().collect()
    }

    /// Bytes waiting for the store, of all volumes.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn committed(&self, volume: &str) -> Option<u64> {
        self.tails.get(volume).map(|t| t.committed(self.need))
    }

    /// Have every keeper answer for a volume, also those that were told to
    /// forget it. Returns whether any had to be asked.
    pub fn remind(&mut self, volume: &str) -> bool {
        let mut any = false;
        for keeper in 0..self.links.len() {
            let at = self.tails.get_mut(volume).map(|t| &mut t.at[keeper]);
            if let Some(at) = at.filter(|at| at.absent) {
                *at = At::default();
                self.send(volume, keeper);
                any = true;
            }
        }
        any
    }

    /// Whether a majority knows that the store has a volume's segments up to
    /// `upto`, and has heard of no other gateway before it did.
    pub fn trimmed(&self, volume: &str, upto: u64) -> bool {
        let at = self.tails.get(volume).into_iter().flat_map(|t| &t.at);
        let knows = |a: &&At| a.held.is_some_and(|(base, _)| base >= upto);
        at.filter(knows).count() >= self.need
    }

    /// Wake everybody who waits for anything.
    fn all_changed(&self) {
        for tail in self.tails.values() {
            tail.changed.notify_all();
        }
    }

    // The keepers' side.

    /// A connection to a keeper stands, and `id` is at its other end. Returns its
    /// number, to be given with what is heard on it.
    pub fn connected(&mut self, keeper: usize, id: KeeperId) -> u64 {
        // One that is at another address than before is not one more, and what
        // was known of whoever was at this one is not known of him.
        for other in 0..self.links.len() {
            let was = self.links[other].id;
            if was.is_some() && (was == Some(id)) != (other == keeper) {
                self.links[other].id = None;
                self.unknown(other);
            }
        }
        self.links[keeper].id = Some(id);
        let link = &mut self.links[keeper];
        link.epoch += 1;
        link.up = true;
        link.ready = false;
        link.slow = false;
        let (ballot, store) = (self.ballot, self.store);
        self.out.push((keeper, Request::Promise { ballot, store }));
        self.links[keeper].epoch
    }

    /// Nothing is known of what a keeper has.
    fn unknown(&mut self, keeper: usize) {
        for tail in self.tails.values_mut() {
            tail.at[keeper] = At::default();
        }
        self.found.retain(|_, held| {
            held.retain(|(from, _)| *from != keeper);
            !held.is_empty()
        });
    }

    pub fn disconnected(&mut self, keeper: usize, epoch: u64) {
        let link = &mut self.links[keeper];
        if link.epoch != epoch {
            return;
        }
        link.up = false;
        link.ready = false;
        self.fetching.retain(|_, from| *from != keeper);
        self.out.retain(|(to, _)| *to != keeper);
    }

    pub fn reply(&mut self, keeper: usize, epoch: u64, reply: Reply) {
        if self.links[keeper].epoch != epoch || !self.links[keeper].up {
            return;
        }
        self.links[keeper].slow = false;
        match reply {
            // One that nobody writes to learns from this that another has
            // taken over: until it does it answers from what was.
            Reply::Seen { ballot, .. } if ballot <= self.ballot => {}
            Reply::Seen { ballot, .. } | Reply::Refused { ballot } => {
                self.refused = self.refused.max(Some(ballot));
                self.all_changed();
            }
            // It does not count.
            Reply::Other { .. } => {}
            Reply::Promised { volumes } => self.promised(keeper, volumes),
            Reply::Fetched { volume, held } => {
                if self.fetching.remove(&volume).is_some() {
                    if let Some(held) = held {
                        self.fetched.insert(volume, held);
                    }
                }
            }
            Reply::Holds { volume, base, end } => {
                let need = self.need;
                if let Some(tail) = self.tails.get_mut(&volume) {
                    let at = &mut tail.at[keeper];
                    at.held = Some((base, end));
                    at.absent = false;
                    tail.settled = tail.settled || tail.is_settled(need);
                    tail.changed.notify_all();
                    // What was on its way over a connection that broke can come
                    // after what was said over the next. If more follows, a trim
                    // does too.
                    if base < tail.base && tail.segments.is_empty() {
                        let (ballot, upto) = (self.ballot, tail.base);
                        let trim = Request::Trim {
                            ballot,
                            volume,
                            upto,
                        };
                        self.out.push((keeper, trim));
                    }
                }
            }
            Reply::Behind { volume } => {
                if let Some(tail) = self.tails.get_mut(&volume) {
                    tail.at[keeper] = At::default();
                    self.send(&volume, keeper);
                }
            }
            Reply::Forgotten { volume } => {
                if let Some(tail) = self.tails.get_mut(&volume) {
                    let at = &mut tail.at[keeper];
                    // Unless it was sent more since: it has that by now.
                    if at.sent == at.told {
                        at.held = None;
                        at.absent = true;
                    }
                }
            }
        }
    }

    fn promised(&mut self, keeper: usize, volumes: Vec<(String, Extent)>) {
        self.links[keeper].ready = true;
        self.found.retain(|_, held| {
            held.retain(|(from, _)| *from != keeper);
            !held.is_empty()
        });
        let mut has: HashMap<String, Extent> = HashMap::new();
        for (volume, extent) in volumes {
            if self.tails.contains_key(&volume) {
                has.insert(volume, extent);
            } else {
                self.found.entry(volume).or_default().push((keeper, extent));
            }
        }
        let ballot = self.ballot;
        let need = self.need;
        let mut behind = Vec::new();
        for (volume, tail) in &mut self.tails {
            let at = &mut tail.at[keeper];
            match has.get(volume) {
                Some(e) if e.ballot == ballot => {
                    *at = At {
                        sent: Some(e.end),
                        held: Some((e.base, e.end)),
                        ..At::default()
                    };
                    // It was away as the store took what it still has.
                    if e.base < tail.base {
                        let (volume, upto) = (volume.clone(), tail.base);
                        let trim = Request::Trim {
                            ballot,
                            volume,
                            upto,
                        };
                        self.out.push((keeper, trim));
                    }
                }
                // It forgot, as it was told to.
                None if at.absent => at.sent = Some(tail.base),
                _ => *at = At::default(),
            }
            tail.settled = tail.settled || tail.is_settled(need);
            behind.push(volume.clone());
        }
        for volume in behind {
            self.send(&volume, keeper);
        }
        self.all_changed();
    }

    /// Send a keeper what it was not sent yet of a volume.
    fn send(&mut self, volume: &str, keeper: usize) {
        let ballot = self.ballot;
        let Some(tail) = self.tails.get_mut(volume) else {
            return;
        };
        if !self.links[keeper].ready {
            return;
        }
        let (base, last) = (tail.base, tail.last());
        let at = &mut tail.at[keeper];
        let sent = at.sent.replace(last);
        let volume = volume.to_owned();
        let Some(sent) = sent else {
            at.absent = false;
            self.out.push((
                keeper,
                Request::Start {
                    ballot,
                    volume,
                    base,
                    segments: tail.segments.iter().cloned().collect(),
                },
            ));
            return;
        };
        at.absent &= last == base;
        for seq in sent.max(base) + 1..=last {
            self.out.push((
                keeper,
                Request::Append {
                    ballot,
                    volume: volume.clone(),
                    base,
                    seq,
                    segment: tail.segments[(seq - base - 1) as usize].clone(),
                },
            ));
        }
    }

    fn send_all(&mut self, volume: &str) {
        for keeper in 0..self.links.len() {
            self.send(volume, keeper);
        }
    }

    // The volumes' side.

    fn begin(&mut self, volume: &str, base: u64, known: bool, segments: VecDeque<Segment>) {
        self.found.remove(volume);
        self.fetching.remove(volume);
        self.fetched.remove(volume);
        let bytes = segments.iter().map(|s| s.len()).sum();
        self.bytes += bytes;
        let tail = Tail {
            base,
            known,
            segments,
            bytes,
            at: vec![At::default(); self.links.len()],
            settled: false,
            idle: 0,
            changed: Arc::default(),
        };
        self.tails.insert(volume.to_owned(), tail);
        self.send_all(volume);
    }

    /// Bring a volume to where it may be read: decide what its last segment
    /// is, and have a majority keep the decision. Ask again until it is
    /// `Ready`. `stored` is the last segment the store has, looked up since a
    /// majority promised.
    pub fn settle(&mut self, volume: &str, stored: Option<u64>) -> Settle {
        if let Some(tail) = self.tails.get(volume) {
            return if tail.settled {
                Settle::Ready
            } else {
                Settle::Wait
            };
        }
        if !self.has_majority() {
            return Settle::Wait;
        }
        // The highest log among a majority's. Of two that are the same, the one
        // that goes back further.
        let held = self.found.get(volume).into_iter().flatten();
        let held = held.filter(|(_, e)| e.ballot.round >= self.from);
        // Up to where a keeper gave up what it had, because the store has it.
        let base = held.clone().map(|(_, e)| e.base).max().unwrap_or(0);
        let best = held
            .filter(|(keeper, _)| self.links[*keeper].ready)
            .max_by_key(|(keeper, e)| {
                let quick = !self.links[*keeper].slow;
                (e.ballot, e.end, std::cmp::Reverse(e.base), quick)
            })
            .copied();
        let Some((keeper, best)) = best.filter(|(_, e)| e.end > e.base) else {
            if let Some(stored) = stored.filter(|stored| *stored < base) {
                return Settle::Lost { stored, base };
            }
            let known = stored.is_some();
            self.begin(volume, stored.unwrap_or(base), known, [].into());
            return Settle::Wait;
        };
        let Some(stored) = stored else {
            return Settle::Stored;
        };
        if best.end <= stored {
            self.begin(volume, stored, true, [].into());
            return Settle::Wait;
        }
        if stored < best.base {
            return Settle::Lost {
                stored,
                base: best.base,
            };
        }
        match self.fetched.remove(volume) {
            Some((ballot, base, segments))
                if ballot == best.ballot
                    && base <= stored
                    && base + segments.len() as u64 == best.end =>
            {
                let segments = segments.into_iter().skip((stored - base) as usize);
                self.begin(volume, stored, true, segments.collect());
            }
            _ => {
                if !self.fetching.contains_key(volume) {
                    self.fetching.insert(volume.to_owned(), keeper);
                    let (ballot, volume) = (self.ballot, volume.to_owned());
                    self.out.push((keeper, Request::Fetch { ballot, volume }));
                }
            }
        }
        Settle::Wait
    }

    /// Whoever was asked for a volume's segments takes long: ask another, if
    /// another has them.
    pub fn pass_over(&mut self, volume: &str) {
        if let Some(keeper) = self.fetching.remove(volume) {
            self.links[keeper].slow = true;
        }
    }

    /// A volume that has only just been made, and begins after segment `base`:
    /// no keeper has heard of it.
    pub fn made(&mut self, volume: &str, base: u64) {
        let absent = At {
            sent: Some(base),
            held: None,
            absent: true,
            told: None,
        };
        let tail = Tail {
            base,
            known: true,
            segments: VecDeque::new(),
            bytes: 0,
            at: vec![absent; self.links.len()],
            settled: true,
            idle: 0,
            changed: Arc::default(),
        };
        self.tails.insert(volume.to_owned(), tail);
    }

    /// The store's copy of a settled volume ends at `stored`. Returns up to
    /// where it is known to have been, if that is further: then this was looked
    /// up before that, or the store has lost something.
    pub fn learned(&mut self, volume: &str, stored: u64) -> Option<u64> {
        let tail = self.tails.get_mut(volume)?;
        if tail.known {
            // It can end further on than when that was looked up: the gateway
            // before this one may have written the volume to the store itself.
            if stored > tail.last() {
                self.uploaded(volume, stored);
            }
            return None;
        }
        if stored < tail.base {
            return Some(tail.base);
        }
        tail.known = true;
        tail.base = stored;
        tail.changed.notify_all();
        None
    }

    /// Where the store's copy ends is no longer known.
    pub fn doubt(&mut self, volume: &str) {
        if let Some(tail) = self.tails.get_mut(volume) {
            if tail.segments.is_empty() {
                tail.known = false;
            }
        }
    }

    /// Make `segment` number `seq` of a volume that is settled and whose end
    /// is known.
    pub fn propose(&mut self, volume: &str, seq: u64, segment: &[u8]) -> Propose {
        let need = self.need;
        let Some(tail) = self.tails.get_mut(volume) else {
            return Propose::Wait;
        };
        let last = tail.last();
        if seq <= last {
            return match tail.segment(seq) {
                Some(held) if ***held == *segment => Propose::Same,
                _ => Propose::Taken,
            };
        }
        if !tail.settled || !tail.known || tail.committed(need) < last {
            return Propose::Wait;
        }
        if seq > last + 1 {
            return Propose::Gap(last);
        }
        tail.segments.push_back(Arc::new(segment.to_vec()));
        tail.bytes += segment.len();
        tail.idle = 0;
        self.bytes += segment.len();
        self.send_all(volume);
        Propose::Sent
    }

    /// The first segments the store lacks, up to about `most` bytes of them:
    /// the number of the first, and all that are durable.
    pub fn to_upload(&self, volume: &str, most: usize) -> Option<(u64, Vec<Segment>)> {
        let tail = self.tails.get(volume)?;
        if !tail.settled || !tail.known {
            return None;
        }
        let count = (tail.committed(self.need) - tail.base) as usize;
        let mut bytes = 0;
        let some: Vec<Segment> = tail
            .segments
            .iter()
            .take(count)
            .take_while(|s| {
                let fits = bytes < most;
                bytes += s.len();
                fits
            })
            .cloned()
            .collect();
        (!some.is_empty()).then_some((tail.base + 1, some))
    }

    /// The store has every segment up to `upto`.
    pub fn uploaded(&mut self, volume: &str, upto: u64) {
        let ballot = self.ballot;
        let Some(tail) = self.tails.get_mut(volume) else {
            return;
        };
        let gone = upto
            .saturating_sub(tail.base)
            .min(tail.segments.len() as u64);
        let gone: usize = tail.segments.drain(..gone as usize).map(|s| s.len()).sum();
        tail.bytes -= gone;
        self.bytes -= gone;
        tail.base = tail.base.max(upto);
        for (keeper, at) in tail.at.iter().enumerate() {
            if self.links[keeper].ready && at.sent.is_some() && !at.absent {
                let volume = volume.to_owned();
                let trim = Request::Trim {
                    ballot,
                    volume,
                    upto,
                };
                self.out.push((keeper, trim));
            }
        }
        tail.changed.notify_all();
    }

    /// The volume is being deleted, and what was not in the store of it goes.
    pub fn discard(&mut self, volume: &str) {
        let end = |held: &Vec<(usize, Extent)>| held.iter().map(|(_, e)| e.end).max();
        if let Some(end) = self.found.get(volume).and_then(end) {
            self.begin(volume, end, true, [].into());
        } else if let Some(last) = self.tails.get(volume).map(Tail::last) {
            self.uploaded(volume, last);
        }
    }

    /// Called every second or so: tell the keepers to forget volumes of which
    /// nothing has waited for a while. All of them must have nothing first,
    /// or one that was away would later be the only one to have something. One
    /// there is no link to, as while the keepers change, may have something.
    pub fn forget_idle(&mut self) {
        if self.links.len() < self.keepers {
            return;
        }
        let ballot = self.ballot;
        for (volume, tail) in &mut self.tails {
            if !tail.segments.is_empty() || !tail.settled {
                tail.idle = 0;
                continue;
            }
            tail.idle = tail.idle.saturating_add(1);
            let nothing = |a: &At| a.absent || a.held.is_some_and(|(base, end)| base == end);
            if tail.idle < IDLE || !tail.at.iter().all(nothing) {
                continue;
            }
            for (keeper, at) in tail.at.iter_mut().enumerate() {
                if !at.absent && self.links[keeper].ready {
                    let volume = volume.clone();
                    at.told = at.sent;
                    self.out.push((keeper, Request::Forget { ballot, volume }));
                }
            }
        }
    }

    /// Forget, here, volumes no keeper has anything of, until no more than
    /// `most` are left. One that is written again is settled again.
    pub fn shrink(&mut self, most: usize) {
        let mut over = self.tails.len().saturating_sub(most);
        self.tails.retain(|_, tail| {
            let quiet = tail.segments.is_empty() && tail.at.iter().all(|a| a.absent);
            let goes = over > 0 && quiet && tail.idle >= IDLE;
            over -= usize::from(goes);
            !goes
        });
    }
}

/// For the model of the protocol: everything that what is here does next
/// depends on, so that two of the same are one state of it. What is of one
/// keeper stands apart, since which of them it is makes no difference.
#[cfg(test)]
impl Quorum {
    pub(super) fn hash_common(&self, volumes: &[String], into: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        let whole = (self.ballot, self.store, self.from, self.keepers, self.need);
        (whole, self.refused, self.links.len()).hash(into);
        assert!(self.out.is_empty());
        for volume in volumes {
            let tail = self.tails.get(volume);
            tail.map(|t| (t.base, t.known, &t.segments, t.settled, t.idle.min(IDLE)))
                .hash(into);
            self.fetched.get(volume).hash(into);
            self.fetching.contains_key(volume).hash(into);
        }
    }

    pub(super) fn hash_link(
        &self,
        volumes: &[String],
        keeper: usize,
        into: &mut impl std::hash::Hasher,
    ) {
        use std::hash::Hash;
        let link = &self.links[keeper];
        (link.up, link.ready, link.slow).hash(into);
        for volume in volumes {
            let at = self.tails.get(volume).map(|t| &t.at[keeper]);
            at.map(|a| (a.sent, a.held, a.absent, a.told)).hash(into);
            let found = self.found.get(volume).into_iter().flatten();
            for (_, extent) in found.filter(|(from, _)| *from == keeper) {
                extent.hash(into);
            }
            (self.fetching.get(volume) == Some(&keeper)).hash(into);
        }
    }

    pub(super) fn id_at(&self, keeper: usize) -> Option<KeeperId> {
        self.links[keeper].id
    }

    pub(super) fn is_fetching(&self, volume: &str) -> bool {
        self.fetching.contains_key(volume)
    }
}
