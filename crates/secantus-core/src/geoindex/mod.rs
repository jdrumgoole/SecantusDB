//! Indexes on places (`2dsphere` and `2d`): the keys of a document, the key
//! ranges a query reads, the order of a scan and the walk of a near query.

pub mod cells;
pub mod grid;
mod heap;
pub mod keys;
pub mod measure;
pub mod near;
pub mod scan;
pub mod shapes;
mod stl;

use crate::geoshape::{self, Geom};
use crate::s2legacy::{latlng_point, Cap, Cell, Loop, Region};
use bson::{Bson, Document};

pub use grid::Grid;
pub use keys::{descending_fields, sphere_options, values_on_path};
pub use measure::Kind;
pub use near::{RingCounts, Source, WalkCounts};
pub use scan::{scan_order, FieldBounds, Key, KeyPart, ScanCounts};

/// How many ranges a shape on a `2d` index is read by.
const FLAT_RANGES: usize = 16;

/// A geo index of a collection, with its name.
#[derive(Clone, Debug)]
pub struct GeoIndex {
    pub name: String,
    pub index: measure::Index,
}

impl std::ops::Deref for GeoIndex {
    type Target = measure::Index;

    fn deref(&self) -> &measure::Index {
        &self.index
    }
}

fn sort_key(v: &Bson) -> Vec<u8> {
    crate::sortkey::encode_value(v, None).unwrap_or_default()
}

impl GeoIndex {
    pub fn new(name: &str, key: &Document, geo_at: usize, kind: Kind) -> GeoIndex {
        GeoIndex {
            name: name.to_string(),
            index: measure::Index {
                kind,
                fields: key.keys().cloned().collect(),
                geo_at,
                descending: descending_fields(key),
            },
        }
    }

    /// The geo index an index spec, as `listIndexes` gives it, describes. None
    /// for another index, a `2dsphere` index before version 3, and a `2d`
    /// index whose place is not its first field.
    pub fn from_spec(spec: &Document) -> Option<GeoIndex> {
        let key = spec.get_document("key").ok()?;
        let geo_at = key
            .values()
            .position(|v| matches!(v.as_str(), Some("2d" | "2dsphere")))?;
        let sphere = key.values().nth(geo_at)?.as_str() == Some("2dsphere");
        let kind = if sphere {
            let version = match spec.get("2dsphereIndexVersion")? {
                Bson::Int32(v) => i64::from(*v),
                Bson::Int64(v) => *v,
                Bson::Double(v) => *v as i64,
                _ => return None,
            };
            if version != 3 {
                return None;
            }
            sphere_options(spec)
        } else {
            if geo_at != 0 {
                return None;
            }
            Kind::Flat(Grid::from_options(spec).ok()?)
        };
        Some(GeoIndex::new(spec.get_str("name").ok()?, key, geo_at, kind))
    }

    pub fn geo_field(&self) -> &str {
        &self.index.fields[self.index.geo_at]
    }

    pub fn is_sphere(&self) -> bool {
        matches!(self.index.kind, Kind::Sphere { .. })
    }

    /// The parts the place gives the keys of `doc`, each once.
    pub fn geo_parts(&self, doc: &Document) -> Vec<KeyPart> {
        keys::geo_parts(&self.index, doc).0.into_iter().collect()
    }

    /// Every key of `doc`.
    pub fn keys(&self, doc: &Document) -> Vec<Key> {
        keys::document_keys(&self.index, doc, sort_key).keys
    }

    /// The bounds of the geo field for a `$geoWithin` or `$geoIntersects` with
    /// operand `arg`. None: this index does not answer it.
    pub fn predicate_bounds(&self, op: &str, arg: &Bson) -> Option<FieldBounds> {
        let shape = if op == "$geoIntersects" {
            geoshape::Shape::Geo(geoshape::intersects_shape(op, arg).ok()?)
        } else {
            geoshape::within_shape(op, arg).ok()?
        };
        match self.index.kind {
            Kind::Sphere { coarsest, .. } => {
                let region = sphere_region(&shape, arg)?;
                Some(FieldBounds::Cells(near::query_ranges(&region, coarsest)))
            }
            Kind::Flat(grid) => {
                let region = match shape {
                    geoshape::Shape::Box(a, b) => grid::Region::Box(a, b),
                    geoshape::Shape::Polygon(points) => grid::Region::Polygon(points),
                    geoshape::Shape::Circle(c, r) => grid::Region::Circle(c, r),
                    geoshape::Shape::Cap(c, r) => grid::Region::Cap(c, r),
                    geoshape::Shape::Geo(_) => return None,
                };
                Some(FieldBounds::Hashes(grid.cover(&region, FLAT_RANGES)))
            }
        }
    }
}

/// A query's shape on the sphere; none for one of the plane.
fn sphere_region(shape: &geoshape::Shape, arg: &Bson) -> Option<Region> {
    match shape {
        geoshape::Shape::Cap(c, r) => Some(Region::Cap(Cap::from_axis_angle(
            latlng_point(c.0, c.1),
            *r,
        ))),
        geoshape::Shape::Geo(Geom::Point(p)) => {
            Some(Region::Cell(Cell::from_point(latlng_point(p.0, p.1))))
        }
        geoshape::Shape::Geo(Geom::BigPolygon(ring)) => {
            let points = ring.iter().map(|p| latlng_point(p.0, p.1)).collect();
            Some(Region::Loop(Loop::new(points)))
        }
        geoshape::Shape::Geo(_) => {
            let geometry = arg.as_document()?.get("$geometry")?;
            Some(shapes::stored(geometry)?.region())
        }
        _ => None,
    }
}

/// How a near query measures the documents of an index.
#[derive(Clone, Debug)]
pub struct Measure {
    index: GeoIndex,
    measure: near::Measure,
    /// Conditions on the other fields of a `2d` index, which its scans test
    /// on each key.
    on_keys: Vec<(String, Document)>,
}

pub type Candidate<T> = near::Candidate<T>;

/// A near query under way.
pub type Search<T> = near::Walk<T>;

impl Measure {
    /// None: the index does not answer the query, or cannot place its centre.
    pub fn new(
        index: &GeoIndex,
        near: &geoshape::Near,
        on_keys: Vec<(String, Document)>,
    ) -> Option<Measure> {
        let asked = near::Near {
            centre: near.centre,
            spherical: near.spherical,
            min: near.min,
            max: near.max,
        };
        Some(Measure {
            index: index.clone(),
            measure: near::Measure::new(&index.index, &asked)?,
            on_keys,
        })
    }

    /// The walk; `others` are the bounds of the index's fields, the geo
    /// field's not used.
    pub fn search<T: Clone>(&self, others: Vec<FieldBounds>) -> Search<T> {
        near::Walk::new(self.measure.clone(), others)
    }

    /// The document with record number `rid`, as the walk reads it.
    pub fn candidate<T>(&self, rid: i64, doc: &Document, payload: T) -> Candidate<T> {
        let keys = keys::document_keys(&self.index.index, doc, sort_key);
        let values = values_on_path(doc, self.index.geo_field(), false, false).0;
        let arrays = keys.multikey_paths.iter().any(|p| !p.is_empty());
        let mut out = self
            .measure
            .candidate(rid, &values, keys.keys, true, payload);
        if arrays {
            out = out.with_arrays();
        }
        let passes = self.on_keys.iter().all(|(field, asked)| {
            let held = bson::doc! { "v": keys::flat_value(doc, field) };
            let query = bson::doc! { "v": asked.clone() };
            crate::query::matches(&held, &query, &Default::default(), None).unwrap_or(false)
        });
        if passes {
            out
        } else {
            out.filtered()
        }
    }
}

/// The order a near query returns `docs` (a collection in record order) in, as
/// places in `docs`. None: the index does not answer it.
pub fn near_order(
    index: &GeoIndex,
    others: &[FieldBounds],
    near: &geoshape::Near,
    docs: &[Document],
    on_keys: Vec<(String, Document)>,
) -> Option<Vec<usize>> {
    struct Fixed(Vec<Candidate<()>>);
    impl Source<()> for Fixed {
        type Error = std::convert::Infallible;
        fn candidates(&mut self) -> Result<&[Candidate<()>], Self::Error> {
            Ok(&self.0)
        }
    }
    let measure = Measure::new(index, near, on_keys)?;
    let all = docs.iter().enumerate();
    let mut source = Fixed(
        all.map(|(i, doc)| measure.candidate(i as i64, doc, ()))
            .collect(),
    );
    let mut search = measure.search(others.to_vec());
    let mut out = Vec::new();
    while let Some((i, ())) = search.next(&mut source).unwrap_or_else(|e| match e {}) {
        out.push(i as usize);
    }
    Some(out)
}
