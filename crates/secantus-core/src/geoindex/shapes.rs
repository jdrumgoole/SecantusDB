//! Stored values on the sphere: GeoJSON objects and pairs of numbers.

use crate::s2legacy::edge::EdgeCrosser;
use crate::s2legacy::{self as s2, latlng_point, Cell, Loop, Point, Polygon, Polyline};
use bson::{Bson, Document};

/// The sphere's radius in metres.
pub const EARTH_RADIUS: f64 = 6_378_100.0;

/// A point of the plane, or a longitude and latitude in degrees.
pub type P = (f64, f64);

#[derive(Clone, Debug)]
pub enum Shape {
    Point(Point),
    Line(Polyline),
    Polygon(Polygon),
    MultiPoint(Vec<Point>),
    MultiLine(Vec<Polyline>),
    MultiPolygon(Vec<Polygon>),
    Collection(Vec<Shape>),
}

/// The distance of two points of the plane.
pub fn flat_distance(p: P, q: P) -> f64 {
    let (dx, dy) = (p.0 - q.0, p.1 - q.1);
    (dx * dx + dy * dy).sqrt()
}

/// The distance in metres of two points of the unit sphere.
pub fn arc_metres(p: Point, q: Point) -> f64 {
    p.angle(q) * EARTH_RADIUS
}

/// Whether the pair is a longitude and latitude.
pub fn on_sphere(p: P) -> bool {
    p.0.abs() <= 180.0 && p.1.abs() <= 90.0
}

/// A number of any type but NaN or infinite.
pub(crate) fn number(v: &Bson) -> Option<f64> {
    let x = match v {
        Bson::Double(d) => *d,
        Bson::Int32(i) => f64::from(*i),
        Bson::Int64(i) => *i as f64,
        Bson::Decimal128(d) => d.to_string().parse().ok()?,
        _ => return None,
    };
    x.is_finite().then_some(x)
}

/// The elements of an array, or the values of an embedded document.
pub(crate) fn elements(v: &Bson) -> Option<Vec<&Bson>> {
    match v {
        Bson::Array(a) => Some(a.iter().collect()),
        Bson::Document(d) => Some(d.values().collect()),
        _ => None,
    }
}

/// The first two elements, when they are numbers.
pub(crate) fn flat_point(v: &Bson) -> Option<P> {
    match elements(v)?.as_slice() {
        [x, y, ..] => Some((number(x)?, number(y)?)),
        _ => None,
    }
}

/// The first two numbers of a list of numbers; what follows (a height) must
/// be a number and is not used.
fn position(v: &Bson) -> Option<Point> {
    let Bson::Array(a) = v else { return None };
    let numbers: Option<Vec<f64>> = a.iter().map(number).collect();
    match numbers?.as_slice() {
        [x, y, ..] => sphere_point((*x, *y)),
        _ => None,
    }
}

fn sphere_point(p: P) -> Option<Point> {
    on_sphere(p).then(|| latlng_point(p.0, p.1))
}

fn list<T>(v: &Bson, read: impl Fn(&Bson) -> Option<T>) -> Option<Vec<T>> {
    let Bson::Array(a) = v else { return None };
    if a.is_empty() {
        return None;
    }
    a.iter().map(read).collect()
}

/// Positions with repeated neighbours taken out. None when two neighbours are
/// opposite points: no single side joins them.
fn chain(v: &Bson) -> Option<Vec<Point>> {
    let mut points = list(v, position)?;
    if points.len() < 2 {
        return None;
    }
    points.dedup();
    let opposite = points.windows(2).any(|w| w[0] == -w[1]);
    (!opposite).then_some(points)
}

fn line(v: &Bson) -> Option<Polyline> {
    chain(v).map(|vertices| Polyline { vertices })
}

/// Whether two sides cross, or two sides that are not neighbours touch.
fn crosses_itself(ring: &[Point]) -> bool {
    let n = ring.len();
    let side = |i: usize| (ring[i], ring[(i + 1) % n]);
    // A box round each side: no point of it is further from its nearer end
    // than the ends are apart. Sorted by where the boxes start along the axis
    // the ring reaches furthest on: a circle round an axis has one place on it.
    let reach = |k: usize| {
        let along = ring.iter().map(|p| p.0[k]);
        along.clone().fold(f64::MIN, f64::max) - along.fold(f64::MAX, f64::min)
    };
    let main = (0..3)
        .max_by(|a, b| reach(*a).total_cmp(&reach(*b)))
        .unwrap_or(0);
    let mut boxes: Vec<([f64; 3], [f64; 3], usize)> = (0..n)
        .map(|i| {
            let (a, b) = side(i);
            let pad = (a - b).norm();
            let end = |k: usize, sign: f64| sign * (sign * a.0[k]).max(sign * b.0[k]) + sign * pad;
            (
                [0, 1, 2].map(|k| end(k, -1.0)),
                [0, 1, 2].map(|k| end(k, 1.0)),
                i,
            )
        })
        .collect();
    boxes.sort_by(|a, b| a.0[main].total_cmp(&b.0[main]));
    let cross = |i: usize, j: usize| {
        let ((a, b), (c, d)) = (side(i), side(j));
        let next = (i + 1) % n == j || (j + 1) % n == i;
        let crossing = EdgeCrosser::new(a, b, c).robust_crossing(d);
        crossing > 0 || (crossing == 0 && !next)
    };
    boxes.iter().enumerate().any(|(at, (_, high, i))| {
        let near = boxes[at + 1..]
            .iter()
            .take_while(|o| o.0[main] <= high[main]);
        near.filter(|(low, other, _)| {
            let (first, _, _) = &boxes[at];
            (0..3).all(|k| low[k] <= high[k] && first[k] <= other[k])
        })
        .any(|(_, _, j)| cross(*i, *j))
    })
}

/// A closed ring, turned so that it holds the smaller side.
fn ring(v: &Bson) -> Option<(Vec<Point>, Loop)> {
    let mut points = chain(v)?;
    let closed = points.first() == points.last();
    points.pop();
    if !closed || points.len() < 3 || crosses_itself(&points) {
        return None;
    }
    let mut l = Loop::new(points.clone());
    l.normalize();
    Some((points, l))
}

/// The first ring is the outline, the others are holes in it.
fn polygon(v: &Bson) -> Option<Polygon> {
    let rings = list(v, ring)?;
    let (outline, holes) = rings.split_first()?;
    for (i, (_, hole)) in holes.iter().enumerate() {
        let apart = |other: &(Vec<Point>, Loop)| !hole.intersects_loop(&other.1);
        if !outline.1.contains_loop(hole) || !holes[..i].iter().all(apart) {
            return None;
        }
    }
    Some(Polygon::new(rings.into_iter().map(|r| r.1).collect()))
}

/// Collections may hold collections this deep.
const DEEPEST: usize = 100;

fn geojson(d: &Document, depth: usize) -> Option<Shape> {
    let kind = d.get_str("type").ok()?;
    if kind == "GeometryCollection" {
        if depth == 0 {
            return None;
        }
        let member = |m: &Bson| geojson(m.as_document()?, depth - 1);
        return list(d.get("geometries")?, member).map(Shape::Collection);
    }
    let at = d.get("coordinates")?;
    match kind {
        "Point" => position(at).map(Shape::Point),
        "LineString" => line(at).map(Shape::Line),
        "Polygon" => polygon(at).map(Shape::Polygon),
        "MultiPoint" => list(at, position).map(Shape::MultiPoint),
        "MultiLineString" => list(at, line).map(Shape::MultiLine),
        "MultiPolygon" => list(at, polygon).map(Shape::MultiPolygon),
        _ => None,
    }
}

/// Exactly two numbers, in an array or an embedded document.
pub(crate) fn pair(v: &Bson) -> Option<P> {
    match elements(v)?.as_slice() {
        [x, y] => Some((number(x)?, number(y)?)),
        _ => None,
    }
}

/// What a field's value is on the sphere: a GeoJSON object, or a pair of
/// numbers. None when it is neither or cannot be read.
pub fn stored(v: &Bson) -> Option<Shape> {
    if let Bson::Document(d) = v {
        if matches!(d.get("type"), Some(Bson::String(_))) {
            return geojson(d, DEEPEST);
        }
    }
    pair(v).and_then(sphere_point).map(Shape::Point)
}

/// The distance in metres from `centre` to a field's value, or to the nearest
/// member of a list of places. None: it holds no place.
pub fn nearest_metres(v: &Bson, centre: P) -> Option<f64> {
    if let Some(shape) = stored(v) {
        return Some(shape.distance_metres(centre));
    }
    let Bson::Array(all) = v else { return None };
    let each = all.iter().filter_map(stored);
    each.map(|shape| shape.distance_metres(centre))
        .reduce(f64::min)
}

fn nearest<T>(of: &[T], distance: impl Fn(&T) -> f64) -> f64 {
    of.iter().map(distance).fold(f64::INFINITY, f64::min)
}

impl Shape {
    /// The cells' view of the shape. A point stands for its leaf cell.
    pub fn region(&self) -> s2::Region {
        fn all<T>(of: &[T], region: impl Fn(&T) -> s2::Region) -> s2::Region {
            s2::Region::Union(of.iter().map(region).collect())
        }
        let leaf = |p: &Point| s2::Region::Cell(Cell::from_point(*p));
        match self {
            Shape::Point(p) => leaf(p),
            Shape::Line(l) => s2::Region::Polyline(l.clone()),
            Shape::Polygon(p) => s2::Region::Polygon(p.clone()),
            Shape::MultiPoint(ps) => all(ps, leaf),
            Shape::MultiLine(ls) => all(ls, |l| s2::Region::Polyline(l.clone())),
            Shape::MultiPolygon(ps) => all(ps, |p| s2::Region::Polygon(p.clone())),
            Shape::Collection(shapes) => all(shapes, Shape::region),
        }
    }

    /// The distance in metres from `centre` to the nearest point of the shape.
    pub fn distance_metres(&self, centre: P) -> f64 {
        self.distance_from(latlng_point(centre.0, centre.1))
    }

    /// NaN when the centre is not a point.
    pub(crate) fn distance_from(&self, c: Point) -> f64 {
        if c.0.iter().any(|x| x.is_nan()) {
            return f64::NAN;
        }
        let line = |l: &Polyline| match l.vertices.len() {
            0 => f64::INFINITY,
            _ => arc_metres(c, l.project(c)),
        };
        let polygon = |p: &Polygon| {
            if p.contains_point(c) {
                return 0.0;
            }
            arc_metres(c, p.project(c))
        };
        match self {
            Shape::Point(p) => arc_metres(*p, c),
            Shape::Line(l) => line(l),
            Shape::Polygon(p) => polygon(p),
            Shape::MultiPoint(ps) => nearest(ps, |p| arc_metres(*p, c)),
            Shape::MultiLine(ls) => nearest(ls, line),
            Shape::MultiPolygon(ps) => nearest(ps, polygon),
            Shape::Collection(shapes) => nearest(shapes, |s| s.distance_from(c)),
        }
    }
}
