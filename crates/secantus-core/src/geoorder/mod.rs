//! The order mongod 8.2 reads documents through a geo index in.
//!
//! A `$geoWithin` or `$geoIntersects` that mongod answers from a geo index
//! is an index scan: the query's region becomes a covering of cells, the
//! cells become key intervals, and the scan returns the index entries
//! inside them by key and then by insertion, a document where its first
//! entry falls. So the order is that of the keys mongod's index holds:
//!
//! - `2dsphere` (version 3): a point is keyed by its leaf S2 cell, anything
//!   else by its covering between the index's coarsest and finest levels
//!   (defaults 2 and 16, at most 20 cells). A key is the cell id as a signed
//!   64-bit integer.
//! - `2d`: a point is keyed by its geohash at the index's `bits`.
//!
//! The query covering is mongod's own (levels 0 to 23, 20 cells, plus each
//! covering cell's ancestors down to the index's coarsest level as exact
//! keys, for the larger shapes keyed at a coarser cell). Both coverings come
//! from [`crate::s2legacy`] and [`crate::geohash2d`], transcriptions of the
//! code mongod runs.
//!
//! `$near` is in [`near`]: mongod's search in widening rings.

pub mod near;
mod parse;
pub mod scan;

use crate::geohash2d::{Box2, Converter, GeoHash, R2Region};
use crate::s2legacy::{CellId, LatLngRect, Region, RegionCoverer};
use std::collections::BTreeSet;

use bson::{Bson, Document};

pub use parse::{flat_pair, query_region, stored as stored_sphere, stored_all, Shape};

/// One field of an index key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KeyPart {
    /// A `2dsphere` cell, as the signed integer the index stores.
    Cell(i64),
    /// A `2d` geohash: eight big-endian bytes, compared unsigned.
    Hash(u64),
    /// Any other field: its sort key (`sortkey::encode_value`).
    Value(Vec<u8>),
}

pub type Key = Vec<KeyPart>;

/// The bounds of one field of an index scan.
#[derive(Clone, Debug)]
pub enum FieldBounds {
    Cells(Vec<(i64, i64)>),
    Hashes(Vec<(u64, u64)>),
    /// One value (an equality on a trailing field).
    Point(Vec<u8>),
    /// Intervals of a trailing field's keys, as byte-sortable keys with
    /// whether each end is included (a range predicate on it).
    Ranges(Vec<(Vec<u8>, bool, Vec<u8>, bool)>),
    /// `[MinKey, MaxKey]`.
    Full,
}

impl FieldBounds {
    fn admits(&self, part: &KeyPart) -> bool {
        match (self, part) {
            (FieldBounds::Full, _) => true,
            (FieldBounds::Cells(list), KeyPart::Cell(k)) => {
                list.iter().any(|(lo, hi)| lo <= k && k <= hi)
            }
            (FieldBounds::Hashes(list), KeyPart::Hash(k)) => {
                list.iter().any(|(lo, hi)| lo <= k && k <= hi)
            }
            (FieldBounds::Point(v), KeyPart::Value(k)) => v == k,
            (FieldBounds::Ranges(list), KeyPart::Value(k)) => {
                list.iter().any(|(lo, lo_in, hi, hi_in)| {
                    (if *lo_in { k >= lo } else { k > lo })
                        && (if *hi_in { k <= hi } else { k < hi })
                })
            }
            _ => false,
        }
    }
}

/// What kind of geo index, with its parameters.
#[derive(Clone, Debug)]
pub enum Kind {
    Sphere {
        finest: i32,
        coarsest: i32,
        max_cells: i32,
    },
    Flat(Converter),
}

/// A geo index as mongod keys it.
#[derive(Clone, Debug)]
pub struct GeoIndex {
    pub name: String,
    pub kind: Kind,
    /// The key pattern's fields in order, and which one is the geo field.
    pub fields: Vec<String>,
    pub geo_at: usize,
    /// Per field, whether the key pattern orders it high to low (`-1`).
    pub descending: Vec<bool>,
}

/// Per field of a key pattern, whether it is descending: a negative
/// number (a geo or other string field is ascending).
pub fn descending_fields(key: &Document) -> Vec<bool> {
    key.values()
        .map(|v| as_f64(v).is_some_and(|n| n < 0.0))
        .collect()
}

/// The values at `path` the way `dps::extractAllElementsAlongPath` finds
/// them: an array on the way contributes each of its members' values (read
/// at a position when the next component is one), and one at the end its
/// elements when `expand_trailing`, else itself. With `empty_is_undefined`,
/// an empty array expanded at the end gives `undefined`, as a `2dsphere`
/// index keys it; a `2d` index takes nothing from it. Also the components
/// (by position) at which an array was expanded.
pub fn extract_elements_along_path<'a>(
    doc: &'a Document,
    path: &str,
    expand_trailing: bool,
    empty_is_undefined: bool,
) -> (Vec<&'a Bson>, BTreeSet<usize>) {
    static UNDEFINED: Bson = Bson::Undefined;
    enum Node<'a> {
        Doc(&'a Document),
        Arr(&'a [Bson]),
    }
    struct Walk<'a> {
        expand: bool,
        undefined: bool,
        out: Vec<&'a Bson>,
        arrays: BTreeSet<usize>,
    }
    impl<'a> Walk<'a> {
        fn get(node: &Node<'a>, name: &str) -> Option<&'a Bson> {
            match node {
                Node::Doc(d) => d.get(name),
                Node::Arr(a) => crate::paths::index_component(name).and_then(|i| a.get(i)),
            }
        }
        fn walk(&mut self, node: Node<'a>, path: &str, depth: usize) {
            if let Some(found) = Self::get(&node, path) {
                match found {
                    Bson::Array(items) if self.expand => {
                        if items.is_empty() && self.undefined {
                            self.out.push(&UNDEFINED);
                        }
                        self.out.extend(items.iter());
                        self.arrays.insert(depth);
                    }
                    other => self.out.push(other),
                }
                return;
            }
            let Some((left, next)) = path.split_once('.') else {
                return;
            };
            match Self::get(&node, left) {
                Some(Bson::Document(d)) => self.walk(Node::Doc(d), next, depth + 1),
                Some(Bson::Array(a)) => {
                    let head = next.split('.').next().unwrap_or(next);
                    if !head.is_empty() && head.bytes().all(|b| b.is_ascii_digit()) {
                        self.walk(Node::Arr(a), next, depth + 1);
                    } else {
                        for member in a {
                            match member {
                                Bson::Document(d) => self.walk(Node::Doc(d), next, depth + 1),
                                Bson::Array(a) => self.walk(Node::Arr(a), next, depth + 1),
                                _ => {}
                            }
                        }
                        self.arrays.insert(depth);
                    }
                }
                _ => {}
            }
        }
    }
    let mut walk = Walk {
        expand: expand_trailing,
        undefined: empty_is_undefined,
        out: Vec::new(),
        arrays: BTreeSet::new(),
    };
    walk.walk(Node::Doc(doc), path, 0);
    (walk.out, walk.arrays)
}

/// [`extract_elements_along_path`]'s values, owned.
pub fn elements_along_path(doc: &Document, path: &str, expand_trailing: bool) -> Vec<Bson> {
    extract_elements_along_path(doc, path, expand_trailing, false)
        .0
        .into_iter()
        .cloned()
        .collect()
}

fn as_i64(v: &Bson) -> Option<i64> {
    match v {
        Bson::Int32(i) => Some(i64::from(*i)),
        Bson::Int64(i) => Some(*i),
        Bson::Double(d) if d.fract() == 0.0 => Some(*d as i64),
        _ => None,
    }
}

fn as_f64(v: &Bson) -> Option<f64> {
    match v {
        Bson::Int32(i) => Some(f64::from(*i)),
        Bson::Int64(i) => Some(*i as f64),
        Bson::Double(d) => Some(*d),
        _ => None,
    }
}

/// A `2dsphere` index's covering parameters, from its options: the levels
/// and the cell budget (mongod's defaults where it is not given).
pub fn sphere_kind(spec: &Document) -> Kind {
    let level = |k: &str, default: i32| spec.get(k).and_then(as_i64).map_or(default, |v| v as i32);
    let radius = crate::geoshape::EARTH_RADIUS_METERS;
    Kind::Sphere {
        finest: level(
            "finestIndexedLevel",
            crate::s2legacy::AVG_EDGE.closest_level(110.0 / radius),
        ),
        coarsest: level(
            "coarsestIndexedLevel",
            crate::s2legacy::AVG_EDGE.closest_level(2_000_000.0 / radius),
        ),
        max_cells: level("maxCellsInCovering", 20),
    }
}

impl GeoIndex {
    /// The index an index spec (as `listIndexes` gives it) describes, when
    /// it is a geo index this module reads: a `2d` index, or a version 3
    /// `2dsphere` index. Older `2dsphere` versions key by cell strings.
    pub fn from_spec(spec: &Document) -> Option<GeoIndex> {
        let key = spec.get_document("key").ok()?;
        let name = spec.get_str("name").ok()?.to_string();
        let fields: Vec<String> = key.keys().cloned().collect();
        let (geo_at, kind) = key
            .values()
            .enumerate()
            .find_map(|(at, v)| match v.as_str() {
                Some(k @ ("2d" | "2dsphere")) => Some((at, k)),
                _ => None,
            })?;
        let kind = if kind == "2dsphere" {
            let version = spec
                .get("2dsphereIndexVersion")
                .and_then(as_i64)
                .unwrap_or(1);
            if version != 3 {
                return None;
            }
            sphere_kind(spec)
        } else {
            if geo_at != 0 {
                return None;
            }
            let bits = spec.get("bits").and_then(as_i64).unwrap_or(26);
            let min = spec.get("min").and_then(as_f64).unwrap_or(-180.0);
            let max = spec.get("max").and_then(as_f64).unwrap_or(180.0);
            if !(1..=32).contains(&bits) || min >= max || !(max - min).is_finite() {
                return None;
            }
            Kind::Flat(Converter::new(bits as u32, min, max))
        };
        Some(GeoIndex {
            name,
            kind,
            fields,
            geo_at,
            descending: descending_fields(key),
        })
    }

    pub fn geo_field(&self) -> &str {
        &self.fields[self.geo_at]
    }

    pub fn is_sphere(&self) -> bool {
        matches!(self.kind, Kind::Sphere { .. })
    }

    /// The geo field's keys for a stored value.
    pub fn geo_keys(&self, value: &Bson) -> Vec<KeyPart> {
        match &self.kind {
            Kind::Sphere {
                finest,
                coarsest,
                max_cells,
            } => match stored_sphere(value) {
                Some(Shape::Point(p)) => vec![KeyPart::Cell(CellId::from_point(p).key())],
                Some(shape) => RegionCoverer {
                    min_level: *coarsest,
                    max_level: *finest,
                    level_mod: 1,
                    max_cells: *max_cells,
                }
                .covering(&shape.region())
                .into_iter()
                .map(|c| KeyPart::Cell(c.key()))
                .collect(),
                None => Vec::new(),
            },
            Kind::Flat(conv) => flat_points(value)
                .into_iter()
                .filter_map(|(x, y)| conv.hash(x, y))
                .map(|h| KeyPart::Hash(h.hash))
                .collect(),
        }
    }

    /// The geo field's keys for a document: those of each value along the
    /// path (mongod's `extractAllElementsAlongPath`: an array on the way
    /// contributes each of its documents' values, a trailing array is one
    /// value, a legacy coordinate pair), distinct and in the order found.
    pub fn geo_key_parts(&self, doc: &Document) -> Vec<KeyPart> {
        let mut out: Vec<KeyPart> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for value in elements_along_path(doc, self.geo_field(), false) {
            for part in self.geo_keys(&value) {
                if seen.insert(part.clone()) {
                    out.push(part);
                }
            }
        }
        out
    }

    /// What a `2d` index holds of `doc` for a field other than the geo one
    /// (`get2DKeys`): the value; a null where there is none; or, where there
    /// are several (an array's elements, or the elements along a path
    /// through arrays), the array of those, distinct and in BSON order.
    pub fn flat_value(doc: &Document, field: &str) -> Bson {
        let mut found = elements_along_path(doc, field, true);
        found.sort_by(crate::order::cmp);
        found.dedup_by(|a, b| crate::order::cmp(a, b).is_eq());
        match found.len() {
            0 => Bson::Null,
            1 => found.remove(0),
            _ => Bson::Array(found),
        }
    }

    /// Every key a document holds in the index: its geo keys, each with the
    /// values of the other fields. A `2dsphere` index has one key per value
    /// of a field holding an array; a `2d` index, which is never multikey,
    /// holds the values of such a field as one array (`get2DKeys`). None when
    /// the geo field holds nothing the index keys.
    pub fn keys(&self, doc: &Document) -> Vec<Key> {
        let mut keys: Vec<Key> = vec![Vec::new()];
        for (at, field) in self.fields.iter().enumerate() {
            let part = |v: &Bson| {
                KeyPart::Value(crate::sortkey::encode_value(v, None).unwrap_or_default())
            };
            let parts: Vec<KeyPart> = if at == self.geo_at {
                self.geo_key_parts(doc)
            } else if self.is_sphere() {
                let mut values = extract_elements_along_path(doc, field, true, true).0;
                if values.is_empty() {
                    static NULL: Bson = Bson::Null;
                    values.push(&NULL);
                }
                values.into_iter().map(part).collect()
            } else {
                vec![part(&Self::flat_value(doc, field))]
            };
            if parts.is_empty() {
                return Vec::new();
            }
            keys = keys
                .into_iter()
                .flat_map(|k| {
                    parts.iter().map(move |p| {
                        let mut k = k.clone();
                        k.push(p.clone());
                        k
                    })
                })
                .collect();
        }
        keys
    }

    /// The bounds of the geo field for a `$geoWithin` / `$geoIntersects`
    /// (`op`) with operand `arg`, or `None` when this index cannot answer
    /// it.
    pub fn predicate_bounds(&self, op: &str, arg: &Bson) -> Option<FieldBounds> {
        match &self.kind {
            Kind::Sphere { coarsest, .. } => {
                let region = query_region(arg)?;
                Some(FieldBounds::Cells(sphere_intervals(
                    &query_covering(&region),
                    *coarsest,
                )))
            }
            Kind::Flat(conv) => {
                if op == "$geoIntersects" {
                    return None;
                }
                let region = flat_region(arg)?;
                let mut cells = conv.covering(&region, 16);
                cells.sort();
                cells.dedup();
                Some(FieldBounds::Hashes(
                    cells.iter().map(|c| (c.hash_min(), c.hash_max())).collect(),
                ))
            }
        }
    }
}

/// The points a stored value holds for a `2d` index (`get2DKeys`): one
/// legacy pair, or each of an array of them.
fn flat_points(v: &Bson) -> Vec<(f64, f64)> {
    let single = match v {
        Bson::Array(a) => a.first().and_then(as_f64).is_some(),
        Bson::Document(d) => d.values().next().and_then(as_f64).is_some(),
        _ => return Vec::new(),
    };
    if single {
        return flat_pair(v).into_iter().collect();
    }
    let members: Vec<&Bson> = match v {
        Bson::Array(a) => a.iter().collect(),
        Bson::Document(d) => d.values().collect(),
        _ => Vec::new(),
    };
    members.into_iter().filter_map(flat_pair).collect()
}

/// mongod's query covering of a region on the sphere
/// (`ExpressionMapping::get2dsphereCovering`).
pub fn query_covering(region: &Region) -> Vec<CellId> {
    RegionCoverer {
        min_level: 0,
        max_level: 23,
        level_mod: 1,
        max_cells: 20,
    }
    .covering(region)
}

/// `S2CellIdsToIntervalsWithParents`: each cell's range, and each of its
/// ancestors down to `coarsest` as a single key; sorted.
pub fn sphere_intervals(cover: &[CellId], coarsest: i32) -> Vec<(i64, i64)> {
    let mut exact = std::collections::BTreeSet::new();
    for &cell in cover {
        let mut c = cell;
        while c.level() > coarsest {
            c = c.immediate_parent();
            exact.insert(c);
        }
    }
    let mut out: Vec<(i64, i64)> = exact.into_iter().map(|c| (c.key(), c.key())).collect();
    out.extend(
        cover
            .iter()
            .map(|c| (c.range_min().key(), c.range_max().key())),
    );
    out.sort();
    out
}

/// A `2d` query shape as mongod's flat region.
fn flat_region(arg: &Bson) -> Option<R2Region> {
    let Bson::Document(d) = arg else { return None };
    let (key, v) = d.iter().find(|(k, _)| k.as_str() != "$uniqueDocs")?;
    let pair = |b: &Bson| flat_pair(b);
    let parts = || -> Option<Vec<&Bson>> {
        match v {
            Bson::Array(a) => Some(a.iter().collect()),
            Bson::Document(d) => Some(d.values().collect()),
            _ => None,
        }
    };
    match key.as_str() {
        "$box" => {
            let p = parts()?;
            Some(R2Region::Box(Box2::new(
                pair(p.first()?)?,
                pair(p.get(1)?)?,
            )))
        }
        "$center" => {
            let p = parts()?;
            Some(R2Region::Circle(pair(p.first()?)?, as_f64(p.get(1)?)?))
        }
        "$polygon" => {
            let points: Option<Vec<(f64, f64)>> = parts()?.into_iter().map(pair).collect();
            let points = points?;
            let first = *points.first()?;
            let bounds = points.iter().fold(Box2::new(first, first), |b, p| {
                Box2::new(
                    (b.min.0.min(p.0), b.min.1.min(p.1)),
                    (b.max.0.max(p.0), b.max.1.max(p.1)),
                )
            });
            Some(R2Region::Polygon(points, bounds))
        }
        "$centerSphere" => {
            let Some(Region::Cap(cap)) = query_region(arg) else {
                return None;
            };
            let r: LatLngRect = cap.rect_bound();
            let deg = 180.0 / std::f64::consts::PI;
            Some(R2Region::Bounds(Box2::new(
                (r.lng.lo * deg, r.lat.lo * deg),
                (r.lng.hi * deg, r.lat.hi * deg),
            )))
        }
        _ => None,
    }
}

/// The order an index scan returns documents in: `entries` are each
/// document's keys (document `i` in insertion order), `bounds` one per key
/// field. A document comes where its first key inside the bounds falls,
/// equal keys in insertion order. Documents with no key inside are left out.
/// `descending`: the direction of each field, as [`descending_fields`].
pub fn scan_order(entries: &[Vec<Key>], bounds: &[FieldBounds], descending: &[bool]) -> Vec<usize> {
    let mut inside: Vec<(&Key, usize)> = Vec::new();
    for (doc, keys) in entries.iter().enumerate() {
        for key in keys {
            if key.iter().zip(bounds).all(|(part, b)| b.admits(part)) {
                inside.push((key, doc));
            }
        }
    }
    inside.sort_by(|a, b| scan::cmp_keys(a.0, b.0, descending).then(a.1.cmp(&b.1)));
    let mut seen = vec![false; entries.len()];
    inside
        .into_iter()
        .filter_map(|(_, doc)| (!std::mem::replace(&mut seen[doc], true)).then_some(doc))
        .collect()
}

/// A geohash of a `2d` index (for a test or a probe).
pub fn flat_hash(conv: &Converter, x: f64, y: f64) -> Option<GeoHash> {
    conv.hash(x, y)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn sphere_index() -> GeoIndex {
        GeoIndex::from_spec(
            &doc! { "key": { "loc": "2dsphere" }, "name": "g", "2dsphereIndexVersion": 3 },
        )
        .unwrap()
    }

    fn flat_index() -> GeoIndex {
        GeoIndex::from_spec(&doc! { "key": { "loc": "2d" }, "name": "f" }).unwrap()
    }

    #[test]
    fn a_point_query_is_its_leaf_and_the_leafs_ancestors() {
        // mongod 8.2.11's `explain` of `{loc: {$geoIntersects: {$geometry:
        // {type: "Point", coordinates: [1, 1]}}}}` over a 2dsphere index.
        let want: [(i64, i64); 22] = [
            (1153202979583557632, 1153202979583557632),
            (1153273348327735296, 1153273348327735296),
            (1153277746374246400, 1153277746374246400),
            (1153277815093723136, 1153277815093723136),
            (1153277832273592320, 1153277832273592320),
            (1153277836568559616, 1153277836568559616),
            (1153277837642301440, 1153277837642301440),
            (1153277837650690049, 1153277837650722815),
            (1153277837650755584, 1153277837650755584),
            (1153277837650952192, 1153277837650952192),
            (1153277837651738624, 1153277837651738624),
            (1153277837654884352, 1153277837654884352),
            (1153277837659078656, 1153277837659078656),
            (1153277837709410304, 1153277837709410304),
            (1153277837910736896, 1153277837910736896),
            (1153278021252153344, 1153278021252153344),
            (1153278845885874176, 1153278845885874176),
            (1153290940513779712, 1153290940513779712),
            (1154047404513689600, 1154047404513689600),
            (1157425104234217472, 1157425104234217472),
            (1170935903116328960, 1170935903116328960),
            (1224979098644774912, 1224979098644774912),
        ];
        let arg = bson::bson!({ "$geometry": { "type": "Point", "coordinates": [1, 1] } });
        let Some(FieldBounds::Cells(got)) = sphere_index().predicate_bounds("$geoIntersects", &arg)
        else {
            panic!("no bounds");
        };
        assert_eq!(got, want);
    }

    #[test]
    fn a_cap_query_covers_with_twenty_cells() {
        // mongod 8.2.11: 56 intervals for `$centerSphere: [[0, 0], 0.05]`,
        // first and last as below.
        let arg = bson::bson!({ "$centerSphere": [[0, 0], 0.05] });
        let Some(FieldBounds::Cells(got)) = sphere_index().predicate_bounds("$geoWithin", &arg)
        else {
            panic!("no bounds");
        };
        assert_eq!(got.len(), 56);
        assert_eq!(got[3], (381680068419649537, 382243018373070847));
        assert_eq!(got[55], (1945555039024054272, 1945555039024054272));
    }

    #[test]
    fn a_2d_box_query_is_a_geohash_covering() {
        // mongod 8.2.11: `$box: [[0, 0], [3, 3]]` over a default 2d index.
        let arg = bson::bson!({ "$box": [[0, 0], [3, 3]] });
        let Some(FieldBounds::Hashes(got)) = flat_index().predicate_bounds("$geoWithin", &arg)
        else {
            panic!("no bounds");
        };
        assert_eq!(got.len(), 16);
        assert_eq!(got[0], (0x3FFF_FFFF_FFFF_F000, 0x3FFF_FFFF_FFFF_FFFF));
        assert_eq!(got[7], (0xC000_0000_0000_0000, 0xC000_FFFF_FFFF_FFFF));
        assert_eq!(got[15], (0xC00C_0000_0000_0000, 0xC00C_0FFF_FFFF_FFFF));
    }

    #[test]
    fn a_line_is_keyed_by_its_covering() {
        // A point is its leaf; a line its covering at levels 2 to 16, which
        // for this one starts at a cell coarser than the point's leaf.
        let ix = sphere_index();
        let point = ix.geo_keys(&bson::bson!({ "type": "Point", "coordinates": [0, 0] }));
        let line =
            ix.geo_keys(&bson::bson!({ "type": "LineString", "coordinates": [[0, 0], [2, 2]] }));
        assert_eq!(point.len(), 1);
        assert!(line.len() > 1 && line.len() <= 20);
        assert!(line.iter().min() < point.iter().min());
    }

    #[test]
    fn a_scan_returns_a_document_at_its_first_key() {
        let keys = vec![
            vec![vec![KeyPart::Cell(5)], vec![KeyPart::Cell(1)]],
            vec![vec![KeyPart::Cell(3)]],
            vec![vec![KeyPart::Cell(3)]],
            vec![vec![KeyPart::Cell(9)]],
        ];
        let bounds = [FieldBounds::Cells(vec![(2, 6)])];
        // Document 0's key 1 is outside: it comes at 5. Document 3 is not
        // reached.
        assert_eq!(scan_order(&keys, &bounds, &[]), [1, 2, 0]);
    }

    #[test]
    fn near_ties_come_in_the_queues_order() {
        // mongod 8.2.12's Linux build (libstdc++'s heap): four points at
        // distance 1 from a 2d `$near` at the origin come back 2, 1, 3, 0.
        // The macOS build (libc++'s) answers 2, 3, 0, 1 (RM-231), which a
        // macOS arm64 build of this server reproduces (RM-559).
        let docs: Vec<Document> = [[1, 0], [0, 1], [-1, 0], [0, -1]]
            .iter()
            .enumerate()
            .map(|(i, p)| doc! { "_id": i as i32, "loc": [p[0], p[1]] })
            .collect();
        let near = crate::geoshape::near_condition(&doc! { "$near": [0, 0] })
            .unwrap()
            .unwrap();
        let ix = flat_index();
        let base = vec![FieldBounds::Full];
        let order = near::near_order(&ix, &base, &near, &docs, vec![]).unwrap();
        let want = if crate::stl::LIBCXX {
            [2, 3, 0, 1]
        } else {
            [2, 1, 3, 0]
        };
        assert_eq!(order, want);
    }

    /// A collection the test writes to between reads.
    struct Live {
        measure: near::Measure,
        docs: Vec<(i64, Document)>,
        held: Vec<near::Candidate<()>>,
    }

    impl near::Source<()> for Live {
        type Error = std::convert::Infallible;
        fn candidates(&mut self) -> Result<&[near::Candidate<()>], Self::Error> {
            self.held = self
                .docs
                .iter()
                .map(|(rid, d)| self.measure.candidate(*rid, d, true, ()))
                .collect();
            Ok(&self.held)
        }
    }

    #[test]
    fn a_near_search_reads_each_ring_as_the_collection_is_then() {
        // RM-347: mongod searches a ring only when the cursor reaches it,
        // so a document written into a ring not yet searched is returned
        // (or, deleted, is not), as on mongod 8.2.11's `$near` cursor.
        let point = |rid: i64, x: f64| (rid, doc! { "_id": rid, "loc": [x, 0.0] });
        let near = crate::geoshape::near_condition(&doc! { "$near": [0, 0] })
            .unwrap()
            .unwrap();
        let measure = near::Measure::new(&flat_index(), &near).unwrap();
        let mut live = Live {
            measure: measure.clone(),
            docs: (0..6).map(|i| point(i, i as f64)).collect(),
            held: Vec::new(),
        };
        let mut search = near::NearSearch::new(measure, vec![FieldBounds::Full]);
        let mut next = |live: &mut Live| search.next(live).unwrap().map(|(rid, ())| rid);
        assert_eq!(next(&mut live), Some(0));
        live.docs.push(point(20, 0.5));
        live.docs.push(point(21, 4.5));
        live.docs.retain(|(rid, _)| *rid != 3);
        let rest: Vec<i64> = std::iter::from_fn(|| next(&mut live)).collect();
        assert_eq!(rest, [20, 1, 2, 4, 21, 5]);
    }

    #[test]
    fn a_flat_near_search_counts_what_mongods_geo_near_2d_reports() {
        // RM-707: mongod 8.2.11's executionStats of `{loc: {$near: [0, 0]}}`
        // over twelve points `[n, n]` and `{loc: "2d"}`: 25 rings, 52 keys
        // examined, 98 works, and per ring the IXSCAN's keys and seeks.
        let near = crate::geoshape::near_condition(&doc! { "$near": [0, 0] })
            .unwrap()
            .unwrap();
        let measure = near::Measure::new(&flat_index(), &near).unwrap();
        let mut live = Live {
            measure: measure.clone(),
            docs: (0..12)
                .map(|i| (i, doc! { "_id": i, "loc": [i as f64, i as f64] }))
                .collect(),
            held: Vec::new(),
        };
        let mut search = near::NearSearch::new(measure, vec![FieldBounds::Full]);
        let mut n = 0;
        while search.next(&mut live).unwrap().is_some() {
            n += 1;
        }
        let c = &search.counts;
        assert_eq!(n, 12);
        assert_eq!(
            (c.works, c.advanced, c.need_time, c.eof),
            (98, 12, 85, true)
        );
        assert_eq!(c.intervals.len(), 25);
        assert_eq!(search.keys_examined, 52);
        assert_eq!(search.docs_examined, 12);
        let keys: Vec<(i64, i64)> = c
            .intervals
            .iter()
            .map(|i| (i.scan.keys_examined, i.scan.seeks))
            .collect();
        let mut want = vec![(2, 1)];
        want.extend([(2, 2); 14]);
        want.extend([
            (3, 2),
            (4, 2),
            (5, 2),
            (6, 2),
            (1, 2),
            (1, 2),
            (1, 2),
            (1, 2),
        ]);
        want.extend([(0, 1), (0, 1)]);
        assert_eq!(keys, want);
        let found: Vec<(i64, i64)> = c
            .intervals
            .iter()
            .map(|i| (i.buffered, i.returned))
            .collect();
        assert_eq!(&found[15..19], &[(1, 1), (2, 1), (3, 3), (5, 6)]);
    }

    #[test]
    fn a_line_from_the_centre_is_at_distance_zero() {
        // mongod 8.2.12 on Linux (x86-64 and arm64, 2026-11-07) rounds each
        // step of S2's arithmetic and measures 0.0; the macOS build fuses
        // multiply-adds and measures 6.4256766055857336e-12 (RM-393).
        let line = bson::bson!({ "type": "LineString", "coordinates": [[0.0, 0.0], [2.0, 2.0]] });
        assert_eq!(near::sphere_distance((0.0, 0.0), &line), Some(0.0));
    }
}
#[cfg(test)]
mod estimate_order {
    use super::*;
    use bson::doc;
    #[test]
    fn a_flat_estimate_reads_its_cells_in_order() {
        // RM-780: mongod 8.2.11 sorts the vertex neighbours before scanning
        // them, so `{flat: {$near: [3, 4]}}` over these sixty points finds
        // (2.05, 1.04) at level 7 and its first ring ends at 8.4375; read
        // unsorted, the scan skipped it and the ring ended at 16.875.
        let pts: Vec<[f64; 2]> = vec![
            [-20.0, -15.0],
            [-12.963330029732408, -3.947680157946693],
            [-5.926660059464816, 7.0029615004935835],
            [1.0099108027750248, -11.944718657453109],
            [8.046580773042617, -0.9940769990128332],
            [15.083250743310208, 10.058242843040475],
            [-17.98017839444995, -8.99111549851925],
            [-10.943508424182358, 2.0612043435340572],
            [-3.906838453914767, 13.011846001974334],
            [3.0297324083250743, -5.935834155972359],
            [10.066402378592667, 5.014807502467917],
            [17.002973240832507, -13.932872655478777],
            [-15.960356788899901, -2.9822309970384997],
            [-8.923686818632309, 8.070088845014807],
            [-1.9871159563924679, -10.979269496544916],
            [5.049554013875124, 0.07305034550839092],
            [12.086223984142716, 11.023692003948668],
            [19.022794846382556, -7.9239881539980255],
            [-13.940535183349851, 3.0266535044422507],
            [-6.90386521308226, 14.078973346495557],
            [0.03270564915758176, -4.970384995064165],
            [7.069375619425173, 6.081934846989141],
            [14.005946481665015, -12.967423494570582],
            [-18.957383548067394, -1.9151036525172753],
            [-11.920713577799802, 9.035538005923001],
            [-4.98414271555996, -9.912142152023693],
            [2.0525272547076314, 1.0384995064165845],
            [9.089197224975223, 12.090819348469891],
            [16.025768087215063, -6.9585389930898325],
            [-16.937561942517345, 4.093780848963474],
            [-9.900891972249752, -14.955577492596248],
            [-2.964321110009911, -3.9032576505429417],
            [4.072348860257681, 7.047384007897334],
            [11.008919722497522, -11.900296150049359],
            [18.045589692765112, -0.9496544916090819],
            [-14.917740336967295, 10.000987166831194],
            [-7.981169474727453, -8.946692991115498],
            [-0.9444995044598612, 2.003948667324778],
            [6.0921704658077305, 13.056268509378086],
            [13.028741328047571, -5.993089832181639],
            [-19.934588701684838, 5.059230009871668],
            [-12.998017839444994, -13.990128331688055],
            [-5.961347869177404, -2.9378084896347483],
            [1.0753221010901883, 8.012833168805528],
            [8.01189296333003, -10.934846989141166],
            [15.048562933597621, 0.01579466929911155],
            [-17.91476709613479, 11.068114511352418],
            [-10.978196233894945, -7.981243830207305],
            [-3.941526263627354, 3.071076011846002],
            [3.095143706640238, 14.021717670286279],
            [10.03171456888008, -4.9259624876604144],
            [17.068384539147672, 6.024679170779862],
            [-15.995044598612488, -12.923000987166832],
            [-8.958374628344895, -1.9723593287265548],
            [-1.9217046580773043, 9.079960513326752],
            [5.014866204162537, -9.969397828232971],
            [12.05153617443013, 1.0829220138203357],
            [19.088206144697722, 12.033563672260613],
            [-13.975222993062438, -6.914116485686081],
            [-6.938553022794847, 4.036525172754195],
        ];
        let ix =
            GeoIndex::from_spec(&doc! { "key": { "flat": "2d", "t": 1 }, "name": "f" }).unwrap();
        let near = crate::geoshape::near_condition(&doc! { "$near": [3, 4] })
            .unwrap()
            .unwrap();
        let measure = near::Measure::new(&ix, &near).unwrap();
        let held: Vec<near::Candidate<()>> = pts
            .iter()
            .enumerate()
            .map(|(i, p)| {
                measure.candidate(
                    i as i64,
                    &doc! {"_id": i as i64, "flat": [p[0], p[1]], "t": (i % 4) as i64},
                    true,
                    (),
                )
            })
            .collect();
        struct L(Vec<near::Candidate<()>>);
        impl near::Source<()> for L {
            type Error = std::convert::Infallible;
            fn candidates(&mut self) -> Result<&[near::Candidate<()>], Self::Error> {
                Ok(&self.0)
            }
        }
        let mut s = near::NearSearch::new(measure, vec![FieldBounds::Full, FieldBounds::Full]);
        let mut l = L(held);
        while s.next(&mut l).unwrap().is_some() {}
        let rings: Vec<f64> = s.counts.intervals.iter().map(|i| i.max).collect();
        assert_eq!(
            rings,
            [
                8.4375,
                25.3125,
                59.0625,
                126.5625,
                261.5625,
                531.5625,
                540.0000000000001
            ]
        );
    }
}
