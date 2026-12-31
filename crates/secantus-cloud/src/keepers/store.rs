//! The object store a gateway with log keepers gives its volumes: a segment
//! is made once a majority of keepers hold it, and is read from here until the
//! store has it.
//!
//! What one volume waits for never holds up another: each has its own
//! condition, and nothing waits for a disk or the network under the lock.

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use secantus_volume as volume;
use volume::{join, Created, Error, JoinedStore, ObjectStore, Result};

use super::link::{keep, Address, Heard, Outbox};
use super::quorum::{Propose, Quorum, Settle};
use super::wire::{hex, Ballot, KeeperId, Reply, Segment, StoreId, NO_STORE};
use crate::locked;

/// The fewest keepers of which one can be lost.
pub const FEWEST: usize = 3;
/// How long one request waits for a majority, or for the store to take what is
/// before it. A volume asks again until its own patience ends.
const WAIT: Duration = Duration::from_secs(5);
/// About how much goes into one object.
const OBJECT: usize = 8 << 20;
/// What may wait for the store of one volume, and of all.
const VOLUME_WAITING: usize = 32 << 20;
const ALL_WAITING: usize = 512 << 20;
/// The longest segment taken. A volume makes none half as long; one longer than
/// a keeper takes in one message, from a database's process that is no longer
/// what it was, would end the connections that every database shares.
const LONGEST_SEGMENT: usize = 64 << 20;
const UPLOADS_AT_ONCE: usize = 64;
/// Volumes settled at once that nobody has asked for yet.
const SETTLED_AT_ONCE: usize = 8;
/// Volumes remembered that have nothing waiting.
const REMEMBERED: usize = 50_000;
/// How long one keeper may take to hand over a volume's segments before another
/// is asked.
const FETCH: Duration = Duration::from_secs(2);
/// Between looks at what no event tells of.
const LOOK: Duration = Duration::from_secs(1);
/// Between tries at an object the store did not take, at first and at most.
const AGAIN: (Duration, Duration) = (Duration::from_millis(100), Duration::from_secs(5));
/// How long a start waits for every keeper, and for a majority.
const EVERY: Duration = Duration::from_secs(1);
const TRIES: usize = 10;
const MAJORITY: Duration = Duration::from_secs(30);
/// How long an end waits for the store to have everything.
const FINISH: Duration = Duration::from_secs(30);

/// With this set to a number of microseconds, every keeper's answer is heard so
/// much later: keepers further away, measured on one machine.
const DELAY: &str = "SECANTUS_CLOUD_KEEPER_DELAY_US";

#[derive(Clone, Debug)]
pub struct Settings {
    pub keepers: Vec<Address>,
    /// How long a segment waits for others to share its object.
    pub upload_after: Duration,
}

/// What is known of a volume beside its tail.
#[derive(Clone)]
struct State {
    /// Whether nobody without keepers can write it any more, once that has been
    /// looked up.
    adopted: Option<bool>,
    /// When the first segment that waits came.
    since: Instant,
    /// Up to which segment somebody waits for the store to have it.
    wanted: u64,
    uploading: bool,
    /// After a failure: when to try again, and how long to wait after that.
    again: Option<(Instant, Duration)>,
    /// The store has something else where a segment of this volume belongs.
    broken: Option<String>,
}

impl Default for State {
    fn default() -> State {
        State {
            adopted: None,
            since: Instant::now(),
            wanted: 0,
            uploading: false,
            again: None,
            broken: None,
        }
    }
}

/// What becomes of what was looked up about a volume.
#[derive(Debug, PartialEq, Eq)]
enum Learnt {
    Known,
    /// First the segments up to this one go to the store.
    First(u64),
    /// The store is known to have had the volume up to here, which is further.
    Behind(u64),
}

/// What is next for a segment somebody wants made.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    /// To find out where the volume ends, and whether a gateway without keepers
    /// may have it open.
    Learn,
    /// To go to the store itself.
    Adopt,
    /// To wait: too much waits for the store.
    Full,
    /// To wait for those before it.
    Wait,
    /// It was sent. It is durable once `committed` reaches it. With it, whether
    /// there may be something to upload.
    Sent(bool),
    /// There is one of its number.
    Taken,
    /// Those before it do not exist: the last that does.
    Gap(u64),
}

/// What a gateway knows and decides, without a thread, a clock or the store in
/// it: `Shared` does the waiting and the asking, and so does, one step at a
/// time, the model of the protocol (`model`).
#[derive(Clone)]
struct Core {
    quorum: Quorum,
    links: Vec<Option<(KeeperId, Outbox)>>,
    states: HashMap<String, State>,
    /// Volumes with segments the store has not.
    busy: HashSet<String>,
    /// Volumes about to be made that have their mark.
    marked: HashSet<String>,
    settling: HashSet<String>,
    /// Objects refused because another gateway has taken over. Asked what is
    /// there instead, the answer is nothing, which tells a volume why.
    denied: HashSet<String>,
    uploads: usize,
    /// Its place in the log is this gateway's: before that it does nothing.
    begun: bool,
    /// Everything goes to the store at once.
    closing: bool,
    /// The gateway is ending: nothing more is written.
    ended: bool,
}

impl Core {
    fn new(quorum: Quorum, links: usize) -> Core {
        Core {
            quorum,
            links: vec![None; links],
            states: HashMap::new(),
            busy: HashSet::new(),
            marked: HashSet::new(),
            settling: HashSet::new(),
            denied: HashSet::new(),
            uploads: 0,
            begun: false,
            closing: false,
            ended: false,
        }
    }

    /// Send what the protocol wants sent. Called before the lock is let go, so
    /// that each keeper gets everything in the order it was decided.
    fn post(&mut self) {
        let waits = self.quorum.bytes();
        for (keeper, request) in self.quorum.take_out() {
            if let Some((_, out)) = &self.links[keeper] {
                out.send(request, waits);
            }
        }
    }

    /// Whether a volume has segments the store lacks, which are then to be
    /// uploaded once they are durable. Asked as soon as they are known here:
    /// whoever settles the volume may give up before that is done.
    fn note_waiting(&mut self, volume: &str) -> bool {
        let waits = self.quorum.tail(volume).is_some_and(|t| !t.is_empty());
        let new = waits && self.busy.insert(volume.to_owned());
        if new {
            self.state(volume).since = Instant::now();
        }
        new
    }

    fn fenced(&self, segment: u64) -> Result<()> {
        match self.quorum.refused() {
            None => Ok(()),
            Some(_) => Err(Error::Fenced { segment }),
        }
    }

    /// Go on settling a volume. Also says whether there is something new to
    /// upload.
    fn settle(&mut self, volume: &str, stored: Option<u64>) -> (Settle, bool) {
        let next = self.quorum.settle(volume, stored);
        (next, self.note_waiting(volume))
    }

    /// Whether it is known where the store's copy of a volume ends, and whether
    /// a gateway without keepers may have it open.
    fn knows(&self, volume: &str) -> bool {
        let ends = self.quorum.tail(volume).is_some_and(|t| t.base().is_some());
        ends && self.states.get(volume).is_some_and(|s| s.adopted.is_some())
    }

    /// Both have been looked up.
    fn learnt(&mut self, volume: &str, stored: u64, adopted: bool) -> Learnt {
        if self.knows(volume) {
            return Learnt::Known;
        }
        // Its marks are of before somebody said that everything is in the store.
        // That is so once these are, and then it is to be marked anew.
        let tail = self.quorum.tail(volume);
        if let Some(tail) = tail.filter(|t| !adopted && !t.is_empty()) {
            return Learnt::First(tail.last());
        }
        if let Some(base) = self.quorum.learned(volume, stored) {
            return Learnt::Behind(base);
        }
        self.state(volume).adopted = Some(adopted);
        Learnt::Known
    }

    /// Make a segment of a volume that is settled, or say what comes first.
    fn make(&mut self, volume: &str, seq: u64, bytes: &[u8]) -> Result<Next> {
        self.fenced(seq)?;
        if self.ended {
            return Err(Error::Store("the server is ending".into()));
        }
        let state = self.state(volume);
        if let Some(why) = &state.broken {
            return Err(Error::Corrupt(why.clone()));
        }
        match state.adopted {
            None => return Ok(Next::Learn),
            Some(true) => {}
            Some(false) => return Ok(Next::Adopt),
        }
        let Some(tail) = self.quorum.tail(volume) else {
            return Ok(Next::Learn);
        };
        if tail.last() < seq
            && (tail.bytes() >= VOLUME_WAITING || self.quorum.bytes() >= ALL_WAITING)
        {
            return Ok(Next::Full);
        }
        Ok(match self.quorum.propose(volume, seq, bytes) {
            Propose::Sent | Propose::Same => {
                let new = self.note_waiting(volume);
                let tail = self.quorum.tail(volume);
                Next::Sent(new || tail.is_some_and(|t| t.bytes() >= OBJECT))
            }
            Propose::Taken => Next::Taken,
            Propose::Wait => Next::Wait,
            Propose::Gap(last) => Next::Gap(last),
        })
    }

    /// Segment `seq` went to the store itself, and `done` is what came of it.
    /// Returns whether it is there, and known to be.
    fn adopted(&mut self, volume: &str, seq: u64, done: &Result<Created>) -> bool {
        let next = self
            .quorum
            .tail(volume)
            .is_some_and(|t| t.last() + 1 == seq);
        if !next || !matches!(done, Ok(Created::Yes)) {
            // Whatever the store was asked and did not answer may have been
            // done.
            self.quorum.doubt(volume);
            self.state(volume).adopted = None;
            return false;
        }
        self.quorum.uploaded(volume, seq);
        self.state(volume).adopted = Some(true);
        true
    }

    /// Up to where the store is known to have a volume, at least.
    fn stored(&self, volume: &str) -> u64 {
        self.quorum.tail(volume).map_or(0, |t| t.stored())
    }

    /// Ask every keeper about segment `seq` of a volume, which the store has:
    /// only a majority can say that no other gateway has taken over. That has
    /// been said once `trimmed`.
    fn confirm(&mut self, volume: &str, seq: u64) {
        let had = self.stored(volume);
        if had >= seq && !self.quorum.trimmed(volume, seq) {
            self.quorum.uploaded(volume, had);
            self.quorum.remind(volume);
        }
    }

    /// A volume was made, with its mark on it, that begins after segment `base`.
    fn made(&mut self, volume: &str, base: u64) {
        self.quorum.made(volume, base);
        self.state(volume).adopted = Some(true);
    }

    /// An object with the segments up to `last` was put in the store, or
    /// something else is there (`false`), or that failed.
    fn uploaded(&mut self, volume: &str, last: u64, key: &str, done: Result<bool>) {
        self.uploads -= 1;
        let state = self.state(volume);
        state.uploading = false;
        match done {
            Ok(true) => {
                state.again = None;
                state.since = Instant::now();
                self.quorum.uploaded(volume, last);
                if self.quorum.tail(volume).is_none_or(|t| t.is_empty()) {
                    self.busy.remove(volume);
                }
            }
            Ok(false) => {
                let why = format!("{key} is in the store already and is something else");
                log::error!("volume {volume}: {why}; its last segments stay on the log keepers");
                state.broken = Some(why);
            }
            Err(e) => {
                let pause = state.again.map_or(AGAIN.0, |(_, p)| (p * 2).min(AGAIN.1));
                state.again = Some((Instant::now() + pause, pause));
                log::error!("volume {volume}: {key} is not in the store yet: {e}");
            }
        }
    }

    /// How many volumes the store may not have all of.
    fn left(&self) -> usize {
        self.busy.len() + self.settling.len() + self.quorum.found().len()
    }

    /// Whether the store has everything, as far as a majority knows.
    fn is_empty(&self) -> bool {
        self.left() == 0 && self.uploads == 0 && self.quorum.has_majority()
    }

    fn state(&mut self, volume: &str) -> &mut State {
        if !self.states.contains_key(volume) {
            self.states.insert(volume.to_owned(), State::default());
        }
        self.states.get_mut(volume).expect("just put there")
    }
}

struct Shared {
    core: Mutex<Core>,
    /// Something changed that is no one volume's.
    changed: Condvar,
    /// There may be something to upload.
    work: Condvar,
    store: Arc<JoinedStore>,
    members: Vec<KeeperId>,
    /// This gateway's place in the store's log, and since which place only
    /// gateways with keepers have written the store.
    place: u64,
    since: u64,
    upload_after: Duration,
    taken_over: tokio::sync::watch::Sender<bool>,
    stopped: AtomicBool,
}

pub struct LogStore {
    shared: Arc<Shared>,
    links: Vec<tokio::task::JoinHandle<()>>,
}

fn segment_key(volume: &str, seq: u64) -> String {
    format!("{volume}/seg/{seq:016x}")
}

/// What a key names, of the kinds that matter here.
enum Name<'a> {
    Segment(&'a str, u64),
    Index(&'a str, u64),
    Meta(&'a str),
    /// The note in a parent that this branch exists.
    Branch(&'a str, &'a str),
    Other,
}

fn name(key: &str) -> Name<'_> {
    let number = |hex: &str| u64::from_str_radix(hex, 16).ok();
    let parts: Vec<&str> = key.split('/').collect();
    match parts[..] {
        [volume, "seg", n] if n.len() == 16 => {
            number(n).map_or(Name::Other, |n| Name::Segment(volume, n))
        }
        [volume, "idx", n] => number(n).map_or(Name::Other, |n| Name::Index(volume, u64::MAX - n)),
        [volume, "meta"] => Name::Meta(volume),
        [volume, "branch", note] => note
            .split_once('-')
            .map_or(Name::Other, |(_, child)| Name::Branch(volume, child)),
        _ => Name::Other,
    }
}

fn lost(volume: &str, stored: u64, base: u64) -> Error {
    Error::Corrupt(format!(
        "volume {volume} ends at segment {stored} in the store, and the log keepers were told \
         that it had {base}"
    ))
}

fn late(what: &str) -> Error {
    Error::Store(format!("{what}, for {} s", WAIT.as_secs()))
}

impl Heard for Shared {
    fn up(&self, keeper: usize, id: KeeperId, out: Outbox) -> std::result::Result<u64, String> {
        let mut core = locked(&self.core);
        if !self.members.contains(&id) {
            return Err(format!(
                "it is {}, which is none of this store's keepers, and does not count: its disk \
                 is another one than it was. A gateway takes it in as it starts",
                hex(&id)
            ));
        }
        let taken = |(n, link): (usize, &Option<(KeeperId, Outbox)>)| {
            n != keeper && link.as_ref().is_some_and(|(other, _)| *other == id)
        };
        if core.links.iter().enumerate().any(taken) {
            return Err(format!("it is {}, as another address is", hex(&id)));
        }
        core.links[keeper] = Some((id, out));
        let epoch = core.quorum.connected(keeper, id);
        core.post();
        Ok(epoch)
    }

    fn reply(&self, keeper: usize, epoch: u64, reply: Reply) {
        if let Reply::Other { store } = &reply {
            log::error!(
                "a log keeper has the log of another store, {}, and does not count",
                hex(store)
            );
        }
        let general = !matches!(reply, Reply::Holds { .. } | Reply::Behind { .. });
        let mut core = locked(&self.core);
        core.quorum.reply(keeper, epoch, reply);
        core.post();
        if core.quorum.refused().is_some() {
            self.taken_over.send_replace(true);
        }
        drop(core);
        if general {
            self.changed.notify_all();
        }
    }

    fn down(&self, keeper: usize, epoch: u64) {
        let mut core = locked(&self.core);
        core.links[keeper] = None;
        core.quorum.disconnected(keeper, epoch);
    }
}

impl Shared {
    fn core(&self) -> MutexGuard<'_, Core> {
        locked(&self.core)
    }

    /// Wait until something about `volume` changes, or for a while.
    fn wait<'a>(
        &self,
        core: MutexGuard<'a, Core>,
        volume: &str,
        until: Instant,
        what: &str,
    ) -> Result<MutexGuard<'a, Core>> {
        let left = until
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or_else(|| late(what))?;
        let changed = core.quorum.tail(volume).map(|t| t.changed.clone());
        let changed = changed.as_deref().unwrap_or(&self.changed);
        // Not every change tells: look now and then.
        let left = left.min(Duration::from_millis(100));
        Ok(changed
            .wait_timeout(core, left)
            .unwrap_or_else(|e| e.into_inner())
            .0)
    }

    /// Bring a volume to where it may be read and written: whatever was in
    /// doubt about its end is decided.
    fn settle(&self, volume: &str) -> Result<()> {
        let until = Instant::now() + WAIT;
        let mut stored = None;
        let mut looked = 0;
        let mut patience = Instant::now() + FETCH;
        let mut core = self.core();
        loop {
            core.fenced(0)?;
            if Instant::now() > patience {
                core.quorum.pass_over(volume);
                patience = Instant::now() + FETCH;
            }
            let (next, new) = core.settle(volume, stored);
            core.post();
            if new {
                self.work.notify_all();
            }
            match next {
                Settle::Ready => return Ok(()),
                Settle::Wait => {
                    core = self.wait(core, volume, until, "no majority of the log keepers")?;
                }
                // Looked up again if a keeper had given up more than was there:
                // the gateway before this one was still uploading.
                Settle::Stored | Settle::Lost { .. } if looked < 2 => {
                    drop(core);
                    looked += 1;
                    stored = Some(volume::head(&*self.store, volume)?);
                    core = self.core();
                }
                Settle::Stored => return Err(late("where the store's copy ends is not known")),
                Settle::Lost { stored, base } => return Err(lost(volume, stored, base)),
            }
        }
    }

    /// Settle a volume if there is anything about it to settle: one of which
    /// no keeper has anything is what the store has.
    fn settle_if_held(&self, volume: &str) -> Result<()> {
        let held = {
            let core = self.core();
            let unsettled = core.quorum.tail(volume).is_some_and(|t| !t.settled());
            unsettled || core.quorum.is_found(volume)
        };
        if held {
            self.settle(volume)?;
        }
        Ok(())
    }

    /// Find out where the store's copy of a settled volume ends, and whether
    /// a gateway without keepers may have it open.
    fn learn(&self, volume: &str) -> Result<()> {
        let mut looked = 0;
        loop {
            if self.core().knows(volume) {
                return Ok(());
            }
            let (stored, adopted) = self.look_up(volume)?;
            let learnt = self.core().learnt(volume, stored, adopted);
            let base = match learnt {
                Learnt::Known => return Ok(()),
                Learnt::First(last) => {
                    self.flush(volume, last)?;
                    continue;
                }
                Learnt::Behind(base) => base,
            };
            // It may have been looked up before the last upload.
            looked += 1;
            if looked == 2 {
                return Err(lost(volume, stored, base));
            }
        }
    }

    /// Where the store's copy of a volume ends, and whether it is out of reach
    /// of a gateway without keepers.
    fn look_up(&self, volume: &str) -> Result<(u64, bool)> {
        loop {
            if self.store.is_marked(volume, self.since, None)? == Some(true) {
                return Ok((volume::head(&*self.store, volume)?, true));
            }
            let stored = volume::head(&*self.store, volume)?;
            if let Some(adopted) = self.store.is_marked(volume, self.since, Some(stored))? {
                if adopted {
                    // The proof is a segment, which may be given up one day.
                    self.store.mark_done(volume, self.place)?;
                }
                return Ok((stored, adopted));
            }
        }
    }

    fn create_segment(&self, volume: &str, seq: u64, bytes: &[u8]) -> Result<Created> {
        if bytes.len() > LONGEST_SEGMENT {
            return Err(Error::Store(format!(
                "segment {seq} of volume {volume} has {} bytes, and the log keepers take \
                 {LONGEST_SEGMENT}",
                bytes.len()
            )));
        }
        let until = Instant::now() + WAIT;
        let mut looked = false;
        'known: loop {
            self.settle(volume)?;
            self.learn(volume)?;
            let mut core = self.core();
            loop {
                let next = core.make(volume, seq, bytes)?;
                core.post();
                match next {
                    Next::Learn => continue 'known,
                    Next::Adopt => {
                        drop(core);
                        return self.adopt(volume, seq, bytes, until);
                    }
                    Next::Full => {
                        self.work.notify_all();
                        core = self.wait(core, volume, until, "the store takes no segments")?;
                    }
                    Next::Sent(due) => {
                        if due {
                            self.work.notify_all();
                        }
                        break 'known;
                    }
                    Next::Taken => {
                        // Whoever asked may find that it is his: he made it, and
                        // was not told. Then this is his answer.
                        let stored = core.stored(volume);
                        drop(core);
                        if stored >= seq {
                            self.confirm(volume, seq, until)?;
                        }
                        return Ok(Created::Exists);
                    }
                    Next::Wait => {
                        core = self.wait(core, volume, until, "no majority of the log keepers")?;
                        if core.quorum.tail(volume).is_none_or(|t| t.base().is_none()) {
                            continue 'known;
                        }
                    }
                    Next::Gap(_) if !looked => {
                        looked = true;
                        core.quorum.doubt(volume);
                        continue 'known;
                    }
                    Next::Gap(last) => {
                        return Err(Error::Corrupt(format!(
                            "segment {seq} of volume {volume}, which ends at {last}"
                        )))
                    }
                }
            }
        }
        let mut core = self.core();
        loop {
            if core.quorum.committed(volume).is_some_and(|c| c >= seq) {
                return Ok(Created::Yes);
            }
            core.fenced(seq)?;
            core = self.wait(core, volume, until, "no majority of the log keepers has it")?;
        }
    }

    /// The first segment this gateway writes of a volume that one without
    /// keepers may have open. It goes to the store itself, which refuses that
    /// one its next; and a mark before it keeps it from opening the volume
    /// anew.
    fn adopt(&self, volume: &str, seq: u64, bytes: &[u8], until: Instant) -> Result<Created> {
        let done = (|| {
            self.store.mark_segment(volume, self.place, seq, bytes)?;
            let key = segment_key(volume, seq);
            let store = self.store.inner();
            if store.create(&key, bytes)? == Created::Exists
                && store.get(&key)?.as_deref() != Some(bytes)
            {
                return Ok(Created::Exists);
            }
            self.store.mark_done(volume, self.place)?;
            Ok(Created::Yes)
        })();
        let known = self.core().adopted(volume, seq, &done);
        if !known {
            self.core().fenced(seq)?;
            if done? == Created::Exists {
                return Ok(Created::Exists);
            }
            // Somebody else found out about it first.
            self.learn(volume)?;
        }
        self.confirm(volume, seq, until)?;
        Ok(Created::Yes)
    }

    /// Wait until a majority knows that the store has segment `seq` of a volume,
    /// and with that says that no other gateway has taken over.
    fn confirm(&self, volume: &str, seq: u64, until: Instant) -> Result<()> {
        let mut core = self.core();
        core.confirm(volume, seq);
        core.post();
        while !core.quorum.trimmed(volume, seq) {
            core.fenced(seq)?;
            // One may have been about to forget it as this began.
            if core.quorum.remind(volume) {
                core.post();
            }
            core = self.wait(core, volume, until, "no majority of the log keepers")?;
            // And then nothing was known of it any more.
            if core.stored(volume) < seq {
                drop(core);
                self.settle(volume)?;
                self.learn(volume)?;
                core = self.core();
                core.confirm(volume, seq);
                core.post();
            }
        }
        Ok(())
    }

    /// A segment the store does not have, once it is durable.
    fn held(&self, volume: &str, seq: u64) -> Result<Option<Segment>> {
        self.settle_if_held(volume)?;
        let until = Instant::now() + WAIT;
        let mut core = self.core();
        loop {
            let Some(segment) = core.quorum.tail(volume).and_then(|t| t.segment(seq)) else {
                return Ok(None);
            };
            if core.quorum.committed(volume).is_some_and(|c| c >= seq) {
                return Ok(Some(segment.clone()));
            }
            core.fenced(seq)?;
            core = self.wait(core, volume, until, "no majority of the log keepers has it")?;
        }
    }

    /// The numbers of the durable segments the store may not have. One that
    /// is on its way when this is asked is waited for: whoever sent it may be
    /// gone, and whoever asks may be about to send another.
    ///
    /// Whoever opens a volume asks this first, so it is where one is settled,
    /// even one of which no keeper has said anything.
    ///
    /// The range begins after the last segment the store is known to have.
    fn waiting(&self, volume: &str) -> Result<std::ops::Range<u64>> {
        self.settle(volume)?;
        let until = Instant::now() + WAIT;
        let mut core = self.core();
        let mut target = None;
        loop {
            let Some(tail) = core.quorum.tail(volume) else {
                return Ok(0..0);
            };
            let (first, last) = (tail.first(), tail.last());
            let target = *target.get_or_insert(last);
            let committed = core.quorum.committed(volume).unwrap_or(0);
            if committed >= target {
                return Ok(first..committed + 1);
            }
            core.fenced(last)?;
            core = self.wait(core, volume, until, "no majority of the log keepers has it")?;
        }
    }

    /// Return once the store has a volume's segments up to `upto`.
    fn flush(&self, volume: &str, upto: u64) -> Result<()> {
        self.settle_if_held(volume)?;
        let until = Instant::now() + WAIT;
        let mut core = self.core();
        loop {
            match core.quorum.tail(volume) {
                Some(tail) if !tail.is_empty() && tail.first() <= upto => {}
                _ => return Ok(()),
            }
            let state = core.state(volume);
            if let Some(why) = &state.broken {
                return Err(Error::Corrupt(why.clone()));
            }
            if state.wanted < upto {
                state.wanted = upto;
                self.work.notify_all();
            }
            core = self.wait(
                core,
                volume,
                until,
                "the store has not taken what is before it",
            )?;
        }
    }

    /// Have a volume's segments uploaded without waiting for others.
    fn hurry(&self, volume: &str) {
        let mut core = self.core();
        if let Some(last) = core.quorum.tail(volume).map(|t| t.last()) {
            let state = core.state(volume);
            state.wanted = state.wanted.max(last);
            self.work.notify_all();
        }
    }

    /// A volume is made with its mark on it: no gateway without keepers ever
    /// opens it.
    fn make(&self, volume: &str, key: &str, meta: &[u8]) -> Result<Created> {
        let marked = self.core().marked.remove(volume);
        let place = self.place;
        let made = std::thread::scope(|s| {
            let mark = (!marked).then(|| s.spawn(|| self.store.mark_done(volume, place)));
            let made = self.store.create(key, meta);
            if let Some(mark) = mark {
                mark.join()
                    .unwrap_or_else(|_| Err(Error::Store("marking a volume panicked".into())))?;
            }
            made
        })?;
        if made == Created::Yes {
            let text = String::from_utf8_lossy(meta);
            let at = text
                .lines()
                .find_map(|l| l.strip_prefix("at ")?.parse().ok());
            self.core().made(volume, at.unwrap_or(0));
        }
        Ok(made)
    }

    fn upload(&self, volume: &str, first: u64, segments: &[Segment]) {
        let last = first + segments.len() as u64 - 1;
        let (key, bytes) = join(volume, first, segments);
        let store = self.store.inner();
        let done = store.create(&key, &bytes).and_then(|made| {
            // Made by an earlier try whose answer was lost, or by the gateway
            // before this one: then it is the same.
            Ok(made == Created::Yes || store.get(&key)?.as_deref() == Some(&bytes[..]))
        });
        let mut core = self.core();
        core.uploaded(volume, last, &key, done);
        core.post();
        if let Some(tail) = core.quorum.tail(volume) {
            tail.changed.notify_all();
        }
        self.work.notify_all();
        self.changed.notify_all();
    }

    /// The thread that decides what is uploaded when.
    fn run(self: Arc<Self>) {
        let mut core = self.core();
        let mut look = Instant::now();
        while !self.stopped.load(Ordering::SeqCst) {
            let now = Instant::now();
            if now >= look {
                look = now + LOOK;
                core.quorum.forget_idle();
                core.quorum.shrink(REMEMBERED);
                if core.states.len() > 2 * REMEMBERED {
                    let Core { quorum, states, .. } = &mut *core;
                    states.retain(|volume, s| s.uploading || quorum.tail(volume).is_some());
                }
                core.post();
                self.settle_others(&mut core);
            }
            let next = self.start_uploads(&mut core, now).min(look);
            let wait = next.saturating_duration_since(Instant::now());
            core = self
                .work
                .wait_timeout(core, wait)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Upload what is due. Returns when to look again.
    fn start_uploads(self: &Arc<Self>, core: &mut Core, now: Instant) -> Instant {
        let mut next = now + LOOK;
        let pressed = core.quorum.bytes() >= ALL_WAITING / 2;
        let busy: Vec<String> = core.busy.iter().cloned().collect();
        for volume in busy {
            if core.uploads >= UPLOADS_AT_ONCE {
                break;
            }
            let all = core.closing || pressed;
            let Some(tail) = core.quorum.tail(&volume) else {
                core.busy.remove(&volume);
                continue;
            };
            let (bytes, first) = (tail.bytes(), tail.first());
            let state = core.state(&volume);
            if state.uploading || state.broken.is_some() {
                continue;
            }
            let full = all || bytes >= OBJECT || state.wanted >= first;
            let mut due = state.since
                + if full {
                    Duration::ZERO
                } else {
                    self.upload_after
                };
            if let Some((again, _)) = state.again {
                due = due.max(again);
            }
            if due > now {
                next = next.min(due);
                continue;
            }
            let Some((first, segments)) = core.quorum.to_upload(&volume, OBJECT) else {
                // What is due is not durable yet.
                next = next.min(now + Duration::from_millis(5));
                continue;
            };
            core.state(&volume).uploading = true;
            core.uploads += 1;
            let shared = self.clone();
            let name = volume.clone();
            let spawned = std::thread::Builder::new()
                .name("log-upload".into())
                .stack_size(256 << 10)
                .spawn(move || shared.upload(&name, first, &segments));
            if let Err(e) = spawned {
                log::error!("a thread for an upload: {e}");
                core.uploads -= 1;
                let state = core.state(&volume);
                state.uploading = false;
                state.again = Some((now + AGAIN.1, AGAIN.1));
            }
        }
        next
    }

    /// Volumes the gateway before this one left on the keepers.
    fn settle_others(self: &Arc<Self>, core: &mut Core) {
        if !core.begun || !core.quorum.has_majority() {
            return;
        }
        let room = SETTLED_AT_ONCE.saturating_sub(core.settling.len());
        for volume in core.quorum.found() {
            if core.settling.len() >= SETTLED_AT_ONCE || room == 0 {
                break;
            }
            if !core.settling.insert(volume.clone()) {
                continue;
            }
            let shared = self.clone();
            let name = volume.clone();
            let spawned = std::thread::Builder::new()
                .name("log-settle".into())
                .spawn(move || shared.settle_one(&name));
            if let Err(e) = spawned {
                log::error!("a thread to settle a volume: {e}");
                core.settling.remove(&volume);
            }
        }
    }

    fn settle_one(&self, volume: &str) {
        let mut done = self.settle(volume);
        if matches!(done, Err(Error::NotFound(_))) {
            // Deleted, all but what a keeper that was away still has.
            let mut core = self.core();
            core.quorum.discard(volume);
            core.post();
            done = Ok(());
        }
        if let Err(e) = done {
            log::error!("volume {volume}: what the log keepers have of it: {e}");
            // It stays with them, and is asked for again.
            std::thread::sleep(AGAIN.1);
        }
        self.core().settling.remove(volume);
        self.work.notify_all();
    }

    fn mark_branch(&self, parent: &str, child: &str, note: &str, data: &[u8]) -> Result<()> {
        // It reads its parent's last segments from here until they are in
        // the store; the sooner that is, the less a lost log could cost it.
        self.hurry(parent);
        let place = self.place;
        std::thread::scope(|s| {
            let mark = s.spawn(|| self.store.mark_done(child, place));
            let noted = self.store.put(note, data);
            mark.join()
                .unwrap_or_else(|_| Err(Error::Store("marking a branch panicked".into())))?;
            noted
        })?;
        self.core().marked.insert(child.to_owned());
        Ok(())
    }

    /// Nothing is left of what was not in the store of a volume, and nothing
    /// of it is on its way there.
    fn discard(&self, volume: &str) {
        let mut core = self.core();
        core.quorum.discard(volume);
        core.post();
        core.busy.remove(volume);
        while core.states.get(volume).is_some_and(|s| s.uploading) {
            core = self
                .changed
                .wait_timeout(core, LOOK)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        core.states.remove(volume);
    }
}

impl ObjectStore for LogStore {
    fn create(&self, key: &str, data: &[u8]) -> Result<Created> {
        let made = match name(key) {
            Name::Segment(volume, seq) => self.shared.create_segment(volume, seq, data),
            // What the store has can be opened by itself: no index is there
            // before what it covers.
            Name::Index(volume, seq) => self
                .shared
                .flush(volume, seq)
                .and_then(|()| self.shared.store.create(key, data)),
            Name::Meta(volume) => return self.shared.make(volume, key, data),
            _ => return self.shared.store.create(key, data),
        };
        if matches!(made, Err(Error::Fenced { .. })) {
            self.shared.core().denied.insert(key.to_owned());
            return Ok(Created::Exists);
        }
        made
    }

    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        match name(key) {
            Name::Branch(parent, child) => self.shared.mark_branch(parent, child, key, data),
            _ => self.shared.store.put(key, data),
        }
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        if self.shared.core().denied.contains(key) {
            return Ok(Some(Vec::new()));
        }
        if let Name::Segment(volume, seq) = name(key) {
            if let Some(held) = self.shared.held(volume, seq)? {
                return Ok(Some(held.to_vec()));
            }
        }
        self.shared.store.get(key)
    }

    fn get_range(&self, key: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        if let Name::Segment(volume, seq) = name(key) {
            if let Some(held) = self.shared.held(volume, seq)? {
                let from = (offset as usize).min(held.len());
                let to = from.saturating_add(len).min(held.len());
                return Ok(held[from..to].to_vec());
            }
        }
        self.shared.store.get_range(key, offset, len)
    }

    fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        let Some(volume) = prefix.strip_suffix("/seg/") else {
            return self.shared.store.list(prefix, after, limit);
        };
        // These first: what leaves here meanwhile is in the store by then.
        let waiting = self.shared.waiting(volume)?;
        let mut out = self.shared.store.list(prefix, after, limit)?;
        let had = waiting.start.saturating_sub(1);
        if let (Some(after), true) = (after, out.len() < limit) {
            // That is all there is: it must go as far as the store once did.
            let last = out.last().map_or(after, String::as_str);
            if let Name::Segment(_, last) = name(last) {
                if last < had {
                    return Err(lost(volume, last, had));
                }
            }
        }
        let waiting = waiting.map(|n| segment_key(volume, n));
        out.extend(waiting.filter(|key| after.is_none_or(|a| key.as_str() > a)));
        out.sort_unstable();
        out.dedup();
        out.truncate(limit);
        Ok(out)
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.shared.store.delete(key)
    }

    fn remove(&self, keys: &[String]) -> Result<u64> {
        self.shared.store.remove(keys)
    }

    fn clear(&self, prefix: &str) -> Result<()> {
        if let Some(volume) = prefix.strip_suffix("/seg/") {
            self.shared.discard(volume);
        }
        self.shared.store.clear(prefix)
    }
}

/// How the log is doing, for `GET /v1/stats`.
#[derive(serde::Serialize)]
pub struct LogStats {
    pub keepers: usize,
    pub connected: usize,
    /// Of databases whose last segments the store does not have yet.
    pub databases_waiting: usize,
    pub bytes_waiting: usize,
}

impl LogStore {
    /// A volume is about to be opened: find out, beside that, what opening it
    /// and its first write will need.
    pub fn prepare(&self, volume: &str) -> io::Result<()> {
        let known = |t: &super::quorum::Tail| t.settled() && t.base().is_some();
        if self.shared.core().quorum.tail(volume).is_some_and(known) {
            return Ok(());
        }
        let (shared, volume) = (self.shared.clone(), volume.to_owned());
        std::thread::Builder::new()
            .name("log-learn".into())
            .spawn(move || {
                let learnt = shared.settle(&volume).and_then(|()| shared.learn(&volume));
                if let Err(e) = learnt {
                    log::warn!("volume {volume}: where it ends: {e}");
                }
            })?;
        Ok(())
    }

    pub fn stats(&self) -> LogStats {
        let core = self.shared.core();
        LogStats {
            keepers: self.shared.members.len(),
            connected: core.quorum.ready(),
            databases_waiting: core.busy.len(),
            bytes_waiting: core.quorum.bytes(),
        }
    }

    /// Turns true when a keeper has refused this gateway: another has taken
    /// over.
    pub fn taken_over(&self) -> tokio::sync::watch::Receiver<bool> {
        self.shared.taken_over.subscribe()
    }

    /// Bring everything the keepers hold into the store, and say there that
    /// nothing is left with them.
    pub fn finish(&self) -> Result<()> {
        self.shared.core().ended = true;
        match self.empty(FINISH) {
            // Whoever took over has everything a majority did.
            Err(Error::Fenced { .. }) => return Ok(()),
            done => done?,
        }
        // If another has begun meanwhile, this says nothing: only the last
        // one's counts.
        let key = format!("{}{DRAINED}", entry_key(self.shared.place));
        self.shared.store.create(&key, EVERYTHING)?;
        Ok(())
    }

    fn empty(&self, within: Duration) -> Result<()> {
        let until = Instant::now() + within;
        let mut core = self.shared.core();
        core.closing = true;
        self.shared.work.notify_all();
        loop {
            core.fenced(0)?;
            if core.is_empty() {
                core.closing = false;
                // A keeper that comes back now may have more, that nobody was
                // told of. It is not to arrive once this has been said.
                core.begun = false;
                return Ok(());
            }
            if Instant::now() > until {
                let left = core.left();
                return Err(Error::Store(format!(
                    "the log keepers still hold the last writes of {left} databases; the next \
                     gateway brings them to the store"
                )));
            }
            core = self
                .shared
                .changed
                .wait_timeout(core, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Wait until a majority has promised.
    fn promised(&self, within: Duration) -> Result<()> {
        let until = Instant::now() + within;
        let mut core = self.shared.core();
        loop {
            core.fenced(0)?;
            if core.quorum.has_majority() {
                return Ok(());
            }
            let what = "no majority of the log keepers";
            core = self.shared.wait(core, "", until, what)?;
        }
    }
}

impl Drop for LogStore {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
        self.shared.work.notify_all();
        for link in &self.links {
            link.abort();
        }
    }
}

// Starting: which keepers the store's log is on, and that it is this
// gateway's.

/// `log/<place>`: a gateway with keepers served this store; it names them. Each
/// is made only if nobody has that place, so they are one chain, and a gateway
/// does nothing to the store or the log until its own is made. They stay for good:
/// a place that was free again would be taken by one that has been away since it
/// looked.
/// `log/<place>-drained`: it brought everything to the store as it ended.
const LOG: &str = "log/";
/// How many of these are asked for at once.
const PAGE: usize = 1000;
const DRAINED: &str = "-drained";
/// What a gateway puts there. An empty one is somebody's who knows that the
/// keepers are lost: what the others still have is better than nothing.
const EVERYTHING: &[u8] = b"everything is in the store\n";
/// Which store this is, to its keepers: drawn before any hears of it.
const STORE: &str = "log/store";

fn entry_key(place: u64) -> String {
    format!("{LOG}{place:016x}")
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    place: u64,
    drained: bool,
}

/// Everybody there has been, the latest last.
fn entries(store: &dyn ObjectStore) -> Result<Vec<Entry>> {
    let mut out: Vec<Entry> = Vec::new();
    let mut keys = store.list(LOG, None, PAGE)?;
    while let Some(last) = keys.last().filter(|_| keys.len() % PAGE == 0).cloned() {
        let more = store.list(LOG, Some(&last), PAGE)?;
        if more.is_empty() {
            break;
        }
        keys.extend(more);
    }
    for key in keys {
        if key == STORE {
            continue;
        }
        let place = key.strip_suffix(DRAINED).unwrap_or(&key);
        let drained = place.len() < key.len();
        let place = u64::from_str_radix(&place[LOG.len()..], 16)
            .map_err(|_| Error::Corrupt(format!("{key} is nobody's place in the log")))?;
        match out.last_mut() {
            Some(last) if last.place == place => last.drained |= drained,
            // One whose own object went first as they were cleared away.
            _ if drained => {}
            _ => out.push(Entry { place, drained }),
        }
    }
    Ok(out)
}

/// A gateway without keepers begins. Returns up to which place marks mean
/// nothing to it, or why there must be none.
///
/// Where there have been any, it takes a place in the log too, with no keepers:
/// whoever looked before and has not taken his finds that one taken, and what is
/// left on keepers of before counts no more once this one may have written.
pub fn without_keepers(store: &dyn ObjectStore) -> Result<u64> {
    loop {
        let before = entries(store)?;
        let Some(last) = before.last() else {
            return Ok(0);
        };
        let there = members(store, last)?;
        if there.ids.is_empty() {
            return Ok(last.place);
        }
        if !last.drained {
            return Err(Error::Store(
                "its last writes may be on log keepers: the server that wrote them did not stop \
                 with everything in the store. Start this one with --log-keeper for each of them"
                    .into(),
            ));
        }
        let none = Members {
            ids: Vec::new(),
            ..there
        };
        take(store, last.place + 1, &none)?;
    }
}

fn store_id(store: &dyn ObjectStore) -> Result<StoreId> {
    let there = match store.get(STORE)? {
        Some(there) => there,
        None => {
            let drawn = hex(&rand::random::<StoreId>()).into_bytes();
            match store.create(STORE, &drawn)? {
                Created::Yes => drawn,
                Created::Exists => store.get(STORE)?.unwrap_or_default(),
            }
        }
    };
    let id = std::str::from_utf8(&there).ok();
    id.and_then(|id| u128::from_str_radix(id, 16).ok())
        .map(u128::to_be_bytes)
        .filter(|id| *id != NO_STORE)
        .ok_or_else(|| Error::Corrupt(format!("{STORE} does not say which store this is")))
}

/// What a `log/<place>` says.
#[derive(serde::Serialize, serde::Deserialize)]
struct Named {
    keepers: Vec<String>,
    from: u64,
    #[serde(default)]
    round: u64,
}

/// The keepers a log is on. None: whoever has that place writes to the store, as
/// anybody may who has none after it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Members {
    ids: Vec<KeeperId>,
    /// Since which round. One of them may have been a keeper of this store
    /// before that, and away as the others gave up what it still has.
    from: u64,
    /// That of the gateway that has the place. Whoever comes after it takes a
    /// higher one, whichever keepers he has: so no word of an earlier one, however
    /// late, is of the time after `from`.
    round: u64,
}

fn members(store: &dyn ObjectStore, entry: &Entry) -> Result<Members> {
    let key = entry_key(entry.place);
    let damaged = || Error::Corrupt(format!("{key} does not name the log keepers"));
    let bytes = store.get(&key)?.ok_or_else(damaged)?;
    let named: Named = serde_json::from_slice(&bytes).map_err(|_| damaged())?;
    let id = |text: &String| u128::from_str_radix(text, 16).map(u128::to_be_bytes);
    let ids: std::result::Result<_, _> = named.keepers.iter().map(id).collect();
    Ok(Members {
        ids: ids.map_err(|_| damaged())?,
        from: named.from,
        round: named.round,
    })
}

/// Take a place in the log, unless somebody has it.
fn take(store: &dyn ObjectStore, place: u64, members: &Members) -> Result<bool> {
    let named = Named {
        keepers: members.ids.iter().map(|id| hex(id)).collect(),
        from: members.from,
        round: members.round,
    };
    let named = serde_json::to_vec(&named).map_err(|e| Error::Io(e.to_string()))?;
    // One whose making was not answered may be there: then it is somebody's,
    // if only this one's, and the next is tried.
    Ok(store.create(&entry_key(place), &named)? == Created::Yes)
}

type Seen = (KeeperId, Ballot, StoreId);

/// Who answers at each address. Returns once all do, or a majority of `known`
/// do and the others have had a while.
fn look(
    runtime: &tokio::runtime::Handle,
    keepers: &[Address],
    known: Option<&[KeeperId]>,
    any: bool,
) -> Result<Vec<Option<Seen>>> {
    let started = Instant::now();
    let mut found: Vec<Option<Seen>> = vec![None; keepers.len()];
    loop {
        let mut why = Vec::new();
        let asked: Vec<_> = keepers
            .iter()
            .enumerate()
            .filter(|(i, _)| found[*i].is_none())
            .map(|(i, k)| (i, k.clone()))
            .map(|(i, k)| (i, runtime.spawn(async move { k.look().await })))
            .collect();
        for (i, answer) in asked {
            match runtime.block_on(answer) {
                Ok(Ok(there)) => found[i] = Some(there),
                Ok(Err(e)) => why.push(format!("{}: {e}", keepers[i].at)),
                Err(e) => why.push(format!("{}: {e}", keepers[i].at)),
            }
        }
        let ids: Vec<KeeperId> = found.iter().flatten().map(|(id, ..)| *id).collect();
        if (1..ids.len()).any(|i| ids[..i].contains(&ids[i])) {
            return Err(Error::Store("two --log-keeper lead to the same one".into()));
        }
        let most = known.is_none_or(|known| {
            let there = known.iter().filter(|id| ids.contains(id)).count();
            there > known.len() / 2
        });
        if why.is_empty() && !most && !any {
            return Err(Error::Store(
                "the log keepers given all answer, and no majority of those the store's log is \
                 on is among them"
                    .into(),
            ));
        }
        if why.is_empty() || (known.is_some() && most && started.elapsed() > EVERY) {
            return Ok(found);
        }
        if started.elapsed() > MAJORITY {
            let what = match known {
                _ if any => "each must answer when they are first used",
                _ => "no majority of those the store's log is on answers",
            };
            return Err(Error::Store(format!(
                "the log keepers: {what}: {}",
                why.join("; ")
            )));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// What a gateway is on its way to: its keepers, and its place in the log.
struct Plan<'a> {
    keepers: &'a [Address],
    members: Members,
    ballot: Ballot,
    id: StoreId,
    place: u64,
    since: u64,
}

fn begin(
    runtime: &tokio::runtime::Handle,
    store: &Arc<dyn ObjectStore>,
    upload_after: Duration,
    plan: Plan<'_>,
) -> io::Result<LogStore> {
    let delay = match std::env::var(DELAY).ok().map(|d| d.trim().parse()) {
        None => Duration::ZERO,
        Some(Ok(us)) => {
            log::warn!("{DELAY}: every answer of a log keeper is heard {us} us later");
            Duration::from_micros(us)
        }
        Some(Err(_)) => return Err(io::Error::other(format!("{DELAY} is a number"))),
    };
    let slots = plan.keepers.len();
    let quorum = Quorum::new(plan.ballot, slots, plan.members.ids.len());
    let quorum = quorum.of(plan.id, plan.members.from);
    let shared = Arc::new(Shared {
        core: Mutex::new(Core::new(quorum, slots)),
        changed: Condvar::new(),
        work: Condvar::new(),
        // It reads no volume that a gateway after this one has begun to write.
        store: Arc::new(JoinedStore::new(store.clone(), plan.place)),
        members: plan.members.ids,
        place: plan.place,
        since: plan.since,
        upload_after,
        taken_over: tokio::sync::watch::Sender::new(false),
        stopped: AtomicBool::new(false),
    });
    let links = plan
        .keepers
        .iter()
        .enumerate()
        .map(|(n, k)| runtime.spawn(keep(n, k.clone(), shared.clone(), delay)))
        .collect();
    let out = LogStore { shared, links };
    let shared = out.shared.clone();
    std::thread::Builder::new()
        .name("log-uploads".into())
        .spawn(move || shared.run())?;
    Ok(out)
}

/// Take over the log of a store, on these keepers. Until this returns nothing
/// of the store is served. It blocks.
pub fn start(
    runtime: &tokio::runtime::Handle,
    store: Arc<dyn ObjectStore>,
    settings: &Settings,
) -> Result<LogStore> {
    for _ in 0..TRIES {
        match try_start(runtime, &store, settings) {
            Ok(Some(log)) => return Ok(log),
            Ok(None) | Err(Error::Fenced { .. }) => {}
            Err(e) => return Err(e),
        }
        log::warn!("another gateway is taking over the log of this store as well; again");
        std::thread::sleep(Duration::from_millis(rand::random::<u64>() % 500));
    }
    Err(Error::Store(
        "other gateways keep taking over the log of this store".into(),
    ))
}

/// Who was before, the keepers of the last of them, and what it or somebody else
/// said as it `drained`.
struct Chain {
    before: Vec<Entry>,
    last: Option<Members>,
    said: Option<Vec<u8>>,
}

fn chain(store: &dyn ObjectStore) -> Result<Chain> {
    let mut before = entries(store)?;
    let last = before.last().map(|e| members(store, e)).transpose()?;
    let said = match (before.last_mut(), &last) {
        // It had no keepers, so everything is in the store.
        (Some(entry), Some(last)) if last.ids.is_empty() => {
            entry.drained = true;
            Some(EVERYTHING.to_vec())
        }
        (Some(entry), _) if entry.drained => {
            store.get(&format!("{}{DRAINED}", entry_key(entry.place)))?
        }
        _ => None,
    };
    Ok(Chain { before, last, said })
}

/// How a gateway takes over.
#[derive(Clone, Debug)]
struct Course {
    /// The round of its ballot.
    round: u64,
    /// The keepers the log is on, and those it is to be on.
    known: Members,
    next: Members,
    changes: bool,
    /// Its place in the log, and since which one only gateways with keepers
    /// have written the store.
    place: u64,
    since: u64,
}

/// What to do, from what was found: every gateway there has been, the keepers
/// of the last of them, what it or somebody else said as it `drained`, and who
/// answers at each address, with the highest round he has seen.
fn course(
    before: &[Entry],
    last: Option<&Members>,
    said: Option<&[u8]>,
    found: &[Option<(KeeperId, u64)>],
) -> Result<Course> {
    // Whoever was last may have been lost before any of these heard of its
    // round, and what is of a round before `from` does not count.
    let seen = found.iter().flatten().map(|(_, round)| *round).max();
    let round = seen.max(last.map(|last| last.from.max(last.round)));
    let round = round.unwrap_or(0) + 1;
    let all: Option<Vec<KeeperId>> = found.iter().map(|f| f.map(|(id, _)| id)).collect();
    // Of one that ended with everything in the store, its keepers have nothing
    // that matters: these may be any.
    let undrained = before.last().is_some_and(|e| !e.drained);
    // Everything is in the store as the log begins on them, and nobody before
    // had this round.
    let from = match (last, said) {
        // Somebody said so who gave up what was lost.
        (Some(last), Some(said)) if said != EVERYTHING => last.from,
        _ => round,
    };
    let known = match (last, &all) {
        (Some(last), _) if undrained => Members {
            round,
            ..last.clone()
        },
        (_, Some(all)) => Members {
            ids: all.clone(),
            from,
            round,
        },
        // Who they are need not be asked if they are the same.
        (Some(last), None) if said == Some(EVERYTHING) && !last.ids.is_empty() => Members {
            ids: last.ids.clone(),
            from,
            round,
        },
        (_, None) => {
            return Err(Error::Store(
                "each of the log keepers must answer when they are first used".into(),
            ))
        }
    };
    // One of them away is no change. Another in its place is, and so is one
    // more or one fewer.
    let there = found.iter().flatten().map(|(id, _)| id);
    let changes = there.clone().any(|id| !known.ids.contains(id)) || found.len() != known.ids.len();
    let next = match all {
        _ if !changes => known.clone(),
        // As above.
        Some(ids) => Members {
            ids,
            from: round,
            round,
        },
        None => {
            return Err(Error::Store(
                "the log keepers are not those of before, and that is changed only while all \
                 that are given answer"
                    .into(),
            ))
        }
    };
    // Marks made since the last time a gateway without keepers could have
    // been started are still good.
    let place = before.last().map_or(0, |e| e.place) + 1;
    let drained = before.iter().filter(|e| e.drained).map(|e| e.place).max();
    let undrained = |e: &&Entry| drained.is_none_or(|d| e.place > d);
    let since = before.iter().filter(undrained).map(|e| e.place).min();
    Ok(Course {
        round,
        known,
        next,
        changes,
        place,
        since: since.unwrap_or(place),
    })
}

/// `None` if another gateway came between.
fn try_start(
    runtime: &tokio::runtime::Handle,
    store: &Arc<dyn ObjectStore>,
    settings: &Settings,
) -> Result<Option<LogStore>> {
    let io = |e: io::Error| Error::Io(e.to_string());
    let id = store_id(&**store)?;
    let Chain { before, last, said } = chain(&**store)?;
    // Of one that ended with everything in the store, any keepers will do, if
    // each answers; and most of the same.
    let undrained = before.last().filter(|e| !e.drained);
    let same = undrained.is_some() || said.as_deref() == Some(EVERYTHING);
    let ids = last.as_ref().filter(|last| same && !last.ids.is_empty());
    let ids = ids.map(|known| &known.ids[..]);
    let any = undrained.is_none();
    let found = look(runtime, &settings.keepers, ids, any).map_err(|e| match (e, undrained) {
        (Error::Store(why), Some(last)) => Error::Store(format!(
            "{why}. If the disks of most of them are lost for good, so are the last writes \
                 they held; to go on without those, put an empty object named {}{DRAINED} in \
                 the store",
            entry_key(last.place)
        )),
        (e, _) => e,
    })?;
    // Before anything is asked of them: whose they are is serving.
    for (keeper, seen) in settings.keepers.iter().zip(&found) {
        if seen.is_some_and(|(.., of)| of != NO_STORE && of != id) {
            return Err(Error::Store(format!(
                "the log keeper {} has the log of another store. A keeper serves one; start \
                 one for this store in an empty directory",
                keeper.at
            )));
        }
    }
    let seen: Vec<_> = found
        .iter()
        .map(|f| f.map(|(id, ballot, _)| (id, ballot.round)))
        .collect();
    let Course {
        round,
        known,
        next,
        changes,
        place,
        since,
    } = course(&before, last.as_ref(), said.as_deref(), &seen)?;
    let ballot = Ballot {
        round,
        id: rand::random(),
    };

    // First with those the log is on: the majority that promises has nothing
    // more to do with whoever was before.
    let plan = Plan {
        keepers: &settings.keepers,
        members: known.clone(),
        ballot,
        id,
        place,
        since,
    };
    let mut log = begin(runtime, store, settings.upload_after, plan).map_err(io)?;
    log.promised(MAJORITY)?;
    if !take(&**store, place, &known)? {
        return Ok(None);
    }
    log.shared.core().begun = true;
    if changes {
        log::warn!("the log keepers change: everything goes to the store first");
        log.empty(MAJORITY * 20)?;
        if !take(&**store, place + 1, &next)? {
            return Ok(None);
        }
        drop(log);
        let plan = Plan {
            keepers: &settings.keepers,
            members: next,
            ballot,
            id,
            place: place + 1,
            since,
        };
        log = begin(runtime, store, settings.upload_after, plan).map_err(io)?;
        log.promised(MAJORITY)?;
        log.shared.core().begun = true;
    }
    let core = log.shared.core();
    log::info!(
        "the log is on {} keepers, {} of them connected, place {}, ballot {ballot}; {} databases \
         had writes the store may lack",
        log.shared.members.len(),
        core.quorum.ready(),
        log.shared.place,
        core.quorum.found().len(),
    );
    drop(core);
    Ok(Some(log))
}

#[cfg(test)]
mod model;

#[cfg(test)]
mod tests {
    use super::*;

    /// A gateway with a lower round than one before it could find what that one
    /// said to a keeper long ago to be of its own time.
    #[test]
    fn a_round_is_above_all_before_it() {
        let before = [Entry {
            place: 7,
            drained: true,
        }];
        let last = Members {
            ids: vec![[1; 16], [2; 16], [3; 16]],
            from: 1,
            round: 9,
        };
        // Others than those, who have never heard of that one.
        let found = [Some(([4; 16], 0)), Some(([5; 16], 2)), Some(([6; 16], 0))];
        let next = course(&before, Some(&last), Some(EVERYTHING), &found).unwrap();
        assert_eq!((next.round, next.known.from), (10, 10));
    }
}
