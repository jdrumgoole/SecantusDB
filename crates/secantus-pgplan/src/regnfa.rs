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
//! Colors are modelled, not ported: a character's color is the character
//! itself ([`Nfa::char_color`]), which is PostgreSQL's after `subcolor`
//! has split it out; any set of more than one character (a bracket, a
//! class escape, `.` under `REG_NLSTOP`, a letter matched
//! case-insensitively) is a color of its own that is never a singleton
//! ([`Nfa::many_color`]). `findprefix` asks of a color only whether it is
//! one character, and the optimisation compares plain colors only to a
//! lookaround constraint's -- the builder refuses those whose color is a
//! set (`unmodelled`), so neither reads a color this model gets wrong.
//! Newline keeps its own color when the newline flags give it one, as
//! `regcomp` gives it one (`v->nlcolor`).

use std::collections::HashMap;

/// A state's index.
pub(crate) type S = usize;
/// An arc's index.
type A = usize;
/// A color: a plain arc's character class, or for a constraint arc
/// (`^`, `$`) 0 (BOS / EOS) or 1 (BOL / EOL), and for a LACON arc its
/// number.
pub(crate) type Color = i32;

/// `COLORLESS`.
const COLORLESS: Color = -1;
/// `RAINBOW`: every color but the pseudocolors.
pub(crate) const RAINBOW: Color = -2;

/// The arc types (`regcomp.c`'s token values).
pub(crate) const EMPTY: u8 = b'n';
pub(crate) const PLAIN: u8 = b'p';
pub(crate) const AHEAD: u8 = b'a';
pub(crate) const BEHIND: u8 = b'r';
pub(crate) const LACON: u8 = b'L';
pub(crate) const CARET: u8 = b'^';
pub(crate) const DOLLAR: u8 = b'$';

/// `MAX_SIMPLE_CHR`: a character above it is colored through the high
/// colormap, and its color counts no `nschrs`.
const MAX_SIMPLE_CHR: u32 = 0x7FF;

/// The most states the model builds before it gives up (`REG_ETOOBIG`
/// in spirit): a regex this large is left unmodelled.
const MAX_STATES: usize = 20_000;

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
}

/// A color's description: its one character, when it has exactly one,
/// and otherwise the set of characters it stands for.
struct ColorDesc {
    chr: Option<char>,
    pseudo: bool,
    set: Option<CharSet>,
}

/// A set of characters an atom matches: its single characters, ranges
/// and classes, the classes complemented inside a bracket (`\D`), the
/// whole perhaps complemented, and for a case-insensitive match each
/// member's other cases too.
#[derive(Clone, Default)]
pub(crate) struct CharSet {
    pub(crate) chars: Vec<char>,
    pub(crate) ranges: Vec<(char, char)>,
    pub(crate) classes: Vec<&'static str>,
    pub(crate) complemented: Vec<&'static str>,
    pub(crate) negated: bool,
    pub(crate) icase: bool,
    pub(crate) c_ctype: bool,
}

/// `pg_wc_tolower` / `pg_wc_toupper`: ASCII only under the `"C"`
/// collation.
pub(crate) fn tolower(c: char, c_ctype: bool) -> char {
    if c_ctype {
        return c.to_ascii_lowercase();
    }
    let mut it = c.to_lowercase();
    match (it.next(), it.next()) {
        (Some(x), None) => x,
        _ => c,
    }
}

pub(crate) fn toupper(c: char, c_ctype: bool) -> char {
    if c_ctype {
        return c.to_ascii_uppercase();
    }
    let mut it = c.to_uppercase();
    match (it.next(), it.next()) {
        (Some(x), None) => x,
        _ => c,
    }
}

/// Whether `c` is of the character class `name` (`pg_wc_isalpha` and the
/// rest): ASCII only under the `"C"` collation.
fn class_has(name: &str, c: char, c_ctype: bool) -> bool {
    if c_ctype && !c.is_ascii() {
        return false;
    }
    match name {
        "alnum" => c.is_alphanumeric(),
        "alpha" => c.is_alphabetic(),
        "ascii" => c.is_ascii(),
        "blank" => c == ' ' || c == '\t',
        "cntrl" => c.is_control(),
        "digit" => c.is_ascii_digit(),
        "graph" => !c.is_whitespace() && !c.is_control(),
        "lower" => c.is_lowercase(),
        "print" => !c.is_control(),
        "punct" => {
            c.is_ascii_punctuation()
                || (!c.is_ascii() && !c.is_alphanumeric() && !c.is_whitespace() && !c.is_control())
        }
        "space" => c.is_whitespace(),
        "upper" => c.is_uppercase(),
        "xdigit" => c.is_ascii_hexdigit(),
        "word" => c.is_alphanumeric() || c == '_',
        _ => false,
    }
}

impl CharSet {
    /// Whether the set, before any complement, holds `c` itself.
    fn holds(&self, c: char) -> bool {
        self.chars.contains(&c)
            || self.ranges.iter().any(|(lo, hi)| (*lo..=*hi).contains(&c))
            || self.classes.iter().any(|n| class_has(n, c, self.c_ctype))
            || self
                .complemented
                .iter()
                .any(|n| !class_has(n, c, self.c_ctype))
    }

    pub(crate) fn contains(&self, c: char) -> bool {
        let mut inner = self.holds(c);
        if !inner && self.icase {
            let (lc, uc) = (tolower(c, self.c_ctype), toupper(c, self.c_ctype));
            inner = (lc != c && self.holds(lc)) || (uc != c && self.holds(uc));
        }
        inner != self.negated
    }

    /// Its members, where they are few enough to list.
    pub(crate) fn finite(&self) -> Option<Vec<char>> {
        if self.negated || !self.classes.is_empty() || !self.complemented.is_empty() {
            return None;
        }
        let mut total = self.chars.len();
        for (lo, hi) in &self.ranges {
            total += (*hi as usize).saturating_sub(*lo as usize) + 1;
            if total > 4096 {
                return None;
            }
        }
        let mut out: Vec<char> = Vec::new();
        let add = |c: char, out: &mut Vec<char>| {
            if !out.contains(&c) {
                out.push(c);
            }
        };
        let mut base: Vec<char> = self.chars.clone();
        for (lo, hi) in &self.ranges {
            base.extend((*lo..=*hi).filter(|c| char::from_u32(*c as u32).is_some()));
        }
        for c in base {
            add(c, &mut out);
            if self.icase {
                add(tolower(c, self.c_ctype), &mut out);
                add(toupper(c, self.c_ctype), &mut out);
            }
        }
        Some(out)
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
    colors: Vec<ColorDesc>,
    by_char: HashMap<char, Color>,
    /// No NFA is built (a regex only checked), or the model gave up.
    off: bool,
    /// The model gave up: too many states, or a construct it does not
    /// model.
    pub(crate) unmodelled: bool,
}

impl Nfa {
    /// An NFA that records nothing: every operation is a no-op.
    pub(crate) fn disabled() -> Self {
        let mut n = Self::empty();
        n.off = true;
        n
    }

    fn empty() -> Self {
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
            // WHITE, the default color.
            colors: vec![ColorDesc {
                chr: None,
                pseudo: false,
                set: None,
            }],
            by_char: HashMap::new(),
            off: false,
            unmodelled: false,
        }
    }

    /// `newnfa`: `post`, `pre`, `init` and `final`, `pre` reaching `init`
    /// by a rainbow and BOL / BOS arcs and `final` reaching `post` by a
    /// rainbow and EOL / EOS arcs.
    pub(crate) fn new() -> Self {
        let mut n = Self::empty();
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

    /// The model cannot answer for this regex.
    pub(crate) fn give_up(&mut self) {
        self.unmodelled = true;
        self.off = true;
    }

    // ---- colors ----

    /// The color of one character.
    pub(crate) fn char_color(&mut self, c: char) -> Color {
        if let Some(co) = self.by_char.get(&c) {
            return *co;
        }
        let co = self.colors.len() as Color;
        self.colors.push(ColorDesc {
            chr: Some(c),
            pseudo: false,
            set: None,
        });
        self.by_char.insert(c, co);
        co
    }

    /// A color of the characters of `set`, distinct from every other.
    pub(crate) fn many_color(&mut self, set: CharSet) -> Color {
        let co = self.colors.len() as Color;
        self.colors.push(ColorDesc {
            chr: None,
            pseudo: false,
            set: Some(set),
        });
        co
    }

    /// `subcolor` and `okcolors`, after the fact: an arc of a set holding
    /// characters that have colors of their own is that many arcs, one of
    /// each such color and one of the rest (none where nothing is left,
    /// and the rest's one character's color where one is), as the
    /// colormap splits a color an atom shares only in part.
    fn split_sets(&mut self) {
        let mut singles: Vec<(char, Color)> =
            self.by_char.iter().map(|(c, co)| (*c, *co)).collect();
        singles.sort_by_key(|(_, co)| *co);
        for s in self.state_list() {
            for a in self.outs(s) {
                let (ty, co, from, to) = (
                    self.arcs[a].ty,
                    self.arcs[a].co,
                    self.arcs[a].from,
                    self.arcs[a].to,
                );
                if ty != PLAIN || co < 0 {
                    continue;
                }
                let Some(set) = self.colors[co as usize].set.clone() else {
                    continue;
                };
                let members: Vec<(char, Color)> = singles
                    .iter()
                    .copied()
                    .filter(|(c, _)| set.contains(*c))
                    .collect();
                let rest = set.finite().map(|all| {
                    all.into_iter()
                        .filter(|c| !members.iter().any(|(m, _)| m == c))
                        .collect::<Vec<char>>()
                });
                for (_, mco) in &members {
                    self.newarc(PLAIN, *mco, from, to);
                }
                match rest.as_deref() {
                    Some([]) => self.freearc(a),
                    Some([only]) => {
                        let oco = self.char_color(*only);
                        self.newarc(PLAIN, oco, from, to);
                        self.freearc(a);
                    }
                    _ => {}
                }
            }
        }
    }

    /// Whether `co` is a set of characters (not one character, not the
    /// rainbow).
    pub(crate) fn is_many(&self, co: Color) -> bool {
        co >= 0 && self.colors[co as usize].chr.is_none()
    }

    fn pseudocolor(&mut self) -> Color {
        let co = self.colors.len() as Color;
        self.colors.push(ColorDesc {
            chr: None,
            pseudo: true,
            set: None,
        });
        co
    }

    fn is_pseudo(&self, co: Color) -> bool {
        co >= 0 && self.colors[co as usize].pseudo
    }

    /// `specialcolors`: the BOS / BOL and EOS / EOL pseudocolors.
    pub(crate) fn specialcolors(&mut self) {
        self.bos = [self.pseudocolor(), self.pseudocolor()];
        self.eos = [self.pseudocolor(), self.pseudocolor()];
    }

    // ---- states ----

    /// `newstate`, appended to the state chain.
    pub(crate) fn newstate(&mut self) -> S {
        if self.off {
            return 0;
        }
        if self.nstates >= MAX_STATES {
            self.give_up();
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
    }

    // ---- arcs ----

    /// `newarc`: an arc, unless one of the same type and color already
    /// joins the two states.
    pub(crate) fn newarc(&mut self, ty: u8, co: Color, from: S, to: S) {
        if self.off {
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
    }

    /// `freearc`.
    fn freearc(&mut self, v: A) {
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
    }

    fn outs(&self, s: S) -> Vec<A> {
        let mut v = Vec::new();
        let mut a = self.states[s].outs;
        while let Some(x) = a {
            v.push(x);
            a = self.arcs[x].outchain;
        }
        v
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
        self.outs(s).iter().any(|a| self.arcs[*a].ty != EMPTY)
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

    /// The colors of a state's out-arcs.
    pub(crate) fn out_colors(&self, s: S) -> Vec<Color> {
        if self.off {
            return Vec::new();
        }
        self.outs(s).iter().map(|a| self.arcs[*a].co).collect()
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

    /// `optimize`, then `findprefix`; `None` where the model cannot say.
    pub(crate) fn prefix(mut self) -> Option<Prefix> {
        if self.off || self.unmodelled {
            return None;
        }
        self.split_sets();
        self.cleanup();
        self.fixempties();
        if !self.fixconstraintloops() {
            return None;
        }
        self.pullback();
        self.pushfwd();
        self.cleanup();
        if self.off {
            return None;
        }
        // `analyze`: no path from `pre` to `post` is `REG_UIMPOSSIBLE`,
        // which `pg_regprefix` answers `REG_NOMATCH`.
        if self.states[self.pre].outs.is_none() {
            return Some(Prefix::NoMatch);
        }
        self.findprefix()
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
    /// dropped; `false` where constraint arcs still form a loop, which
    /// `breakconstraintloop` would split and this model does not.
    fn fixconstraintloops(&mut self) -> bool {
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
            return true;
        }
        // A cycle of constraint arcs: a depth-first search over them.
        let mut color: HashMap<S, u8> = HashMap::new();
        for root in self.state_list() {
            if color.contains_key(&root) {
                continue;
            }
            let mut stack: Vec<(S, Vec<S>)> = vec![(root, self.constraint_succ(root))];
            color.insert(root, 1);
            while let Some((s, succ)) = stack.last_mut() {
                let s = *s;
                match succ.pop() {
                    Some(t) => match color.get(&t) {
                        Some(1) => return false,
                        Some(_) => {}
                        None => {
                            color.insert(t, 1);
                            let next = self.constraint_succ(t);
                            stack.push((t, next));
                        }
                    },
                    None => {
                        color.insert(s, 2);
                        stack.pop();
                    }
                }
            }
        }
        for s in self.state_list() {
            let st = &self.states[s];
            if (st.nins == 0 || st.nouts == 0) && st.flag == 0 {
                self.dropstate(s);
            }
        }
        true
    }

    fn constraint_succ(&self, s: S) -> Vec<S> {
        self.outs(s)
            .into_iter()
            .filter(|a| self.is_constraint(*a))
            .map(|a| self.arcs[a].to)
            .collect()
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
            // The color must be one character, of the simple colormap.
            match self.colors[thiscolor as usize].chr {
                Some(c) if (c as u32) <= MAX_SIMPLE_CHR => prefix.push(c),
                _ => break,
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
            // Not modelled: a word boundary, a lookaround of a set or its
            // complement.
            ("^a\\yb", false, None),
            ("^a(?=[bc])", false, None),
            ("^a(?!b)", false, None),
        ] {
            assert_eq!(prefix(pattern, icase), expected, "{pattern} {icase}");
        }
    }

    /// A regex whose NFA outgrows the model is left to it, not built.
    #[test]
    fn a_huge_regex_is_not_modelled() {
        assert_eq!(prefix("^(?:a{255}){255}", false), None);
    }
}
