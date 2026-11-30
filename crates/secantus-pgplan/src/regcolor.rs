//! The colormap of PostgreSQL's regex compiler (`regc_color.c`; RP-423).
//!
//! A port of PostgreSQL 15.20's: characters no part of the regex tells
//! apart share a *color*, and an arc carries a color rather than a
//! character. A character up to [`MAX_SIMPLE_CHR`] has its color in an
//! array; those above it share the entries of a two-dimensional "high"
//! map, a row for each range the regex names and a column for each
//! combination of the locale's character classes it uses.
//!
//! Reading an atom moves its characters into open *subcolors*
//! ([`ColorMap::subcolorcvec`]); `okcolors` then makes those full colors
//! and gives the arcs of each parent color parallel ones. That step walks
//! the arcs of a color, so it and the other functions that make arcs are
//! [`crate::regnfa::Nfa`]'s; this file holds what touches the map alone.
//! Colors are numbered, freed and reused as PostgreSQL does it, since the
//! numbers order the arcs `colorcomplement` makes.
//!
//! `pg_reg_getcolor`, the lookup of a high character, is not here: only
//! matching needs it, and the fixed prefix holds no high character.

/// A color: a plain arc's character class, or for a constraint arc
/// (`^`, `$`) 0 (BOS / EOS) or 1 (BOL / EOL), and for a LACON arc its
/// number.
pub(crate) type Color = i32;

/// `COLORLESS`.
pub(crate) const COLORLESS: Color = -1;
/// `RAINBOW`: every color but the pseudocolors.
pub(crate) const RAINBOW: Color = -2;
/// `WHITE`, the color every character starts with.
const WHITE: Color = 0;
/// `NOSUB`: the color has no open subcolor.
pub(crate) const NOSUB: Color = COLORLESS;
/// `MAX_COLOR`.
const MAX_COLOR: usize = 32767;

/// `MAX_SIMPLE_CHR`: a character above it is colored through the high
/// colormap, and its color counts no `nschrs`.
pub(crate) const MAX_SIMPLE_CHR: u32 = 0x7FF;

/// `enum char_classes`, in its order, which is also the order `bracket`
/// takes complemented classes in.
pub(crate) const CLASSES: [&str; 14] = [
    "alnum", "alpha", "ascii", "blank", "cntrl", "digit", "graph", "lower", "print", "punct",
    "space", "upper", "xdigit", "word",
];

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

/// Whether `c` is of a class the locale decides (`pg_wc_isalpha` and the
/// rest): ASCII only under the `"C"` collation.
fn class_has(name: &str, c: char, c_ctype: bool) -> bool {
    if c_ctype && !c.is_ascii() {
        return false;
    }
    match name {
        "alnum" => c.is_alphanumeric(),
        "alpha" => c.is_alphabetic(),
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
        "word" => c.is_alphanumeric() || c == '_',
        _ => false,
    }
}

/// `struct cvec`: a set of characters, as characters, ranges and, for the
/// characters above [`MAX_SIMPLE_CHR`], a locale-dependent class.
#[derive(Debug, Default)]
pub(crate) struct Cvec {
    pub(crate) chrs: Vec<u32>,
    pub(crate) ranges: Vec<(u32, u32)>,
    /// `cclasscode`, an index into [`CLASSES`]; `None` is its -1.
    pub(crate) cclass: Option<usize>,
}

impl Cvec {
    /// `allcases`: a character's lower- and upper-case forms.
    pub(crate) fn allcases(c: char, c_ctype: bool) -> Self {
        let (lc, uc) = (tolower(c, c_ctype), toupper(c, c_ctype));
        let mut cv = Cvec::default();
        cv.chrs.push(lc as u32);
        if lc != uc {
            cv.chrs.push(uc as u32);
        }
        cv
    }

    /// `range`: `a` to `b`, and for a case-insensitive match the other
    /// cases that fall outside it.
    pub(crate) fn range(a: char, b: char, cases: bool, c_ctype: bool) -> Self {
        let mut cv = Cvec::default();
        cv.ranges.push((a as u32, b as u32));
        if cases {
            for c in a..=b {
                for cc in [tolower(c, c_ctype), toupper(c, c_ctype)] {
                    if cc != c && (cc < a || b < cc) {
                        cv.chrs.push(cc as u32);
                    }
                }
            }
        }
        cv
    }

    /// `cclasscvec`: the members of a class. One the locale decides is
    /// probed up to [`MAX_SIMPLE_CHR`] (`pg_ctype_get_cache`), and under
    /// the `"C"` collation up to 127 with no class above it.
    pub(crate) fn cclass(class: usize, cases: bool, c_ctype: bool) -> Self {
        let name = match CLASSES[class] {
            "lower" | "upper" if cases => "alpha",
            name => name,
        };
        let mut cv = Cvec::default();
        match name {
            "ascii" => cv.ranges.push((0, 0x7f)),
            "blank" => cv.chrs.extend(['\t' as u32, ' ' as u32]),
            "cntrl" => cv.ranges.extend([(0, 0x1f), (0x7f, 0x9f)]),
            "xdigit" => cv.ranges.extend(
                [('0', '9'), ('a', 'f'), ('A', 'F')].map(|(lo, hi)| (lo as u32, hi as u32)),
            ),
            _ => {
                let max_chr = if c_ctype { 127 } else { MAX_SIMPLE_CHR };
                if !c_ctype {
                    cv.cclass = CLASSES.iter().position(|n| *n == name);
                }
                let mut start: Option<u32> = None;
                for c in 0..=max_chr + 1 {
                    let has = c <= max_chr
                        && char::from_u32(c).is_some_and(|c| class_has(name, c, c_ctype));
                    match (has, start) {
                        (true, None) => start = Some(c),
                        (false, Some(s)) => {
                            // `store_match`.
                            if s + 1 == c {
                                cv.chrs.push(s);
                            } else {
                                cv.ranges.push((s, c - 1));
                            }
                            start = None;
                        }
                        _ => {}
                    }
                }
            }
        }
        cv
    }
}

/// `struct colordesc`.
#[derive(Clone)]
pub(crate) struct ColorDesc {
    /// How many characters up to [`MAX_SIMPLE_CHR`] have the color.
    pub(crate) nschrs: u32,
    /// How many high colormap entries have it.
    pub(crate) nuchrs: u32,
    /// Its open subcolor; itself where it is one.
    pub(crate) sub: Color,
    /// The head of the chain of arcs of the color.
    pub(crate) arcs: Option<usize>,
    /// The first character given the color.
    pub(crate) firstchr: u32,
    /// `FREECOL`: the color is on the free list.
    pub(crate) unused: bool,
    /// `PSEUDO`: the color is no character's.
    pub(crate) pseudo: bool,
}

impl ColorDesc {
    fn new() -> Self {
        ColorDesc {
            nschrs: 0,
            nuchrs: 0,
            sub: NOSUB,
            arcs: None,
            firstchr: 0,
            unused: false,
            pseudo: false,
        }
    }
}

/// `colormaprange`: a range of high characters and its row.
#[derive(Clone, Copy)]
struct Range {
    cmin: u32,
    cmax: u32,
    row: usize,
}

/// The colors an atom's characters were given, in order, less immediate
/// repeats (`lastsubcolor`).
#[derive(Default)]
struct Subcolors(Vec<Color>);

impl Subcolors {
    fn add(&mut self, co: Color) {
        if self.0.last() != Some(&co) {
            self.0.push(co);
        }
    }
}

/// `struct colormap`. A function that may need a new color answers `None`
/// where there are [`MAX_COLOR`] already (`REG_ECOLORS`).
pub(crate) struct ColorMap {
    pub(crate) cd: Vec<ColorDesc>,
    /// The highest color in use.
    max: usize,
    /// The head of the free list, 0 for none.
    free: Color,
    lo: Vec<Color>,
    /// Each class's column bit, 0 where it has none.
    classbits: [usize; CLASSES.len()],
    ranges: Vec<Range>,
    rows: usize,
    cols: usize,
    /// The high map, by row; row 0 is every character in no range.
    hi: Vec<Color>,
}

impl ColorMap {
    /// `initcm`: every character is `WHITE`.
    pub(crate) fn new() -> Self {
        let simple = MAX_SIMPLE_CHR + 1;
        ColorMap {
            cd: vec![ColorDesc {
                nschrs: simple,
                nuchrs: 1,
                ..ColorDesc::new()
            }],
            max: 0,
            free: 0,
            lo: vec![WHITE; simple as usize],
            classbits: [0; CLASSES.len()],
            ranges: Vec::new(),
            rows: 1,
            cols: 1,
            hi: vec![WHITE],
        }
    }

    /// `CDEND`: one past the highest color in use.
    pub(crate) fn end(&self) -> Color {
        self.max as Color + 1
    }

    /// `GETCOLOR` of a character up to [`MAX_SIMPLE_CHR`].
    pub(crate) fn getcolor(&self, c: u32) -> Color {
        self.lo[c as usize]
    }

    /// `newcolor`.
    fn newcolor(&mut self) -> Option<Color> {
        let co = if self.free != 0 {
            let co = self.free as usize;
            self.free = self.cd[co].sub;
            co
        } else {
            if self.max == MAX_COLOR {
                return None;
            }
            self.max += 1;
            if self.cd.len() == self.max {
                self.cd.push(ColorDesc::new());
            }
            self.max
        };
        self.cd[co] = ColorDesc::new();
        Some(co as Color)
    }

    /// `freecolor`: a color without arcs, characters or a subcolor.
    pub(crate) fn freecolor(&mut self, co: Color) {
        if co == WHITE {
            return;
        }
        let c = co as usize;
        self.cd[c].unused = true;
        if c != self.max {
            self.cd[c].sub = self.free;
            self.free = co;
            return;
        }
        while self.max > WHITE as usize && self.cd[self.max].unused {
            self.max -= 1;
        }
        // The free list loses what is now past the end.
        while self.free as usize > self.max {
            self.free = self.cd[self.free as usize].sub;
        }
        if self.free > 0 {
            let mut pco = self.free as usize;
            let mut nco = self.cd[pco].sub;
            while nco > 0 {
                if nco as usize > self.max {
                    nco = self.cd[nco as usize].sub;
                    self.cd[pco].sub = nco;
                } else {
                    pco = nco as usize;
                    nco = self.cd[pco].sub;
                }
            }
        }
    }

    /// `pseudocolor`.
    pub(crate) fn pseudocolor(&mut self) -> Option<Color> {
        let co = self.newcolor()?;
        let cd = &mut self.cd[co as usize];
        // "Pretend it is in the upper map."
        cd.nuchrs = 1;
        cd.pseudo = true;
        Some(co)
    }

    /// `subcolor`: the open subcolor of a character up to
    /// [`MAX_SIMPLE_CHR`].
    pub(crate) fn subcolor(&mut self, c: u32) -> Option<Color> {
        let co = self.lo[c as usize];
        let sco = self.newsub(co)?;
        if co != sco {
            self.cd[co as usize].nschrs -= 1;
            let scd = &mut self.cd[sco as usize];
            if scd.nschrs == 0 {
                scd.firstchr = c;
            }
            scd.nschrs += 1;
            self.lo[c as usize] = sco;
        }
        Some(sco)
    }

    /// `subcolorhi`: the same for an entry of the high map.
    fn subcolorhi(&mut self, entry: usize) -> Option<Color> {
        let co = self.hi[entry];
        let sco = self.newsub(co)?;
        if co != sco {
            self.cd[co as usize].nuchrs -= 1;
            self.cd[sco as usize].nuchrs += 1;
            self.hi[entry] = sco;
        }
        Some(sco)
    }

    /// `newsub`: a color's open subcolor, made where it has none; a color
    /// of one character is its own.
    fn newsub(&mut self, co: Color) -> Option<Color> {
        let cd = &self.cd[co as usize];
        if cd.sub != NOSUB {
            return Some(cd.sub);
        }
        if cd.nschrs + cd.nuchrs == 1 {
            return Some(co);
        }
        let sco = self.newcolor()?;
        self.cd[co as usize].sub = sco;
        self.cd[sco as usize].sub = sco;
        Some(sco)
    }

    /// `newhicolorrow`: a new row of the high map, a copy of `oldrow`.
    fn newhicolorrow(&mut self, oldrow: usize) -> usize {
        let start = oldrow * self.cols;
        for i in start..start + self.cols {
            let co = self.hi[i];
            self.hi.push(co);
            self.cd[co as usize].nuchrs += 1;
        }
        self.rows += 1;
        self.rows - 1
    }

    /// `newhicolorcols`: the high map's columns, doubled.
    fn newhicolorcols(&mut self) {
        let mut hi = Vec::with_capacity(self.hi.len() * 2);
        for row in self.hi.chunks(self.cols) {
            hi.extend_from_slice(row);
            hi.extend_from_slice(row);
            for co in row {
                self.cd[*co as usize].nuchrs += 1;
            }
        }
        self.hi = hi;
        self.cols *= 2;
    }

    /// `subcolorcvec`'s colors: the open subcolors of the set's members,
    /// each of which the caller makes an arc of, in order.
    pub(crate) fn subcolorcvec(&mut self, cv: &Cvec) -> Option<Vec<Color>> {
        let mut out = Subcolors::default();
        for ch in &cv.chrs {
            self.subcoloronechr(*ch, &mut out)?;
        }
        for &(from, to) in &cv.ranges {
            let mut from = from;
            while from <= to.min(MAX_SIMPLE_CHR) {
                out.add(self.subcolor(from)?);
                from += 1;
            }
            match from.cmp(&to) {
                std::cmp::Ordering::Less => self.subcoloronerange(from, to, &mut out)?,
                std::cmp::Ordering::Equal => self.subcoloronechr(from, &mut out)?,
                std::cmp::Ordering::Greater => {}
            }
        }
        if let Some(class) = cv.cclass {
            if self.classbits[class] == 0 {
                self.classbits[class] = self.cols;
                self.newhicolorcols();
            }
            let classbit = self.classbits[class];
            for entry in 0..self.rows * self.cols {
                if (entry % self.cols) & classbit != 0 {
                    out.add(self.subcolorhi(entry)?);
                }
            }
        }
        Some(out.0)
    }

    /// `subcoloronechr`.
    fn subcoloronechr(&mut self, ch: u32, out: &mut Subcolors) -> Option<()> {
        if ch <= MAX_SIMPLE_CHR {
            out.add(self.subcolor(ch)?);
            return Some(());
        }
        // The ranges before the character are unchanged.
        let i = self.ranges.partition_point(|r| r.cmax < ch);
        let mut new: Vec<Range> = self.ranges[..i].to_vec();
        let mut rest = i;
        let one = |row| Range {
            cmin: ch,
            cmax: ch,
            row,
        };
        let newrow;
        match self.ranges.get(i).copied() {
            Some(old) if old.cmin <= ch => {
                rest += 1;
                if old.cmin == old.cmax {
                    new.push(old);
                    newrow = old.row;
                } else {
                    // Split the range it is in.
                    if ch > old.cmin {
                        new.push(Range {
                            cmax: ch - 1,
                            ..old
                        });
                    }
                    newrow = self.newhicolorrow(old.row);
                    new.push(one(newrow));
                    if ch < old.cmax {
                        let row = if ch > old.cmin {
                            self.newhicolorrow(old.row)
                        } else {
                            old.row
                        };
                        new.push(Range {
                            cmin: ch + 1,
                            cmax: old.cmax,
                            row,
                        });
                    }
                }
            }
            // In no range: its row is a copy of row 0.
            _ => {
                newrow = self.newhicolorrow(0);
                new.push(one(newrow));
            }
        }
        self.subcoloronerow(newrow, out)?;
        new.extend_from_slice(&self.ranges[rest..]);
        self.ranges = new;
        Some(())
    }

    /// `subcoloronerange`, of characters above [`MAX_SIMPLE_CHR`].
    fn subcoloronerange(&mut self, from: u32, to: u32, out: &mut Subcolors) -> Option<()> {
        let mut from = from;
        let mut i = self.ranges.partition_point(|r| r.cmax < from);
        let mut new: Vec<Range> = self.ranges[..i].to_vec();
        // The ranges it overlaps, `from` moving past each.
        while let Some(old) = self.ranges.get(i).copied().filter(|r| r.cmin <= to) {
            if from < old.cmin {
                let row = self.newhicolorrow(0);
                new.push(Range {
                    cmin: from,
                    cmax: old.cmin - 1,
                    row,
                });
                self.subcoloronerow(row, out)?;
                from = old.cmin;
            }
            let newrow;
            if from <= old.cmin && to >= old.cmax {
                new.push(old);
                newrow = old.row;
            } else {
                if from > old.cmin {
                    new.push(Range {
                        cmax: from - 1,
                        ..old
                    });
                }
                newrow = self.newhicolorrow(old.row);
                new.push(Range {
                    cmin: from,
                    cmax: to.min(old.cmax),
                    row: newrow,
                });
                if to < old.cmax {
                    let row = if from > old.cmin {
                        self.newhicolorrow(old.row)
                    } else {
                        old.row
                    };
                    new.push(Range {
                        cmin: to + 1,
                        cmax: old.cmax,
                        row,
                    });
                }
            }
            from = old.cmax + 1;
            self.subcoloronerow(newrow, out)?;
            i += 1;
        }
        if from <= to {
            let row = self.newhicolorrow(0);
            new.push(Range {
                cmin: from,
                cmax: to,
                row,
            });
            self.subcoloronerow(row, out)?;
        }
        new.extend_from_slice(&self.ranges[i..]);
        self.ranges = new;
        Some(())
    }

    /// `subcoloronerow`.
    fn subcoloronerow(&mut self, row: usize, out: &mut Subcolors) -> Option<()> {
        for entry in row * self.cols..(row + 1) * self.cols {
            out.add(self.subcolorhi(entry)?);
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every color's counts are those of the entries that hold it.
    fn check_counts(cm: &ColorMap) {
        for co in 0..cm.end() {
            let cd = &cm.cd[co as usize];
            if cd.unused || cd.pseudo {
                continue;
            }
            let lo = cm.lo.iter().filter(|c| **c == co).count();
            let hi = cm.hi.iter().filter(|c| **c == co).count();
            assert_eq!((cd.nschrs as usize, cd.nuchrs as usize), (lo, hi), "{co}");
        }
        assert_eq!(cm.hi.len(), cm.rows * cm.cols);
        for w in cm.ranges.windows(2) {
            assert!(w[0].cmin <= w[0].cmax && w[0].cmax < w[1].cmin);
        }
    }

    /// Ranges, characters and classes that overlap above and below
    /// `MAX_SIMPLE_CHR` keep every count, with a disjoint sorted range
    /// list, whichever way they cut each other (RP-423).
    #[test]
    fn overlapping_sets_keep_the_counts() {
        let sets: [&[(u32, u32)]; 7] = [
            &[(0x1000, 0x2000)],
            &[(0x1800, 0x2800)],
            &[(0x1900, 0x1900)],
            &[(0x0700, 0x0900)],
            &[(0x1000, 0x1000), (0x2800, 0x2800)],
            &[(0x0900, 0x3000)],
            &[(0x1850, 0x1860)],
        ];
        for class in [None, Some(1), Some(13)] {
            let mut cm = ColorMap::new();
            for ranges in sets {
                let cv = Cvec {
                    ranges: ranges.to_vec(),
                    ..Cvec::default()
                };
                assert!(!cm.subcolorcvec(&cv).expect("colors").is_empty());
                check_counts(&cm);
                if let Some(class) = class {
                    let cv = Cvec::cclass(class, false, false);
                    cm.subcolorcvec(&cv).expect("colors");
                    check_counts(&cm);
                }
            }
        }
    }

    /// A freed color is the next one given out, and freeing the last
    /// takes those freed below it off the free list.
    #[test]
    fn colors_are_reused() {
        let mut cm = ColorMap::new();
        let co: Vec<Color> = (0..4).map(|_| cm.newcolor().expect("color")).collect();
        assert_eq!(co, [1, 2, 3, 4]);
        cm.freecolor(2);
        assert_eq!(cm.newcolor(), Some(2));
        cm.freecolor(3);
        cm.freecolor(1);
        cm.freecolor(4);
        assert_eq!(cm.end(), 3);
        assert_eq!(cm.newcolor(), Some(1));
        assert_eq!(cm.newcolor(), Some(3));
    }
}
