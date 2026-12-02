//! The NFA PostgreSQL's regex compiler builds, its optimisation and
//! `pg_regprefix`'s walk of it (`regc_nfa.c`, `regprefix.c`; RP-423).
//!
//! A port of the parts of PostgreSQL 15.20's `regc_nfa.c` a regex's fixed
//! prefix depends on: the state and arc primitives (`newarc`'s duplicate
//! check, `moveins`, `copyouts`, `dupnfa`, `delsub`, ...) that
//! `regcomp.c`'s parser builds the NFA with ([`crate::regcomp`] drives
//! them), and `optimize`'s passes -- `cleanup`, `fixempties`,
//! `fixconstraintloops`, `pullback`, `pushfwd` -- after which `findprefix`
//! reads the prefix as `regprefix.c` does. The order of every loop is the
//! C code's, as are the linked arc chains (an arc is created at the head of
//! its chains), so states merge and split as PostgreSQL's do.
//!
//! The arcs carry the colors of [`crate::regcolor`]'s colormap. An arc of
//! the NFA being parsed is on its color's chain, for `okcolors` to find it
//! when the color is split; `nfanode`'s copy, the one that is optimised,
//! keeps no chains (`nfa->parent`).

pub(crate) use crate::regcolor::{Color, RAINBOW};
use crate::regcolor::{ColorMap, Cvec, COLORLESS, NOSUB};
use std::collections::HashMap;

/// A state's index.
pub(crate) type S = usize;
/// An arc's index.
type A = usize;

/// The arc types (`regcomp.c`'s token values).
pub(crate) const EMPTY: u8 = b'n';
pub(crate) const PLAIN: u8 = b'p';
pub(crate) const AHEAD: u8 = b'a';
pub(crate) const BEHIND: u8 = b'r';
pub(crate) const LACON: u8 = b'L';
pub(crate) const CARET: u8 = b'^';
pub(crate) const DOLLAR: u8 = b'$';
/// An arc that matches nothing (`CANTMATCH`).
const CANTMATCH: u8 = b'x';

/// `sizeof(struct state)` and `sizeof(struct arc)` on an LP64 build
/// (`regguts.h`): an `int`, a `char` and two `int`s then five pointers;
/// an `int` and a `short` (`color`) then eight pointers.
const STATE_SIZE: usize = 56;
const ARC_SIZE: usize = 72;
/// `offsetof(struct statebatch, s)` and `offsetof(struct arcbatch, a)`:
/// a chain link and a `size_t`.
const BATCH_HEADER: usize = 16;
/// `FIRSTSBSIZE` / `MAXSBSIZE` and `FIRSTABSIZE` / `MAXABSIZE`: a batch
/// holds twice its predecessor's states (arcs), up to the maximum.
const FIRSTSBSIZE: usize = 32;
const MAXSBSIZE: usize = 1024;
const FIRSTABSIZE: usize = 64;
const MAXABSIZE: usize = 1024;

/// `REG_MAX_COMPILE_SPACE`: the batches of states and arcs one regex's
/// NFAs may hold before `newstate` or `allocarc` refuses another,
/// `REG_ETOOBIG` (RP-1305).
const REG_MAX_COMPILE_SPACE: usize = 500_000 * (STATE_SIZE + 4 * ARC_SIZE);

#[cfg(test)]
thread_local! {
    /// A smaller budget, for the test of reaching it.
    static TEST_COMPILE_SPACE: std::cell::Cell<usize> =
        const { std::cell::Cell::new(REG_MAX_COMPILE_SPACE) };
    /// The most `spaceused` has reached, for the tests that compare it
    /// with PostgreSQL's.
    static TEST_PEAK_SPACE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn max_compile_space() -> usize {
    #[cfg(test)]
    return TEST_COMPILE_SPACE.with(|m| m.get());
    #[cfg(not(test))]
    REG_MAX_COMPILE_SPACE
}

/// `STATEBATCHSIZE(n)`.
fn statebatchsize(n: usize) -> usize {
    n * STATE_SIZE + BATCH_HEADER
}

/// `ARCBATCHSIZE(n)`.
fn arcbatchsize(n: usize) -> usize {
    n * ARC_SIZE + BATCH_HEADER
}

/// `v->spaceused`: the space the batches of one regex's NFAs hold, the
/// one being parsed and each `nfanode` copies, shared by them all.
pub(crate) type Space = std::rc::Rc<std::cell::Cell<usize>>;

/// One NFA's batches of states or of arcs, as `newstate` / `allocarc`
/// take from them: the freelist first, then what is left of the last
/// batch, then a new batch twice its size, if the budget allows. The
/// port keeps its states and arcs in vectors, so only the counts are
/// kept here.
#[derive(Default)]
struct Batches {
    /// The freelist's length.
    free: usize,
    /// The last batch's size, and how much of it is taken.
    last: usize,
    used: usize,
    /// The space all of them hold, which `freenfa` gives back.
    held: usize,
}

impl Batches {
    /// One more state or arc: false where a new batch is refused,
    /// `REG_ETOOBIG`.
    fn take(&mut self, space: &Space, first: usize, max: usize, size: fn(usize) -> usize) -> bool {
        if self.free > 0 {
            self.free -= 1;
        } else if self.last > 0 && self.used < self.last {
            self.used += 1;
        } else {
            if space.get() >= max_compile_space() {
                return false;
            }
            let n = if self.last > 0 {
                (self.last * 2).min(max)
            } else {
                first
            };
            let bytes = size(n);
            space.set(space.get() + bytes);
            #[cfg(test)]
            TEST_PEAK_SPACE.with(|p| p.set(p.get().max(space.get())));
            self.held += bytes;
            self.last = n;
            self.used = 1;
        }
        true
    }
}

/// How deep `clonesuccessorstates` recurses before the model gives up
/// (`STACK_TOO_DEEP`, which is `REG_ETOOBIG`).
const MAX_CLONE_DEPTH: usize = 500;

struct State {
    no: usize,
    flag: u8,
    nins: usize,
    nouts: usize,
    ins: Option<A>,
    outs: Option<A>,
    tmp: Option<S>,
    next: Option<S>,
    prev: Option<S>,
    live: bool,
}

struct Arc {
    ty: u8,
    co: Color,
    from: S,
    to: S,
    outchain: Option<A>,
    outchain_rev: Option<A>,
    inchain: Option<A>,
    inchain_rev: Option<A>,
    colorchain: Option<A>,
    colorchain_rev: Option<A>,
}

impl Arc {
    /// `COLORED`: its color is one of the colormap's.
    fn colored(&self) -> bool {
        self.co >= 0 && matches!(self.ty, PLAIN | AHEAD | BEHIND)
    }
}

/// `combine`'s answers.
#[derive(PartialEq, Eq)]
enum Combine {
    Incompatible,
    Satisfied,
    Compatible,
    ReplaceArc,
}

/// `pg_regprefix`'s answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Prefix {
    /// `REG_NOMATCH`: no fixed prefix.
    NoMatch,
    /// `REG_PREFIX`.
    Partial(String),
    /// `REG_EXACT`: the regex matches only this string.
    Exact(String),
}

pub(crate) struct Nfa {
    states: Vec<State>,
    arcs: Vec<Arc>,
    first: Option<S>,
    last: Option<S>,
    nstates: usize,
    pub(crate) pre: S,
    pub(crate) post: S,
    pub(crate) init: S,
    pub(crate) final_: S,
    bos: [Color; 2],
    eos: [Color; 2],
    cm: ColorMap,
    /// `nfa->parent` is set: the colormap's chains are not this NFA's.
    child: bool,
    /// `HASCANTMATCH`.
    hascantmatch: bool,
    /// The model gave up, or a batch was refused: every operation is a
    /// no-op.
    off: bool,
    /// The model gave up: too many states, or a construct it does not
    /// model.
    pub(crate) unmodelled: bool,
    /// `v->spaceused`, shared with the NFAs `nfanode` copies.
    space: Space,
    states_held: Batches,
    arcs_held: Batches,
    /// A batch was refused: `REG_ETOOBIG`.
    pub(crate) toobig: bool,
    /// A cancel arrived while it was built: `REG_CANCEL`.
    pub(crate) cancelled: bool,
    /// The states and arcs asked for, for [`Nfa::cancel_requested`].
    made: u32,
}

impl Nfa {
    fn empty(cm: ColorMap) -> Self {
        Nfa {
            states: Vec::new(),
            arcs: Vec::new(),
            first: None,
            last: None,
            nstates: 0,
            pre: 0,
            post: 0,
            init: 0,
            final_: 0,
            bos: [COLORLESS; 2],
            eos: [COLORLESS; 2],
            cm,
            child: false,
            hascantmatch: false,
            off: false,
            unmodelled: false,
            space: Space::default(),
            states_held: Batches::default(),
            arcs_held: Batches::default(),
            toobig: false,
            cancelled: false,
            made: 0,
        }
    }

    /// `newnfa`: `post`, `pre`, `init` and `final`, `pre` reaching `init`
    /// by a rainbow and BOL / BOS arcs and `final` reaching `post` by a
    /// rainbow and EOL / EOS arcs.
    pub(crate) fn new() -> Self {
        Self::newnfa(ColorMap::new(), Space::default(), false)
    }

    fn newnfa(cm: ColorMap, space: Space, child: bool) -> Self {
        let mut n = Self::empty(cm);
        n.child = child;
        n.space = space;
        n.post = n.newfstate(b'@');
        n.pre = n.newfstate(b'>');
        n.init = n.newstate();
        n.final_ = n.newstate();
        let (pre, post, init, fin) = (n.pre, n.post, n.init, n.final_);
        n.newarc(PLAIN, RAINBOW, pre, init);
        n.newarc(CARET, 1, pre, init);
        n.newarc(CARET, 0, pre, init);
        n.newarc(PLAIN, RAINBOW, fin, post);
        n.newarc(DOLLAR, 1, fin, post);
        n.newarc(DOLLAR, 0, fin, post);
        n
    }

    pub(crate) fn is_off(&self) -> bool {
        self.off
    }

    /// `CANCEL_REQUESTED`, which `newstate` and `newarc` ask before making
    /// anything, as "no code path will go very long without making a new
    /// state or arc": a cancel (or a statement timeout) stops a regex
    /// that takes seconds to compile. Asked once in 4,096 times here, the
    /// cancel hook being dearer than PostgreSQL's flag.
    fn cancel_requested(&mut self) -> bool {
        self.made = self.made.wrapping_add(1);
        if self.made.is_multiple_of(4096) && crate::cancel::pending() {
            self.cancelled = true;
            self.give_up();
            return true;
        }
        false
    }

    /// `REG_ETOOBIG`: a batch of states or arcs past the budget.
    fn too_big(&mut self) {
        self.toobig = true;
        self.give_up();
    }

    /// `freenfa`: the space this NFA's batches hold is given back.
    fn freenfa(&mut self) {
        let held = self.states_held.held + self.arcs_held.held;
        self.space.set(self.space.get() - held);
        self.states_held = Batches::default();
        self.arcs_held = Batches::default();
    }

    /// The model cannot answer for this regex.
    pub(crate) fn give_up(&mut self) {
        self.unmodelled = true;
        self.off = true;
    }

    // ---- colors ----

    /// What a colormap function answered, or no more of the NFA where
    /// there are too many colors (`REG_ECOLORS`).
    fn colors<T>(&mut self, answer: Option<T>) -> Option<T> {
        if answer.is_none() {
            self.give_up();
        }
        answer
    }

    /// `subcolor` and `okcolors` of one character up to `MAX_SIMPLE_CHR`:
    /// its own color.
    pub(crate) fn unique_color(&mut self, c: char) -> Color {
        if self.off {
            return COLORLESS;
        }
        let co = self.cm.subcolor(c as u32);
        let co = self.colors(co).unwrap_or(COLORLESS);
        self.okcolors();
        co
    }

    /// `subcolorcvec`: the arcs from `lp` to `rp` of a set of characters,
    /// each in its open subcolor.
    pub(crate) fn subcolorcvec(&mut self, cv: &Cvec, lp: S, rp: S) {
        if self.off {
            return;
        }
        let cos = self.cm.subcolorcvec(cv);
        for co in self.colors(cos).unwrap_or_default() {
            self.newarc(PLAIN, co, lp, rp);
        }
    }

    /// `okcolors`: the open subcolors become full colors, a parent's arcs
    /// gaining parallel ones, or changing color where nothing is left of
    /// the parent.
    pub(crate) fn okcolors(&mut self) {
        if self.off {
            return;
        }
        for co in 0..self.cm.end() {
            let cd = &self.cm.cd[co as usize];
            let sco = cd.sub;
            // A color without a subcolor, or a subcolor, which its parent
            // deals with.
            if cd.unused || sco == NOSUB || sco == co {
                continue;
            }
            let emptied = cd.nschrs == 0 && cd.nuchrs == 0;
            self.cm.cd[co as usize].sub = NOSUB;
            self.cm.cd[sco as usize].sub = NOSUB;
            if emptied {
                while let Some(a) = self.cm.cd[co as usize].arcs {
                    self.uncolorchain(a);
                    self.arcs[a].co = sco;
                    self.colorchain(a);
                }
                self.cm.freecolor(co);
            } else {
                let mut a = self.cm.cd[co as usize].arcs;
                while let Some(x) = a {
                    let (ty, from, to) = (self.arcs[x].ty, self.arcs[x].from, self.arcs[x].to);
                    self.newarc(ty, sco, from, to);
                    a = self.arcs[x].colorchain;
                }
            }
        }
    }

    /// `colorchain`.
    fn colorchain(&mut self, a: A) {
        let co = self.arcs[a].co as usize;
        let head = self.cm.cd[co].arcs;
        if let Some(h) = head {
            self.arcs[h].colorchain_rev = Some(a);
        }
        self.arcs[a].colorchain = head;
        self.arcs[a].colorchain_rev = None;
        self.cm.cd[co].arcs = Some(a);
    }

    /// `uncolorchain`.
    fn uncolorchain(&mut self, a: A) {
        let co = self.arcs[a].co as usize;
        let (next, prev) = (self.arcs[a].colorchain, self.arcs[a].colorchain_rev);
        match prev {
            None => self.cm.cd[co].arcs = next,
            Some(p) => self.arcs[p].colorchain = next,
        }
        if let Some(n) = next {
            self.arcs[n].colorchain_rev = prev;
        }
        self.arcs[a].colorchain = None;
        self.arcs[a].colorchain_rev = None;
    }

    /// `rainbow`: arcs of every full color but `but`; one `RAINBOW` arc
    /// without an exception.
    pub(crate) fn rainbow(&mut self, but: Option<Color>, from: S, to: S) {
        if self.off {
            return;
        }
        let Some(but) = but else {
            self.newarc(PLAIN, RAINBOW, from, to);
            return;
        };
        for co in 0..self.cm.end() {
            let cd = &self.cm.cd[co as usize];
            if !cd.unused && cd.sub != co && co != but && !cd.pseudo {
                self.newarc(PLAIN, co, from, to);
            }
        }
    }

    /// `colorcomplement`: an arc of type `ty` from `from` to `to` for
    /// each color none of `of`'s plain out-arcs has.
    pub(crate) fn colorcomplement(&mut self, ty: u8, of: S, from: S, to: S) {
        if self.off {
            return;
        }
        let marked = self.plain_out_colors(of);
        if marked.contains(&RAINBOW) {
            // Nothing is left: an arc that cannot match keeps the NFA
            // connected until `optimize`.
            self.newarc(CANTMATCH, 0, from, to);
            self.hascantmatch = true;
            return;
        }
        for co in 0..self.cm.end() {
            let cd = &self.cm.cd[co as usize];
            if !cd.unused && !cd.pseudo && !marked.contains(&co) {
                self.newarc(ty, co, from, to);
            }
        }
    }

    fn plain_out_colors(&self, s: S) -> std::collections::HashSet<Color> {
        self.outs(s)
            .into_iter()
            .filter(|a| self.arcs[*a].ty == PLAIN)
            .map(|a| self.arcs[a].co)
            .collect()
    }

    /// `optimizebracket`: a bracket with an arc of every color is a
    /// rainbow.
    pub(crate) fn optimizebracket(&mut self, lp: S, rp: S) {
        if self.off {
            return;
        }
        let marked = self.plain_out_colors(lp);
        let israinbow = (0..self.cm.end()).all(|co| {
            let cd = &self.cm.cd[co as usize];
            cd.unused || cd.pseudo || marked.contains(&co)
        });
        if !israinbow {
            return;
        }
        while let Some(a) = self.states[lp].outs {
            self.freearc(a);
        }
        self.newarc(PLAIN, RAINBOW, lp, rp);
    }

    fn is_pseudo(&self, co: Color) -> bool {
        co >= 0 && self.cm.cd[co as usize].pseudo
    }

    /// `specialcolors`: the BOS / BOL and EOS / EOL pseudocolors.
    pub(crate) fn specialcolors(&mut self) {
        if self.off {
            return;
        }
        let mut special = [COLORLESS; 4];
        for co in &mut special {
            let new = self.cm.pseudocolor();
            *co = self.colors(new).unwrap_or(COLORLESS);
        }
        self.bos = [special[0], special[1]];
        self.eos = [special[2], special[3]];
    }

    // ---- states ----

    /// `newstate`, appended to the state chain.
    pub(crate) fn newstate(&mut self) -> S {
        if self.off || self.cancel_requested() {
            return 0;
        }
        if !self
            .states_held
            .take(&self.space, FIRSTSBSIZE, MAXSBSIZE, statebatchsize)
        {
            self.too_big();
            return 0;
        }
        let id = self.states.len();
        self.states.push(State {
            no: self.nstates,
            flag: 0,
            nins: 0,
            nouts: 0,
            ins: None,
            outs: None,
            tmp: None,
            next: None,
            prev: self.last,
            live: true,
        });
        self.nstates += 1;
        match self.last {
            Some(l) => self.states[l].next = Some(id),
            None => self.first = Some(id),
        }
        self.last = Some(id);
        id
    }

    fn newfstate(&mut self, flag: u8) -> S {
        let s = self.newstate();
        if !self.off {
            self.states[s].flag = flag;
        }
        s
    }

    /// `dropstate`: free a state and its arcs.
    pub(crate) fn dropstate(&mut self, s: S) {
        if self.off {
            return;
        }
        while let Some(a) = self.states[s].ins {
            self.freearc(a);
        }
        while let Some(a) = self.states[s].outs {
            self.freearc(a);
        }
        self.freestate(s);
    }

    /// `freestate`: unlink a state (its arcs already gone).
    pub(crate) fn freestate(&mut self, s: S) {
        if self.off || !self.states[s].live {
            return;
        }
        let (prev, next) = (self.states[s].prev, self.states[s].next);
        match next {
            Some(n) => self.states[n].prev = prev,
            None => self.last = prev,
        }
        match prev {
            Some(p) => self.states[p].next = next,
            None => self.first = next,
        }
        let st = &mut self.states[s];
        st.prev = None;
        st.next = None;
        st.live = false;
        st.flag = 0;
        self.states_held.free += 1;
    }

    // ---- arcs ----

    /// `newarc`: an arc, unless one of the same type and color already
    /// joins the two states.
    pub(crate) fn newarc(&mut self, ty: u8, co: Color, from: S, to: S) {
        if self.off || self.cancel_requested() {
            return;
        }
        if self.states[from].nouts <= self.states[to].nins {
            let mut a = self.states[from].outs;
            while let Some(x) = a {
                let arc = &self.arcs[x];
                if arc.to == to && arc.co == co && arc.ty == ty {
                    return;
                }
                a = arc.outchain;
            }
        } else {
            let mut a = self.states[to].ins;
            while let Some(x) = a {
                let arc = &self.arcs[x];
                if arc.from == from && arc.co == co && arc.ty == ty {
                    return;
                }
                a = arc.inchain;
            }
        }
        self.createarc(ty, co, from, to);
    }

    /// `createarc`: an arc at the head of both chains.
    fn createarc(&mut self, ty: u8, co: Color, from: S, to: S) {
        if !self
            .arcs_held
            .take(&self.space, FIRSTABSIZE, MAXABSIZE, arcbatchsize)
        {
            self.too_big();
            return;
        }
        let id = self.arcs.len();
        let (ins, outs) = (self.states[to].ins, self.states[from].outs);
        self.arcs.push(Arc {
            ty,
            co,
            from,
            to,
            outchain: outs,
            outchain_rev: None,
            inchain: ins,
            inchain_rev: None,
            colorchain: None,
            colorchain_rev: None,
        });
        if let Some(i) = ins {
            self.arcs[i].inchain_rev = Some(id);
        }
        self.states[to].ins = Some(id);
        if let Some(o) = outs {
            self.arcs[o].outchain_rev = Some(id);
        }
        self.states[from].outs = Some(id);
        self.states[from].nouts += 1;
        self.states[to].nins += 1;
        if !self.child && self.arcs[id].colored() {
            self.colorchain(id);
        }
    }

    /// `freearc`.
    fn freearc(&mut self, v: A) {
        if !self.child && self.arcs[v].colored() {
            self.uncolorchain(v);
        }
        let Arc {
            from,
            to,
            outchain,
            outchain_rev,
            inchain,
            inchain_rev,
            ..
        } = self.arcs[v];
        match outchain_rev {
            None => self.states[from].outs = outchain,
            Some(p) => self.arcs[p].outchain = outchain,
        }
        if let Some(n) = outchain {
            self.arcs[n].outchain_rev = outchain_rev;
        }
        self.states[from].nouts -= 1;
        match inchain_rev {
            None => self.states[to].ins = inchain,
            Some(p) => self.arcs[p].inchain = inchain,
        }
        if let Some(n) = inchain {
            self.arcs[n].inchain_rev = inchain_rev;
        }
        self.states[to].nins -= 1;
        let a = &mut self.arcs[v];
        a.ty = 0;
        a.outchain = None;
        a.outchain_rev = None;
        a.inchain = None;
        a.inchain_rev = None;
        self.arcs_held.free += 1;
    }

    /// A state's out-chain, walked as it is: for a search that changes
    /// nothing and may stop early.
    fn out_chain(&self, s: S) -> impl Iterator<Item = A> + '_ {
        std::iter::successors(self.states[s].outs, |a| self.arcs[*a].outchain)
    }

    /// A state's out-arcs as they are now, for a loop that changes them.
    fn outs(&self, s: S) -> Vec<A> {
        self.out_chain(s).collect()
    }

    fn ins(&self, s: S) -> Vec<A> {
        let mut v = Vec::new();
        let mut a = self.states[s].ins;
        while let Some(x) = a {
            v.push(x);
            a = self.arcs[x].inchain;
        }
        v
    }

    fn hasnonemptyout(&self, s: S) -> bool {
        self.out_chain(s).any(|a| self.arcs[a].ty != EMPTY)
    }

    fn cparc(&mut self, oa: A, from: S, to: S) {
        let (ty, co) = (self.arcs[oa].ty, self.arcs[oa].co);
        self.newarc(ty, co, from, to);
    }

    /// `sortins_cmp`'s key.
    fn in_key(&self, a: A) -> (usize, Color, u8) {
        let arc = &self.arcs[a];
        (self.states[arc.from].no, arc.co, arc.ty)
    }

    /// `sortins`: a state's in-chain in `sortins_cmp` order.
    fn sortins(&mut self, s: S) {
        let mut v = self.ins(s);
        if v.len() <= 1 {
            return;
        }
        v.sort_by_key(|a| self.in_key(*a));
        self.states[s].ins = Some(v[0]);
        for (i, a) in v.iter().enumerate() {
            self.arcs[*a].inchain_rev = if i == 0 { None } else { Some(v[i - 1]) };
            self.arcs[*a].inchain = v.get(i + 1).copied();
        }
    }

    /// `moveins`: every in-arc of `old` moved to `new`.
    pub(crate) fn moveins(&mut self, old: S, new: S) {
        if self.off {
            return;
        }
        let fresh = self.states[new].nins == 0;
        while let Some(a) = self.states[old].ins {
            let (ty, co, from) = (self.arcs[a].ty, self.arcs[a].co, self.arcs[a].from);
            if fresh {
                self.createarc(ty, co, from, new);
            } else {
                self.newarc(ty, co, from, new);
            }
            self.freearc(a);
        }
    }

    /// `copyins`.
    fn copyins(&mut self, old: S, new: S) {
        let fresh = self.states[new].nins == 0;
        for a in self.ins(old) {
            let (ty, co, from) = (self.arcs[a].ty, self.arcs[a].co, self.arcs[a].from);
            if fresh {
                self.createarc(ty, co, from, new);
            } else {
                self.newarc(ty, co, from, new);
            }
        }
    }

    /// `mergeins`: `arcs`' copies into `s`, less duplicates.
    fn mergeins(&mut self, s: S, arcs: &mut [A]) {
        if arcs.is_empty() {
            return;
        }
        self.sortins(s);
        arcs.sort_by_key(|a| self.in_key(*a));
        let mut have: std::collections::HashSet<(usize, Color, u8)> =
            self.ins(s).iter().map(|a| self.in_key(*a)).collect();
        for a in arcs.iter() {
            let key = self.in_key(*a);
            if have.insert(key) {
                let (ty, co, from) = (self.arcs[*a].ty, self.arcs[*a].co, self.arcs[*a].from);
                self.createarc(ty, co, from, s);
            }
        }
    }

    /// `moveouts`.
    pub(crate) fn moveouts(&mut self, old: S, new: S) {
        if self.off {
            return;
        }
        let fresh = self.states[new].nouts == 0;
        while let Some(a) = self.states[old].outs {
            let (ty, co, to) = (self.arcs[a].ty, self.arcs[a].co, self.arcs[a].to);
            if fresh {
                self.createarc(ty, co, new, to);
            } else {
                self.newarc(ty, co, new, to);
            }
            self.freearc(a);
        }
    }

    /// `copyouts`.
    fn copyouts(&mut self, old: S, new: S) {
        let fresh = self.states[new].nouts == 0;
        for a in self.outs(old) {
            let (ty, co, to) = (self.arcs[a].ty, self.arcs[a].co, self.arcs[a].to);
            if fresh {
                self.createarc(ty, co, new, to);
            } else {
                self.newarc(ty, co, new, to);
            }
        }
    }

    /// `cloneouts`: an arc of type `ty` from `from` to `to` for each
    /// color of `old`'s out-arcs.
    pub(crate) fn cloneouts(&mut self, old: S, from: S, to: S, ty: u8) {
        if self.off {
            return;
        }
        for a in self.outs(old) {
            let co = self.arcs[a].co;
            self.newarc(ty, co, from, to);
        }
    }

    /// `single_color_transition`: the state whose plain out-arcs, all to
    /// one state, are the whole of a sub-NFA from `s1` to `s2`.
    pub(crate) fn single_color_transition(&self, s1: S, s2: S) -> Option<S> {
        if self.off {
            return None;
        }
        let mut s1 = s1;
        let mut s2 = s2;
        if self.states[s1].nouts == 1 {
            let a = self.states[s1].outs?;
            if self.arcs[a].ty == EMPTY {
                s1 = self.arcs[a].to;
            }
        }
        if self.states[s2].nins == 1 {
            let a = self.states[s2].ins?;
            if self.arcs[a].ty == EMPTY {
                s2 = self.arcs[a].from;
            }
        }
        if s1 == s2 {
            return None;
        }
        let outs = self.outs(s1);
        if outs.is_empty() {
            return None;
        }
        outs.iter()
            .all(|a| self.arcs[*a].ty == PLAIN && self.arcs[*a].to == s2)
            .then_some(s1)
    }

    /// `delsub`: delete the sub-NFA between `lp` and `rp`.
    pub(crate) fn delsub(&mut self, lp: S, rp: S) {
        if self.off {
            return;
        }
        self.states[rp].tmp = Some(rp);
        self.deltraverse(lp);
        self.states[rp].tmp = None;
        self.states[lp].tmp = None;
    }

    /// `deltraverse`, its recursion on an explicit stack.
    fn deltraverse(&mut self, root: S) {
        if self.states[root].nouts == 0 || self.states[root].tmp.is_some() {
            return;
        }
        self.states[root].tmp = Some(root);
        // (state, whether the head arc's target has been traversed)
        let mut stack: Vec<(S, bool)> = vec![(root, false)];
        while let Some(&(s, descended)) = stack.last() {
            let Some(a) = self.states[s].outs else {
                self.states[s].tmp = None;
                stack.pop();
                continue;
            };
            let to = self.arcs[a].to;
            if !descended {
                stack.last_mut().expect("frame").1 = true;
                if self.states[to].nouts != 0 && self.states[to].tmp.is_none() {
                    self.states[to].tmp = Some(to);
                    stack.push((to, false));
                }
                continue;
            }
            self.freearc(a);
            if self.states[to].nins == 0 && self.states[to].tmp.is_none() {
                self.freestate(to);
            }
            stack.last_mut().expect("frame").1 = false;
        }
    }

    /// `dupnfa`: a copy of the sub-NFA from `start` to `stop`, between
    /// `from` and `to`.
    pub(crate) fn dupnfa(&mut self, start: S, stop: S, from: S, to: S) {
        if self.off {
            return;
        }
        if start == stop {
            self.newarc(EMPTY, 0, from, to);
            return;
        }
        self.states[stop].tmp = Some(to);
        self.duptraverse(start, from);
        self.states[stop].tmp = None;
        self.cleartraverse(start);
    }

    /// `duptraverse`, its recursion on an explicit stack: each state
    /// reached gets its copy as it is first reached, and each arc is
    /// copied once its target has been.
    fn duptraverse(&mut self, root: S, stmp: S) {
        if self.states[root].tmp.is_some() {
            return;
        }
        self.states[root].tmp = Some(stmp);
        let mut stack: Vec<(S, Option<A>, bool)> = vec![(root, self.states[root].outs, false)];
        while let Some(&(s, cur, descended)) = stack.last() {
            if self.off {
                return;
            }
            let Some(a) = cur else {
                stack.pop();
                continue;
            };
            let to = self.arcs[a].to;
            if !descended {
                stack.last_mut().expect("frame").2 = true;
                if self.states[to].tmp.is_none() {
                    let copy = self.newstate();
                    if self.off {
                        return;
                    }
                    self.states[to].tmp = Some(copy);
                    stack.push((to, self.states[to].outs, false));
                }
                continue;
            }
            let (sc, tc) = (
                self.states[s].tmp.expect("copied"),
                self.states[to].tmp.expect("copied"),
            );
            self.cparc(a, sc, tc);
            let frame = stack.last_mut().expect("frame");
            frame.1 = self.arcs[a].outchain;
            frame.2 = false;
        }
    }

    /// `removeconstraints`: the constraint arcs between `start` and
    /// `stop` become empty ones.
    pub(crate) fn removeconstraints(&mut self, start: S, stop: S) {
        if self.off || start == stop {
            return;
        }
        self.states[stop].tmp = Some(stop);
        // `removetraverse`, on an explicit stack.
        if self.states[start].tmp.is_none() {
            self.states[start].tmp = Some(start);
            let mut stack: Vec<(S, Option<A>, bool)> =
                vec![(start, self.states[start].outs, false)];
            while let Some(&(s, cur, descended)) = stack.last() {
                let Some(a) = cur else {
                    stack.pop();
                    continue;
                };
                let to = self.arcs[a].to;
                if !descended {
                    stack.last_mut().expect("frame").2 = true;
                    if self.states[to].tmp.is_none() {
                        self.states[to].tmp = Some(to);
                        stack.push((to, self.states[to].outs, false));
                    }
                    continue;
                }
                let oa = self.arcs[a].outchain;
                match self.arcs[a].ty {
                    AHEAD | BEHIND | CARET | DOLLAR | LACON => {
                        self.newarc(EMPTY, 0, s, to);
                        self.freearc(a);
                    }
                    _ => {}
                }
                let frame = stack.last_mut().expect("frame");
                frame.1 = oa;
                frame.2 = false;
            }
        }
        self.states[stop].tmp = None;
        self.cleartraverse(start);
    }

    /// `cleartraverse`.
    fn cleartraverse(&mut self, s: S) {
        let mut stack = vec![s];
        while let Some(s) = stack.pop() {
            if self.states[s].tmp.is_none() {
                continue;
            }
            self.states[s].tmp = None;
            for a in self.outs(s) {
                stack.push(self.arcs[a].to);
            }
        }
    }

    // ---- optimize ----

    /// `nfanode`: the sub-NFA from `begin` to `end`, the regex's topmost
    /// subexpression, copied into an NFA of its own.
    fn nfanode(&mut self, begin: S, end: S) -> Nfa {
        let cm = std::mem::replace(&mut self.cm, ColorMap::new());
        let mut n = Nfa::newnfa(cm, self.space.clone(), true);
        n.bos = self.bos;
        n.eos = self.eos;
        n.hascantmatch = self.hascantmatch;
        // `dupnfa`, from one NFA to another.
        let (init, fin) = (n.init, n.final_);
        if begin == end {
            n.newarc(EMPTY, 0, init, fin);
            return n;
        }
        let mut copies: HashMap<S, S> = HashMap::from([(end, fin), (begin, init)]);
        let mut stack: Vec<(S, Option<A>, bool)> = vec![(begin, self.states[begin].outs, false)];
        while let Some((s, cur, descended)) = stack.last_mut() {
            let Some(a) = *cur else {
                stack.pop();
                continue;
            };
            let arc = &self.arcs[a];
            if !*descended {
                *descended = true;
                if let std::collections::hash_map::Entry::Vacant(e) = copies.entry(arc.to) {
                    let copy = n.newstate();
                    if n.off {
                        break;
                    }
                    e.insert(copy);
                    stack.push((arc.to, self.states[arc.to].outs, false));
                }
                continue;
            }
            n.newarc(arc.ty, arc.co, copies[s], copies[&arc.to]);
            *cur = arc.outchain;
            *descended = false;
        }
        n
    }

    /// `nfanode`'s share of the budget, for the sub-NFA from `begin` to
    /// `end`: copied and optimised beside this NFA (and for `search`, a
    /// lookbehind constraint's, given `makesearch`'s implicit `.*`), then
    /// freed, its colormap given back. A copy past the budget leaves this
    /// NFA `REG_ETOOBIG` too, as `v->err` is the whole compile's.
    pub(crate) fn nfanode_space(&mut self, begin: S, end: S, search: bool) {
        if self.off {
            return;
        }
        let mut n = self.nfanode(begin, end);
        n.optimize();
        if search {
            n.makesearch();
        }
        n.freenfa();
        self.cm = std::mem::replace(&mut n.cm, ColorMap::new());
        if n.toobig {
            self.too_big();
        }
        if n.cancelled {
            self.cancelled = true;
            self.give_up();
        }
    }

    /// The last of `pg_regcomp`'s work on its NFA: `optimize`, with the
    /// main NFA as the work area, then `makesearch`, which can as much as
    /// double it (measured on 15.20's own `spaceused`: `(?:a*b*c*d*e*f*
    /// g*h*i*j*){155}` is refused there, 72.5 MB at `{100}` against the
    /// optimised 36.5 MB).
    pub(crate) fn search_space(&mut self) {
        self.optimize();
        self.makesearch();
    }

    /// `makesearch`: an unanchored regex gains an implicit `.*` (and `^*`,
    /// `\A*`) at `pre`, and each state `pre` reaches that is also reached
    /// another way is split in two, the other way's in-arcs moving to the
    /// copy.
    fn makesearch(&mut self) {
        if self.off {
            return;
        }
        let pre = self.pre;
        let bos = self.bos;
        if self
            .out_chain(pre)
            .any(|a| self.arcs[a].co != bos[0] && self.arcs[a].co != bos[1])
        {
            self.rainbow(None, pre, pre);
            self.newarc(PLAIN, bos[0], pre, pre);
            self.newarc(PLAIN, bos[1], pre, pre);
        }
        // `slist`, a list each state joins at its head.
        let mut slist: Vec<S> = Vec::new();
        for a in self.outs(pre) {
            let s = self.arcs[a].to;
            let mut b = self.states[s].ins;
            while let Some(x) = b {
                if self.arcs[x].from != pre {
                    break;
                }
                b = self.arcs[x].inchain;
            }
            if b.is_some() && self.states[s].tmp.is_none() {
                self.states[s].tmp = Some(s);
                slist.push(s);
            }
        }
        for s in slist.into_iter().rev() {
            let s2 = self.newstate();
            if self.off {
                return;
            }
            self.copyouts(s, s2);
            for a in self.ins(s) {
                let from = self.arcs[a].from;
                if from != pre {
                    self.cparc(a, from, s2);
                    self.freearc(a);
                }
            }
            if self.off {
                return;
            }
            self.states[s].tmp = None;
        }
    }

    /// The fixed prefix of the sub-NFA from `begin` to `end`: `nfanode`,
    /// `optimize`, then `findprefix`. `None` where the model gave up.
    pub(crate) fn prefix(mut self, begin: S, end: S) -> Option<Prefix> {
        if self.off || self.unmodelled {
            return None;
        }
        let mut n = self.nfanode(begin, end);
        n.optimize();
        if n.off {
            return None;
        }
        // `analyze`: no path from `pre` to `post` is `REG_UIMPOSSIBLE`,
        // which `pg_regprefix` answers `REG_NOMATCH`.
        if n.states[n.pre].outs.is_none() {
            return Some(Prefix::NoMatch);
        }
        n.findprefix()
    }

    /// `optimize`, up to its `analyze`.
    fn optimize(&mut self) {
        if self.off {
            return;
        }
        if self.hascantmatch {
            // `removecantmatch`.
            for s in self.state_list() {
                for a in self.outs(s) {
                    if self.arcs[a].ty == CANTMATCH {
                        self.freearc(a);
                    }
                }
            }
            self.hascantmatch = false;
        }
        self.cleanup();
        self.fixempties();
        self.fixconstraintloops();
        if self.off {
            return;
        }
        self.pullback();
        self.pushfwd();
        if self.off {
            return;
        }
        self.cleanup();
    }

    fn state_list(&self) -> Vec<S> {
        let mut v = Vec::new();
        let mut s = self.first;
        while let Some(x) = s {
            v.push(x);
            s = self.states[x].next;
        }
        v
    }

    /// `cleanup`: drop the states `pre` cannot reach or that cannot reach
    /// `post`, and renumber.
    fn cleanup(&mut self) {
        let pre = self.pre;
        let post = self.post;
        // `markreachable`: `tmp` = pre on every state `pre` reaches.
        let mut stack = vec![pre];
        while let Some(s) = stack.pop() {
            if self.states[s].tmp.is_some() {
                continue;
            }
            self.states[s].tmp = Some(pre);
            for a in self.outs(s) {
                stack.push(self.arcs[a].to);
            }
        }
        // `markcanreach`: `tmp` = post on those that reach `post`.
        let mut stack = vec![post];
        while let Some(s) = stack.pop() {
            if self.states[s].tmp != Some(pre) {
                continue;
            }
            self.states[s].tmp = Some(post);
            for a in self.ins(s) {
                stack.push(self.arcs[a].from);
            }
        }
        for s in self.state_list() {
            if self.states[s].tmp != Some(post) && self.states[s].flag == 0 {
                self.dropstate(s);
            }
        }
        let mut n = 0;
        for s in self.state_list() {
            self.states[s].tmp = None;
            self.states[s].no = n;
            n += 1;
        }
        self.nstates = n;
    }

    /// `fixempties`: get rid of the EMPTY arcs.
    fn fixempties(&mut self) {
        // A state whose only out-arc is EMPTY: its in-arcs move to the
        // arc's target.
        let mut s = self.first;
        while let Some(x) = s {
            s = self.states[x].next;
            if self.states[x].flag != 0 || self.states[x].nouts != 1 {
                continue;
            }
            let a = self.states[x].outs.expect("one out-arc");
            if self.arcs[a].ty != EMPTY {
                continue;
            }
            let to = self.arcs[a].to;
            if x != to {
                self.moveins(x, to);
            }
            self.dropstate(x);
        }
        // And one whose only in-arc is EMPTY: its out-arcs move to the
        // arc's source.
        let mut s = self.first;
        while let Some(x) = s {
            s = self.states[x].next;
            if self.states[x].flag != 0 || self.states[x].nins != 1 {
                continue;
            }
            let a = self.states[x].ins.expect("one in-arc");
            if self.arcs[a].ty != EMPTY {
                continue;
            }
            let from = self.arcs[a].from;
            if x != from {
                self.moveouts(x, from);
            }
            self.dropstate(x);
        }
        // Each state with a non-EMPTY out-arc gains a copy of every
        // non-EMPTY in-arc of the states that reach it through EMPTY arcs
        // alone, the in-arcs read as they were before this pass.
        let list = self.state_list();
        let mut inarcsorig: HashMap<S, Vec<A>> = HashMap::new();
        for s in &list {
            inarcsorig.insert(*s, self.ins(*s));
        }
        for s in &list {
            let s = *s;
            if self.states[s].flag == 0 && !self.hasnonemptyout(s) {
                continue;
            }
            // `emptyreachable`.
            let mut seen = vec![s];
            let mut stack = vec![s];
            let mut marked: std::collections::HashSet<S> = std::collections::HashSet::new();
            marked.insert(s);
            while let Some(x) = stack.pop() {
                for a in &inarcsorig[&x] {
                    let arc = &self.arcs[*a];
                    if arc.ty == EMPTY && marked.insert(arc.from) {
                        seen.push(arc.from);
                        stack.push(arc.from);
                    }
                }
            }
            let mut arcarray: Vec<A> = Vec::new();
            for s2 in seen.iter().skip(1) {
                for a in &inarcsorig[s2] {
                    if self.arcs[*a].ty != EMPTY {
                        arcarray.push(*a);
                    }
                }
            }
            self.mergeins(s, &mut arcarray);
        }
        // Then the EMPTY arcs go, and the states left without arcs.
        for s in self.state_list() {
            for a in self.outs(s) {
                if self.arcs[a].ty == EMPTY {
                    self.freearc(a);
                }
            }
        }
        for s in self.state_list() {
            let st = &self.states[s];
            if (st.nins == 0 || st.nouts == 0) && st.flag == 0 {
                self.dropstate(s);
            }
        }
    }

    fn is_constraint(&self, a: A) -> bool {
        matches!(self.arcs[a].ty, CARET | DOLLAR | BEHIND | AHEAD | LACON)
    }

    /// `fixconstraintloops`: a constraint arc looping on its own state is
    /// dropped, and a loop of several is broken.
    fn fixconstraintloops(&mut self) {
        let mut any = false;
        for s in self.state_list() {
            for a in self.outs(s) {
                if self.is_constraint(a) {
                    if self.arcs[a].to == s {
                        self.freearc(a);
                    } else {
                        any = true;
                    }
                }
            }
            if self.states[s].nouts == 0 && self.states[s].flag == 0 {
                self.dropstate(s);
            }
        }
        if !any {
            return;
        }
        // Each broken loop starts the search over.
        'restart: loop {
            let mut s = self.first;
            while let Some(x) = s {
                if self.findconstraintloop(x) {
                    if self.off {
                        return;
                    }
                    continue 'restart;
                }
                s = self.states[x].next;
            }
            break;
        }
        for s in self.state_list() {
            self.states[s].tmp = None;
            let st = &self.states[s];
            if (st.nins == 0 || st.nouts == 0) && st.flag == 0 {
                self.dropstate(s);
            }
        }
    }

    /// `findconstraintloop`, its recursion on an explicit stack: whether
    /// a loop of constraint arcs was found from `root`, and broken. A
    /// state's `tmp` is the next on the path, or itself once no loop
    /// leads out of it.
    fn findconstraintloop(&mut self, root: S) -> bool {
        if let Some(t) = self.states[root].tmp {
            debug_assert_eq!(t, root, "no path is open between searches");
            return false;
        }
        let mut stack: Vec<(S, Option<A>)> = vec![(root, self.states[root].outs)];
        while let Some((s, cur)) = stack.last_mut() {
            let s = *s;
            let Some(a) = *cur else {
                self.states[s].tmp = Some(s);
                stack.pop();
                continue;
            };
            *cur = self.arcs[a].outchain;
            if !self.is_constraint(a) {
                continue;
            }
            let to = self.arcs[a].to;
            self.states[s].tmp = Some(to);
            match self.states[to].tmp {
                Some(t) if t == to => {}
                Some(_) => {
                    self.breakconstraintloop(to);
                    return true;
                }
                None => stack.push((to, self.states[to].outs)),
            }
        }
        false
    }

    /// `breakconstraintloop`: break the loop `tmp` links from `sinitial`,
    /// at a step of one constraint arc where there is one, by a clone of
    /// the states past the break that does not lead back to it.
    fn breakconstraintloop(&mut self, sinitial: S) {
        let mut refarc: Option<A> = None;
        let mut s = sinitial;
        loop {
            let nexts = self.states[s].tmp.expect("a step of the loop");
            if refarc.is_none() {
                let step: Vec<A> = self
                    .outs(s)
                    .into_iter()
                    .filter(|a| self.arcs[*a].to == nexts && self.is_constraint(*a))
                    .collect();
                if let [only] = step[..] {
                    refarc = Some(only);
                }
            }
            s = nexts;
            if s == sinitial {
                break;
            }
        }
        let (shead, stail) = match refarc {
            Some(a) => (self.arcs[a].from, self.arcs[a].to),
            None => (sinitial, self.states[sinitial].tmp.expect("a step")),
        };
        for s in self.state_list() {
            self.states[s].tmp = None;
        }
        let sclone = self.newstate();
        if self.off {
            return;
        }
        // Its color and type, all `clonesuccessorstates` reads of it.
        let refarc = refarc.map(|a| (self.arcs[a].ty, self.arcs[a].co));
        let mut donemap = vec![false; self.nstates];
        donemap[self.states[shead].no] = true;
        self.clonesuccessorstates(stail, sclone, refarc, donemap, 0);
        if self.off {
            return;
        }
        let sclone = if self.states[sclone].nouts == 0 {
            self.freestate(sclone);
            None
        } else {
            Some(sclone)
        };
        let mut a = self.states[shead].outs;
        while let Some(x) = a {
            a = self.arcs[x].outchain;
            if self.arcs[x].to == stail && self.is_constraint(x) {
                if let Some(c) = sclone {
                    self.cparc(x, shead, c);
                }
                self.freearc(x);
            }
        }
    }

    /// `clonesuccessorstates` at the outer level for a clone: merge
    /// `ssource`'s out-arcs into `sclone`, then do the same for each
    /// child clone that made, with a copy of this level's `donemap`.
    fn clonesuccessorstates(
        &mut self,
        ssource: S,
        sclone: S,
        refarc: Option<(u8, Color)>,
        mut donemap: Vec<bool>,
        depth: usize,
    ) {
        if depth > MAX_CLONE_DEPTH {
            self.give_up();
            return;
        }
        self.mergesuccessor(ssource, sclone, refarc, &mut donemap, depth);
        let mut a = self.states[sclone].outs;
        while let Some(x) = a {
            if self.off {
                return;
            }
            let stoclone = self.arcs[x].to;
            if let Some(sto) = self.states[stoclone].tmp.take() {
                self.clonesuccessorstates(sto, stoclone, refarc, donemap.clone(), depth + 1);
            }
            a = self.arcs[x].outchain;
        }
    }

    /// `clonesuccessorstates`' first pass, which recurses with the same
    /// clone and `donemap` (`curdonemap`) where a successor can be merged
    /// into it: `ssource`'s out-arcs copied to `sclone`, each successor
    /// with a constraint out-arc of its own cloned, its clone's `tmp` the
    /// state it is a clone of.
    fn mergesuccessor(
        &mut self,
        ssource: S,
        sclone: S,
        refarc: Option<(u8, Color)>,
        donemap: &mut [bool],
        depth: usize,
    ) {
        if depth > MAX_CLONE_DEPTH {
            self.give_up();
            return;
        }
        donemap[self.states[ssource].no] = true;
        let mut a = self.states[ssource].outs;
        while let Some(x) = a {
            if self.off {
                return;
            }
            a = self.arcs[x].outchain;
            let (ty, co, sto) = (self.arcs[x].ty, self.arcs[x].co, self.arcs[x].to);
            // `hasconstraintout` of the arc's target.
            if !(self.is_constraint(x) && self.out_chain(sto).any(|o| self.is_constraint(o))) {
                self.cparc(x, sclone, sto);
                continue;
            }
            // A link back, or a state already merged.
            if donemap[self.states[sto].no] {
                continue;
            }
            let prevclone = self
                .out_chain(sclone)
                .map(|o| self.arcs[o].to)
                .find(|t| self.states[*t].tmp == Some(sto));
            // The same constraint as `refarc`, or as one already passed on
            // the way to `sclone`, adds nothing.
            let mut canmerge = refarc == Some((ty, co));
            let mut s = sclone;
            while let (false, Some(i)) = (canmerge, self.states[s].ins) {
                let arc = &self.arcs[i];
                canmerge = self.states[s].nins == 1 && (arc.ty, arc.co) == (ty, co);
                s = arc.from;
            }
            if canmerge {
                if let Some(p) = prevclone {
                    self.dropstate(p);
                    self.states[p].tmp = None;
                }
                self.mergesuccessor(sto, sclone, refarc, donemap, depth + 1);
            } else if let Some(p) = prevclone {
                self.cparc(x, sclone, p);
            } else {
                let stoclone = self.newstate();
                if self.off {
                    return;
                }
                self.states[stoclone].tmp = Some(sto);
                self.cparc(x, sclone, stoclone);
            }
        }
    }

    /// `pullback`: pull `^` and BEHIND constraints back to `pre`, where a
    /// `^` becomes a plain arc of the BOS / BOL pseudocolor.
    fn pullback(&mut self) {
        loop {
            let mut progress = false;
            let mut s = self.first;
            while let Some(x) = s {
                if self.off {
                    return;
                }
                s = self.states[x].next;
                let mut intermediates: Vec<S> = Vec::new();
                let mut a = self.states[x].outs;
                while let Some(arc) = a {
                    let nexta = self.arcs[arc].outchain;
                    if matches!(self.arcs[arc].ty, CARET | BEHIND)
                        && self.pull(arc, &mut intermediates)
                    {
                        progress = true;
                    }
                    a = nexta;
                }
                let st = &self.states[x];
                if (st.nins == 0 || st.nouts == 0) && st.flag == 0 {
                    self.dropstate(x);
                }
            }
            if !progress {
                break;
            }
        }
        for a in self.outs(self.pre) {
            if self.arcs[a].ty == CARET {
                let (co, from, to) = (self.arcs[a].co, self.arcs[a].from, self.arcs[a].to);
                let bos = self.bos[co as usize];
                self.newarc(PLAIN, bos, from, to);
                self.freearc(a);
            }
        }
    }

    /// `pull`.
    fn pull(&mut self, con: A, intermediates: &mut Vec<S>) -> bool {
        let mut con = con;
        let mut from = self.arcs[con].from;
        let to = self.arcs[con].to;
        if self.states[from].flag != 0 {
            return false;
        }
        if from == to {
            // `pull` asserts this away (`fixconstraintloops`): not
            // modelled.
            self.give_up();
            return false;
        }
        if self.states[from].nins == 0 {
            self.freearc(con);
            return true;
        }
        if self.states[from].nouts > 1 {
            let s = self.newstate();
            if self.off {
                return false;
            }
            self.copyins(from, s);
            self.cparc(con, s, to);
            if self.off {
                return false;
            }
            self.freearc(con);
            from = s;
            con = self.states[from].outs.expect("the constraint");
        }
        let mut a = self.states[from].ins;
        while let Some(x) = a {
            let nexta = self.arcs[x].inchain;
            match self.combine(con, x) {
                Combine::Incompatible => self.freearc(x),
                Combine::Satisfied => {}
                Combine::Compatible => {
                    let afrom = self.arcs[x].from;
                    let found = intermediates.iter().copied().find(|s| {
                        let i = self.states[*s].ins.map(|i| self.arcs[i].from);
                        let o = self.states[*s].outs.map(|o| self.arcs[o].to);
                        i == Some(afrom) && o == Some(to)
                    });
                    let s = match found {
                        Some(s) => s,
                        None => {
                            let s = self.newstate();
                            if self.off {
                                return false;
                            }
                            intermediates.push(s);
                            s
                        }
                    };
                    self.cparc(con, afrom, s);
                    self.cparc(x, s, to);
                    self.freearc(x);
                }
                Combine::ReplaceArc => {
                    let (ty, afrom) = (self.arcs[x].ty, self.arcs[x].from);
                    let co = self.arcs[con].co;
                    self.newarc(ty, co, afrom, to);
                    self.freearc(x);
                }
            }
            a = nexta;
        }
        self.moveins(from, to);
        self.freearc(con);
        true
    }

    /// `pushfwd`: push `$` and AHEAD constraints forward to `post`, where
    /// a `$` becomes a plain arc of the EOS / EOL pseudocolor.
    fn pushfwd(&mut self) {
        loop {
            let mut progress = false;
            let mut s = self.first;
            while let Some(x) = s {
                if self.off {
                    return;
                }
                s = self.states[x].next;
                let mut intermediates: Vec<S> = Vec::new();
                let mut a = self.states[x].ins;
                while let Some(arc) = a {
                    let nexta = self.arcs[arc].inchain;
                    if matches!(self.arcs[arc].ty, DOLLAR | AHEAD)
                        && self.push(arc, &mut intermediates)
                    {
                        progress = true;
                    }
                    a = nexta;
                }
                let st = &self.states[x];
                if (st.nins == 0 || st.nouts == 0) && st.flag == 0 {
                    self.dropstate(x);
                }
            }
            if !progress {
                break;
            }
        }
        for a in self.ins(self.post) {
            if self.arcs[a].ty == DOLLAR {
                let (co, from, to) = (self.arcs[a].co, self.arcs[a].from, self.arcs[a].to);
                let eos = self.eos[co as usize];
                self.newarc(PLAIN, eos, from, to);
                self.freearc(a);
            }
        }
    }

    /// `push`.
    fn push(&mut self, con: A, intermediates: &mut Vec<S>) -> bool {
        let mut con = con;
        let from = self.arcs[con].from;
        let mut to = self.arcs[con].to;
        if self.states[to].flag != 0 {
            return false;
        }
        if from == to {
            self.give_up();
            return false;
        }
        if self.states[to].nouts == 0 {
            self.freearc(con);
            return true;
        }
        if self.states[to].nins > 1 {
            let s = self.newstate();
            if self.off {
                return false;
            }
            self.copyouts(to, s);
            self.cparc(con, from, s);
            if self.off {
                return false;
            }
            self.freearc(con);
            to = s;
            con = self.states[to].ins.expect("the constraint");
        }
        let mut a = self.states[to].outs;
        while let Some(x) = a {
            let nexta = self.arcs[x].outchain;
            match self.combine(con, x) {
                Combine::Incompatible => self.freearc(x),
                Combine::Satisfied => {}
                Combine::Compatible => {
                    let ato = self.arcs[x].to;
                    let found = intermediates.iter().copied().find(|s| {
                        let i = self.states[*s].ins.map(|i| self.arcs[i].from);
                        let o = self.states[*s].outs.map(|o| self.arcs[o].to);
                        i == Some(from) && o == Some(ato)
                    });
                    let s = match found {
                        Some(s) => s,
                        None => {
                            let s = self.newstate();
                            if self.off {
                                return false;
                            }
                            intermediates.push(s);
                            s
                        }
                    };
                    self.cparc(con, s, ato);
                    self.cparc(x, from, s);
                    self.freearc(x);
                }
                Combine::ReplaceArc => {
                    let (ty, ato) = (self.arcs[x].ty, self.arcs[x].to);
                    let co = self.arcs[con].co;
                    self.newarc(ty, co, from, ato);
                    self.freearc(x);
                }
            }
            a = nexta;
        }
        self.moveouts(to, from);
        self.freearc(con);
        true
    }

    /// `combine`: what a constraint makes of an arc it meets.
    fn combine(&self, con: A, a: A) -> Combine {
        let (ct, cco) = (self.arcs[con].ty, self.arcs[con].co);
        let (at, aco) = (self.arcs[a].ty, self.arcs[a].co);
        // The color rule of a lookaround constraint against a plain arc,
        // or against another of its own kind.
        let colors = || {
            if cco == aco {
                return Combine::Satisfied;
            }
            if cco == RAINBOW {
                if !self.is_pseudo(aco) {
                    return Combine::Satisfied;
                }
            } else if aco == RAINBOW {
                if self.is_pseudo(cco) {
                    return Combine::Incompatible;
                }
                return Combine::ReplaceArc;
            }
            Combine::Incompatible
        };
        match (ct, at) {
            (CARET, PLAIN) | (DOLLAR, PLAIN) => Combine::Incompatible,
            (AHEAD, PLAIN) | (BEHIND, PLAIN) => colors(),
            (CARET, CARET) | (DOLLAR, DOLLAR) => {
                if cco == aco {
                    Combine::Satisfied
                } else {
                    Combine::Incompatible
                }
            }
            (AHEAD, AHEAD) | (BEHIND, BEHIND) => colors(),
            (CARET, BEHIND) | (BEHIND, CARET) | (DOLLAR, AHEAD) | (AHEAD, DOLLAR) => {
                Combine::Incompatible
            }
            (CARET, DOLLAR)
            | (CARET, AHEAD)
            | (BEHIND, DOLLAR)
            | (BEHIND, AHEAD)
            | (DOLLAR, CARET)
            | (DOLLAR, BEHIND)
            | (AHEAD, CARET)
            | (AHEAD, BEHIND)
            | (CARET, LACON)
            | (BEHIND, LACON)
            | (DOLLAR, LACON)
            | (AHEAD, LACON) => Combine::Compatible,
            _ => Combine::Incompatible,
        }
    }

    // ---- regprefix.c ----

    /// `findprefix` over the optimised NFA, its arcs as `compact` leaves
    /// them: plain arcs (constraints now pseudocolors) and LACONs.
    fn findprefix(&self) -> Option<Prefix> {
        for s in self.state_list() {
            for a in self.outs(s) {
                if !matches!(self.arcs[a].ty, PLAIN | LACON) {
                    // `compact` would fail its assertion: not modelled.
                    return None;
                }
            }
        }
        let is_bos = |co: Color| co == self.bos[0] || co == self.bos[1];
        let is_eos = |co: Color| co == self.eos[0] || co == self.eos[1];
        // The initial state must have only BOS / BOL out-arcs, to one
        // state.
        let mut nextst: Option<S> = None;
        for a in self.outs(self.pre) {
            let arc = &self.arcs[a];
            if arc.ty == PLAIN && is_bos(arc.co) {
                match nextst {
                    None => nextst = Some(arc.to),
                    Some(n) if n != arc.to => return Some(Prefix::NoMatch),
                    _ => {}
                }
            } else {
                return Some(Prefix::NoMatch);
            }
        }
        let Some(mut nextst) = nextst else {
            return Some(Prefix::NoMatch);
        };
        let mut prefix = String::new();
        let mut st;
        loop {
            st = nextst;
            let mut next: Option<S> = None;
            let mut thiscolor = COLORLESS;
            for a in self.outs(st) {
                let arc = &self.arcs[a];
                if arc.ty == PLAIN && is_bos(arc.co) {
                    continue;
                }
                if arc.ty == LACON || is_eos(arc.co) || arc.co == RAINBOW {
                    thiscolor = COLORLESS;
                    break;
                }
                if thiscolor == COLORLESS {
                    thiscolor = arc.co;
                    next = Some(arc.to);
                } else if thiscolor == arc.co {
                    next = None;
                } else {
                    thiscolor = COLORLESS;
                    break;
                }
            }
            if thiscolor == COLORLESS {
                break;
            }
            // The color must be one character, of the simple colormap: the
            // first it was given, if it still has it.
            let cd = &self.cm.cd[thiscolor as usize];
            if cd.nschrs != 1 || cd.nuchrs != 0 || self.cm.getcolor(cd.firstchr) != thiscolor {
                break;
            }
            match char::from_u32(cd.firstchr) {
                Some(c) => prefix.push(c),
                None => break,
            }
            match next {
                Some(n) => nextst = n,
                None => break,
            }
        }
        // Ending at a state whose only out-arcs are EOS / EOL ones to
        // `post`: an exact match.
        let mut to: Option<S> = None;
        let mut only_eos = true;
        for a in self.outs(st) {
            let arc = &self.arcs[a];
            if arc.ty == PLAIN && is_eos(arc.co) {
                match to {
                    None => to = Some(arc.to),
                    Some(t) if t != arc.to => {
                        only_eos = false;
                        break;
                    }
                    _ => {}
                }
            } else {
                only_eos = false;
                break;
            }
        }
        if only_eos && to == Some(self.post) {
            return Some(Prefix::Exact(prefix));
        }
        if !prefix.is_empty() {
            return Some(Prefix::Partial(prefix));
        }
        Some(Prefix::NoMatch)
    }
}

#[cfg(test)]
mod tests {
    use super::Prefix::{self, Exact, NoMatch, Partial};

    fn prefix(pattern: &str, icase: bool) -> Option<Prefix> {
        crate::regcomp::regprefix(pattern, icase, true)
    }

    /// The prefixes PostgreSQL 15.20 reads from these regexes' NFAs, each
    /// a `"C"` column's `Index Cond` (or its absence): constraints
    /// anywhere, lookarounds of one character, the colormap's split of a
    /// set by a character, the high colormap, and the anchors an optional
    /// group holds (RP-423).
    #[test]
    fn prefixes_match_postgres() {
        let p = |s: &str| Some(Partial(s.to_string()));
        let e = |s: &str| Some(Exact(s.to_string()));
        for (pattern, icase, expected) in [
            // A `^` an optional or starred group holds: `pre`'s BOS arcs
            // reach two states.
            ("^(?:^w0)?1", false, Some(NoMatch)),
            ("(?:^w)?0", false, Some(NoMatch)),
            ("^(^w)*0", false, Some(NoMatch)),
            ("^(ab){1,3}", false, Some(NoMatch)),
            // A lookahead or lookbehind of one character is an AHEAD /
            // BEHIND arc; a longer one a LACON, which stops the walk.
            ("^a(?=b)", false, p("ab")),
            ("^a(?<=a)b", false, p("ab")),
            ("^a(?=bc)d", false, p("a")),
            // The lookahead's `a` splits `[ab]`'s color.
            ("^(?=a)[ab]+$", false, p("a")),
            // A character past `MAX_SIMPLE_CHR` is in no prefix.
            ("^\u{20ac}a", false, Some(NoMatch)),
            ("^a\u{e9}\u{20ac}", false, p("a\u{e9}")),
            // `\A`, `\Z`, and constraints inside the regex.
            ("\\Aab", false, p("ab")),
            ("^ab\\Z", false, e("ab")),
            ("^x\\Z", false, e("x")),
            ("^a$b", false, Some(NoMatch)),
            ("^a(?:$|b)c", false, p("abc")),
            ("^(?:a\\Z|b)", false, Some(NoMatch)),
            ("x$", false, Some(NoMatch)),
            // Newline modes: a `^` under `REG_NLANCH` also looks behind
            // for a newline; `\A` does not.
            ("(?n)\\Aw0", false, p("w0")),
            ("(?n)^w0", false, Some(NoMatch)),
            ("(?w)^w0", false, Some(NoMatch)),
            ("(?p)^w.0", false, p("w")),
            ("^\\n", false, p("\n")),
            // Non-greedy quantifiers, back references, brackets.
            ("^(?:a|b)*?c", false, Some(NoMatch)),
            ("^a*?b", false, Some(NoMatch)),
            ("^(a)*?\\1", false, p("a")),
            ("^ab{2}?c", false, p("abbc")),
            ("^(a|b)\\1", false, Some(NoMatch)),
            ("^((a)(b))\\2\\3", false, p("abab")),
            ("^(?:(?:a))+b", false, p("a")),
            ("^[[:digit:]]", false, Some(NoMatch)),
            ("^[[.a.]]b", false, p("ab")),
            ("^[[=a=]]b", false, p("ab")),
            ("^[1]2", true, p("12")),
            ("^[a]2", true, Some(NoMatch)),
            // A lookaround of a set, or its complement, meets the plain
            // arcs color by color.
            ("^a(?=[bc])", false, p("a")),
            ("^a(?!b)", false, p("a")),
            ("^w(?=[0-9])00", false, p("w00")),
            ("^w(?!x)00", false, p("w00")),
            ("^(?=[ab])[bc]d", false, p("bd")),
            ("^(?![^a])[ab]c", false, p("ac")),
            ("^[ab](?<=[bc])d", false, p("bd")),
            ("^[ab](?<!a)d", false, Some(NoMatch)),
            ("^1(?=[2])", true, p("12")),
            ("^a(?=B)", true, Some(NoMatch)),
            // The complement of every color is a CANTMATCH arc.
            ("^a(?!.)", false, e("a")),
            ("^a(?![\\w\\W])", false, e("a")),
            ("^[\\w\\W]a", false, Some(NoMatch)),
            // A set that reaches into the high colormap.
            ("^(?=[\u{20ac}\u{20ad}])[\u{20ac}a]b", false, Some(NoMatch)),
            ("^(?![^a\u{20ac}])[ab]c", false, p("ac")),
            // Newline's own color, outside a complement under
            // `REG_NLSTOP`.
            ("(?n)\\A[^b](?<=a)c", false, p("ac")),
            // Word boundaries.
            ("^a\\yb", false, Some(NoMatch)),
            ("^w0\\y", false, p("w0")),
            ("^w0\\y$", false, e("w0")),
            ("^\\mab", false, p("ab")),
            ("^ab\\M", false, p("ab")),
            ("^a\\Yb", false, p("ab")),
            ("^[[:<:]]ab", false, p("ab")),
            ("^ab[[:>:]]", false, p("ab")),
            // Loops of constraints, which `breakconstraintloop` breaks.
            ("^(?:\\y|(?=a))*ab", false, p("ab")),
            ("^(?:\\m\\M|\\Y$)+ab", false, Some(NoMatch)),
            ("^(?:$|^(?=a))+ab", false, p("ab")),
        ] {
            assert_eq!(prefix(pattern, icase), expected, "{pattern} {icase}");
        }
    }

    /// A letter past ASCII is a word character under a locale, and not
    /// under the `"C"` collation (15.20: a `text_pattern_ops` index on a
    /// `C.UTF-8` column, and a `"C"` column's) (RP-423).
    #[test]
    fn a_class_is_the_locales() {
        let pattern = "^(?=\u{e9})\\wb";
        let locale = crate::regcomp::regprefix(pattern, false, false);
        assert_eq!(locale, Some(Partial("\u{e9}b".to_string())));
        assert_eq!(prefix(pattern, false), Some(NoMatch));
    }

    /// A batch refused anywhere leaves the regex unmodelled, wherever it
    /// is refused: the constraint arc `pull` or `push` copies may be the
    /// one that is not made (RP-423, RP-1305).
    #[test]
    fn a_refused_batch_is_not_modelled() {
        for pattern in [
            "^(?:a|b\\y)+(?!c)[cd]$",
            "(?:\\y|(?=a)\\m|^)*(?:a$|b)+",
            "^ab\\M",
        ] {
            let whole = prefix(pattern, false);
            assert!(whole.is_some(), "{pattern}");
            let (mut refused, mut built) = (0, 0);
            for at in (0..200_000).step_by(997) {
                super::TEST_COMPILE_SPACE.with(|m| m.set(at));
                // No panic, and the whole answer or none.
                match prefix(pattern, false) {
                    None => refused += 1,
                    answer => {
                        assert_eq!(answer, whole, "{pattern} {at}");
                        built += 1;
                    }
                }
            }
            assert!(refused > 0 && built > 0, "{pattern} {refused} {built}");
            super::TEST_COMPILE_SPACE.with(|m| m.set(super::REG_MAX_COMPILE_SPACE));
        }
        super::TEST_COMPILE_SPACE.with(|m| m.set(super::REG_MAX_COMPILE_SPACE));
        assert_eq!(prefix("^ab", false), Some(Partial("ab".to_string())));
    }

    /// The batches `newstate` and `allocarc` allocate double from 32
    /// states and 64 arcs up to 1024, after the freelist and the last
    /// batch are used up, and `freenfa` gives their space back (RP-1305).
    #[test]
    fn batches_are_postgres() {
        let space = super::Space::default();
        let mut b = super::Batches::default();
        let take = |b: &mut super::Batches| {
            assert!(b.take(
                &space,
                super::FIRSTSBSIZE,
                super::MAXSBSIZE,
                super::statebatchsize
            ));
        };
        take(&mut b);
        assert_eq!(space.get(), 16 + 32 * 56);
        for _ in 1..32 {
            take(&mut b);
        }
        assert_eq!(space.get(), 16 + 32 * 56);
        b.free = 1;
        take(&mut b);
        assert_eq!((b.free, space.get()), (0, 16 + 32 * 56));
        take(&mut b);
        assert_eq!((b.last, space.get()), (64, 32 + 96 * 56));
        let mut n = super::Nfa::new();
        let held = n.space.get();
        assert_eq!(
            held,
            (16 + 32 * 56) + (16 + 64 * 72),
            "four states, six arcs"
        );
        n.freenfa();
        assert_eq!(n.space.get(), 0);
        assert_eq!(super::REG_MAX_COMPILE_SPACE, 172_000_000);
    }

    /// The most space a regex's batches hold while `pg_regcomp` compiles
    /// it, at each stage that can hold the most -- the parse, `nfatree`'s
    /// copy, a lookahead's and a lookbehind's copy, the main NFA's
    /// `optimize` and `makesearch` -- is PostgreSQL's, to the byte:
    /// measured with a `fprintf` of `v->spaceused` beside each batch
    /// `newstate` and `allocarc` allocate, in a 15.20 build (RP-1305).
    #[test]
    fn the_space_a_regex_holds_is_postgres() {
        use crate::regcomp::{regcomp, RegError, ADVANCED};
        for (pattern, peak) in [
            ("(?:a*b*c*d*e*f*g*h*i*j*){10}", 833_568),
            ("(?:[a-z]*b*c*d*e*f*){10}", 597_984),
            ("(?<=(?:a*b*c*d*){5})a", 93_856),
            ("(?=(?:a*b*c*d*){5})a", 56_976),
            ("^(?:a*b*c*d*){10}", 155_520),
            ("((?:a*b*c*d*){10})", 181_968),
            ("(?:a{255}){3}", 249_632),
            ("a|b|c(d|e)*", 12_864),
            ("\\mfoo\\M[[:alpha:]]+", 12_864),
            ("x(?!y)z", 12_864),
            ("(a)(b)\\2*(?:c|d){3,7}", 38_528),
        ] {
            super::TEST_PEAK_SPACE.with(|p| p.set(0));
            assert_eq!(regcomp(pattern, ADVANCED), Ok(()), "{pattern}");
            assert_eq!(super::TEST_PEAK_SPACE.with(|p| p.get()), peak, "{pattern}");
        }
        // Past the budget in `fixconstraintloops` and the passes after it
        // (15.20 refuses it), and a refusal the parse meets first stands.
        assert_eq!(
            regcomp("(?:\\y(?:ab|cd)*\\Y){20}", ADVANCED),
            Err(RegError::ETooBig)
        );
        assert_eq!(
            regcomp("(?:a*b*c*d*e*f*g*h*i*j*){155}(", ADVANCED),
            Err(RegError::EParen)
        );
    }
}
