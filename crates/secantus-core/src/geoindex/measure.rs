//! What a near query asks, and what it needs to know of a document.

use crate::geoindex::cells::FARTHEST;
use crate::geoindex::grid::{self, in_circle, Grid};
use crate::geoindex::scan::Key;
use crate::geoindex::shapes::{self, flat_distance, flat_point, on_sphere, stored, P};
use crate::s2legacy::{self as s2, latlng_point};
use bson::Bson;
use std::cmp::Ordering;

#[derive(Clone, Debug)]
pub struct Index {
    pub kind: Kind,
    pub fields: Vec<String>,
    /// Which field holds the places.
    pub geo_at: usize,
    pub descending: Vec<bool>,
}

#[derive(Clone, Copy, Debug)]
pub enum Kind {
    /// The levels and number of cells that shapes are stored by.
    Sphere {
        finest: i32,
        coarsest: i32,
        max_cells: usize,
    },
    Flat(Grid),
}

/// What is asked. Bounds are metres when `spherical`, units of the plane
/// when not.
#[derive(Clone, Copy, Debug)]
pub struct Near {
    pub centre: P,
    pub spherical: bool,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

/// The keys and distance of a document as the walk needs them.
#[derive(Clone, Debug)]
pub struct Candidate<T> {
    pub rid: i64,
    pub payload: T,
    pub(crate) keys: Vec<Key>,
    pub(crate) distance: Option<f64>,
    nearest: Option<(usize, Option<usize>)>,
    /// Whether the fetch lets it through.
    pub(crate) fetched: bool,
    /// Whether the scan's own filter lets its keys through.
    pub(crate) scanned: bool,
    /// Whether an array was opened on a path of the index.
    pub(crate) arrays: bool,
}

impl<T> Candidate<T> {
    /// The distance of the nearest place, in the unit of the bounds. None:
    /// the document holds no place.
    pub fn distance(&self) -> Option<f64> {
        self.distance
    }

    /// Which of the values is nearest, and which member of it when the value
    /// is a list of places.
    pub fn nearest(&self) -> Option<(usize, Option<usize>)> {
        self.nearest
    }

    /// Says that a condition on the other fields of a 2d index, which the
    /// scan tests on each key, turns the document's keys away.
    pub fn filtered(mut self) -> Candidate<T> {
        self.scanned = false;
        self
    }

    /// Says that an array was opened on the way to a key of the document. It
    /// makes a sphere index multikey.
    pub fn with_arrays(mut self) -> Candidate<T> {
        self.arrays = true;
        self
    }
}

/// How the walk measures and reads.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Way {
    /// A sphere index, and the coarsest cells it stores shapes by.
    Sphere(i32),
    /// A 2d index, distances in the plane.
    Flat(Grid),
    /// A 2d index, distances on the sphere.
    Arc(Grid),
}

/// A place of a document, measured.
#[derive(Clone, Copy)]
struct Place {
    distance: f64,
    /// Which member of a list it is.
    member: Option<usize>,
    /// Whether the document reaches the pool with it.
    fetched: bool,
}

#[derive(Clone, Debug)]
pub struct Measure {
    pub(crate) way: Way,
    pub(crate) centre: P,
    /// The centre on the unit sphere.
    pub(crate) axis: s2::Point,
    /// The bounds as asked, cut to what can be.
    pub(crate) min: f64,
    pub(crate) max: f64,
    pub(crate) geo_at: usize,
    pub(crate) descending: Vec<bool>,
}

impl Measure {
    /// None: the index does not answer this query, or the centre is outside
    /// the grid or is not a place on the sphere.
    pub fn new(index: &Index, near: &Near) -> Option<Measure> {
        let (x, y) = near.centre;
        let way = match (index.kind, near.spherical) {
            (Kind::Sphere { coarsest, .. }, true) => Way::Sphere(coarsest),
            (Kind::Sphere { .. }, false) => return None,
            (Kind::Flat(grid), true) => Way::Arc(grid),
            (Kind::Flat(grid), false) => Way::Flat(grid),
        };
        let inside = match way {
            Way::Sphere(_) => on_sphere(near.centre),
            Way::Flat(grid) => grid.cell(x, y).is_some(),
            Way::Arc(grid) => on_sphere(near.centre) && grid.cell(x, y).is_some(),
        };
        if !inside {
            return None;
        }
        let farthest = match way {
            Way::Flat(grid) => 1.5 * grid.span(),
            _ => FARTHEST,
        };
        let min = near.min.filter(|m| *m > 0.0).unwrap_or(0.0);
        let max = near.max.filter(|m| !m.is_nan()).unwrap_or(farthest);
        Some(Measure {
            way,
            centre: near.centre,
            axis: latlng_point(x, y),
            min: match way {
                Way::Flat(_) => min,
                _ => min.min(farthest),
            },
            max: max.min(farthest),
            geo_at: index.geo_at,
            descending: index.descending.clone(),
        })
    }

    fn place(&self, v: &Bson) -> Option<Place> {
        let mut fetched = true;
        let distance = match self.way {
            Way::Sphere(_) => stored(v)?.distance_from(self.axis),
            Way::Flat(_) => {
                let p = flat_point(v)?;
                // In the plane a document out of bounds is turned away on
                // fetching.
                fetched = in_circle(p, self.centre, self.max)
                    && !grid::nearer_than(p, self.centre, self.min);
                flat_distance(p, self.centre)
            }
            Way::Arc(_) => {
                let (x, y) = flat_point(v)?;
                shapes::arc_metres(latlng_point(x, y), self.axis)
            }
        };
        (!distance.is_nan()).then_some(Place {
            distance,
            member: None,
            fetched,
        })
    }

    /// A value's place, or the nearest member of a list of places (the first
    /// of equals).
    fn value(&self, v: &Bson) -> Option<Place> {
        let listed = shapes::elements(v)
            .filter(|all| matches!(all.first(), Some(Bson::Array(_) | Bson::Document(_))));
        // A GeoJSON object may hold an object first: it is read whole.
        if listed.is_none() || is_geojson(v) {
            if let Some(place) = self.place(v) {
                return Some(place);
            }
        }
        let mut best: Option<Place> = None;
        let mut fetched = false;
        for (i, member) in listed?.into_iter().enumerate() {
            if let Some(place) = self.place(member) {
                fetched |= place.fetched;
                if best.is_none_or(|b| place.distance < b.distance) {
                    let member = Some(i);
                    best = Some(Place { member, ..place });
                }
            }
        }
        best.map(|b| Place { fetched, ..b })
    }

    /// `values`: what the geo field's path holds, in order. `keys`: the
    /// document's index keys. `passes`: false for a document a filter of the
    /// stage turns away on fetching.
    pub fn candidate<T>(
        &self,
        rid: i64,
        values: &[&Bson],
        keys: Vec<Key>,
        passes: bool,
        payload: T,
    ) -> Candidate<T> {
        let mut best: Option<(Place, usize)> = None;
        // One place in bounds is enough.
        let mut fetched = false;
        for (i, v) in values.iter().enumerate() {
            let Some(place) = self.value(v) else {
                continue;
            };
            fetched |= place.fetched;
            // Of equally near values, the first in the order of BSON values.
            let nearer = best.is_none_or(|(b, at)| {
                place.distance < b.distance
                    || (place.distance == b.distance
                        && compare_values(v, values[at]) == Ordering::Less)
            });
            if nearer {
                best = Some((place, i));
            }
        }
        Candidate {
            rid,
            payload,
            keys,
            distance: best.map(|b| b.0.distance),
            nearest: best.map(|b| (b.1, b.0.member)),
            fetched: passes && fetched,
            scanned: true,
            arrays: false,
        }
    }
}

fn is_geojson(v: &Bson) -> bool {
    matches!(v, Bson::Document(d) if d.get_str("type").is_ok())
}

/// The order of BSON values, for the kinds a place is made of: numbers,
/// strings, embedded documents, arrays.
fn compare_values(a: &Bson, b: &Bson) -> Ordering {
    let rank = |v: &Bson| match v {
        Bson::String(_) => 1,
        Bson::Document(_) => 2,
        Bson::Array(_) => 3,
        _ => 0,
    };
    match (a, b) {
        (Bson::String(x), Bson::String(y)) => x.cmp(y),
        (Bson::Array(x), Bson::Array(y)) => {
            let first = x.iter().zip(y).map(|(x, y)| compare_values(x, y));
            let first = first.fold(Ordering::Equal, Ordering::then);
            first.then(x.len().cmp(&y.len()))
        }
        (Bson::Document(x), Bson::Document(y)) => {
            let first = x.iter().zip(y).map(|((m, x), (n, y))| {
                let kind = rank(x).cmp(&rank(y));
                kind.then_with(|| m.cmp(n))
                    .then_with(|| compare_values(x, y))
            });
            let first = first.fold(Ordering::Equal, Ordering::then);
            first.then(x.len().cmp(&y.len()))
        }
        _ => match (shapes::number(a), shapes::number(b)) {
            (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
            _ => rank(a).cmp(&rank(b)),
        },
    }
}
