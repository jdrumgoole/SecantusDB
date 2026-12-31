//! Visiting every world there is, and finding out how one of them was reached.
//!
//! Depth first: what is visited is remembered as a digest of 128 bits, and only the
//! worlds on the way to the present one are held whole. Breadth first would hold
//! whole every world it has still to go on from, which is most of the memory there
//! is. That finds the shortest way to a wrong world; here [`shorten`] makes one of
//! the way found.

use super::*;
use std::fmt::Write as _;

/// 128 bits, mixed by two multiplications: nobody chooses what is hashed here.
#[derive(Clone)]
struct Digest(u64, u64);

impl Digest {
    fn new() -> Digest {
        Digest(0x243f_6a88_85a3_08d3, 0x1319_8a2e_0370_7344)
    }

    fn word(&mut self, x: u64) {
        let mix = |a: u64, k: u64| {
            let m = u128::from(a) * u128::from(k);
            (m >> 64) as u64 ^ m as u64
        };
        self.0 = mix(self.0 ^ x, 0x9e37_79b9_7f4a_7c15).wrapping_add(0x51);
        self.1 = mix(self.1.rotate_left(23) ^ x, 0xc2b2_ae3d_27d4_eb4f) ^ self.1.rotate_left(41);
    }

    fn whole(self) -> u128 {
        let mut out = self.clone();
        out.word(self.1);
        out.word(self.0);
        u128::from(out.0) << 64 | u128::from(out.1)
    }
}

impl Hasher for Digest {
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.word(u64::from_le_bytes(word));
        }
        self.word(bytes.len() as u64);
    }
    fn write_u8(&mut self, x: u8) {
        self.word(x.into());
    }
    fn write_u32(&mut self, x: u32) {
        self.word(x.into());
    }
    fn write_u64(&mut self, x: u64) {
        self.word(x);
    }
    fn write_usize(&mut self, x: usize) {
        self.word(x as u64);
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

fn digest(what: impl Hash) -> u128 {
    let mut into = Digest::new();
    what.hash(&mut into);
    into.whole()
}

impl World {
    /// What everything that can happen from here depends on. Two worlds that
    /// differ only in which keeper is which are one: what is of a keeper is
    /// put together keeper by keeper, and the keepers are sorted.
    fn digest(&self) -> u128 {
        let names: Vec<String> = (0..self.told.len()).map(volume_name).collect();
        let into = &mut Digest::new();
        self.left.hash(into);
        for bin in &self.bins {
            for (place, members) in &bin.log {
                (place, members.ids.len(), members.from, members.round).hash(into);
            }
            (&bin.drained, &bin.volumes).hash(into);
        }
        for gate in &self.gates {
            let Some(gate) = gate else {
                0u8.hash(into);
                continue;
            };
            let core = &gate.core;
            core.quorum.hash_common(&names, into);
            for name in &names {
                let state = core.states.get(name);
                state
                    .map(|s| (s.adopted, s.uploading, s.broken.is_some()))
                    .hash(into);
                let sets = [&core.busy, &core.marked, &core.settling];
                sets.map(|set| set.contains(name)).hash(into);
            }
            (core.begun, core.closing, core.ended).hash(into);
            let course = &gate.course;
            (course.since, course.changes, course.next.ids.len()).hash(into);
            (gate.home, gate.place, gate.phase, gate.wrote).hash(into);
            (gate.members.ids.len(), gate.members.from).hash(into);
            gate.doing.hash(into);
        }
        (&self.plains, &self.told).hash(into);
        let mut orders: Vec<u128> = self.orders.iter().map(digest).collect();
        orders.sort_unstable();
        orders.hash(into);
        let mut hosts: Vec<u128> = (0..self.hosts.len())
            .map(|h| self.digest_host(h, &names))
            .collect();
        hosts.sort_unstable();
        hosts.hash(into);
        into.clone().whole()
    }

    fn digest_host(&self, h: usize, names: &[String]) -> u128 {
        let into = &mut Digest::new();
        let host = &self.hosts[h];
        let id = keeper_id(host.book.id);
        let has = |book: &Book, into: &mut Digest| {
            (book.promised, book.store, &book.logs).hash(into);
        };
        (host.up, host.hangs, host.before.len()).hash(into);
        has(&host.book, into);
        host.before.iter().for_each(|book| has(book, into));
        let given = self.rules.given.iter().map(|given| given.contains(&h));
        given.for_each(|given| given.hash(into));
        for bin in &self.bins {
            for members in bin.log.values() {
                members.ids.contains(&id).hash(into);
            }
        }
        for gate in self.gates.iter().flatten() {
            gate.members.ids.contains(&id).hash(into);
            gate.course.next.ids.contains(&id).hash(into);
            let Some(l) = gate.wires.iter().position(|wire| wire.host == h) else {
                continue;
            };
            let wire = &gate.wires[l];
            let stand = match wire.stand {
                Stand::Down => 0u8,
                Stand::Up(_) => 1,
                Stand::Broken(_) => 2,
            };
            (stand, &wire.there, &wire.back).hash(into);
            // Who was at the other end of what, as far as anybody still is.
            let of = |other: &KeeperId| match () {
                () if *other == id => 1u8,
                () if self.hosts.iter().any(|k| keeper_id(k.book.id) == *other) => 2,
                () => 3,
            };
            let at = |l| gate.core.quorum.id_at(l);
            (at(l).as_ref().map(of), of(&wire.id)).hash(into);
            let links = 0..gate.wires.len();
            links.filter(|l| at(*l) == Some(id)).count().hash(into);
            let ends = gate.wires.iter();
            ends.filter(|w| w.stand != Stand::Down && w.id == id)
                .count()
                .hash(into);
            gate.core.quorum.hash_link(names, l, into);
        }
        let late = self.late.iter().filter(|(host, _)| *host == h);
        let mut late: Vec<u128> = late.map(|(_, queue)| digest(queue)).collect();
        late.sort_unstable();
        late.hash(into);
        into.clone().whole()
    }

    /// Everything goes on until nothing more happens, without mishaps.
    pub(super) fn calm(&mut self) -> std::result::Result<(), Wrong> {
        self.calm_with(|act| !matches!(act, Act::Idle { .. }))
    }

    fn calm_with(&mut self, may: fn(&Act) -> bool) -> std::result::Result<(), Wrong> {
        let left = std::mem::take(&mut self.left);
        let mut round = VecDeque::new();
        for _ in 0..2000 {
            let mut acts = self.acts();
            // As much at once as there is.
            acts.reverse();
            let mut went = false;
            for act in acts.into_iter().filter(may) {
                // What was next may have been done along with one before it.
                went = self.may(act) && self.act(act)?;
                if went {
                    round.push_back(act);
                    if round.len() > 12 {
                        round.pop_front();
                    }
                    break;
                }
            }
            if !went {
                self.left = left;
                return Ok(());
            }
        }
        Err(format!("it goes round in a circle: {round:?}"))
    }

    /// Whether what an act is about is there at all.
    fn may(&self, act: Act) -> bool {
        self.acts().contains(&act)
    }

    /// From here on nothing breaks, and somebody starts a gateway if there is
    /// none: then all volumes are served and written, and in the end everything is
    /// in the store. The same if one keeper takes everything and never says
    /// another word, where a majority is there without it.
    pub(super) fn all_ends_well(&self) -> std::result::Result<(), Wrong> {
        self.clone().ends(None)?;
        let changes = self.gates.iter().flatten().any(|g| g.course.changes);
        if !changes && self.rules.given.len() == 1 && self.bins.len() == 1 {
            // Which one makes no difference to what is found in all of them.
            let h = self.digest_host(0, &[]) as usize % self.hosts.len();
            if self.hosts.len() > 2 && self.starts_without(h) {
                let silent = |wrong| format!("k{h} is silent: {wrong}");
                self.clone().ends(Some(h)).map_err(silent)?;
            }
        }
        Ok(())
    }

    fn ends(self, silent: Option<usize>) -> std::result::Result<(), Wrong> {
        let mut world = self;
        world.left = Left::default();
        for (h, host) in world.hosts.iter_mut().enumerate() {
            host.up = true;
            host.hangs = silent == Some(h);
        }
        if let Some(h) = silent {
            world.late.retain(|(host, _)| *host != h);
        }
        world.post_all();
        let mut why = String::new();
        // One that learns that it was replaced ends, and what runs it starts it
        // again.
        for _ in 0..world.gates.len() + 3 {
            world.calm()?;
            for g in 0..world.gates.len() {
                if let (Some(gate), Some(h)) = (&world.gates[g], silent) {
                    // `converse`, after `SILENT`; it is there again and does not
                    // promise.
                    if let Some(l) = gate.wires.iter().position(|w| w.host == h) {
                        world.break_wire(g, l, false);
                    }
                }
                if world.gates[g].is_some() {
                    world.act(Act::Idle { g })?;
                }
            }
            if silent.is_none() {
                world.nobody_asks()?;
            }
            world.calm()?;
            // With keepers again.
            (0..world.plains.len()).for_each(|p| world.end_plain(p));
            world.calm()?;
            let lost = !world.most_without(world.hosts.len());
            let ends = |gate: &Gate| lost || gate.phase != Phase::Serve;
            for g in 0..world.gates.len() {
                if world.gates[g].as_ref().is_some_and(ends) {
                    // It gives up: `MAJORITY`. Or its keepers are lost, and it is
                    // stopped to say so.
                    why = format!("a gateway stays at {:?}", world.gate(g).phase);
                    world.end_gate(g);
                }
            }
            let serves = |g: &Option<Gate>| g.as_ref().is_some_and(Gate::serves);
            let Some(g) = world.gates.iter().rposition(serves) else {
                world.left.gates = 1;
                let started = world.act(Act::Start { high: false })?;
                world.left.by_hand = 1;
                if !started && world.act(Act::ByHand)? {
                    continue;
                }
                world.left = Left::default();
                // They may be of different stores: somebody has to choose.
                if !started && world.bins.len() == 1 {
                    return Err("nobody can start".into());
                } else if !started {
                    return Ok(());
                }
                continue;
            };
            match world.ends_well(g)? {
                None => return Ok(()),
                Some(what) if world.gates[g].is_some() => return Err(what),
                Some(what) => why = what,
            }
        }
        Err(why)
    }

    /// Whether gateway `g` does all it should. Returns what it does not.
    /// Nothing is asked of a gateway and nothing goes wrong: one that was replaced
    /// learns it all the same, and keepers give up what the store has.
    fn nobody_asks(&mut self) -> std::result::Result<(), Wrong> {
        // The first may have found that a volume can go, and the next asks.
        for _ in 0..2 {
            self.calm_with(|act| matches!(act, Act::Arrive { .. } | Act::Hear { .. }))?;
            for g in 0..self.gates.len() {
                if self.gates[g].is_some() {
                    self.act(Act::Idle { g })?;
                }
            }
        }
        self.calm_with(|act| matches!(act, Act::Arrive { .. } | Act::Hear { .. }))?;
        let lost = self.rules.left.lose > 0 || self.rules.left.by_hand > 0;
        if self.rules.given.len() > 1 || self.bins.len() > 1 || lost {
            return Ok(());
        }
        let last = self
            .gates
            .iter()
            .rposition(|g| g.as_ref().is_some_and(Gate::serves));
        let Some(last) = last else {
            return Ok(());
        };
        let refused = |g: &Gate| g.core.quorum.refused().is_some();
        if !self.gates[..last].iter().flatten().all(refused) {
            return Err("one that was replaced does not learn of it".into());
        }
        let gate = self.gate(last);
        let whole = gate.core.quorum.ready() == gate.wires.len() && !refused(gate);
        let left = gate
            .wires
            .iter()
            .any(|w| !self.hosts[w.host].book.logs.is_empty());
        if whole && left && gate.core.left() == 0 {
            return Err("a keeper still holds what the store has, and nobody tells it".into());
        }
        Ok(())
    }

    fn ends_well(&mut self, g: usize) -> std::result::Result<Option<String>, Wrong> {
        for v in 0..self.told.len() {
            if self.told[v].deleted || self.rules.home[v] != self.gate(g).home {
                continue;
            }
            let known = self.told[v].known.len();
            // Whoever is refused opens the volume again.
            for _ in 0..3 {
                self.left.writes = u8::from(self.told[v].known.len() == known);
                self.act(Act::Write { g, v })?;
                self.left.writes = 0;
                self.calm()?;
                let Some(gate) = &self.gates[g] else {
                    return Ok(Some("the gateway is replaced again and again".into()));
                };
                let doing = &gate.doing[v];
                if self.told[v].known.len() > known && doing.open.is_some() {
                    break;
                }
            }
            let doing = &self.gate(g).doing[v];
            if self.told[v].known.len() == known || doing.open.is_none() || !doing.ops.is_empty() {
                let at: Vec<At> = doing.ops.iter().map(|op| op.at).collect();
                return Ok(Some(format!("v{v} cannot be written: {at:?}")));
            }
        }
        for _ in 0..2 {
            self.act(Act::Idle { g })?;
            // Nobody opens it again.
            self.calm_with(|act| matches!(act, Act::Arrive { .. } | Act::Hear { .. }))?;
        }
        let Some(gate) = &self.gates[g] else {
            return Ok(Some("the gateway is replaced again and again".into()));
        };
        // One of another store never says that it has nothing.
        let whole = gate.core.quorum.ready() == gate.wires.len();
        let mut of = gate.wires.iter().map(|w| &self.hosts[w.host].book);
        if whole && of.any(|book| !book.logs.is_empty()) {
            return Ok(Some("a keeper still holds what the store has".into()));
        }
        self.left.end = 1;
        self.act(Act::End { g })?;
        self.calm()?;
        self.left.end = 0;
        Ok(self.gates[g]
            .is_some()
            .then(|| "the gateway cannot put everything in the store and end".into()))
    }
}

/// How much of a search there is.
pub(super) struct Bounds {
    /// Worlds visited before it is given up.
    pub states: usize,
    /// One in so many is looked at for whether all can end well.
    pub every: u128,
    /// Which way is gone first, where a world is too large for all of them:
    /// another number is another part of it. 0 is as they are listed.
    pub order: u64,
}

impl Bounds {
    fn acts(&self, world: &World, digest: u128) -> Vec<Act> {
        let mut acts = world.acts();
        if self.order > 0 {
            let mut place = (digest as u64 ^ self.order.wrapping_mul(0x9E37_79B9_7F4A_7C15)) | 1;
            for i in (1..acts.len()).rev() {
                place ^= place << 13;
                place ^= place >> 7;
                place ^= place << 17;
                acts.swap(i, (place % (i as u64 + 1)) as usize);
            }
        }
        acts
    }
}

#[derive(Debug, Default)]
pub(super) struct Report {
    pub states: usize,
    /// How many acts led from one to another, or back to one seen before.
    pub steps: usize,
    /// The longest way there was.
    pub depth: usize,
    /// How many were looked at for whether all can end well.
    pub ended: usize,
    pub complete: bool,
}

pub(super) struct Broken {
    pub wrong: Wrong,
    pub way: Vec<Act>,
}

/// Visit every world `rules` allows.
pub(super) fn search(rules: &Rules, bounds: &Bounds) -> std::result::Result<Report, Box<Broken>> {
    let first = World::new(rules.clone());
    let first = first.map_err(|wrong| Box::new(Broken { wrong, way: vec![] }))?;
    let mut report = Report::default();
    let mut seen = std::collections::HashSet::with_capacity(1 << 16);
    let digest = first.digest();
    seen.insert(digest);
    let acts = bounds.acts(&first, digest);
    // The worlds on the way here, what can happen in each, and how much of it
    // has been tried.
    let mut way: Vec<(World, Vec<Act>, usize)> = vec![(first, acts, 0)];
    let broken = |wrong: Wrong, way: &[(World, Vec<Act>, usize)]| {
        let way = way.iter().map(|(_, acts, next)| acts[next - 1]).collect();
        Box::new(shorten(rules, Broken { wrong, way }))
    };
    while let Some((world, acts, next)) = way.last_mut() {
        let Some(act) = acts.get(*next).copied() else {
            way.pop();
            continue;
        };
        *next += 1;
        let mut to = world.clone();
        match to.act(act) {
            Err(wrong) => return Err(broken(wrong, &way)),
            Ok(false) => continue,
            Ok(true) => {}
        }
        report.steps += 1;
        let digest = to.digest();
        if !seen.insert(digest) {
            continue;
        }
        if digest % bounds.every == 0 {
            report.ended += 1;
            if let Err(wrong) = to.all_ends_well() {
                return Err(broken(format!("no way out: {wrong}"), &way));
            }
        }
        if seen.len() >= bounds.states {
            report.states = seen.len();
            return Ok(report);
        }
        let acts = bounds.acts(&to, digest);
        way.push((to, acts, 0));
        report.depth = report.depth.max(way.len());
    }
    report.states = seen.len();
    report.complete = true;
    Ok(report)
}

/// Go a way, leaving out what cannot be done. Returns what is wrong at its end,
/// and what was done.
fn go(rules: &Rules, way: &[Act]) -> Option<Broken> {
    let mut world = World::new(rules.clone()).ok()?;
    let mut done = Vec::new();
    for act in way {
        if !world.may(*act) {
            continue;
        }
        let before = world.clone();
        match world.act(*act) {
            Ok(true) => done.push(*act),
            Ok(false) => world = before,
            Err(wrong) => {
                done.push(*act);
                return Some(Broken { wrong, way: done });
            }
        }
    }
    let wrong = world.all_ends_well().err()?;
    let wrong = format!("no way out: {wrong}");
    Some(Broken { wrong, way: done })
}

/// Leave out of a way whatever it takes to be wrong does not need.
fn shorten(rules: &Rules, mut broken: Broken) -> Broken {
    let kind = |wrong: &str| wrong.starts_with("no way out");
    let mut size = broken.way.len() / 2;
    while size > 0 {
        let mut from = 0;
        let mut less = false;
        while from < broken.way.len() {
            let mut way = broken.way.clone();
            way.drain(from..(from + size).min(way.len()));
            match go(rules, &way) {
                Some(b)
                    if b.way.len() < broken.way.len() && kind(&b.wrong) == kind(&broken.wrong) =>
                {
                    broken = b;
                    less = true;
                }
                _ => from += size,
            }
        }
        if !less || size > 1 {
            size /= 2;
        }
    }
    // Once more, to tell.
    TOLD.set(true);
    go(rules, &broken.way);
    TOLD.set(false);
    broken
}

impl std::fmt::Display for Broken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut out = format!("{}\n", self.wrong);
        for act in &self.way {
            writeln!(out, "  {act:?},")?;
        }
        f.write_str(&out)
    }
}
