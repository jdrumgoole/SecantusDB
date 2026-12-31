//! 2dsphere (sections 1, 2, P, J, G).
use super::geom::{self, V};
use super::num::{is_number, num_f64};
use super::textval::{fmt_g, fmt_value, type_name};
use bson::{Bson, Document};

/// Result of checking a single stored value under a 2dsphere field.
#[derive(Debug, Clone, PartialEq)]
pub enum SphereVerdict {
    Accept,
    /// code 16755; full message = "Can't extract geo keys: " + <doc> + "  " + reason
    Keys16755 {
        reason: String,
    },
    /// code 16756; full message = "Unable to generate keys for (likely malformed) geometry: " + <doc>
    Malformed16756,
    /// code 9911928; empty message
    Empty9911928,
}

const GEOJSON_TYPES: &[&str] = &[
    "Point",
    "LineString",
    "Polygon",
    "MultiPoint",
    "MultiLineString",
    "MultiPolygon",
    "GeometryCollection",
];

fn is_empty_array(b: &Bson) -> bool {
    matches!(b, Bson::Array(a) if a.is_empty())
}
fn is_empty_doc(b: &Bson) -> bool {
    matches!(b, Bson::Document(d) if d.is_empty())
}

/// Public entry. `version` is 1, 2 or 3. Assumes `v` is the lone resolved value,
/// so the S1 pardon applies on v2/v3.
pub fn sphere_key_problem_v(field: &str, v: Option<&Bson>, version: i32) -> SphereVerdict {
    sphere_value_checked(field, v, version, version != 1)
}

/// `pardon` enables the S1 null/[]/{} pardon (only when the value is lone).
pub fn sphere_value_checked(
    field: &str,
    v: Option<&Bson>,
    _version: i32,
    pardon: bool,
) -> SphereVerdict {
    let b = match v {
        None => return SphereVerdict::Accept,
        Some(b) => b,
    };
    if pardon && (matches!(b, Bson::Null | Bson::Undefined) || is_empty_array(b) || is_empty_doc(b))
    {
        return SphereVerdict::Accept;
    }
    match b {
        Bson::Array(a) => sphere_array_pair(a),
        Bson::Document(d) => sphere_object(d),
        other => SphereVerdict::Keys16755 {
            reason: format!(
                "geo element must be an array or object: {}: {}",
                field,
                fmt_value(other, 0)
            ),
        },
    }
}

/// Reason text for reading a pair (section P) from an array or object.
/// Returns Ok((x,y)) or Err(reason).
fn read_pair_box(b: &Bson) -> Result<(f64, f64), String> {
    let (first, second): (Option<&Bson>, Option<&Bson>) = match b {
        Bson::Array(a) => (a.first(), a.get(1)),
        Bson::Document(d) => {
            let mut it = d.iter();
            (it.next().map(|(_, v)| v), it.next().map(|(_, v)| v))
        }
        other => {
            return Err(format!(
                "Point must be an array or object, instead got type {}",
                type_name(other)
            ))
        }
    };
    let tn = |o: Option<&Bson>| match o {
        None => "missing",
        Some(x) => type_name(x),
    };
    match first {
        Some(x) if is_number(x) => {}
        o => {
            return Err(format!(
                "Point must only contain numeric elements, instead got type {}",
                tn(o)
            ))
        }
    }
    match second {
        Some(x) if is_number(x) => {}
        o => {
            return Err(format!(
                "Point must only contain numeric elements, instead got type {}",
                tn(o)
            ))
        }
    }
    let x = num_f64(first.unwrap()).unwrap();
    let y = num_f64(second.unwrap()).unwrap();
    if !x.is_finite() || !y.is_finite() {
        return Err("Point coordinates must be finite numbers".to_string());
    }
    Ok((x, y))
}

/// S3: top-level array treated as a legacy pair.
fn sphere_array_pair(a: &[Bson]) -> SphereVerdict {
    let b = Bson::Array(a.to_vec());
    match read_pair_box(&b) {
        Err(reason) => SphereVerdict::Keys16755 { reason },
        Ok((x, y)) => {
            if x < -180.0 || x > 180.0 || y < -90.0 || y > 90.0 {
                SphereVerdict::Keys16755 {
                    reason: format!(
                        "can't project geometry into spherical CRS: {}",
                        fmt_value(&b, 0)
                    ),
                }
            } else {
                SphereVerdict::Accept
            }
        }
    }
}

fn find_type(d: &Document) -> Option<&str> {
    match d.get("type") {
        Some(Bson::String(s)) => Some(s.as_str()),
        _ => None,
    }
}
fn known_type(d: &Document) -> Option<&str> {
    find_type(d).filter(|t| GEOJSON_TYPES.contains(t))
}

/// S4 / S5: an object under the field.
fn sphere_object(d: &Document) -> SphereVerdict {
    let obj = Bson::Document(d.clone());
    // leading finite pair?
    let mut it = d.iter();
    let m0 = it.next().map(|(_, v)| v);
    let m1 = it.next().map(|(_, v)| v);
    let leading_pair = match (m0, m1) {
        (Some(a), Some(b)) if is_number(a) && is_number(b) => {
            let x = num_f64(a).unwrap();
            let y = num_f64(b).unwrap();
            if x.is_finite() && y.is_finite() {
                Some((x, y))
            } else {
                None
            }
        }
        _ => None,
    };

    if let Some((x, y)) = leading_pair {
        // S5
        let kt = known_type(d);
        if kt.is_none() {
            // pair counts, range as S3
            return pair_range(x, y, &obj);
        }
        let kt = kt.unwrap().to_string();
        // evaluate geojson
        let problem = geojson_problem(d);
        match problem {
            None => SphereVerdict::Accept, // good geojson wins, even if pair OOR
            Some(GeoProblem::Reason(r)) => {
                if kt == "Polygon" {
                    // a strict-winding polygon is refused as in J3
                    if is_strict(d) {
                        return SphereVerdict::Keys16755 { reason: r };
                    }
                    // bad (non-strict) polygon
                    if x >= -180.0 && x <= 180.0 && y >= -90.0 && y <= 90.0 {
                        if crs_ok(d) {
                            SphereVerdict::Malformed16756
                        } else {
                            SphereVerdict::Empty9911928
                        }
                    } else {
                        pair_range(x, y, &obj)
                    }
                } else {
                    // bad geojson forgotten, pair counts
                    pair_range(x, y, &obj)
                }
            }
        }
    } else {
        // S4
        match known_type(d) {
            Some(_) => match geojson_problem(d) {
                None => SphereVerdict::Accept,
                Some(GeoProblem::Reason(r)) => SphereVerdict::Keys16755 { reason: r },
            },
            None => SphereVerdict::Keys16755 {
                reason: format!("unknown GeoJSON type: {}", fmt_value(&obj, 0)),
            },
        }
    }
}

fn pair_range(x: f64, y: f64, obj: &Bson) -> SphereVerdict {
    if x < -180.0 || x > 180.0 || y < -90.0 || y > 90.0 {
        SphereVerdict::Keys16755 {
            reason: format!(
                "can't project geometry into spherical CRS: {}",
                fmt_value(obj, 0)
            ),
        }
    } else {
        SphereVerdict::Accept
    }
}

enum GeoProblem {
    Reason(String),
}

// ---------- J: GeoJSON ----------

#[derive(PartialEq)]
enum Crs {
    None,
    Named,  // CRS84 / EPSG4326
    Strict, // strict winding
}

fn is_strict(d: &Document) -> bool {
    matches!(crs_kind(d), Ok(Crs::Strict))
}
fn crs_ok(d: &Document) -> bool {
    crs_kind(d).is_ok()
}

/// J1: inspect crs. Returns Ok(kind) or Err(reason).
fn crs_kind(d: &Document) -> Result<Crs, String> {
    let crs = match d.get("crs") {
        None => return Ok(Crs::None),
        Some(c) => c,
    };
    let cd = match crs {
        Bson::Array(_) | Bson::Document(_) => crs,
        other => {
            return Err(format!(
                "GeoJSON CRS must be an object, instead got type {}",
                type_name(other)
            ))
        }
    };
    let cd = match cd {
        Bson::Document(cd) => cd,
        _ => {
            // array: treated as a box but its "type" member absent
            return Err("GeoJSON CRS must have field \"type\": \"name\"".to_string());
        }
    };
    match cd.get("type") {
        Some(Bson::String(s)) if s == "name" => {}
        _ => return Err("GeoJSON CRS must have field \"type\": \"name\"".to_string()),
    }
    let props = match cd.get("properties") {
        Some(b @ (Bson::Document(_) | Bson::Array(_))) => b,
        other => {
            let tn = match other {
                None => "missing",
                Some(x) => type_name(x),
            };
            return Err(format!(
                "CRS must have field \"properties\" which is an object, instead got type {}",
                tn
            ));
        }
    };
    let props = match props {
        Bson::Document(p) => p,
        _ => {
            return Err(
                "In CRS, \"properties.name\" must be a string, instead got type missing"
                    .to_string(),
            )
        }
    };
    let name = match props.get("name") {
        Some(Bson::String(s)) => s.as_str(),
        other => {
            let tn = match other {
                None => "missing",
                Some(x) => type_name(x),
            };
            return Err(format!(
                "In CRS, \"properties.name\" must be a string, instead got type {}",
                tn
            ));
        }
    };
    match name {
        "urn:ogc:def:crs:OGC:1.3:CRS84" | "EPSG:4326" => Ok(Crs::Named),
        "urn:x-mongodb:crs:strictwinding:EPSG:4326" => Ok(Crs::Strict),
        other => Err(format!("Unknown CRS name: {}", other)),
    }
}

/// Validate GeoJSON object. None = good (keys generated); Some = refused (16755 reason).
fn geojson_problem(d: &Document) -> Option<GeoProblem> {
    let t = find_type(d)?;
    if !GEOJSON_TYPES.contains(&t) {
        return Some(GeoProblem::Reason(format!(
            "unknown GeoJSON type: {}",
            fmt_value(&Bson::Document(d.clone()), 0)
        )));
    }
    // J1 crs (all but collection, which ignores its own)
    let crs = if t == "GeometryCollection" {
        Crs::None
    } else {
        match crs_kind(d) {
            Ok(c) => c,
            Err(r) => return Some(GeoProblem::Reason(r)),
        }
    };
    // J2 strict only on polygon
    if crs == Crs::Strict && t != "Polygon" {
        return Some(GeoProblem::Reason(
            "Strict winding order CRS is only supported by polygon".to_string(),
        ));
    }
    let coords = d.get("coordinates");
    let r = match t {
        "Point" => check_point(coords),
        "LineString" => check_linestring(coords),
        "MultiPoint" => check_multipoint(coords),
        "Polygon" => {
            if crs == Crs::Strict {
                return check_strict_polygon(coords).map(GeoProblem::Reason);
            }
            check_polygon(coords, d)
        }
        "MultiLineString" => check_multi(coords, d, "MultiLineString"),
        "MultiPolygon" => check_multi(coords, d, "MultiPolygon"),
        "GeometryCollection" => check_collection(d),
        _ => unreachable!(),
    };
    r.map(GeoProblem::Reason)
}

// ---- position / J4 ----
fn check_position(b: Option<&Bson>) -> Result<V, String> {
    let b = match b {
        None => {
            return Err(format!(
                "Point must be an array or object, instead got type {}",
                "missing"
            ))
        }
        Some(b) => b,
    };
    let (x, y) = read_pair_box(b)?;
    if x < -180.0 || x > 180.0 || y < -90.0 || y > 90.0 {
        return Err(format!(
            "Longitude/latitude is out of bounds, lng: {} lat: {}",
            fmt_g(x, 6),
            fmt_g(y, 6)
        ));
    }
    Ok(geom::place(x, y))
}

fn check_point(coords: Option<&Bson>) -> Option<String> {
    check_position(coords).err()
}

// J5: list of positions
fn check_poslist(coords: Option<&Bson>) -> Result<Vec<V>, String> {
    let arr = match coords {
        Some(Bson::Array(a)) => a,
        other => {
            let tn = match other {
                None => "missing",
                Some(x) => type_name(x),
            };
            return Err(format!(
                "GeoJSON coordinates must be an array of coordinates, instead got type {}",
                tn
            ));
        }
    };
    let mut out = Vec::new();
    for item in arr {
        match item {
            Bson::Array(_) => {}
            other => {
                return Err(format!(
                    "GeoJSON coordinates must be an array, instead got type {}",
                    type_name(other)
                ))
            }
        }
        out.push(check_position(Some(item))?);
    }
    Ok(out)
}

fn check_linestring(coords: Option<&Bson>) -> Option<String> {
    let full = coords_text(coords);
    let pts = match check_poslist(coords) {
        Ok(p) => p,
        Err(e) => return Some(e),
    };
    line_valid(&pts, &full).err()
}

fn line_valid(pts: &[V], full: &str) -> Result<(), String> {
    // drop each position equal to the one before it
    let mut v: Vec<V> = Vec::new();
    for p in pts {
        if v.last().map(|l| geom::same(l, p)).unwrap_or(false) {
            continue;
        }
        v.push(*p);
    }
    if v.len() < 2 {
        return Err(format!(
            "GeoJSON LineString must have at least 2 vertices, instead got {} vertices: {}",
            v.len(),
            full
        ));
    }
    for i in 0..v.len() - 1 {
        if geom::same(&v[i], &v[i + 1]) || geom::opposite(&v[i], &v[i + 1]) {
            return Err(format!(
                "GeoJSON LineString is not valid: Vertices {} and {} are identical or antipodal {}",
                i,
                i + 1,
                full
            ));
        }
    }
    Ok(())
}

fn check_multipoint(coords: Option<&Bson>) -> Option<String> {
    let pts = match check_poslist(coords) {
        Ok(p) => p,
        Err(e) => return Some(e),
    };
    if pts.is_empty() {
        return Some("MultiPoint coordinates must have at least 1 element".to_string());
    }
    None
}

fn coords_text(coords: Option<&Bson>) -> String {
    match coords {
        Some(b) => fmt_value(b, 0),
        None => "missing".to_string(),
    }
}

// J7 MultiLineString / MultiPolygon
fn check_multi(coords: Option<&Bson>, _d: &Document, kind: &str) -> Option<String> {
    let arr = match coords {
        Some(Bson::Array(a)) => a,
        other => {
            let tn = match other {
                None => "missing",
                Some(x) => type_name(x),
            };
            return Some(format!(
                "{} coordinates must be an array, instead got type {}",
                kind, tn
            ));
        }
    };
    if arr.is_empty() {
        return Some(format!("{} coordinates must have at least 1 element", kind));
    }
    for item in arr {
        let r = if kind == "MultiLineString" {
            let full = fmt_value(item, 0);
            match check_poslist(Some(item)) {
                Ok(p) => line_valid(&p, &full).err(),
                Err(e) => Some(e),
            }
        } else {
            check_polygon(Some(item), &Document::new())
        };
        if r.is_some() {
            return r;
        }
    }
    None
}

// J10 GeometryCollection
fn check_collection(d: &Document) -> Option<String> {
    let geoms = match d.get("geometries") {
        Some(Bson::Array(a)) => a,
        other => {
            let tn = match other {
                None => "missing",
                Some(x) => type_name(x),
            };
            return Some(format!(
                "GeometryCollection geometries must be an array, instead got type {}",
                tn
            ));
        }
    };
    if geoms.is_empty() {
        return Some("GeometryCollection geometries must have at least 1 element".to_string());
    }
    let mut strict_tail: Option<String> = None;
    for (i, item) in geoms.iter().enumerate() {
        let gd = match item {
            Bson::Document(gd) => gd,
            other => {
                return Some(format!(
                    "Element {} of \"geometries\" must be an object, instead got type {}: {}",
                    i,
                    type_name(other),
                    fmt_value(item, 0)
                ))
            }
        };
        match known_type(gd) {
            None => return Some(format!("Unknown GeoJSON type: {}", fmt_value(item, 0))),
            Some("GeometryCollection") => {
                return Some(format!(
                    "GeometryCollections cannot be nested: {}",
                    fmt_value(item, 0)
                ))
            }
            Some(_) => {}
        }
        if is_strict(gd) && find_type(gd) == Some("Polygon") {
            // defer: only after all items
            if strict_tail.is_none() {
                strict_tail = Some("can't index geometry with strict winding order".to_string());
            }
            continue;
        }
        if let Some(GeoProblem::Reason(r)) = geojson_problem(gd) {
            return Some(r);
        }
    }
    strict_tail
}

// ---- J8 Polygon (non-strict) ----
fn check_polygon(coords: Option<&Bson>, _d: &Document) -> Option<String> {
    let full = coords_text(coords);
    let arr = match coords {
        Some(Bson::Array(a)) => a,
        other => {
            let tn = match other {
                None => "missing",
                Some(x) => type_name(x),
            };
            return Some(format!(
                "Polygon coordinates must be an array, instead got type {}",
                tn
            ));
        }
    };
    if arr.is_empty() {
        return Some("Polygon has no loops.".to_string());
    }
    let mut rings: Vec<Vec<V>> = Vec::new();
    for (idx, ring) in arr.iter().enumerate() {
        let rfull = fmt_value(ring, 0);
        match ring_vertices(Some(ring), &full) {
            Err(e) => return Some(e),
            Ok(verts) => {
                // containment of secondary loops in first, checked as encountered
                if idx >= 1 {
                    let first = &rings[0];
                    if !ring_contains(first, &verts) {
                        return Some(format!(
                            "Secondary loops not contained by first exterior loop - secondary loops must be holes: {} first loop: {}",
                            rfull,
                            fmt_value(&arr[0], 0)
                        ));
                    }
                }
                rings.push(verts);
            }
        }
    }
    // Phase B: checks across turned rings, in order.
    if let Some(e) = dup_edge(&rings, &full) {
        return Some(e);
    }
    if let Some(e) = loop_cross(&rings, &full) {
        return Some(e);
    }
    if let Some(e) = shared_and_nested(&rings, &full) {
        return Some(e);
    }
    None
}

// J8.1 duplicate edge across all (turned) rings.
fn dup_edge(rings: &[Vec<V>], full: &str) -> Option<String> {
    let mut seen: Vec<(V, V, usize, usize)> = Vec::new();
    for (li, ring) in rings.iter().enumerate() {
        let n = ring.len();
        for e in 0..n {
            let a = ring[e];
            let b = ring[(e + 1) % n];
            if let Some((_, _, lj, fj)) = seen.iter().find(|(x, y, _, _)| {
                (geom::same(x, &a) && geom::same(y, &b)) || (geom::same(x, &b) && geom::same(y, &a))
            }) {
                return Some(format!(
                    "Polygon isn't valid: Duplicate edge: loop {}, edge {} and loop {}, edge {} {}",
                    li, e, lj, fj, full
                ));
            }
            seen.push((a, b, li, e));
        }
    }
    None
}

// J8.2 loop crossings.
fn loop_cross(rings: &[Vec<V>], full: &str) -> Option<String> {
    for i in 0..rings.len() {
        for j in (i + 1)..rings.len() {
            if loops_cross(&rings[i], &rings[j]) {
                return Some(format!(
                    "Polygon isn't valid: Loop {} crosses loop {} {}",
                    i, j, full
                ));
            }
        }
    }
    None
}

fn loops_cross(a: &[V], b: &[V]) -> bool {
    let na = a.len();
    let nb = b.len();
    for i in 0..na {
        for j in 0..nb {
            // skip edges sharing a vertex (handled by shared-vertex check)
            if geom::same(&a[i], &b[j])
                || geom::same(&a[i], &b[(j + 1) % nb])
                || geom::same(&a[(i + 1) % na], &b[j])
                || geom::same(&a[(i + 1) % na], &b[(j + 1) % nb])
            {
                continue;
            }
            if geom::arcs_cross(&a[i], &a[(i + 1) % na], &b[j], &b[(j + 1) % nb]) {
                return true;
            }
        }
    }
    false
}

// J8.3 shared vertex with parent, and J8.4 nested interior loops.
fn shared_and_nested(rings: &[Vec<V>], full: &str) -> Option<String> {
    let n = rings.len();
    // parent(i) = innermost ring (other than i) that contains ring i's first vertex.
    let mut parent = vec![0usize; n];
    for i in 1..n {
        let mut best: Option<usize> = None;
        for j in 0..n {
            if j == i {
                continue;
            }
            if point_in_ring(&rings[j], &rings[i][0]) {
                // innermost = the containing ring that is itself contained by all others
                best = match best {
                    None => Some(j),
                    Some(b) => {
                        if point_in_ring(&rings[b], &rings[j][0]) {
                            Some(j)
                        } else {
                            Some(b)
                        }
                    }
                };
            }
        }
        parent[i] = best.unwrap_or(0);
    }
    // numbering: outer first, each ring followed by what is inside it (children in given order)
    let mut order: Vec<usize> = Vec::new();
    fn dfs(root: usize, parent: &[usize], order: &mut Vec<usize>) {
        order.push(root);
        for (c, &p) in parent.iter().enumerate() {
            if c != root && p == root {
                dfs(c, parent, order);
            }
        }
    }
    dfs(0, &parent, &mut order);
    let pos: Vec<usize> = {
        let mut p = vec![0usize; n];
        for (idx, &r) in order.iter().enumerate() {
            p[r] = idx;
        }
        p
    };
    // J8.3 shared vertex: a loop shares >1 vertex with its parent
    for i in 1..n {
        let p = parent[i];
        let shared = rings[i]
            .iter()
            .filter(|v| rings[p].iter().any(|w| geom::same(v, w)))
            .count();
        if shared > 1 {
            return Some(format!(
                "Loop {} shares more than one vertex with its parent loop {}: {}",
                pos[i], pos[p], full
            ));
        }
    }
    // J8.4 interior loops nested: a non-outer ring contains another non-outer ring
    for i in 1..n {
        if parent[i] != 0 {
            return Some(format!("Polygon interior loops cannot be nested: {}", full));
        }
    }
    None
}

// J9 ring -> turned vertices (dropped, without closing vertex)
fn ring_vertices(ring: Option<&Bson>, full: &str) -> Result<Vec<V>, String> {
    let pts = match check_poslist(ring) {
        Ok(p) => p,
        Err(e) => {
            // J3/J9: the texts quote the whole coordinates (handled by caller via `full`)
            return Err(e);
        }
    };
    if pts.is_empty() {
        return Err("Loop has no vertices: []".to_string());
    }
    let ring_full = fmt_value(ring.unwrap(), 0);
    // closed?
    if !geom::same(&pts[0], &pts[pts.len() - 1]) {
        return Err(format!(
            "Loop is not closed, first vertex does not equal last vertex: {}",
            ring_full
        ));
    }
    // drop repeats of the one before, then drop the last
    let mut v: Vec<V> = Vec::new();
    for p in &pts {
        if v.last().map(|l| geom::same(l, p)).unwrap_or(false) {
            continue;
        }
        v.push(*p);
    }
    v.pop(); // drop last (closing)
    let n = v.len();
    if n < 3 {
        return Err(format!(
            "Loop must have at least 3 different vertices, {} unique vertices were provided: {}",
            n, ring_full
        ));
    }
    // validity: duplicates then edge crossings
    if let Some(e) = loop_valid(&v, &ring_full) {
        return Err(e);
    }
    let _ = full;
    Ok(turn_ring(v))
}

fn loop_valid(v: &[V], ring_full: &str) -> Option<String> {
    let n = v.len();
    // duplicate vertices: smallest J, then I
    let mut best: Option<(usize, usize)> = None;
    for j in 0..n {
        for i in 0..j {
            if geom::same(&v[i], &v[j]) {
                best = Some((i, j));
                break;
            }
        }
        if best.is_some() {
            break;
        }
    }
    if let Some((i, j)) = best {
        return Some(format!(
            "Loop is not valid: {} Duplicate vertices: {} and {}",
            ring_full, i, j
        ));
    }
    // edge crossings: edges k from v[k]..v[k+1 mod n]; non-adjacent; smallest I then J
    for i in 0..n {
        for j in (i + 1)..n {
            // adjacency: share a vertex
            if j == i + 1 {
                continue;
            }
            if i == 0 && j == n - 1 {
                continue;
            }
            let a = &v[i];
            let b = &v[(i + 1) % n];
            let c = &v[j];
            let dd = &v[(j + 1) % n];
            if geom::arcs_cross(a, b, c, dd) {
                return Some(format!(
                    "Loop is not valid: {} Edges {} and {} cross. Edge locations in degrees: {}-{} and {}-{}",
                    ring_full,
                    i, j,
                    geom::fmt_place(a), geom::fmt_place(b),
                    geom::fmt_place(c), geom::fmt_place(dd),
                ));
            }
        }
    }
    None
}

/// G3: turn the ring so its smaller side is on the left (reverse if needed).
fn turn_ring(v: Vec<V>) -> Vec<V> {
    // signed area sign via sum of side() at each vertex relative to v[0].
    // Determine orientation: compute spherical signed area sign.
    if ring_is_ccw_small(&v) {
        v
    } else {
        let mut r = v;
        r.reverse();
        r
    }
}

fn ring_is_ccw_small(v: &[V]) -> bool {
    // Use the sign of the sum of triple products (approx signed area*2).
    let n = v.len();
    let mut acc = [0.0f64; 3];
    for i in 0..n {
        let a = &v[i];
        let b = &v[(i + 1) % n];
        acc[0] += a[1] * b[2] - a[2] * b[1];
        acc[1] += a[2] * b[0] - a[0] * b[2];
        acc[2] += a[0] * b[1] - a[1] * b[0];
    }
    // reference direction: centroid
    let mut c = [0.0f64; 3];
    for p in v {
        c[0] += p[0];
        c[1] += p[1];
        c[2] += p[2];
    }
    let dot = acc[0] * c[0] + acc[1] * c[1] + acc[2] * c[2];
    dot >= 0.0
}

fn cross(p: &V, q: &V) -> V {
    [
        p[1] * q[2] - p[2] * q[1],
        p[2] * q[0] - p[0] * q[2],
        p[0] * q[1] - p[1] * q[0],
    ]
}
fn dot(p: &V, q: &V) -> f64 {
    p[0] * q[0] + p[1] * q[1] + p[2] * q[2]
}

/// v lies on the minor arc p..q (endpoints included).
fn on_arc(p: &V, q: &V, v: &V) -> bool {
    if geom::same(v, p) || geom::same(v, q) {
        return true;
    }
    let n = cross(p, q);
    if dot(&n, v) != 0.0 {
        return false;
    }
    // between: v is on the same side as the short arc
    dot(p, v) >= dot(p, q) && dot(q, v) >= dot(p, q)
}

fn on_ring(a: &[V], v: &V) -> bool {
    let n = a.len();
    (0..n).any(|i| on_arc(&a[i], &a[(i + 1) % n], v))
}

/// G4 (approx): ring B contained in ring A.
fn ring_contains(a: &[V], b: &[V]) -> bool {
    let na = a.len();
    let nb = b.len();
    // no proper crossings (edges sharing a vertex are not proper crossings)
    for i in 0..na {
        for j in 0..nb {
            if geom::same(&a[i], &b[j])
                || geom::same(&a[i], &b[(j + 1) % nb])
                || geom::same(&a[(i + 1) % na], &b[j])
                || geom::same(&a[(i + 1) % na], &b[(j + 1) % nb])
            {
                continue;
            }
            if geom::arcs_cross(&a[i], &a[(i + 1) % na], &b[j], &b[(j + 1) % nb]) {
                return false;
            }
        }
    }
    // every vertex of B inside or on A
    b.iter().all(|v| point_in_ring(a, v) || on_ring(a, v))
}

fn point_in_ring(a: &[V], p: &V) -> bool {
    // Spherical winding: sum the signed angles subtended at p by successive edges.
    // |sum| ~ 2*pi when p is inside the loop's interior, ~0 when outside. This avoids
    // the ray/vertex ties that a crossing-parity test hits on axis-aligned loops.
    let n = a.len();
    let mut sum = 0.0f64;
    for i in 0..n {
        let v0 = &a[i];
        let v1 = &a[(i + 1) % n];
        // project onto the tangent plane at p
        let d0 = dot(v0, p);
        let d1 = dot(v1, p);
        let t0 = [v0[0] - d0 * p[0], v0[1] - d0 * p[1], v0[2] - d0 * p[2]];
        let t1 = [v1[0] - d1 * p[0], v1[1] - d1 * p[1], v1[2] - d1 * p[2]];
        let n0 = (t0[0] * t0[0] + t0[1] * t0[1] + t0[2] * t0[2]).sqrt();
        let n1 = (t1[0] * t1[0] + t1[1] * t1[1] + t1[2] * t1[2]).sqrt();
        if n0 == 0.0 || n1 == 0.0 {
            continue;
        }
        let c = (dot(&t0, &t1) / (n0 * n1)).clamp(-1.0, 1.0);
        let mut ang = c.acos();
        let crossp = cross(&t0, &t1);
        if dot(&crossp, p) < 0.0 {
            ang = -ang;
        }
        sum += ang;
    }
    sum.abs() > std::f64::consts::PI
}

// ---- J3 strict polygon ----
fn check_strict_polygon(coords: Option<&Bson>) -> Option<String> {
    let arr = match coords {
        Some(Bson::Array(a)) => a,
        other => {
            let tn = match other {
                None => "missing",
                Some(x) => type_name(x),
            };
            return Some(format!(
                "Coordinates of polygon must be an array, instead got type {}",
                tn
            ));
        }
    };
    let full = fmt_value(coords.unwrap(), 0);
    if arr.len() != 1 {
        return Some(format!(
            "Only one simple loop is allowed in a big polygon, instead provided {} loops: {}",
            arr.len(),
            full
        ));
    }
    // ring by J9, but "different vertices"/"not valid" texts quote the whole coordinates
    match ring_vertices_strict(&arr[0], &full) {
        Err(e) => Some(e),
        Ok(_) => Some("can't index geometry with strict winding order".to_string()),
    }
}

fn ring_vertices_strict(ring: &Bson, coords_full: &str) -> Result<Vec<V>, String> {
    let pts = check_poslist(Some(ring))?;
    let ring_full = fmt_value(ring, 0);
    if pts.is_empty() {
        return Err("Loop has no vertices: []".to_string());
    }
    if !geom::same(&pts[0], &pts[pts.len() - 1]) {
        return Err(format!(
            "Loop is not closed, first vertex does not equal last vertex: {}",
            ring_full
        ));
    }
    let mut v: Vec<V> = Vec::new();
    for p in &pts {
        if v.last().map(|l| geom::same(l, p)).unwrap_or(false) {
            continue;
        }
        v.push(*p);
    }
    v.pop();
    let n = v.len();
    if n < 3 {
        return Err(format!(
            "Loop must have at least 3 different vertices, {} unique vertices were provided: {}",
            n, coords_full
        ));
    }
    if let Some(e) = loop_valid(&v, coords_full) {
        return Err(e);
    }
    Ok(v)
}
