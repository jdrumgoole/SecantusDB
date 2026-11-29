//! `regcomp`'s refusals: PostgreSQL's regex parser (`regcomp.c`'s
//! `parse`, `parsebranch`, `parseqatom` and `brackpart`, over
//! `regc_lex.c`'s lexer and `prefixes()`), run in front of whichever engine
//! matches, so a regex PostgreSQL refuses is refused here with its error
//! code and `pg_regerror`'s text (RP-1123).
//!
//! The port keeps the parser's order of checks. [`regcomp`] only checks a
//! regex: the engines (`pg_regex`, `secantus-core`'s `$regex`) still run
//! it; before this, a regex they could not compile was 22P02 with the
//! `regex` crate's message, and one they read differently (`a{2,1}`)
//! matched nothing. [`regprefix`] also builds the regex's NFA as
//! `parseqatom`, `repeat`, `bracket` and `processlacon` build it, over
//! [`crate::regnfa`]'s port of `regc_nfa.c`, for the fixed prefix the
//! planner's estimate reads (RP-423).

use crate::regnfa::{self, CharSet, Color, Nfa, Prefix, RAINBOW, S};
use crate::{Error, Result};

/// `REG_EXTENDED`.
pub(crate) const EXTENDED: u32 = 0o1;
/// `REG_ADVF`: the ARE extensions.
const ADVF: u32 = 0o2;
/// `REG_ADVANCED`, an ARE: `REG_EXTENDED | REG_ADVF`.
pub(crate) const ADVANCED: u32 = EXTENDED | ADVF;
/// `REG_QUOTE`: a literal string.
const QUOTE: u32 = 0o4;
/// `REG_ICASE`.
pub(crate) const ICASE: u32 = 0o10;
/// `REG_NLSTOP`.
const NLSTOP: u32 = 0o100;
/// `REG_NLANCH`.
const NLANCH: u32 = 0o200;
/// `REG_NEWLINE`: `REG_NLSTOP | REG_NLANCH`.
const NEWLINE: u32 = NLSTOP | NLANCH;
/// `REG_EXPANDED`.
const EXPANDED: u32 = 0o40;

/// `_POSIX2_RE_DUP_MAX`, the largest bound.
const DUPMAX: u32 = 255;
/// `DUPINF`, an unbounded repetition.
const DUPINF: u32 = DUPMAX + 1;

/// A subexpression's flags (`regguts.h`).
const LONGER: u32 = 0o1;
const SHORTER: u32 = 0o2;
const MIXED: u32 = 0o4;
const CAP: u32 = 0o10;
const BACKR: u32 = 0o20;
const BRUSE: u32 = 0o40;
const UPPROP: u32 = MIXED | CAP | BACKR;

/// `UP`: the flags that propagate up, a preference clash as `MIXED`.
fn up(f: u32) -> u32 {
    (f & UPPROP) | ((f << 2) & (f << 1) & MIXED)
}

/// `MESSY`.
fn messy(f: u32) -> u32 {
    f & (MIXED | CAP | BACKR)
}

/// `PREF`.
fn pref(f: u32) -> u32 {
    f & (LONGER | SHORTER)
}

/// `COMBINE`.
fn combine(f1: u32, f2: u32) -> u32 {
    let p = if pref(f1) != 0 { pref(f1) } else { pref(f2) };
    up(f1 | f2) | p
}
/// `CHR_MAX`, the largest character an escape may name.
const CHR_MAX: u64 = 0x7fff_fffe;

/// A `regcomp` failure, as `regerrs.h` names and spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegError {
    BadPat,
    ECollate,
    ECtype,
    EEscape,
    ESubreg,
    EBrack,
    EParen,
    EBrace,
    BadBr,
    ERange,
    BadRpt,
    Assert,
    InvArg,
    BadOpt,
}

impl RegError {
    /// `pg_regerror`'s text.
    pub(crate) fn text(self) -> &'static str {
        match self {
            RegError::BadPat => "invalid regexp (reg version 0.8)",
            RegError::ECollate => "invalid collating element",
            RegError::ECtype => "invalid character class",
            RegError::EEscape => "invalid escape \\ sequence",
            RegError::ESubreg => "invalid backreference number",
            RegError::EBrack => "brackets [] not balanced",
            RegError::EParen => "parentheses () not balanced",
            RegError::EBrace => "braces {} not balanced",
            RegError::BadBr => "invalid repetition count(s)",
            RegError::ERange => "invalid character range",
            RegError::BadRpt => "quantifier operand invalid",
            RegError::Assert => "\"can't happen\" -- you found a bug",
            RegError::InvArg => "invalid argument to regex function",
            RegError::BadOpt => "invalid embedded option",
        }
    }
}

/// `RE_compile_and_cache`'s error: 2201B, "invalid regular expression: "
/// and `pg_regerror`'s text.
pub(crate) fn check(pattern: &str, cflags: u32) -> Result<()> {
    regcomp(pattern, cflags)
        .map_err(|e| Error::InvalidRegex(format!("invalid regular expression: {}", e.text())))
}

/// The compile flags `parse_re_flags` reads from a regex function's
/// options, letter by letter, as PostgreSQL does: `e` clears
/// `REG_ADVANCED`, which holds `REG_EXTENDED`, so it leaves a BRE
/// (measured on 15.20: `regexp_replace('a+', 'a+', 'b', 'e')` is `b`).
/// A letter that is no option is the caller's to refuse.
pub(crate) fn options_cflags(options: &str) -> u32 {
    let mut cflags = ADVANCED;
    for c in options.chars() {
        match c {
            'b' => cflags &= !(ADVANCED | QUOTE),
            'c' => cflags &= !ICASE,
            'e' => {
                cflags |= EXTENDED;
                cflags &= !(ADVANCED | QUOTE);
            }
            'i' => cflags |= ICASE,
            'm' | 'n' => cflags |= NEWLINE,
            'p' => {
                cflags |= NLSTOP;
                cflags &= !NLANCH;
            }
            'q' => {
                cflags |= QUOTE;
                cflags &= !ADVANCED;
            }
            's' => cflags &= !NEWLINE,
            't' => cflags &= !EXPANDED,
            'w' => {
                cflags &= !NLSTOP;
                cflags |= NLANCH;
            }
            'x' => cflags |= EXPANDED,
            _ => {}
        }
    }
    cflags
}

/// `jspConvertRegexFlags`: a jsonpath `like_regex` is an ARE, or with `q`
/// a literal string. Its other flags move only the newline handling, which
/// refuses nothing.
pub(crate) fn jsonpath_cflags(flags: &str) -> u32 {
    if flags.contains('q') {
        QUOTE
    } else {
        ADVANCED
    }
}

/// `pg_regcomp`'s answer for `pattern` under `cflags`: `Ok` for a regex it
/// compiles, its first error otherwise.
pub(crate) fn regcomp(pattern: &str, cflags: u32) -> std::result::Result<(), RegError> {
    if cflags & QUOTE != 0 && cflags & (ADVANCED | EXPANDED | NEWLINE) != 0 {
        return Err(RegError::InvArg);
    }
    if cflags & EXTENDED == 0 && cflags & ADVF != 0 {
        return Err(RegError::InvArg);
    }
    let mut v = Vars::new(pattern, cflags, true, Nfa::disabled());
    v.lexstart();
    if v.err.is_none() {
        v.parse(Stop::Eos, false, 0, 0);
    }
    match v.err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// `pg_regprefix` of `regexp_fixed_prefix`'s regex: `pattern` compiled as
/// an ARE (case-insensitively for `icase`), its NFA built and optimised as
/// `regcomp` builds it ([`crate::regnfa`]), and its fixed prefix read.
/// `c_ctype` is whether case folds ASCII letters only (the `"C"`
/// collation). `None` for a regex `regcomp` refuses, or one whose NFA the
/// model does not build (a lookaround constraint of a set or its
/// complement, a word boundary, a constraint loop) (RP-423).
pub(crate) fn regprefix(pattern: &str, icase: bool, c_ctype: bool) -> Option<Prefix> {
    let cflags = ADVANCED | if icase { ICASE } else { 0 };
    let mut v = Vars::new(pattern, cflags, c_ctype, Nfa::new());
    v.lexstart();
    if v.err.is_some() {
        return None;
    }
    if v.cflags & (NLSTOP | NLANCH) != 0 {
        // Newline's own color.
        v.nlcolor = v.nfa.char_color('\n');
    }
    let (init, fin) = (v.nfa.init, v.nfa.final_);
    v.parse(Stop::Eos, false, init, fin);
    if v.err.is_some() {
        return None;
    }
    v.nfa.specialcolors();
    v.nfa.prefix()
}

/// A token, as `regc_lex.c` returns it (the type, and the value where the
/// checks read one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok {
    Empty,
    Eos,
    Plain(char),
    Digit(u32),
    Comma,
    Pipe,
    /// `*`, `+`, `?`, greedy or not.
    Star(bool),
    Plus(bool),
    Quest(bool),
    LBrace,
    /// `}`, greedy or not.
    RBrace(bool),
    /// `(`, capturing or not.
    LParen(bool),
    RParen,
    /// `[`, `true` unless complemented.
    LBracket(bool),
    RBracket,
    Range(char),
    Dot,
    Caret,
    Dollar,
    Collel,
    Eclass,
    Cclass,
    End,
    /// `\d`, `\s`, `\w` (the letter).
    CclassS(char),
    /// `\D`, `\S`, `\W` (the letter, lower-cased).
    CclassC(char),
    Backref(u32),
    SBegin,
    SEnd,
    WBdry,
    NWBdry,
    Lt,
    Gt,
    Lacon(Latype),
}

/// A lookaround constraint's kind (`LATYPE_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Latype {
    AheadPos,
    AheadNeg,
    BehindPos,
    BehindNeg,
}

impl Tok {
    /// The type alone, as `SEE` and `LASTTYPE` compare tokens.
    fn is(self, other: Tok) -> bool {
        std::mem::discriminant(&self) == std::mem::discriminant(&other)
    }
}

/// The lexer's context (`L_ERE`, `L_BRE`, `L_Q`, `L_EBND`, `L_BBND`,
/// `L_BRACK`, `L_CEL`, `L_ECL`, `L_CCL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Con {
    Ere,
    Bre,
    Q,
    Ebnd,
    Bbnd,
    Brack,
    Cel,
    Ecl,
    Ccl,
}

/// `parse`'s stopper: the end of the regex, or a `)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Eos,
    Paren,
}

struct Vars {
    chars: Vec<char>,
    now: usize,
    cflags: u32,
    lexcon: Con,
    nexttype: Tok,
    lasttype: Tok,
    err: Option<RegError>,
    /// Capturing groups opened so far (`v->nsubexp`).
    nsubexp: u32,
    /// Each closed capturing group's subexpression (`v->subs`), by
    /// number.
    subs: Vec<Option<usize>>,
    /// The NFA being built; a disabled one when the regex is only
    /// checked.
    nfa: Nfa,
    /// The subexpressions (`struct subre`), as far as the NFA's shape
    /// depends on them.
    tree: Vec<Subre>,
    /// Whether case folds ASCII letters only.
    c_ctype: bool,
    /// Newline's color, under the newline flags.
    nlcolor: Color,
    /// LACONs so far.
    nlacons: Color,
    /// The bracket expression being read.
    brack: CharSet,
}

impl Vars {
    fn new(pattern: &str, cflags: u32, c_ctype: bool, nfa: Nfa) -> Self {
        Vars {
            chars: pattern.chars().collect(),
            now: 0,
            cflags,
            lexcon: Con::Ere,
            nexttype: Tok::Empty,
            lasttype: Tok::Empty,
            err: None,
            nsubexp: 0,
            subs: Vec::new(),
            nfa,
            tree: Vec::new(),
            c_ctype,
            nlcolor: 0,
            nlacons: 0,
            brack: CharSet::default(),
        }
    }
}

/// A subexpression node, as `parseqatom` reads one: its operator, flags,
/// states and capture number, and its children.
struct Subre {
    op: u8,
    flags: u32,
    begin: S,
    end: S,
    capno: u32,
    child: Option<usize>,
    sibling: Option<usize>,
}

/// A bracket's character or range.
fn brack_add(set: &mut CharSet, lo: char, hi: char) {
    if lo != hi {
        set.ranges.push((lo, hi));
    } else if !set.chars.contains(&lo) {
        set.chars.push(lo);
    }
}

/// The class a class escape names (`\d`, `\s`, `\w`).
fn class_of(k: char) -> &'static str {
    match k {
        'd' => "digit",
        's' => "space",
        _ => "word",
    }
}

/// `pg_wc_isalpha`, `pg_wc_isspace` under the server's UTF-8 locale
/// (measured on 15.20 under `en_US.UTF-8`: `(?é)a` is an invalid embedded
/// option, and `(?x)` skips a no-break space).
fn isalpha(c: char) -> bool {
    c.is_alphabetic()
}

fn isspace(c: char) -> bool {
    c.is_whitespace()
}

/// `regc_locale.c`'s `cnames`: the collating elements a bracket may name.
const CNAMES: &[(&str, char)] = &[
    ("NUL", '\0'),
    ("SOH", '\u{1}'),
    ("STX", '\u{2}'),
    ("ETX", '\u{3}'),
    ("EOT", '\u{4}'),
    ("ENQ", '\u{5}'),
    ("ACK", '\u{6}'),
    ("BEL", '\u{7}'),
    ("alert", '\u{7}'),
    ("BS", '\u{8}'),
    ("backspace", '\u{8}'),
    ("HT", '\t'),
    ("tab", '\t'),
    ("LF", '\n'),
    ("newline", '\n'),
    ("VT", '\u{b}'),
    ("vertical-tab", '\u{b}'),
    ("FF", '\u{c}'),
    ("form-feed", '\u{c}'),
    ("CR", '\r'),
    ("carriage-return", '\r'),
    ("SO", '\u{e}'),
    ("SI", '\u{f}'),
    ("DLE", '\u{10}'),
    ("DC1", '\u{11}'),
    ("DC2", '\u{12}'),
    ("DC3", '\u{13}'),
    ("DC4", '\u{14}'),
    ("NAK", '\u{15}'),
    ("SYN", '\u{16}'),
    ("ETB", '\u{17}'),
    ("CAN", '\u{18}'),
    ("EM", '\u{19}'),
    ("SUB", '\u{1a}'),
    ("ESC", '\u{1b}'),
    ("IS4", '\u{1c}'),
    ("FS", '\u{1c}'),
    ("IS3", '\u{1d}'),
    ("GS", '\u{1d}'),
    ("IS2", '\u{1e}'),
    ("RS", '\u{1e}'),
    ("IS1", '\u{1f}'),
    ("US", '\u{1f}'),
    ("space", ' '),
    ("exclamation-mark", '!'),
    ("quotation-mark", '"'),
    ("number-sign", '#'),
    ("dollar-sign", '$'),
    ("percent-sign", '%'),
    ("ampersand", '&'),
    ("apostrophe", '\''),
    ("left-parenthesis", '('),
    ("right-parenthesis", ')'),
    ("asterisk", '*'),
    ("plus-sign", '+'),
    ("comma", ','),
    ("hyphen", '-'),
    ("hyphen-minus", '-'),
    ("period", '.'),
    ("full-stop", '.'),
    ("slash", '/'),
    ("solidus", '/'),
    ("zero", '0'),
    ("one", '1'),
    ("two", '2'),
    ("three", '3'),
    ("four", '4'),
    ("five", '5'),
    ("six", '6'),
    ("seven", '7'),
    ("eight", '8'),
    ("nine", '9'),
    ("colon", ':'),
    ("semicolon", ';'),
    ("less-than-sign", '<'),
    ("equals-sign", '='),
    ("greater-than-sign", '>'),
    ("question-mark", '?'),
    ("commercial-at", '@'),
    ("left-square-bracket", '['),
    ("backslash", '\\'),
    ("reverse-solidus", '\\'),
    ("right-square-bracket", ']'),
    ("circumflex", '^'),
    ("circumflex-accent", '^'),
    ("underscore", '_'),
    ("low-line", '_'),
    ("grave-accent", '`'),
    ("left-brace", '{'),
    ("left-curly-bracket", '{'),
    ("vertical-line", '|'),
    ("right-brace", '}'),
    ("right-curly-bracket", '}'),
    ("tilde", '~'),
    ("DEL", '\u{7f}'),
];

/// `regc_locale.c`'s `classNames`.
const CLASS_NAMES: &[&str] = &[
    "alnum", "alpha", "ascii", "blank", "cntrl", "digit", "graph", "lower", "print", "punct",
    "space", "upper", "xdigit", "word",
];

impl Vars {
    fn ateos(&self) -> bool {
        self.now >= self.chars.len()
    }

    fn have(&self, n: usize) -> bool {
        self.chars.len() - self.now.min(self.chars.len()) >= n
    }

    fn at(&self, off: usize) -> Option<char> {
        self.chars.get(self.now + off).copied()
    }

    fn next1(&self, c: char) -> bool {
        self.at(0) == Some(c)
    }

    /// `ERR`: the first error stands, and the token stream ends.
    fn error(&mut self, e: RegError) {
        self.nexttype = Tok::Eos;
        if self.err.is_none() {
            self.err = Some(e);
        }
    }

    fn see(&self, t: Tok) -> bool {
        self.nexttype.is(t)
    }

    fn see_stop(&self, stop: Stop) -> bool {
        match stop {
            Stop::Eos => self.see(Tok::Eos),
            Stop::Paren => self.see(Tok::RParen),
        }
    }

    fn eat(&mut self, t: Tok) -> bool {
        if self.see(t) {
            self.next();
            true
        } else {
            false
        }
    }

    /// `RETV`: the token, and success.
    fn ret(&mut self, t: Tok) -> bool {
        self.nexttype = t;
        true
    }

    /// `FAILW`.
    fn fail(&mut self, e: RegError) -> bool {
        self.error(e);
        false
    }

    // ---- regc_lex.c ----

    /// `lexstart`: the director and embedded options, then the first
    /// token.
    fn lexstart(&mut self) {
        self.prefixes();
        if self.err.is_some() {
            return;
        }
        self.lexcon = if self.cflags & QUOTE != 0 {
            Con::Q
        } else if self.cflags & EXTENDED != 0 {
            Con::Ere
        } else {
            Con::Bre
        };
        self.nexttype = Tok::Empty;
        self.next();
    }

    /// `prefixes`.
    fn prefixes(&mut self) {
        if self.cflags & QUOTE != 0 {
            return;
        }
        if self.have(4)
            && self.at(0) == Some('*')
            && self.at(1) == Some('*')
            && self.at(2) == Some('*')
        {
            match self.at(3) {
                Some('?') => {
                    self.error(RegError::BadPat);
                    return;
                }
                Some('=') => {
                    self.cflags |= QUOTE;
                    self.cflags &= !(ADVANCED | EXPANDED | NEWLINE);
                    self.now += 4;
                    return;
                }
                Some(':') => {
                    self.cflags |= ADVANCED;
                    self.now += 4;
                }
                _ => {
                    self.error(RegError::BadRpt);
                    return;
                }
            }
        }
        if self.cflags & ADVANCED != ADVANCED {
            return;
        }
        if self.have(3)
            && self.at(0) == Some('(')
            && self.at(1) == Some('?')
            && self.at(2).is_some_and(isalpha)
        {
            self.now += 2;
            while let Some(c) = self.at(0).filter(|c| isalpha(*c)) {
                match c {
                    'b' => self.cflags &= !(ADVANCED | QUOTE),
                    'c' => self.cflags &= !ICASE,
                    'e' => {
                        self.cflags |= EXTENDED;
                        self.cflags &= !(ADVF | QUOTE);
                    }
                    'i' => self.cflags |= ICASE,
                    'm' | 'n' => self.cflags |= NEWLINE,
                    'p' => {
                        self.cflags |= NLSTOP;
                        self.cflags &= !NLANCH;
                    }
                    'q' => {
                        self.cflags |= QUOTE;
                        self.cflags &= !ADVANCED;
                    }
                    's' => self.cflags &= !NEWLINE,
                    't' => self.cflags &= !EXPANDED,
                    'w' => {
                        self.cflags &= !NLSTOP;
                        self.cflags |= NLANCH;
                    }
                    'x' => self.cflags |= EXPANDED,
                    _ => {
                        self.error(RegError::BadOpt);
                        return;
                    }
                }
                self.now += 1;
            }
            if !self.next1(')') {
                self.error(RegError::BadOpt);
                return;
            }
            self.now += 1;
            if self.cflags & QUOTE != 0 {
                self.cflags &= !(EXPANDED | NEWLINE);
            }
        }
    }

    /// `skip`: an expanded regex's white space and `#` comments.
    fn skip(&mut self) {
        loop {
            while self.at(0).is_some_and(isspace) {
                self.now += 1;
            }
            if !self.next1('#') {
                break;
            }
            while self.at(0).is_some_and(|c| c != '\n') {
                self.now += 1;
            }
        }
    }

    /// `next`: lex one token into `nexttype`.
    fn next(&mut self) -> bool {
        loop {
            if self.err.is_some() {
                return false;
            }
            self.lasttype = self.nexttype;
            if self.cflags & EXPANDED != 0
                && matches!(self.lexcon, Con::Ere | Con::Bre | Con::Ebnd | Con::Bbnd)
            {
                self.skip();
            }
            if self.ateos() {
                return match self.lexcon {
                    Con::Ere | Con::Bre | Con::Q => self.ret(Tok::Eos),
                    Con::Ebnd | Con::Bbnd => self.fail(RegError::EBrace),
                    Con::Brack | Con::Cel | Con::Ecl | Con::Ccl => self.fail(RegError::EBrack),
                };
            }
            let c = self.chars[self.now];
            self.now += 1;
            match self.lexcon {
                Con::Bre => return self.brenext(c),
                Con::Ere => {}
                Con::Q => return self.ret(Tok::Plain(c)),
                Con::Ebnd | Con::Bbnd => {
                    return match c {
                        '0'..='9' => self.ret(Tok::Digit(c as u32 - '0' as u32)),
                        ',' => self.ret(Tok::Comma),
                        '}' if self.lexcon == Con::Ebnd => {
                            self.lexcon = Con::Ere;
                            if self.cflags & ADVF != 0 && self.next1('?') {
                                self.now += 1;
                                return self.ret(Tok::RBrace(false));
                            }
                            self.ret(Tok::RBrace(true))
                        }
                        '\\' if self.lexcon == Con::Bbnd && self.next1('}') => {
                            self.now += 1;
                            self.lexcon = Con::Bre;
                            self.ret(Tok::RBrace(true))
                        }
                        _ => self.fail(RegError::BadBr),
                    };
                }
                Con::Brack => return self.brack_next(c),
                Con::Cel | Con::Ecl | Con::Ccl => {
                    let close = match self.lexcon {
                        Con::Cel => '.',
                        Con::Ecl => '=',
                        _ => ':',
                    };
                    if c == close && self.next1(']') {
                        self.now += 1;
                        self.lexcon = Con::Brack;
                        return self.ret(Tok::End);
                    }
                    return self.ret(Tok::Plain(c));
                }
            }
            // An ERE or an ARE.
            let advf = self.cflags & ADVF != 0;
            return match c {
                '|' => self.ret(Tok::Pipe),
                '*' | '+' | '?' => {
                    let greedy = !(advf && self.next1('?'));
                    if !greedy {
                        self.now += 1;
                    }
                    self.ret(match c {
                        '*' => Tok::Star(greedy),
                        '+' => Tok::Plus(greedy),
                        _ => Tok::Quest(greedy),
                    })
                }
                '{' => {
                    if self.cflags & EXPANDED != 0 {
                        self.skip();
                    }
                    if self.at(0).is_some_and(|d| d.is_ascii_digit()) {
                        self.lexcon = Con::Ebnd;
                        self.ret(Tok::LBrace)
                    } else {
                        self.ret(Tok::Plain(c))
                    }
                }
                '(' => {
                    if advf && self.next1('?') {
                        self.now += 1;
                        let Some(k) = self.at(0) else {
                            return self.fail(RegError::BadRpt);
                        };
                        self.now += 1;
                        match k {
                            ':' => self.ret(Tok::LParen(false)),
                            '#' => {
                                while self.at(0).is_some_and(|c| c != ')') {
                                    self.now += 1;
                                }
                                if !self.ateos() {
                                    self.now += 1;
                                }
                                // `goto next_restart`, with the last type
                                // kept.
                                self.nexttype = self.lasttype;
                                continue;
                            }
                            '=' => self.ret(Tok::Lacon(Latype::AheadPos)),
                            '!' => self.ret(Tok::Lacon(Latype::AheadNeg)),
                            '<' => {
                                let Some(k) = self.at(0) else {
                                    return self.fail(RegError::BadRpt);
                                };
                                self.now += 1;
                                match k {
                                    '=' => self.ret(Tok::Lacon(Latype::BehindPos)),
                                    '!' => self.ret(Tok::Lacon(Latype::BehindNeg)),
                                    _ => self.fail(RegError::BadRpt),
                                }
                            }
                            _ => self.fail(RegError::BadRpt),
                        }
                    } else {
                        self.ret(Tok::LParen(true))
                    }
                }
                ')' => self.ret(Tok::RParen),
                '[' => {
                    if self.word_bracket() {
                        return true;
                    }
                    self.open_bracket()
                }
                '.' => self.ret(Tok::Dot),
                '^' => self.ret(Tok::Caret),
                '$' => self.ret(Tok::Dollar),
                '\\' => {
                    if self.ateos() {
                        return self.fail(RegError::EEscape);
                    }
                    if !advf {
                        let p = self.chars[self.now];
                        self.now += 1;
                        return self.ret(Tok::Plain(p));
                    }
                    self.lexescape()
                }
                _ => self.ret(Tok::Plain(c)),
            };
        }
    }

    /// `[[:<:]]` and `[[:>:]]`, the word boundaries, after a `[`.
    fn word_bracket(&mut self) -> bool {
        if self.have(6)
            && self.at(0) == Some('[')
            && self.at(1) == Some(':')
            && matches!(self.at(2), Some('<' | '>'))
            && self.at(3) == Some(':')
            && self.at(4) == Some(']')
            && self.at(5) == Some(']')
        {
            let lt = self.at(2) == Some('<');
            self.now += 6;
            return self.ret(if lt { Tok::Lt } else { Tok::Gt });
        }
        false
    }

    /// A bracket expression opens.
    fn open_bracket(&mut self) -> bool {
        self.lexcon = Con::Brack;
        if self.next1('^') {
            self.now += 1;
            return self.ret(Tok::LBracket(false));
        }
        self.ret(Tok::LBracket(true))
    }

    /// The `L_BRACK` context.
    fn brack_next(&mut self, c: char) -> bool {
        match c {
            ']' => {
                if self.lasttype.is(Tok::LBracket(true)) {
                    self.ret(Tok::Plain(c))
                } else {
                    self.lexcon = if self.cflags & EXTENDED != 0 {
                        Con::Ere
                    } else {
                        Con::Bre
                    };
                    self.ret(Tok::RBracket)
                }
            }
            '\\' => {
                if self.cflags & ADVF == 0 {
                    return self.ret(Tok::Plain(c));
                }
                if self.ateos() {
                    return self.fail(RegError::EEscape);
                }
                if !self.lexescape() {
                    return false;
                }
                match self.nexttype {
                    Tok::Plain(_) | Tok::CclassS(_) | Tok::CclassC(_) => true,
                    _ => self.fail(RegError::EEscape),
                }
            }
            '-' => {
                if self.lasttype.is(Tok::LBracket(true)) || self.next1(']') {
                    self.ret(Tok::Plain(c))
                } else {
                    self.ret(Tok::Range(c))
                }
            }
            '[' => {
                let Some(k) = self.at(0) else {
                    return self.fail(RegError::EBrack);
                };
                self.now += 1;
                match k {
                    '.' => {
                        self.lexcon = Con::Cel;
                        self.ret(Tok::Collel)
                    }
                    '=' => {
                        self.lexcon = Con::Ecl;
                        self.ret(Tok::Eclass)
                    }
                    ':' => {
                        self.lexcon = Con::Ccl;
                        self.ret(Tok::Cclass)
                    }
                    _ => {
                        self.now -= 1;
                        self.ret(Tok::Plain(c))
                    }
                }
            }
            _ => self.ret(Tok::Plain(c)),
        }
    }

    /// `lexescape`: an ARE's backslash sequence, the backslash eaten.
    fn lexescape(&mut self) -> bool {
        let c = self.chars[self.now];
        self.now += 1;
        if !c.is_ascii_alphanumeric() {
            return self.ret(Tok::Plain(c));
        }
        match c {
            'a' => self.ret(Tok::Plain('\u{7}')),
            'A' => self.ret(Tok::SBegin),
            'b' => self.ret(Tok::Plain('\u{8}')),
            'B' => self.ret(Tok::Plain('\\')),
            'c' => {
                let Some(n) = self.at(0) else {
                    return self.fail(RegError::EEscape);
                };
                self.now += 1;
                self.ret(Tok::Plain(char::from_u32(n as u32 & 0o37).unwrap_or('\0')))
            }
            'd' | 's' | 'w' => self.ret(Tok::CclassS(c)),
            'D' | 'S' | 'W' => self.ret(Tok::CclassC(c.to_ascii_lowercase())),
            'e' => self.ret(Tok::Plain('\u{1b}')),
            'f' => self.ret(Tok::Plain('\u{c}')),
            'm' => self.ret(Tok::Lt),
            'M' => self.ret(Tok::Gt),
            'n' => self.ret(Tok::Plain('\n')),
            'r' => self.ret(Tok::Plain('\r')),
            't' => self.ret(Tok::Plain('\t')),
            'v' => self.ret(Tok::Plain('\u{b}')),
            'u' | 'U' | 'x' => {
                let (min, max) = match c {
                    'u' => (4, 4),
                    'U' => (8, 8),
                    _ => (1, 255),
                };
                match self.lexdigits(16, min, max) {
                    Some(n) if n <= CHR_MAX => self.ret(Tok::Plain(
                        char::from_u32(n as u32).unwrap_or(char::REPLACEMENT_CHARACTER),
                    )),
                    _ => self.fail(RegError::EEscape),
                }
            }
            'y' => self.ret(Tok::WBdry),
            'Y' => self.ret(Tok::NWBdry),
            'Z' => self.ret(Tok::SEnd),
            '1'..='9' => {
                let save = self.now;
                self.now -= 1;
                let Some(n) = self.lexdigits(10, 1, 255) else {
                    return self.fail(RegError::EEscape);
                };
                if self.now == save || (n > 0 && n <= u64::from(self.nsubexp)) {
                    return self.ret(Tok::Backref(u32::try_from(n).unwrap_or(u32::MAX)));
                }
                // Not a back reference after all: an octal escape.
                self.now = save;
                self.octal()
            }
            '0' => self.octal(),
            // An unknown ASCII letter is reserved.
            _ => self.fail(RegError::EEscape),
        }
    }

    /// The octal escape whose first digit was just read.
    fn octal(&mut self) -> bool {
        self.now -= 1;
        let Some(mut n) = self.lexdigits(8, 1, 3) else {
            return self.fail(RegError::EEscape);
        };
        if n > 0xff {
            self.now -= 1;
            n >>= 3;
        }
        self.ret(Tok::Plain(char::from_u32(n as u32).unwrap_or('\0')))
    }

    /// `lexdigits`: `None` (`REG_EESCAPE`) for fewer than `minlen` digits.
    /// The value wraps as `uchr` does.
    fn lexdigits(&mut self, base: u32, minlen: usize, maxlen: usize) -> Option<u64> {
        let mut n: u32 = 0;
        let mut len = 0;
        while len < maxlen && !self.ateos() {
            let c = self.chars[self.now];
            self.now += 1;
            let d = match c {
                '0'..='9' => c as u32 - '0' as u32,
                'a'..='f' => c as u32 - 'a' as u32 + 10,
                'A'..='F' => c as u32 - 'A' as u32 + 10,
                _ => u32::MAX,
            };
            if d >= base {
                self.now -= 1;
                break;
            }
            n = n.wrapping_mul(base).wrapping_add(d);
            len += 1;
        }
        (len >= minlen).then_some(u64::from(n))
    }

    /// `brenext`: a BRE's token.
    fn brenext(&mut self, c: char) -> bool {
        match c {
            '*' => {
                if self.lasttype.is(Tok::Empty)
                    || self.lasttype.is(Tok::LParen(true))
                    || self.lasttype.is(Tok::Caret)
                {
                    return self.ret(Tok::Plain(c));
                }
                return self.ret(Tok::Star(true));
            }
            '[' => {
                if self.word_bracket() {
                    return true;
                }
                return self.open_bracket();
            }
            '.' => return self.ret(Tok::Dot),
            '^' => {
                if self.lasttype.is(Tok::Empty) || self.lasttype.is(Tok::LParen(true)) {
                    return self.ret(Tok::Caret);
                }
                return self.ret(Tok::Plain(c));
            }
            '$' => {
                if self.cflags & EXPANDED != 0 {
                    self.skip();
                }
                if self.ateos() || (self.at(0) == Some('\\') && self.at(1) == Some(')')) {
                    return self.ret(Tok::Dollar);
                }
                return self.ret(Tok::Plain(c));
            }
            '\\' => {}
            _ => return self.ret(Tok::Plain(c)),
        }
        let Some(c) = self.at(0) else {
            return self.fail(RegError::EEscape);
        };
        self.now += 1;
        match c {
            '{' => {
                self.lexcon = Con::Bbnd;
                self.ret(Tok::LBrace)
            }
            '(' => self.ret(Tok::LParen(true)),
            ')' => self.ret(Tok::RParen),
            '<' => self.ret(Tok::Lt),
            '>' => self.ret(Tok::Gt),
            '1'..='9' => self.ret(Tok::Backref(c as u32 - '0' as u32)),
            _ => self.ret(Tok::Plain(c)),
        }
    }

    // ---- regcomp.c ----

    /// `subre`: a subexpression node.
    fn subre(&mut self, op: u8, flags: u32, begin: S, end: S) -> usize {
        self.tree.push(Subre {
            op,
            flags,
            begin,
            end,
            capno: 0,
            child: None,
            sibling: None,
        });
        self.tree.len() - 1
    }

    /// `EMPTYARC`.
    fn emptyarc(&mut self, from: S, to: S) {
        self.nfa.newarc(regnfa::EMPTY, 0, from, to);
    }

    /// `parse`: alternatives up to `stopper`, between `init` and `fin`.
    fn parse(&mut self, stopper: Stop, lacon: bool, init: S, fin: S) -> usize {
        let branches = self.subre(b'|', LONGER, init, fin);
        let mut lastbranch: Option<usize> = None;
        loop {
            let left = self.nfa.newstate();
            let right = self.nfa.newstate();
            self.emptyarc(init, left);
            self.emptyarc(right, fin);
            let branch = self.parsebranch(stopper, lacon, left, right, false);
            if self.err.is_some() {
                return branches;
            }
            match lastbranch {
                Some(l) => self.tree[l].sibling = Some(branch),
                None => self.tree[branches].child = Some(branch),
            }
            let f = self.tree[branches].flags | self.tree[branch].flags;
            self.tree[branches].flags |= up(f);
            lastbranch = Some(branch);
            if !self.eat(Tok::Pipe) {
                break;
            }
        }
        if !self.see_stop(stopper) {
            // A `)` the regex never reaches.
            self.error(RegError::EParen);
        }
        if lastbranch == self.tree[branches].child {
            // Only one branch.
            return lastbranch.expect("a branch");
        }
        if messy(self.tree[branches].flags) == 0 {
            self.tree[branches].child = None;
            self.tree[branches].op = b'=';
        }
        branches
    }

    /// `parsebranch`: one alternative, between `left` and `right`.
    fn parsebranch(
        &mut self,
        stopper: Stop,
        lacon: bool,
        left: S,
        right: S,
        partial: bool,
    ) -> usize {
        let _ = partial;
        let mut lp = left;
        let mut seencontent = false;
        let mut t = self.subre(b'=', 0, left, right);
        while !self.see(Tok::Pipe) && !self.see_stop(stopper) && !self.see(Tok::Eos) {
            if seencontent {
                // Implicit concatenation.
                lp = self.nfa.newstate();
                self.nfa.moveins(right, lp);
            }
            seencontent = true;
            t = self.parseqatom(stopper, lacon, lp, right, t);
            if self.err.is_some() {
                return t;
            }
        }
        if !seencontent {
            self.emptyarc(left, right);
        }
        t
    }

    /// `ARCV`.
    fn arcv(&mut self, ty: u8, co: Color, lp: S, rp: S) {
        self.nfa.newarc(ty, co, lp, rp);
    }

    /// `parseqatom`: an atom or constraint and its quantifier, between
    /// `lp` and `rp`, `top` the branch's subexpression so far.
    fn parseqatom(&mut self, stopper: Stop, lacon: bool, lp: S, rp: S, top: usize) -> usize {
        #[derive(PartialEq)]
        enum Kind {
            Paren,
            Backref,
            Other,
        }
        let mut top = top;
        let mut atom: Option<usize> = None;
        let mut subno = 0usize;
        let mut kind = Kind::Other;
        let nlanch = self.cflags & NLANCH != 0;
        match self.nexttype {
            // Constraints take no quantifier.
            Tok::Caret => {
                self.arcv(regnfa::CARET, 1, lp, rp);
                if nlanch {
                    self.arcv(regnfa::BEHIND, self.nlcolor, lp, rp);
                }
                self.next();
                return top;
            }
            Tok::Dollar => {
                self.arcv(regnfa::DOLLAR, 1, lp, rp);
                if nlanch {
                    self.arcv(regnfa::AHEAD, self.nlcolor, lp, rp);
                }
                self.next();
                return top;
            }
            Tok::SBegin => {
                self.arcv(regnfa::CARET, 1, lp, rp);
                self.arcv(regnfa::CARET, 0, lp, rp);
                self.next();
                return top;
            }
            Tok::SEnd => {
                self.arcv(regnfa::DOLLAR, 1, lp, rp);
                self.arcv(regnfa::DOLLAR, 0, lp, rp);
                self.next();
                return top;
            }
            // Word boundaries: lookaround arcs over the word characters'
            // colors, which the model does not keep.
            Tok::Lt | Tok::Gt | Tok::WBdry | Tok::NWBdry => {
                self.nfa.give_up();
                self.next();
                return top;
            }
            Tok::Lacon(latype) => {
                self.next();
                let s = self.nfa.newstate();
                let s2 = self.nfa.newstate();
                self.parse(Stop::Paren, true, s, s2);
                if self.err.is_some() {
                    return top;
                }
                self.next();
                self.processlacon(s, s2, latype, lp, rp);
                return top;
            }
            Tok::Star(_) | Tok::Plus(_) | Tok::Quest(_) | Tok::LBrace => {
                self.error(RegError::BadRpt);
                return top;
            }
            Tok::RParen => {
                // Legal in an ERE, "due to specification botch".
                if self.cflags & ADVANCED != EXTENDED {
                    self.error(RegError::EParen);
                    return top;
                }
                self.onechr(')', lp, rp);
                self.next();
            }
            Tok::Plain(c) => {
                self.onechr(c, lp, rp);
                self.next();
            }
            Tok::LBracket(positive) => {
                self.bracket(lp, rp, positive);
                if self.err.is_some() {
                    return top;
                }
                self.next();
            }
            Tok::CclassS(k) => {
                let set = CharSet {
                    classes: vec![class_of(k)],
                    ..self.charset()
                };
                self.set_arc(set, lp, rp);
                self.next();
            }
            Tok::CclassC(k) => {
                // `charclasscomplement`: newline too, whatever the flags.
                let set = CharSet {
                    classes: vec![class_of(k)],
                    negated: true,
                    ..self.charset()
                };
                self.set_arc(set, lp, rp);
                self.next();
            }
            Tok::Dot => {
                if self.cflags & NLSTOP != 0 {
                    // Every color but newline's.
                    let set = CharSet {
                        chars: vec!['\n'],
                        negated: true,
                        ..self.charset()
                    };
                    self.set_arc(set, lp, rp);
                } else {
                    self.nfa.newarc(regnfa::PLAIN, RAINBOW, lp, rp);
                }
                self.next();
            }
            Tok::LParen(cap) => {
                // A lookaround's groups do not capture.
                let cap = cap && !lacon;
                if cap {
                    self.nsubexp += 1;
                    subno = self.nsubexp as usize;
                    kind = Kind::Paren;
                }
                self.next();
                // Separate endpoint states keep the sub-NFA distinct from
                // what surrounds it, for a back reference to copy.
                let s = self.nfa.newstate();
                let s2 = self.nfa.newstate();
                self.emptyarc(lp, s);
                self.emptyarc(s2, rp);
                let a = self.parse(Stop::Paren, lacon, s, s2);
                if self.err.is_some() {
                    return top;
                }
                self.next();
                if self.err.is_some() {
                    return top;
                }
                if cap {
                    let a = if self.tree[a].capno == 0 {
                        self.tree[a].flags |= CAP;
                        self.tree[a].capno = subno as u32;
                        a
                    } else {
                        // A no-op wrapper for `((x))`.
                        let f = self.tree[a].flags | CAP;
                        let t = self.subre(b'(', f, s, s2);
                        self.tree[t].capno = subno as u32;
                        self.tree[t].child = Some(a);
                        t
                    };
                    if self.subs.len() <= subno {
                        self.subs.resize(subno + 1, None);
                    }
                    self.subs[subno] = Some(a);
                    atom = Some(a);
                } else {
                    atom = Some(a);
                }
            }
            Tok::Backref(n) => {
                let n = n as usize;
                let target = self.subs.get(n).copied().flatten();
                let Some(target) = target.filter(|_| !lacon) else {
                    self.error(RegError::ESubreg);
                    return top;
                };
                subno = n;
                kind = Kind::Backref;
                let a = self.subre(b'b', BACKR, lp, rp);
                self.tree[target].flags |= BRUSE;
                self.emptyarc(lp, rp);
                self.next();
                atom = Some(a);
            }
            _ => {
                self.error(RegError::Assert);
                return top;
            }
        }
        if self.err.is_some() {
            return top;
        }
        // The quantifier.
        let prefer = |greedy: bool| if greedy { LONGER } else { SHORTER };
        let (m, n, qprefer) = match self.nexttype {
            Tok::Star(g) => {
                self.next();
                (0, DUPINF, prefer(g))
            }
            Tok::Plus(g) => {
                self.next();
                (1, DUPINF, prefer(g))
            }
            Tok::Quest(g) => {
                self.next();
                (0, 1, prefer(g))
            }
            Tok::LBrace => {
                self.next();
                let m = self.scannum();
                let (n, qprefer) = if self.eat(Tok::Comma) {
                    let n = if self.see(Tok::Digit(0)) {
                        self.scannum()
                    } else {
                        DUPINF
                    };
                    if m > n {
                        self.error(RegError::BadBr);
                        return top;
                    }
                    // `{m,n}` exercises preference, even if it is `{m,m}`.
                    let g = !matches!(self.nexttype, Tok::RBrace(false));
                    (n, prefer(g))
                } else {
                    (m, 0)
                };
                if !self.see(Tok::RBrace(true)) {
                    self.error(RegError::BadBr);
                    return top;
                }
                self.next();
                (m, n, qprefer)
            }
            _ => (1, 1, 0),
        };
        // `{0}` cancels everything; a capturing group's states stay, as a
        // back reference may still name it.
        if m == 0 && n == 0 {
            match atom {
                Some(a) if self.tree[a].flags & CAP != 0 => {
                    let (b, e) = (self.tree[a].begin, self.tree[a].end);
                    self.nfa.delsub(lp, b);
                    self.nfa.delsub(e, rp);
                }
                _ => self.nfa.delsub(lp, rp),
            }
            self.emptyarc(lp, rp);
            return top;
        }
        // Not a messy case: the easy part.
        let f = self.tree[top].flags | qprefer | atom.map_or(0, |a| self.tree[a].flags);
        if kind == Kind::Other && messy(up(f)) == 0 {
            if !(m == 1 && n == 1) {
                self.repeat(lp, rp, m, n);
            }
            self.tree[top].flags = f;
            return top;
        }
        // The hard part: capturing parentheses, a back reference, a
        // short / long clash, or an atom holding one of those.
        let atom = match atom {
            Some(a) => a,
            None => self.subre(b'=', 0, lp, rp),
        };
        if self.tree[atom].begin == lp || self.tree[atom].end == rp {
            let s = self.nfa.newstate();
            let s2 = self.nfa.newstate();
            self.nfa.moveouts(lp, s);
            self.nfa.moveins(rp, s2);
            self.tree[atom].begin = s;
            self.tree[atom].end = s2;
        } else {
            // Disconnect it from `lp` and `rp`: the EMPTY arcs go.
            let (b, e) = (self.tree[atom].begin, self.tree[atom].end);
            self.nfa.delsub(lp, b);
            self.nfa.delsub(e, rp);
        }
        let s = self.nfa.newstate();
        self.emptyarc(lp, s);
        let af = self.tree[atom].flags;
        let t = self.subre(b'.', combine(qprefer, af), lp, rp);
        self.tree[t].child = Some(atom);
        let tf = self.tree[top].flags;
        let (tb, _) = (self.tree[top].begin, self.tree[top].end);
        let prefix = self.subre(b'=', tf, tb, lp);
        self.tree[top].child = Some(prefix);
        self.tree[top].op = b'.';
        self.tree[prefix].sibling = Some(t);
        let (ab, ae) = (self.tree[atom].begin, self.tree[atom].end);
        if kind == Kind::Backref {
            // The back reference is a copy of the group it names, its
            // constraints not enforced.
            self.nfa.delsub(ab, ae);
            let target = self.subs[subno].expect("closed group");
            let (gb, ge) = (self.tree[target].begin, self.tree[target].end);
            self.nfa.dupnfa(gb, ge, ab, ae);
            self.nfa.removeconstraints(ab, ae);
        }
        let s2 = if kind == Kind::Backref {
            self.emptyarc(s, ab);
            self.repeat(ab, ae, m, n);
            let f = self.tree[atom].flags;
            self.tree[atom].flags |= combine(qprefer, f);
            ae
        } else if m == 1
            && n == 1
            && (qprefer == 0
                || af & (LONGER | SHORTER | MIXED) == 0
                || qprefer == af & (LONGER | SHORTER | MIXED))
        {
            // No quantifier, or a vacuous one.
            self.emptyarc(s, ab);
            ae
        } else if af & (CAP | BACKR) == 0 {
            // Nothing captured or referenced inside: a plain node.
            self.emptyarc(s, ab);
            self.repeat(ab, ae, m, n);
            let f = combine(qprefer, af);
            let t2 = self.subre(b'=', f, ab, ae);
            self.tree[t].child = Some(t2);
            ae
        } else if m > 0 && af & BACKR == 0 {
            // `x{m,n}` as `x{m-1,n-1}x`, capturing only in the second x.
            self.nfa.dupnfa(ab, ae, s, ab);
            let n1 = if n == DUPINF { n } else { n - 1 };
            self.repeat(s, ab, m - 1, n1);
            let f = combine(qprefer, af);
            let t2 = self.subre(b'.', f, s, ae);
            let c = self.subre(b'=', pref(f), s, ab);
            self.tree[t2].child = Some(c);
            self.tree[c].sibling = Some(atom);
            self.tree[t].child = Some(t2);
            ae
        } else {
            // The general case: an iteration node.
            let ns = self.nfa.newstate();
            self.nfa.moveouts(ae, ns);
            self.nfa.dupnfa(ab, ae, s, ns);
            self.repeat(s, ns, m, n);
            let f = combine(qprefer, af);
            let t2 = self.subre(b'*', f, s, ns);
            self.tree[t2].child = Some(atom);
            self.tree[t].child = Some(t2);
            ns
        };
        // The rest of the branch, postponed until the skeleton is built.
        let t = self.tree[prefix].sibling.expect("t");
        if !(self.see(Tok::Pipe) || self.see_stop(stopper) || self.see(Tok::Eos)) {
            let rest = self.parsebranch(stopper, lacon, s2, rp, true);
            let tc = self.tree[t].child.expect("atom");
            self.tree[tc].sibling = Some(rest);
            if self.err.is_some() {
                return top;
            }
            let (tf, rf) = (self.tree[t].flags, self.tree[rest].flags);
            self.tree[t].flags |= combine(tf, rf);
            let (tpf, tf) = (self.tree[top].flags, self.tree[t].flags);
            self.tree[top].flags |= combine(tpf, tf);
            if self.tree[prefix].begin == self.tree[prefix].end {
                // The messy atom was the first thing in the branch.
                self.tree[top].child = Some(tc);
            } else if self.tree[tc].op == b'='
                && self.tree[rest].op == b'='
                && messy(up(self.tree[tc].flags | self.tree[rest].flags)) == 0
            {
                self.tree[t].op = b'=';
                self.tree[t].flags = combine(self.tree[tc].flags, self.tree[rest].flags);
                self.tree[t].child = None;
            }
        } else {
            self.emptyarc(s2, rp);
            let tc = self.tree[t].child.expect("atom");
            self.tree[prefix].sibling = Some(tc);
            let (tpf, cf) = (self.tree[top].flags, self.tree[tc].flags);
            self.tree[top].flags |= combine(tpf, cf);
            if self.tree[prefix].begin == self.tree[prefix].end {
                self.tree[prefix].sibling = None;
                top = tc;
            }
        }
        top
    }

    /// `repeat`: the sub-NFA between `lp` and `rp` repeated `m` to `n`
    /// times, as `regcomp.c` builds it.
    fn repeat(&mut self, lp: S, rp: S, m: u32, n: u32) {
        const SOME: u32 = 2;
        const INF: u32 = 3;
        let reduce = |x: u32| {
            if x == DUPINF {
                INF
            } else if x > 1 {
                SOME
            } else {
                x
            }
        };
        if self.nfa.is_off() {
            return;
        }
        match (reduce(m), reduce(n)) {
            (0, 0) => {
                self.nfa.delsub(lp, rp);
                self.emptyarc(lp, rp);
            }
            // `x|`.
            (0, 1) => self.emptyarc(lp, rp),
            // `x{1,n}|`.
            (0, SOME) => {
                self.repeat(lp, rp, 1, n);
                self.emptyarc(lp, rp);
            }
            // Loop `x` around.
            (0, INF) => {
                let s = self.nfa.newstate();
                self.nfa.moveouts(lp, s);
                self.nfa.moveins(rp, s);
                self.emptyarc(lp, s);
                self.emptyarc(s, rp);
            }
            (1, 1) => {}
            // `x{0,n-1}x` = `(x{1,n-1}|)x`.
            (1, SOME) => {
                let s = self.nfa.newstate();
                self.nfa.moveouts(lp, s);
                self.nfa.dupnfa(s, rp, lp, s);
                self.repeat(lp, s, 1, n - 1);
                self.emptyarc(lp, s);
            }
            // A loopback arc.
            (1, INF) => {
                let s = self.nfa.newstate();
                let s2 = self.nfa.newstate();
                self.nfa.moveouts(lp, s);
                self.nfa.moveins(rp, s2);
                self.emptyarc(lp, s);
                self.emptyarc(s2, rp);
                self.emptyarc(s2, s);
            }
            // `x{m-1,n-1}x`.
            (SOME, SOME) => {
                let s = self.nfa.newstate();
                self.nfa.moveouts(lp, s);
                self.nfa.dupnfa(s, rp, lp, s);
                self.repeat(lp, s, m - 1, n - 1);
            }
            // `x{m-1,}x`.
            (SOME, INF) => {
                let s = self.nfa.newstate();
                self.nfa.moveouts(lp, s);
                self.nfa.dupnfa(s, rp, lp, s);
                self.repeat(lp, s, m - 1, n);
            }
            _ => self.error(RegError::Assert),
        }
    }

    /// `processlacon`: a lookaround constraint of one color set becomes
    /// AHEAD / BEHIND arcs of its colors; any other is a LACON arc.
    fn processlacon(&mut self, begin: S, end: S, latype: Latype, lp: S, rp: S) {
        if let Some(s1) = self.nfa.single_color_transition(begin, end) {
            match latype {
                Latype::AheadPos | Latype::BehindPos => {
                    // A color set's AHEAD / BEHIND arcs meet plain arcs
                    // color by color, which the model cannot.
                    let colors = self.nfa.out_colors(s1);
                    if colors.iter().any(|c| self.nfa.is_many(*c)) {
                        self.nfa.give_up();
                        return;
                    }
                    let ty = if latype == Latype::AheadPos {
                        regnfa::AHEAD
                    } else {
                        regnfa::BEHIND
                    };
                    self.nfa.cloneouts(s1, lp, rp, ty);
                    return;
                }
                // The complement of the color set: not modelled.
                Latype::AheadNeg | Latype::BehindNeg => {
                    self.nfa.give_up();
                    return;
                }
            }
        }
        self.nlacons += 1;
        let n = self.nlacons;
        self.nfa.newarc(regnfa::LACON, n, lp, rp);
    }

    /// `allcases`: a character's lower- and upper-case forms.
    fn allcases(&self, c: char) -> (char, char) {
        (
            regnfa::tolower(c, self.c_ctype),
            regnfa::toupper(c, self.c_ctype),
        )
    }

    /// An empty set under the regex's case rules.
    fn charset(&self) -> CharSet {
        CharSet {
            icase: self.cflags & ICASE != 0,
            c_ctype: self.c_ctype,
            ..CharSet::default()
        }
    }

    /// The arc of a set of characters: its one character's color where
    /// it has one, a color of the set otherwise.
    fn set_arc(&mut self, set: CharSet, lp: S, rp: S) {
        let co = match set.finite().as_deref() {
            Some([c]) => self.nfa.char_color(*c),
            _ => self.nfa.many_color(set),
        };
        self.nfa.newarc(regnfa::PLAIN, co, lp, rp);
    }

    /// `onechr`: a plain character's arc, and its other case's where the
    /// match ignores case.
    fn onechr(&mut self, c: char, lp: S, rp: S) {
        if self.cflags & ICASE == 0 {
            let co = self.nfa.char_color(c);
            self.nfa.newarc(regnfa::PLAIN, co, lp, rp);
            return;
        }
        let (lc, uc) = self.allcases(c);
        let chars = if lc == uc { vec![lc] } else { vec![lc, uc] };
        let set = CharSet {
            chars,
            icase: false,
            ..self.charset()
        };
        self.set_arc(set, lp, rp);
    }

    /// `scannum`: a bound, at most `DUPMAX`.
    fn scannum(&mut self) -> u32 {
        let mut n = 0;
        while let Tok::Digit(d) = self.nexttype {
            if n >= DUPMAX {
                break;
            }
            n = n * 10 + d;
            self.next();
        }
        if self.see(Tok::Digit(0)) || n > DUPMAX {
            self.error(RegError::BadBr);
            return 0;
        }
        n
    }

    /// `bracket` / `cbracket`: a bracket expression's parts, up to its
    /// `]`, and their arcs.
    fn bracket(&mut self, lp: S, rp: S, positive: bool) {
        self.brack = CharSet::default();
        self.next();
        while !self.see(Tok::RBracket) && !self.see(Tok::Eos) {
            self.brackpart();
        }
        if self.err.is_some() {
            return;
        }
        let mut set = std::mem::take(&mut self.brack);
        set.icase = self.cflags & ICASE != 0;
        set.c_ctype = self.c_ctype;
        if !positive {
            // `cbracket`: in `REG_NLSTOP` mode newline is not in the
            // complement.
            if self.cflags & NLSTOP != 0 && !set.chars.contains(&'\n') {
                set.chars.push('\n');
            }
            set.negated = true;
        }
        self.set_arc(set, lp, rp);
    }

    /// `brackpart`: one character, range, class or element.
    fn brackpart(&mut self) {
        let startc = match self.nexttype {
            Tok::Range(_) => {
                self.error(RegError::ERange);
                return;
            }
            Tok::Plain(c) => {
                self.next();
                if !self.see(Tok::Range('-')) {
                    brack_add(&mut self.brack, c, c);
                    return;
                }
                c
            }
            Tok::Collel => match self.scanplain(RegError::ECollate) {
                Some(name) => match element(&name) {
                    Some(c) => c,
                    None => {
                        self.error(RegError::ECollate);
                        return;
                    }
                },
                None => return,
            },
            Tok::Eclass => {
                if let Some(name) = self.scanplain(RegError::ECollate) {
                    match element(&name) {
                        // An equivalence class is its one character.
                        Some(c) => brack_add(&mut self.brack, c, c),
                        None => self.error(RegError::ECollate),
                    }
                }
                return;
            }
            Tok::Cclass => {
                if let Some(name) = self.scanplain(RegError::ECtype) {
                    match CLASS_NAMES.iter().find(|n| **n == name) {
                        Some(n) => self.brack.classes.push(n),
                        None => self.error(RegError::ECtype),
                    }
                }
                return;
            }
            Tok::CclassS(k) => {
                self.brack.classes.push(class_of(k));
                self.next();
                return;
            }
            Tok::CclassC(k) => {
                self.brack.complemented.push(class_of(k));
                self.next();
                return;
            }
            _ => {
                self.error(RegError::Assert);
                return;
            }
        };
        let endc = if self.eat(Tok::Range('-')) {
            match self.nexttype {
                Tok::Plain(c) | Tok::Range(c) => {
                    self.next();
                    c
                }
                Tok::Collel => match self.scanplain(RegError::ECollate) {
                    Some(name) => match element(&name) {
                        Some(c) => c,
                        None => {
                            self.error(RegError::ECollate);
                            return;
                        }
                    },
                    None => return,
                },
                _ => {
                    self.error(RegError::ERange);
                    return;
                }
            }
        } else {
            startc
        };
        if startc > endc {
            self.error(RegError::ERange);
            return;
        }
        brack_add(&mut self.brack, startc, endc);
    }

    /// `scanplain`: the name inside `[. .]`, `[= =]` or `[: :]`; `None`
    /// after an error (`empty` for an empty name).
    fn scanplain(&mut self, empty: RegError) -> Option<String> {
        self.next();
        let mut name = String::new();
        while let Tok::Plain(c) = self.nexttype {
            name.push(c);
            self.next();
        }
        if self.err.is_some() {
            return None;
        }
        self.next();
        if self.err.is_some() {
            return None;
        }
        if name.is_empty() {
            self.error(empty);
            return None;
        }
        Some(name)
    }
}

/// `element`: a collating element's character, a single character or a
/// name from `cnames`.
fn element(name: &str) -> Option<char> {
    let mut chars = name.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return Some(c);
    }
    CNAMES.iter().find(|(n, _)| *n == name).map(|(_, c)| *c)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn are(p: &str) -> std::result::Result<(), RegError> {
        regcomp(p, ADVANCED)
    }

    /// Each answer measured on PostgreSQL 15.20 (`select 'a' ~ p`).
    #[test]
    fn refusals_match_postgres() {
        use RegError::*;
        let cases: &[(&str, Option<RegError>)] = &[
            ("(", Some(EParen)),
            (")", Some(EParen)),
            ("a)", Some(EParen)),
            ("(?z)a", Some(BadOpt)),
            ("a{2,1}", Some(BadBr)),
            ("a{256}", Some(BadBr)),
            ("a{255}", None),
            ("a{1", Some(EBrace)),
            ("a{1x}", Some(BadBr)),
            ("a{1,2,3}", Some(BadBr)),
            ("a{,2}", None),
            ("*a", Some(BadRpt)),
            ("a**", Some(BadRpt)),
            ("^*", Some(BadRpt)),
            ("a|*", Some(BadRpt)),
            ("(*)", Some(BadRpt)),
            ("(?=a)*", Some(BadRpt)),
            ("$*", Some(BadRpt)),
            (r"\y*", Some(BadRpt)),
            ("[", Some(EBrack)),
            ("[a", Some(EBrack)),
            ("[]", Some(EBrack)),
            ("[]a]", None),
            ("[^]", Some(EBrack)),
            ("[z-a]", Some(ERange)),
            (r"[a-\d]", Some(ERange)),
            (r"[\d-a]", Some(ERange)),
            ("[[:foo:]]", Some(ECtype)),
            ("[[:alpha:]]", None),
            ("[[:word:]]", None),
            ("[[::]]", Some(ECtype)),
            ("[[.a.]]", None),
            ("[[.ab.]]", Some(ECollate)),
            ("[[.space.]]", None),
            ("[[.hyphen.]-z]", None),
            ("[[=a=]]", None),
            ("[[=ab=]]", Some(ECollate)),
            (r"\1", Some(ESubreg)),
            (r"(a)\1", None),
            (r"(a\1)", Some(ESubreg)),
            (r"(?=\1)", Some(ESubreg)),
            (r"(a)(?=\1)", Some(ESubreg)),
            (r"\12", None),
            (r"[\1]", Some(EEscape)),
            (r"[\A]", Some(EEscape)),
            (r"[\d]", None),
            (r"\q", Some(EEscape)),
            (r"\z", Some(EEscape)),
            ("\\", Some(EEscape)),
            (r"a\\", None),
            (r"\x", Some(EEscape)),
            (r"\xg", Some(EEscape)),
            (r"\u12", Some(EEscape)),
            (r"\c", Some(EEscape)),
            ("***?", Some(BadPat)),
            ("***x", Some(BadRpt)),
            ("***", Some(BadRpt)),
            ("***=(", None),
            ("***:(", Some(EParen)),
            ("(?", Some(BadRpt)),
            ("(?x", Some(BadOpt)),
            ("(?i", Some(BadOpt)),
            ("(?<", Some(BadRpt)),
            ("(?<x)", Some(BadRpt)),
            ("(?y)", Some(BadOpt)),
            ("(?é)a", Some(BadOpt)),
            ("(?:", Some(EParen)),
            ("(?#abc", None),
            ("(?#abc)(", Some(EParen)),
            ("a{1}{2}", Some(BadRpt)),
            ("a{1}?", None),
            ("a*?", None),
            ("a+?+", Some(BadRpt)),
            ("(?e)a)", None),
            (r"(?e)\d", None),
            ("(?e)(?:a)", Some(BadRpt)),
            ("(?e)(", Some(EParen)),
            ("(?e)a{1", Some(EBrace)),
            (r"(?b)\(", Some(EParen)),
            (r"(?b)a\{1", Some(EBrace)),
            ("(?b)*a", None),
            (r"(?b)\(*a\)", None),
            (r"(?b)a\{,2\}", None),
            (r"(?b)\{1\}", Some(BadRpt)),
            (r"(?b)a\)", Some(EParen)),
            (r"(?b)\1", Some(ESubreg)),
            (r"(?b)\(a\)\1", None),
            ("(?q)(", None),
            ("(?x)a{ 1 }", None),
            ("(?x)a{1 }", None),
            ("(?x)a\u{a0}", None),
            ("[[:<:]]a", None),
            ("[[:<:]]*", Some(BadRpt)),
            (r"\m*", Some(BadRpt)),
            (r"a\Z*", Some(BadRpt)),
            (r"\A*", Some(BadRpt)),
            ("(?x)a #(", None),
            ("[a-]", None),
            ("[a-a]", None),
            ("[--a]", None),
            ("[a--]", Some(ERange)),
            ("[%--]", None),
            (r"\x110000", None),
            (r"\U00110000", None),
            (r"\UFFFFFFFF", Some(EEscape)),
            (r"[\x]", Some(EEscape)),
            ("[[.]", Some(EBrack)),
            ("[[=", Some(EBrack)),
            ("[[:alpha:", Some(EBrack)),
            ("(a|)", None),
            ("|", None),
            ("()", None),
        ];
        for (p, want) in cases {
            assert_eq!(are(p).err(), *want, "{p}");
        }
    }

    /// `parse_re_flags`' options (15.20, `regexp_replace`).
    #[test]
    fn function_options() {
        let with = |p: &str, o: &str| regcomp(p, options_cflags(o)).err();
        assert_eq!(with("a", "qx"), Some(RegError::InvArg));
        assert_eq!(with("a", "nq"), Some(RegError::InvArg));
        assert_eq!(with("(", "q"), None);
        // `e` leaves a BRE, where `(` is itself.
        assert_eq!(with("(", "e"), None);
        assert_eq!(with(r"\(", "e"), Some(RegError::EParen));
        assert_eq!(with(r"a\{1", "e"), Some(RegError::EBrace));
        assert_eq!(with("(?z)", "e"), None);
        assert_eq!(with("(", "qe"), None);
        assert_eq!(with("***:(", "e"), Some(RegError::EParen));
        assert_eq!(with("***=(", "e"), None);
        assert_eq!(with("(?z)", ""), Some(RegError::BadOpt));
    }
}
