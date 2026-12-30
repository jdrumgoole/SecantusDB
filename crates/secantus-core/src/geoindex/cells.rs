//! Cells and keys of a sphere index.

use crate::geoindex::shapes::{Shape, EARTH_RADIUS};
use crate::s2legacy::{self as s2, Cap, CellId, RegionCoverer};
use std::f64::consts::PI;

/// The finest cells a query on the sphere reads.
pub(crate) const QUERY_FINEST: i32 = 23;
/// The coarsest cells a shape is stored by, unless the index says another.
const STORED_COARSEST: i32 = 2;
const QUERY_CELLS: i32 = 20;
/// No two points of the sphere are further apart, in metres.
pub(crate) const FARTHEST: f64 = PI * EARTH_RADIUS;
pub(crate) const DEGREE: f64 = PI / 180.0;

/// The key ranges of the cells of a level round the corner nearest `leaf`, in
/// key order.
pub(crate) fn ranges_around(leaf: CellId, level: i32) -> Vec<(i64, i64)> {
    let cells = leaf.vertex_neighbors(level).into_iter();
    let mut out: Vec<_> = cells
        .map(|c| (c.range_min().key(), c.range_max().key()))
        .collect();
    out.sort_unstable();
    out
}

/// The circle in the plane, in degrees, that stands for a ring on the sphere
/// round a point of latitude `lat`.
pub(crate) fn arc_ring(lat: f64, lo: f64, hi: f64) -> (f64, f64) {
    let degrees = |metres: f64| metres / EARTH_RADIUS * (180.0 / PI);
    let d = degrees(hi);
    let north = (lat + d).min(89.0) * DEGREE;
    let south = (lat - d).max(-89.0) * DEGREE;
    let wide = d / north.cos().min(south.cos());
    ((degrees(lo) - wide).max(0.0), d + wide)
}

/// The least height of a ring's outer cap: a third of a metre across.
const LEAST_HEIGHT: f64 = 1e-15;

/// A ring on the sphere, as the outer cap and, unless it starts at the centre,
/// the cap of everything that is not nearer.
pub(crate) fn sphere_ring(axis: s2::Point, lo: f64, hi: f64) -> s2::Region {
    let cap = |metres: f64| Cap::from_axis_angle(axis, metres / EARTH_RADIUS);
    let height = cap(hi).height.max(LEAST_HEIGHT);
    let mut caps = vec![s2::Region::Cap(Cap::from_axis_height(axis, height))];
    if lo > 0.0 {
        caps.push(s2::Region::Cap(cap(lo).complement()));
    }
    // The covering of an intersection starts from the cap round its box, that
    // of a cap from the cap itself.
    s2::Region::Intersection(caps)
}

/// The cells a ring is read by, without what was scanned before.
pub(crate) fn fresh_cells(ring: &s2::Region, scanned: &[CellId]) -> Vec<CellId> {
    let cells = coverer(0, QUERY_FINEST, QUERY_CELLS).covering(ring);
    let mut fresh = s2::cell_union_difference(&cells, scanned);
    fresh.retain(|c| ring.may_intersect(&s2::Cell::new(*c)));
    fresh
}

fn coverer(coarsest: i32, finest: i32, max_cells: i32) -> RegionCoverer {
    RegionCoverer {
        min_level: coarsest,
        max_level: finest,
        level_mod: 1,
        max_cells,
    }
}

/// The key ranges that find what is stored in the cells: each cell's leaves,
/// and each coarser cell above it, down from level `coarsest`, that a shape
/// may be stored by.
pub fn stored_ranges(cells: &[CellId], coarsest: i32) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    for cell in cells {
        out.push((cell.range_min().key(), cell.range_max().key()));
        for level in coarsest.max(0)..cell.level() {
            let above = cell.parent(level).key();
            out.push((above, above));
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// `stored_ranges` for an index with the default coarsest level.
pub fn sphere_ranges(cells: &[CellId]) -> Vec<(i64, i64)> {
    stored_ranges(cells, STORED_COARSEST)
}

/// The key ranges a region is read by in a sphere index whose shapes are
/// stored by cells of level `coarsest` or finer.
pub fn query_ranges(region: &s2::Region, coarsest: i32) -> Vec<(i64, i64)> {
    let cells = coverer(0, QUERY_FINEST, QUERY_CELLS).covering(region);
    stored_ranges(&cells, coarsest)
}

/// `query_ranges` for an index with the default coarsest level.
pub fn cover_query(region: &s2::Region) -> Vec<(i64, i64)> {
    query_ranges(region, STORED_COARSEST)
}

/// A sphere index's keys of one stored value: a point's leaf cell, the
/// finest allowed cells of several points, a covering of anything else.
pub fn sphere_keys(shape: &Shape, finest: i32, coarsest: i32, max_cells: usize) -> Vec<i64> {
    let finest = finest.clamp(0, s2::MAX_LEVEL);
    let coarsest = coarsest.clamp(0, finest);
    let cells = match shape {
        Shape::Point(p) => vec![CellId::from_point(*p)],
        Shape::MultiPoint(points) => {
            let cell = |p: &s2::Point| CellId::from_point(*p).parent(finest);
            s2::normalize(points.iter().map(cell).collect())
        }
        _ => {
            let max_cells = i32::try_from(max_cells).unwrap_or(i32::MAX);
            coverer(coarsest, finest, max_cells).covering(&shape.region())
        }
    };
    let mut keys: Vec<i64> = cells.into_iter().map(CellId::key).collect();
    keys.sort_unstable();
    keys
}
