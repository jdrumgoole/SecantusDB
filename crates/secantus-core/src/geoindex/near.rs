//! Near queries: the walk outward from a centre, ring by ring.

use crate::geoindex::cells::{arc_ring, fresh_cells, ranges_around, sphere_ring};
use crate::geoindex::cells::{DEGREE, FARTHEST, QUERY_FINEST};
use crate::geoindex::grid::{self, Grid};
use crate::geoindex::heap::{Heap, HeapOrder};
use crate::geoindex::measure::Way;
use crate::geoindex::scan::{compare_keys, FieldBounds, Filter, IndexScan, Key, ScanCounts, Step};
use crate::geoindex::shapes::EARTH_RADIUS;
use crate::s2legacy::{self as s2, CellId};
use std::cmp::Ordering;
use std::collections::HashSet;

pub use crate::geoindex::cells::{
    cover_query, query_ranges, sphere_keys, sphere_ranges, stored_ranges,
};
pub use crate::geoindex::measure::{Candidate, Index, Kind, Measure, Near};

/// How many cells a ring on a 2d index is read by.
const FLAT_CELLS: usize = 16;

/// The collection, read again for the first width and for every ring: it may
/// change between.
pub trait Source<T> {
    type Error;
    /// The candidates in record order.
    fn candidates(&mut self) -> Result<&[Candidate<T>], Self::Error>;
}

/// One ring of a walk.
#[derive(Clone, Debug, PartialEq)]
pub struct RingCounts {
    pub lo: f64,
    pub hi: f64,
    /// The outer end belongs to the ring: it is the last.
    pub closed: bool,
    /// Documents that went into the pool.
    pub buffered: i64,
    pub returned: i64,
    /// What the scan read of the geo field: `Cells` or `Hashes`.
    pub bounds: FieldBounds,
    /// The ring's index scan, always run to its end. The fetch above it takes
    /// as many works and fetches `scan.advanced` documents.
    pub scan: ScanCounts,
    /// The documents the fetch let through.
    pub let_through: i64,
}

/// The work of a walk so far. With a limit it is right as soon as the last
/// document wanted was returned.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WalkCounts {
    pub works: i64,
    pub advanced: i64,
    pub need_time: i64,
    /// The walk said that there is nothing more.
    pub is_eof: bool,
    /// The part of `works` spent on the search for the first width.
    pub search_works: i64,
    /// The keys that the last scan of that search looked at. The profiler adds
    /// them to `keys_examined`.
    pub search_keys: i64,
    /// Keys and documents looked at in all rings.
    pub keys_examined: i64,
    pub docs_examined: i64,
}

struct Pooled<T> {
    distance: f64,
    rid: i64,
    payload: T,
}

impl<T> HeapOrder for Pooled<T> {
    fn heap_less(&self, other: &Self) -> bool {
        self.distance > other.distance
    }
}

/// What the walk has read so far.
enum Scanned {
    Sphere(Vec<CellId>),
    Flat(Vec<(u64, u64)>),
}

/// The keys of all candidates in index order, as (candidate, key). It is
/// checked, not sorted, each time the candidates are read.
#[derive(Default)]
struct Order {
    keys: Vec<(usize, usize)>,
    /// How many keys each candidate had.
    sizes: Vec<usize>,
}

impl Order {
    fn entries<'a, T>(
        &mut self,
        all: &'a [Candidate<T>],
        descending: &[bool],
    ) -> Vec<(&'a Key, usize)> {
        let compare = |a: &(&Key, usize), b: &(&Key, usize)| {
            compare_keys(a.0, b.0, descending).then(a.1.cmp(&b.1))
        };
        let look = |keys: &[(usize, usize)]| -> Vec<(&'a Key, usize)> {
            keys.iter().map(|(c, k)| (&all[*c].keys[*k], *c)).collect()
        };
        if self
            .sizes
            .iter()
            .copied()
            .eq(all.iter().map(|c| c.keys.len()))
        {
            let entries = look(&self.keys);
            if entries.is_sorted_by(|a, b| compare(a, b) != Ordering::Greater) {
                return entries;
            }
        }
        self.sizes = all.iter().map(|c| c.keys.len()).collect();
        let sizes = self.sizes.iter().enumerate();
        self.keys = sizes
            .flat_map(|(c, n)| (0..*n).map(move |k| (c, k)))
            .collect();
        self.keys
            .sort_by(|a, b| compare(&(&all[a.0].keys[a.1], a.0), &(&all[b.0].keys[b.1], b.0)));
        look(&self.keys)
    }
}

/// Whether the fields beside the geo field are in their bounds.
fn others_hold(key: &Key, geo_at: usize, others: &[FieldBounds]) -> bool {
    let mut parts = key.iter().zip(others).enumerate();
    parts.all(|(i, (part, b))| i == geo_at || b.holds(part))
}

/// A near query under way. The pool of documents read and not yet returned
/// outlives each call.
pub struct Walk<T> {
    measure: Measure,
    others: Vec<FieldBounds>,
    pool: Heap<Pooled<T>>,
    pooled: HashSet<i64>,
    scanned: Scanned,
    order: Order,
    width: f64,
    rings: Vec<RingCounts>,
    /// The last of `rings` still gives documents.
    open: bool,
    distance: f64,
    counts: WalkCounts,
    multikey: bool,
}

impl<T: Clone> Walk<T> {
    /// `others`: the bounds of all fields; the geo field's is not used. In a
    /// 2d index they bound nothing: the scan tests them on each key it finds.
    pub fn new(measure: Measure, others: Vec<FieldBounds>) -> Walk<T> {
        let scanned = match measure.way {
            Way::Sphere(_) => Scanned::Sphere(Vec::new()),
            _ => Scanned::Flat(Vec::new()),
        };
        Walk {
            measure,
            others,
            pool: Heap::new(),
            pooled: HashSet::new(),
            scanned,
            order: Order::default(),
            width: 0.0,
            rings: Vec::new(),
            open: false,
            distance: f64::NAN,
            counts: WalkCounts::default(),
            multikey: false,
        }
    }

    /// The next document, nearest first. After an error the call may be
    /// made again.
    pub fn next<S: Source<T>>(&mut self, s: &mut S) -> Result<Option<(i64, T)>, S::Error> {
        loop {
            if self.open {
                if let Some(out) = self.take() {
                    self.counts.works += 1;
                    self.counts.advanced += 1;
                    return Ok(Some(out));
                }
                self.open = false;
                self.counts.works += 1;
            }
            if self.is_done() {
                self.counts.works += i64::from(!self.counts.is_eof);
                self.counts.is_eof = true;
                return Ok(None);
            }
            self.read_ring(s.candidates()?);
        }
    }

    /// Whether the last ring is behind: `next` gives nothing more.
    pub fn is_done(&self) -> bool {
        !self.open && self.rings.last().is_some_and(|r| r.closed)
    }

    pub fn rings(&self) -> &[RingCounts] {
        &self.rings
    }

    pub fn counts(&self) -> WalkCounts {
        let c = self.counts;
        WalkCounts {
            need_time: c.works - c.advanced - i64::from(c.is_eof),
            ..c
        }
    }

    /// Whether the index is multikey by the documents read so far.
    pub fn is_multikey(&self) -> bool {
        self.multikey
    }

    /// The distance of the document last returned, in the unit of the bounds.
    pub fn distance(&self) -> f64 {
        self.distance
    }

    /// The nearest pooled document of the open ring. Those nearer than the
    /// ring are dropped.
    fn take(&mut self) -> Option<(i64, T)> {
        let ring = self.rings.last_mut()?;
        loop {
            let distance = self.pool.top()?.distance;
            let early = distance < ring.lo;
            if !(early || distance < ring.hi || (ring.closed && distance == ring.hi)) {
                return None;
            }
            let out = self.pool.pop()?;
            self.pooled.remove(&out.rid);
            if !early {
                ring.returned += 1;
                self.distance = distance;
                return Some((out.rid, out.payload));
            }
            self.counts.works += 1;
        }
    }

    fn read_ring(&mut self, all: &[Candidate<T>]) {
        let sphere = matches!(self.measure.way, Way::Sphere(_));
        let many = |c: &Candidate<T>| c.keys.len() > 1 || (sphere && c.arrays);
        self.multikey = self.multikey || all.iter().any(many);
        let entries = self.order.entries(all, &self.measure.descending);
        let (min, max) = (self.measure.min, self.measure.max);
        // In the plane the first ring starts and the last ends a hair wide.
        let pad = match self.measure.way {
            Way::Flat(_) => {
                let (x, y) = self.measure.centre;
                f64::EPSILON * (x.abs().max(y.abs()) + max)
            }
            _ => 0.0,
        };
        let (lo, inner, end) = match self.rings.last() {
            None => {
                self.width = self.first_width(&entries);
                ((min - pad).max(0.0), min, min + self.width)
            }
            Some(ring) => {
                if ring.returned < 300 {
                    self.width *= 2.0;
                } else if ring.returned > 600 {
                    self.width = (self.width / 2.0).max(self.least_width());
                }
                (ring.hi, ring.hi, ring.hi + self.width)
            }
        };
        let closed = end >= max || end.is_nan();
        let hi = if closed { max + pad } else { end };
        let bounds = self.new_cells(inner, hi);
        let (fields, filtered) = self.scan_bounds(bounds.clone());
        let (at, others) = (self.measure.geo_at, &self.others);
        let filter =
            |key: &Key, i: usize| all[i].scanned && (!filtered || others_hold(key, at, others));
        let descending = &self.measure.descending;
        let filter: Option<Filter> = Some(Box::new(filter));
        let mut scan = IndexScan::new(&entries, &fields, descending, filter, false);
        let (mut buffered, mut let_through) = (0, 0);
        loop {
            let i = match scan.step() {
                Step::Advanced(i) => i,
                Step::NeedTime => continue,
                Step::Done => break,
            };
            let c = &all[i];
            let Some(distance) = c.distance.filter(|_| c.fetched) else {
                continue;
            };
            let_through += 1;
            if self.pooled.insert(c.rid) {
                buffered += 1;
                self.pool.push(Pooled {
                    distance,
                    rid: c.rid,
                    payload: c.payload.clone(),
                });
            }
        }
        let scan = scan.counts();
        self.counts.works += scan.works;
        self.counts.keys_examined += scan.keys_examined;
        self.counts.docs_examined += scan.advanced;
        self.rings.push(RingCounts {
            lo,
            hi,
            closed,
            buffered,
            returned: 0,
            bounds,
            scan,
            let_through,
        });
        self.open = true;
    }

    /// The bounds of all fields with these for the geo field, and whether the
    /// others are left to a filter, as in a 2d index.
    fn scan_bounds(&self, geo: FieldBounds) -> (Vec<FieldBounds>, bool) {
        let at = self.measure.geo_at;
        let mut fields = self.others.clone();
        let filtered = !matches!(self.measure.way, Way::Sphere(_));
        if filtered {
            fields.fill(FieldBounds::Full);
        }
        fields.resize(fields.len().max(at + 1), FieldBounds::Full);
        fields[at] = geo;
        (fields, filtered)
    }

    /// No ring after the first is narrower.
    fn least_width(&self) -> f64 {
        let Way::Arc(grid) = self.measure.way else {
            return 0.0;
        };
        let e = grid.finest_side();
        let half = (e * e + e * e).sqrt() / 2.0;
        (half + grid.span() / 4_294_967_296.0 / 2000.0) * (DEGREE * EARTH_RADIUS)
    }

    /// Three times the side of the finest cells round the centre that hold a
    /// key.
    fn first_width(&mut self, entries: &[(&Key, usize)]) -> f64 {
        let (axis, max) = (self.measure.axis, self.measure.max);
        match self.measure.way {
            Way::Sphere(_) => {
                let leaf = CellId::from_point(axis);
                // Not `s2::MIN_WIDTH`, which is one rounding less.
                let widest = 2.0 * std::f64::consts::SQRT_2 / 3.0;
                let wide = |level: i32| s2::Metric(widest).value(level) * EARTH_RADIUS > max;
                let level = self.search(entries, QUERY_FINEST, wide, |level| {
                    FieldBounds::Cells(ranges_around(leaf, level))
                });
                3.0 * (s2::AVG_EDGE.value(level) * EARTH_RADIUS)
            }
            Way::Flat(grid) => 3.0 * self.flat_side(entries, &grid),
            Way::Arc(grid) => {
                let side = self.flat_side(entries, &grid);
                let most = (FARTHEST / 1000.0).max(self.least_width());
                most.min(side * EARTH_RADIUS * 3.0 * DEGREE)
            }
        }
    }

    fn flat_side(&mut self, entries: &[(&Key, usize)], grid: &Grid) -> f64 {
        let ((x, y), max) = (self.measure.centre, self.measure.max);
        let Some(centre) = grid.cell(x, y) else {
            return grid.span();
        };
        let wide = |level: i32| grid.side(level as u32) > max;
        let level = self.search(entries, grid.bits as i32 - 1, wide, |level| {
            let mut cells: Vec<_> = match level {
                0 => vec![grid::Cell::WHOLE],
                _ => grid.around(centre, level as u32).collect(),
            };
            cells.sort_unstable();
            FieldBounds::Hashes(grid::ranges(&cells))
        });
        grid.side(level as u32)
    }

    /// One scan for each level from the finest on, until one finds a key. The
    /// level next to the finest that is wider than the greatest distance asked
    /// (`wide`) is the last.
    fn search(
        &mut self,
        entries: &[(&Key, usize)],
        finest: i32,
        wide: impl Fn(i32) -> bool,
        cells: impl Fn(i32) -> FieldBounds,
    ) -> i32 {
        let last = (0..=finest + 1).rev().find(|l| wide(*l));
        let last = last.unwrap_or(0).saturating_sub(1).clamp(0, finest);
        for level in (last..=finest).rev() {
            let (fields, _) = self.scan_bounds(cells(level));
            let descending = &self.measure.descending;
            let mut scan = IndexScan::new(entries, &fields, descending, None, false);
            let found = loop {
                match scan.step() {
                    Step::Advanced(_) => break true,
                    Step::NeedTime => {}
                    Step::Done => break false,
                }
            };
            let counts = scan.counts();
            self.counts.works += counts.works;
            self.counts.search_works += counts.works;
            self.counts.search_keys = counts.keys_examined;
            if found {
                return level;
            }
        }
        last
    }

    /// The cells of a ring that were not scanned before, which then are.
    fn new_cells(&mut self, lo: f64, hi: f64) -> FieldBounds {
        let centre = self.measure.centre;
        match (&mut self.scanned, self.measure.way) {
            (Scanned::Sphere(scanned), way) => {
                let ring = sphere_ring(self.measure.axis, lo, hi);
                let fresh = fresh_cells(&ring, scanned);
                scanned.extend(&fresh);
                *scanned = s2::normalize(std::mem::take(scanned));
                let coarsest = match way {
                    Way::Sphere(coarsest) => coarsest,
                    _ => 0,
                };
                FieldBounds::Cells(stored_ranges(&fresh, coarsest))
            }
            (Scanned::Flat(scanned), way) => {
                let cells = match way {
                    Way::Arc(grid) => {
                        let (inner, outer) = arc_ring(centre.1, lo, hi);
                        grid.cover_ring(centre, inner, outer, FLAT_CELLS)
                    }
                    Way::Flat(grid) => grid.cover_ring(centre, lo, hi, FLAT_CELLS),
                    Way::Sphere(_) => Vec::new(),
                };
                let fresh = grid::without_scanned(&cells, scanned);
                grid::add_scanned(scanned, &fresh);
                FieldBounds::Hashes(grid::ranges(&fresh))
            }
        }
    }
}
