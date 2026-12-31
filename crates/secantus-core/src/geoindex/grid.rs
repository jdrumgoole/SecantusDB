//! The 2d index: a square area cut in four, and each part again, `bits`
//! times. A key is the path to a finest cell, x before y at each cut.

use crate::geoindex::heap::Heap;
use crate::geoindex::shapes::{flat_distance, on_sphere, P};
use crate::s2legacy::{self as s2, latlng_point, Cap};
use bson::{Bson, Document};

/// A cell of the grid. `x` and `y` hold its place in the high `level` bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cell {
    first: u64,
    level: u32,
}

/// The bits of `v`, each moved to twice its place.
fn spread(v: u32) -> u64 {
    let mut v = u64::from(v);
    v = (v | (v << 16)) & 0x0000_ffff_0000_ffff;
    v = (v | (v << 8)) & 0x00ff_00ff_00ff_00ff;
    v = (v | (v << 4)) & 0x0f0f_0f0f_0f0f_0f0f;
    v = (v | (v << 2)) & 0x3333_3333_3333_3333;
    (v | (v << 1)) & 0x5555_5555_5555_5555
}

/// The other way round: every second bit of `v`.
fn gather(v: u64) -> u32 {
    let mut v = v & 0x5555_5555_5555_5555;
    v = (v | (v >> 1)) & 0x3333_3333_3333_3333;
    v = (v | (v >> 2)) & 0x0f0f_0f0f_0f0f_0f0f;
    v = (v | (v >> 4)) & 0x00ff_00ff_00ff_00ff;
    v = (v | (v >> 8)) & 0x0000_ffff_0000_ffff;
    (v | (v >> 16)) as u32
}

/// The high `n` bits, `n` at most 32.
fn high_bits(n: u32) -> u32 {
    !(u32::MAX.checked_shr(n).unwrap_or(0))
}

impl Cell {
    pub(crate) const WHOLE: Cell = Cell { first: 0, level: 0 };

    fn at(x: u32, y: u32, level: u32) -> Cell {
        let mask = high_bits(level);
        Cell {
            first: spread(x & mask) << 1 | spread(y & mask),
            level,
        }
    }

    /// The least key in the cell; of a finest cell, its key.
    pub fn first(&self) -> u64 {
        self.first
    }

    /// The greatest key in the cell.
    pub fn last(&self) -> u64 {
        self.first | u64::MAX.checked_shr(2 * self.level).unwrap_or(0)
    }

    pub fn level(&self) -> u32 {
        self.level
    }

    fn place(&self) -> (u32, u32) {
        (gather(self.first >> 1), gather(self.first))
    }

    /// The four parts in key order. Not for a cell of level 32.
    fn children(&self) -> [Cell; 4] {
        let step = 1u64 << (62 - 2 * self.level);
        [0, 1, 2, 3].map(|k| Cell {
            first: self.first + k * step,
            level: self.level + 1,
        })
    }

    fn parent(&self) -> Cell {
        let level = self.level.saturating_sub(1);
        let below = u64::MAX.checked_shr(2 * level).unwrap_or(0);
        Cell {
            first: self.first & !below,
            level,
        }
    }
}

/// A rectangle, borders included.
#[derive(Clone, Copy, Debug)]
struct Rect {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
}

impl Rect {
    fn corners(&self) -> [P; 4] {
        [
            (self.x0, self.y0),
            (self.x1, self.y0),
            (self.x1, self.y1),
            (self.x0, self.y1),
        ]
    }

    fn meets(&self, o: &Rect) -> bool {
        self.x0 <= o.x1 && o.x0 <= self.x1 && self.y0 <= o.y1 && o.y0 <= self.y1
    }

    fn holds(&self, o: &Rect) -> bool {
        self.x0 <= o.x0 && o.x1 <= self.x1 && self.y0 <= o.y0 && o.y1 <= self.y1
    }

    /// The point of the rectangle nearest `p`.
    fn nearest(&self, p: P) -> P {
        let to = |v: f64, lo: f64, hi: f64| {
            if v < lo {
                lo
            } else if v > hi {
                hi
            } else {
                v
            }
        };
        (to(p.0, self.x0, self.x1), to(p.1, self.y0, self.y1))
    }
}

/// A region of the plane; the cap's centre is a longitude and latitude, its
/// radius an angle in radians.
#[derive(Clone, Debug, PartialEq)]
pub enum Region {
    Box(P, P),
    Circle(P, f64),
    Polygon(Vec<P>),
    Cap(P, f64),
}

/// Whether `p` is in the box with corners `a` and `b`, borders included.
pub fn in_box(p: P, a: P, b: P) -> bool {
    box_rect(a, b).holds(&Rect {
        x0: p.0,
        y0: p.1,
        x1: p.0,
        y1: p.1,
    })
}

fn box_rect(a: P, b: P) -> Rect {
    Rect {
        x0: a.0.min(b.0),
        y0: a.1.min(b.1),
        x1: a.0.max(b.0),
        y1: a.1.max(b.1),
    }
}

/// Whether `p` is in the circle, border included. Straight above or beside
/// the centre the far coordinate is compared, not the distance.
pub fn in_circle(p: P, centre: P, radius: f64) -> bool {
    if p.0 == centre.0 {
        p.1.max(centre.1) <= p.1.min(centre.1) + radius
    } else if p.1 == centre.1 {
        p.0.max(centre.0) <= p.0.min(centre.0) + radius
    } else {
        flat_distance(p, centre) <= radius
    }
}

/// Whether `p` is nearer the centre than `radius`, compared as `in_circle`
/// compares.
pub(crate) fn nearer_than(p: P, centre: P, radius: f64) -> bool {
    if p.0 == centre.0 {
        p.1.max(centre.1) < p.1.min(centre.1) + radius
    } else if p.1 == centre.1 {
        p.0.max(centre.0) < p.0.min(centre.0) + radius
    } else {
        flat_distance(p, centre) < radius
    }
}

/// The sides of a polygon, the last one back to the first point.
fn sides(polygon: &[P]) -> impl Iterator<Item = (P, P)> + '_ {
    let next = polygon.iter().cycle().skip(1);
    polygon.iter().zip(next).map(|(a, b)| (*a, *b))
}

/// Whether `p` is in the polygon: a corner or on a level or upright side, or
/// else with an odd number of sides to its right.
pub fn in_polygon(p: P, polygon: &[P]) -> bool {
    let (x, y) = p;
    let mut inside = false;
    for (a, b) in sides(polygon) {
        let (left, right) = (a.0.min(b.0), a.0.max(b.0));
        let (low, high) = (a.1.min(b.1), a.1.max(b.1));
        let within = left <= x && x <= right && low <= y && y <= high;
        if p == a || (within && (a.0 == b.0 || a.1 == b.1)) {
            return true;
        }
        if low < y && y <= high && x <= right && x <= (y - a.1) * (b.0 - a.0) / (b.1 - a.1) + a.0 {
            inside = !inside;
        }
    }
    inside
}

/// Whether the cap touches the leaf cell of `p`. A point or a centre that is
/// no longitude and latitude: never.
pub fn in_cap(p: P, centre: P, radius: f64) -> bool {
    if !on_sphere(p) || !on_sphere(centre) || radius.is_nan() || radius < 0.0 {
        return false;
    }
    let cap = Cap::from_axis_angle(latlng_point(centre.0, centre.1), radius);
    cap.may_intersect_cell(&s2::Cell::from_point(latlng_point(p.0, p.1)))
}

/// The side of `c` seen from the line through `a` and `b`.
fn side_of(a: P, b: P, c: P) -> f64 {
    (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
}

/// Whether two segments have a point in common.
fn segments_meet(a: P, b: P, c: P, d: P) -> bool {
    let apart = |s: f64, t: f64| (s > 0.0 && t > 0.0) || (s < 0.0 && t < 0.0);
    box_rect(a, b).meets(&box_rect(c, d))
        && !apart(side_of(a, b, c), side_of(a, b, d))
        && !apart(side_of(c, d, a), side_of(c, d, b))
}

impl Region {
    /// The box around the region. None: the region is empty.
    fn bounds(&self) -> Option<Rect> {
        match self {
            Region::Box(a, b) => Some(box_rect(*a, *b)),
            Region::Circle(c, r) => (*r >= 0.0).then(|| Rect {
                x0: c.0 - r,
                y0: c.1 - r,
                x1: c.0 + r,
                y1: c.1 + r,
            }),
            Region::Polygon(ps) => {
                let (first, rest) = ps.split_first()?;
                Some(rest.iter().fold(box_rect(*first, *first), |r, p| Rect {
                    x0: r.x0.min(p.0),
                    y0: r.y0.min(p.1),
                    x1: r.x1.max(p.0),
                    y1: r.y1.max(p.1),
                }))
            }
            Region::Cap(c, r) => (on_sphere(*c) && *r >= 0.0).then(|| cap_bounds(*c, *r)),
        }
    }

    /// Whether the rectangle is known to lie inside, clear of the border.
    /// Never for a cap.
    fn holds(&self, rect: &Rect) -> bool {
        let corners = rect.corners();
        match self {
            Region::Box(a, b) => box_rect(*a, *b).holds(rect),
            Region::Circle(c, r) => corners.iter().all(|p| nearer_than(*p, *c, *r)),
            Region::Polygon(ps) => {
                corners.iter().all(|p| in_polygon(*p, ps))
                    && !sides(ps)
                        .any(|(a, b)| sides(&corners).any(|(c, d)| segments_meet(a, b, c, d)))
            }
            Region::Cap(..) => false,
        }
    }
}

/// The box of a cap in degrees. When the cap crosses the 180 degree line the
/// two ends are sorted, so the box is the other part of the circle.
fn cap_bounds(centre: P, radius: f64) -> Rect {
    let degrees = 180.0 / std::f64::consts::PI;
    let rect = Cap::from_axis_angle(latlng_point(centre.0, centre.1), radius).rect_bound();
    let (a, b) = (rect.lng.lo * degrees, rect.lng.hi * degrees);
    Rect {
        x0: a.min(b),
        y0: rect.lat.lo * degrees,
        x1: a.max(b),
        y1: rect.lat.hi * degrees,
    }
}

/// The grid of a 2d index.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Grid {
    pub bits: u32,
    pub min: f64,
    pub max: f64,
    /// Finest steps of 32 bits per unit.
    scale: f64,
}

const STEPS: f64 = 4_294_967_296.0;

/// A decimal's text rounded to the nearest integer, ties to even.
fn round_decimal(text: &str) -> f64 {
    let near: f64 = text.parse().unwrap_or(f64::NAN);
    if near.abs() >= STEPS || near.is_nan() || near.fract().abs() != 0.5 {
        return near.round_ties_even();
    }
    // A half to the last bit of a double: digits further on break the tie.
    let mantissa = text.split(['e', 'E']).next().unwrap_or("");
    let digits = mantissa.trim_start_matches(['-', '+', '0', '.']);
    let half = near.to_string();
    let half = half.trim_start_matches(['-', '0', '.']);
    let significant = |s: &str| {
        let s: String = s.chars().filter(char::is_ascii_digit).collect();
        s.trim_end_matches('0').to_string()
    };
    match significant(digits).cmp(&significant(half)) {
        std::cmp::Ordering::Equal => near.round_ties_even(),
        std::cmp::Ordering::Less => near.trunc(),
        std::cmp::Ordering::Greater => near.trunc() + near.signum(),
    }
}

/// C's `%g`: six digits, no trailing zeros.
fn six_digits(x: f64) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf" } else { "-inf" }.into();
    }
    let text = format!("{x:.5e}");
    let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let strip = |s: &str| match s.contains('.') {
        true => s.trim_end_matches('0').trim_end_matches('.').to_string(),
        false => s.to_string(),
    };
    if (-4..6).contains(&exponent) {
        return strip(&format!("{x:.*}", (5 - exponent) as usize));
    }
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{}e{sign}{:02}", strip(mantissa), exponent.abs())
}

impl Grid {
    /// For options already checked. `bits` is brought into 1 to 32.
    pub fn new(bits: u32, min: f64, max: f64) -> Grid {
        Grid {
            bits: bits.clamp(1, 32),
            min,
            max,
            scale: STEPS / (max - min),
        }
    }

    /// The options of an index spec, or the code and message of the refusal.
    /// A value that is not a number is read as absent.
    pub fn from_options(spec: &Document) -> Result<Grid, (i32, String)> {
        let number = |name: &str, absent: f64| match spec.get(name) {
            Some(Bson::Double(d)) => *d,
            Some(Bson::Int32(i)) => f64::from(*i),
            Some(Bson::Int64(i)) => *i as f64,
            Some(Bson::Decimal128(d)) => d.to_string().parse().unwrap_or(f64::NAN),
            _ => absent,
        };
        // Casts to i32 stop at its ends and turn NaN to 0.
        let bits = match spec.get("bits") {
            Some(Bson::Decimal128(d)) => round_decimal(&d.to_string()) as i32,
            _ => number("bits", 26.0) as i32,
        };
        let (min, max) = (number("min", -180.0), number("max", 180.0));
        let area = format!("[{}, {}]", six_digits(min), six_digits(max));
        if !(1..=32).contains(&bits) {
            let what = "bits for hash must be > 0 and <= 32, but";
            return Err((72, format!("{what} {bits} bits were specified")));
        }
        if !(min < max && min.is_finite() && max.is_finite()) {
            let what = "region for hash must be valid and have positive area, but";
            return Err((72, format!("{what} {area} was specified")));
        }
        let grid = Grid::new(bits as u32, min, max);
        if grid.scale.is_infinite() || grid.scale == 0.0 {
            return Err((72, format!("range {area} is too small.")));
        }
        let side = grid.side(grid.bits);
        if (side * side + side * side).sqrt().is_infinite() {
            return Err((4_799_400, "Invalid GeoHashConverter parameters".into()));
        }
        Ok(grid)
    }

    /// The width of the whole area.
    pub fn span(&self) -> f64 {
        self.max - self.min
    }

    /// The side of a cell of a level.
    pub(crate) fn side(&self, level: u32) -> f64 {
        self.span() / 2f64.powi(level as i32)
    }

    /// The side of a finest cell, measured at the lower corner of the area.
    pub(crate) fn finest_side(&self) -> f64 {
        (self.min + 2f64.powi(32 - self.bits as i32) / self.scale) - self.min
    }

    fn step(&self, v: f64) -> Option<u32> {
        let inside = self.min <= v && v <= self.max;
        inside.then_some(((v - self.min) * self.scale) as u32)
    }

    /// The finest cell of a point. None: outside the area.
    pub fn cell(&self, x: f64, y: f64) -> Option<Cell> {
        Some(Cell::at(self.step(x)?, self.step(y)?, self.bits))
    }

    /// The cells of a level round the corner that is nearest the middle of
    /// the finest cell `at`; those off the area are left out.
    pub(crate) fn around(&self, at: Cell, level: u32) -> impl Iterator<Item = Cell> {
        let (x, y) = at.place();
        let step = 1u64 << (32 - level.clamp(1, 31));
        let beside = move |v: u32| {
            let v = u64::from(v);
            let to = match v & (step >> 1) {
                0 => v.checked_sub(step),
                _ => Some(v + step),
            };
            to.and_then(|v| u32::try_from(v).ok())
        };
        [Some(x), beside(x)].into_iter().flat_map(move |x| {
            [Some(y), beside(y)]
                .into_iter()
                .filter_map(move |y| Some(Cell::at(x?, y?, level)))
        })
    }

    /// The square of a cell, a hair wider than it is.
    fn rect(&self, cell: &Cell) -> Rect {
        let (x, y) = cell.place();
        let pad = 4.0 * f64::EPSILON * self.min.abs().max(self.max.abs());
        let side = self.side(cell.level);
        let from = |v: u32| self.min + f64::from(v) / self.scale;
        Rect {
            x0: from(x) - pad,
            y0: from(y) - pad,
            x1: from(x) + side + pad,
            y1: from(y) + side + pad,
        }
    }

    /// At most `limit` cells (more when single cells are followed down) that
    /// cover what `touched` accepts; a cell `inside` accepts is not split.
    fn search(
        &self,
        limit: usize,
        touched: impl Fn(&Rect) -> bool,
        inside: impl Fn(&Rect) -> bool,
    ) -> Vec<Cell> {
        struct Open {
            cell: Cell,
            children: Vec<(Cell, bool)>,
        }
        let look = |cell: Cell| -> Option<(Cell, bool)> {
            let rect = self.rect(&cell);
            touched(&rect).then(|| (cell, cell.level >= self.bits || inside(&rect)))
        };
        let mut out = Vec::new();
        let mut queue: Heap<(i32, Open)> = Heap::new();
        let mut waiting: Vec<(Cell, bool)> = look(Cell::WHOLE).into_iter().collect();
        loop {
            for (cell, done) in waiting.drain(..) {
                if done {
                    out.push(cell);
                    continue;
                }
                let children: Vec<_> = cell.children().into_iter().filter_map(look).collect();
                let finished = children.iter().filter(|c| c.1).count();
                if finished == 4 {
                    out.push(cell);
                } else if !children.is_empty() {
                    let rank = (cell.level as usize * 4 + children.len()) * 4 + finished;
                    queue.push((-(rank as i32), Open { cell, children }));
                }
            }
            let Some((_, open)) = queue.pop() else {
                return out;
            };
            let n = open.children.len();
            if n == 1 || out.len() + queue.len() + n <= limit {
                waiting = open.children;
            } else {
                out.push(open.cell);
            }
        }
    }

    /// The ranges a region is read by, as key ranges in order. Neighbouring
    /// ranges are not joined.
    pub fn cover(&self, region: &Region, limit: usize) -> Vec<(u64, u64)> {
        let area = box_rect((self.min, self.min), (self.max, self.max));
        let Some(bounds) = region.bounds() else {
            return Vec::new();
        };
        let mut cells = if region.holds(&area) {
            vec![Cell::WHOLE]
        } else if !bounds.meets(&area) {
            Vec::new()
        } else {
            self.search(limit, |r| r.meets(&bounds), |r| region.holds(r))
        };
        cells.sort_unstable();
        ranges(&cells)
    }

    /// The cells of a flat ring round `centre`, in order, with four siblings
    /// joined to their parent.
    pub(crate) fn cover_ring(&self, centre: P, inner: f64, outer: f64, limit: usize) -> Vec<Cell> {
        let near = |r: &Rect, radius: f64| in_circle(r.nearest(centre), centre, radius);
        let within = |r: &Rect, radius: f64| {
            let corners = r.corners();
            corners.iter().all(|p| nearer_than(*p, centre, radius))
        };
        // A cell one rounding outside the ring is still read.
        let reach = outer * (1.0 + f64::EPSILON);
        let mut cells = self.search(
            limit,
            |r| near(r, reach) && !(inner > 0.0 && within(r, inner)),
            |r| within(r, outer) && !(inner > 0.0 && near(r, inner)),
        );
        cells.sort_unstable();
        join_siblings(cells)
    }
}

/// The key ranges of cells.
pub(crate) fn ranges(cells: &[Cell]) -> Vec<(u64, u64)> {
    cells.iter().map(|c| (c.first(), c.last())).collect()
}

fn join_siblings(cells: Vec<Cell>) -> Vec<Cell> {
    let mut out: Vec<Cell> = Vec::with_capacity(cells.len());
    for cell in cells {
        out.push(cell);
        while let [.., a, b, c, d] = out.as_slice() {
            let parent = a.parent();
            if a.level == 0 || parent.children() != [*a, *b, *c, *d] {
                break;
            }
            out.truncate(out.len() - 4);
            out.push(parent);
        }
    }
    out
}

/// Joins `cells` to the ranges scanned so far; ranges that touch become one.
pub(crate) fn add_scanned(scanned: &mut Vec<(u64, u64)>, cells: &[Cell]) {
    scanned.extend(ranges(cells));
    scanned.sort_unstable();
    scanned.dedup_by(|next, last| {
        let joined = last.1.checked_add(1).is_none_or(|after| next.0 <= after);
        if joined {
            last.1 = last.1.max(next.1);
        }
        joined
    });
}

/// `cells` without what was scanned: a cell scanned in part is split.
pub(crate) fn without_scanned(cells: &[Cell], scanned: &[(u64, u64)]) -> Vec<Cell> {
    fn add(cell: Cell, scanned: &[(u64, u64)], out: &mut Vec<Cell>) {
        let at = scanned.partition_point(|r| r.1 < cell.first());
        match scanned.get(at) {
            Some(r) if r.0 <= cell.first() && cell.last() <= r.1 => {}
            Some(r) if r.0 <= cell.last() && cell.level < 32 => {
                for child in cell.children() {
                    add(child, scanned, out);
                }
            }
            _ => out.push(cell),
        }
    }
    let mut out = Vec::new();
    for cell in cells {
        add(*cell, scanned, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_print_as_c_prints_them() {
        for (x, want) in [
            (0.0, "0"),
            (-180.0, "-180"),
            (10.1037, "10.1037"),
            (999_999.5, "1e+06"),
            (123_456.0, "123456"),
            (0.0001, "0.0001"),
            (0.000_012_5, "1.25e-05"),
            (4.94066e-324, "4.94066e-324"),
        ] {
            assert_eq!(six_digits(x), want);
        }
    }

    #[test]
    fn decimals_round_to_even() {
        for (text, want) in [
            ("12.5", 12.0),
            ("13.5", 14.0),
            ("12.50000000000000000000000001", 13.0),
            ("12.49999999999999999999999999", 12.0),
            ("0.5000000000000000000000000001", 1.0),
            ("0.50", 0.0),
            ("-1.5", -2.0),
            ("125E-1", 12.0),
            ("12.7", 13.0),
        ] {
            assert_eq!(round_decimal(text), want, "{text}");
        }
    }

    #[test]
    fn odd_input_gives_answers() {
        let bad = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, 1e300];
        let grids = [Grid::new(26, -180.0, 180.0), Grid::new(0, f64::NAN, 1.0)];
        for grid in grids {
            for a in bad {
                for b in bad {
                    grid.cell(a, b);
                    for region in [
                        Region::Box((a, b), (b, a)),
                        Region::Circle((a, 0.0), b),
                        Region::Polygon(vec![(a, b), (b, a), (0.0, 0.0)]),
                        Region::Cap((a, 0.0), b),
                    ] {
                        grid.cover(&region, 16);
                    }
                }
            }
            grid.cover(&Region::Polygon(Vec::new()), 0);
        }
    }

    #[test]
    fn the_worked_example() {
        let grid = Grid::new(4, 0.0, 16.0);
        let got = grid.cover(&Region::Box((1.0, 1.0), (2.0, 2.0)), 16);
        let first: Vec<u64> = got.iter().map(|r| r.0 >> 56).collect();
        assert_eq!(first, [0, 4, 6, 8, 9, 0xc]);
        assert_eq!(got[0].1, 0x03ff_ffff_ffff_ffff);
    }
}
