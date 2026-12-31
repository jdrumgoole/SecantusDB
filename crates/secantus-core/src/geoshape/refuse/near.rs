//! Section 6: parsing a legacy $near / $nearSphere / $geoNear centre.
use super::num::{is_number, num_f64};
use super::textval::{fmt_doc, fmt_value, type_name};
use bson::{Bson, Document};

#[derive(Debug, Clone, PartialEq)]
pub struct Near {
    pub centre: (f64, f64),
    pub spherical: bool,
    pub geojson: bool,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum NearResult {
    /// not a near condition (host wants Ok(None))
    NotNear,
    Refuse {
        code: i32,
        msg: String,
    },
    Near(Near),
}

const NEAR_OPS: &[&str] = &["$near", "$nearSphere", "$geoNear"];

fn is_box(b: &Bson) -> bool {
    matches!(b, Bson::Array(_) | Bson::Document(_))
}
fn vals(b: &Bson) -> Vec<&Bson> {
    match b {
        Bson::Array(a) => a.iter().collect(),
        Bson::Document(d) => d.iter().map(|(_, v)| v).collect(),
        _ => vec![],
    }
}

enum Centre {
    Flat { c: (f64, f64), max: Option<f64> },
    Earth { c: (f64, f64) },
    NotRead,
}

/// Read a centre from a near box. Err carries an immediate refusal (18522).
fn read_centre(val: &Bson) -> Result<Centre, NearResult> {
    let vs = vals(val);
    let all_num = vs.iter().all(|v| is_number(v));
    if (vs.len() == 2 || vs.len() == 3)
        && all_num
        && num_f64(vs[0]).unwrap().is_finite()
        && num_f64(vs[1]).unwrap().is_finite()
    {
        let c = (num_f64(vs[0]).unwrap(), num_f64(vs[1]).unwrap());
        let max = if vs.len() == 3 {
            let third = num_f64(vs[2]).unwrap();
            if !(third >= 0.0) {
                return Err(NearResult::Refuse {
                    code: 18522,
                    msg: "max distance must be non-negative".to_string(),
                });
            }
            Some(third)
        } else {
            None
        };
        return Ok(Centre::Flat { c, max });
    }
    // earth point: object with coordinates passing J4, type Point or none, good crs
    if let Bson::Document(d) = val {
        if d.contains_key("coordinates") {
            if let Some(c) = earth_point(d) {
                return Ok(Centre::Earth { c });
            }
        }
    }
    Ok(Centre::NotRead)
}

/// Returns the centre if `d` is a valid GeoJSON Point (type Point/none, good crs, J4 position).
fn earth_point(d: &Document) -> Option<(f64, f64)> {
    match d.get("type") {
        None => {}
        Some(Bson::String(s)) if s == "Point" => {}
        _ => return None,
    }
    // crs: absent ok; otherwise require a known name (light check)
    if let Some(crs) = d.get("crs") {
        if !crs_ok_light(crs) {
            return None;
        }
    }
    let coords = d.get("coordinates")?;
    let vs = vals(coords);
    if vs.len() < 2 || !is_number(vs[0]) || !is_number(vs[1]) {
        return None;
    }
    let x = num_f64(vs[0]).unwrap();
    let y = num_f64(vs[1]).unwrap();
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    if x < -180.0 || x > 180.0 || y < -90.0 || y > 90.0 {
        return None;
    }
    Some((x, y))
}

fn crs_ok_light(crs: &Bson) -> bool {
    if let Bson::Document(cd) = crs {
        if let Some(Bson::Document(p)) = cd.get("properties") {
            if let Some(Bson::String(n)) = p.get("name") {
                // strict winding is invalid for a Point (J2)
                return n == "urn:ogc:def:crs:OGC:1.3:CRS84" || n == "EPSG:4326";
            }
        }
        return false;
    }
    false
}

pub fn near_condition(cond: &Document) -> NearResult {
    if cond.is_empty() {
        return NotNear_();
    }
    let keys: Vec<String> = cond.keys().cloned().collect();
    // $not wrapping a near operator: a near must be a top-level expression.
    if keys[0] == "$not" {
        if let Some(Bson::Document(inner)) = cond.get("$not") {
            if inner.keys().any(|k| NEAR_OPS.contains(&k.as_str())) {
                return NearResult::Refuse {
                    code: 2,
                    msg: "geo $near must be top-level expr".to_string(),
                };
            }
        }
    }
    let has_near = keys.iter().any(|k| NEAR_OPS.contains(&k.as_str()));
    if !has_near {
        if let Some(k) = keys
            .iter()
            .find(|k| k.as_str() == "$minDistance" || k.as_str() == "$maxDistance")
        {
            return NearResult::Refuse {
                code: 2,
                msg: format!("unknown operator: {}", k),
            };
        }
        return NotNear_();
    }
    let k0 = keys[0].as_str();
    if k0 == "$minDistance" || k0 == "$maxDistance" {
        return NearResult::Refuse {
            code: 2,
            msg: format!("unknown operator: {}", k0),
        };
    }
    if !NEAR_OPS.contains(&k0) {
        return NearResult::Refuse {
            code: 2,
            msg: format!("near must be first in: {}", fmt_doc(cond, 0)),
        };
    }
    // The operative near op is the last near op whose value is a box (re-read: last
    // stands). A near op with a non-box value becomes a stray "extra field".
    let op: &str = keys
        .iter()
        .rev()
        .find(|k| NEAR_OPS.contains(&k.as_str()) && is_box(cond.get(k.as_str()).unwrap()))
        .map(|s| s.as_str())
        .unwrap_or(k0);
    let val = cond.get(op).unwrap();
    if !is_box(val) {
        return NearResult::Refuse {
            code: 2,
            msg: format!("near must be first in: {}", fmt_doc(cond, 0)),
        };
    }
    let spherical = op == "$nearSphere";
    let centre = match read_centre(val) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let others: Vec<(&String, &Bson)> = cond.iter().filter(|(k, _)| k.as_str() != op).collect();

    match centre {
        Centre::Flat { c, max } => near_with_centre(c, false, spherical, max, &others),
        Centre::Earth { c } => near_with_centre(c, true, spherical, None, &others),
        Centre::NotRead => {
            if !others.is_empty() {
                for (name, v) in &others {
                    let name = name.as_str();
                    if name == "$minDistance" {
                        if let Some(e) = beside_dist(v, "$minDistance", 16893, 16894) {
                            return e;
                        }
                    } else if name == "$maxDistance" {
                        if let Some(e) = beside_dist(v, "$maxDistance", 16895, 16896) {
                            return e;
                        }
                    } else if NEAR_OPS.contains(&name) || name == "$uniqueDocs" {
                        // ignore
                    } else {
                        return NearResult::Refuse {
                            code: 34413,
                            msg: format!("invalid argument in geo near query: {}", name),
                        };
                    }
                }
                match others
                    .iter()
                    .find(|(n, v)| !NEAR_OPS.contains(&n.as_str()) || !is_box(v))
                {
                    Some((n, v)) => NearResult::Refuse {
                        code: 2,
                        msg: format!(
                            "geo near accepts just one argument when querying for a GeoJSON point. Extra field found: {}: {}",
                            n,
                            fmt_value(v, 0)
                        ),
                    },
                    None => n5(val, spherical),
                }
            } else {
                n5(val, spherical)
            }
        }
    }
}

fn near_with_centre(
    c: (f64, f64),
    geojson: bool,
    spherical: bool,
    max0: Option<f64>,
    others: &[(&String, &Bson)],
) -> NearResult {
    {
        let mut min: Option<f64> = None;
        let mut maxd: Option<f64> = max0;
        for (name, v) in others {
            let name = name.as_str();
            if NEAR_OPS.contains(&name) {
                if is_box(v) {
                    continue; // duplicate centre, ignored
                }
                return NearResult::Refuse {
                        code: 2,
                        msg: format!(
                            "geo near accepts just one argument when querying for a GeoJSON point. Extra field found: {}: {}",
                            name,
                            fmt_value(v, 0)
                        ),
                    };
            } else if name == "$minDistance" {
                if let Some(e) = beside_dist(v, "$minDistance", 16893, 16894) {
                    return e;
                }
                min = num_f64(v);
            } else if name == "$maxDistance" {
                if let Some(e) = beside_dist(v, "$maxDistance", 16895, 16896) {
                    return e;
                }
                maxd = num_f64(v);
            } else if name == "$uniqueDocs" {
                // ignored
            } else {
                return NearResult::Refuse {
                    code: 34413,
                    msg: format!("invalid argument in geo near query: {}", name),
                };
            }
        }
        NearResult::Near(Near {
            centre: c,
            spherical,
            geojson,
            min,
            max: maxd,
        })
    }
}

#[allow(non_snake_case)]
fn NotNear_() -> NearResult {
    NearResult::NotNear
}

/// Beside-form distance check (N3): not a number -> code_num; not >=0 -> code_neg. Inf allowed.
fn beside_dist(v: &Bson, name: &str, code_num: i32, code_neg: i32) -> Option<NearResult> {
    if !is_number(v) {
        return Some(NearResult::Refuse {
            code: code_num,
            msg: format!("{} must be a number", name),
        });
    }
    let x = num_f64(v).unwrap();
    if !(x >= 0.0) {
        return Some(NearResult::Refuse {
            code: code_neg,
            msg: format!("{} must be non-negative", name),
        });
    }
    None
}

/// N5: centre not read and alone -> walk the box's members.
fn n5(val: &Bson, spherical: bool) -> NearResult {
    let entries: Vec<(String, &Bson)> = match val {
        Bson::Document(d) => d.iter().map(|(k, v)| (k.clone(), v)).collect(),
        Bson::Array(a) => a
            .iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v))
            .collect(),
        _ => {
            return NearResult::Refuse {
                code: 2,
                msg: "$geometry is required for geo near query".to_string(),
            }
        }
    };
    let mut centre: Option<(f64, f64)> = None;
    // The distances are validated here (N5) and carried through, so the host
    // can bound the query; they are discarded only when there is no centre.
    let mut min: Option<f64> = None;
    let mut max: Option<f64> = None;
    for (name, v) in &entries {
        let name = name.as_str();
        if name == "$geometry" {
            if is_box(v) {
                match earth_point_box(v) {
                    Some(c) => centre = Some(c),
                    None => {
                        return NearResult::Refuse {
                            code: 2,
                            msg: geometry_refusal(v),
                        }
                    }
                }
            }
            // not a box -> ignored
        } else if name == "$minDistance" {
            if let Some(e) = inside_dist(v, "$minDistance") {
                return e;
            }
            min = num_f64(v);
        } else if name == "$maxDistance" {
            if let Some(e) = inside_dist(v, "$maxDistance") {
                return e;
            }
            max = num_f64(v);
        } else {
            return NearResult::Refuse {
                code: 2,
                msg: format!("invalid argument in geo near query: {}", name),
            };
        }
    }
    match centre {
        None => NearResult::Refuse {
            code: 2,
            msg: "$geometry is required for geo near query".to_string(),
        },
        Some(c) => NearResult::Near(Near {
            centre: c,
            spherical,
            geojson: true,
            min,
            max,
        }),
    }
}

fn earth_point_box(v: &Bson) -> Option<(f64, f64)> {
    match v {
        Bson::Document(d) => earth_point(d),
        _ => None,
    }
}

fn first_is_number(v: &Bson) -> bool {
    vals(v).first().map(|x| is_number(x)).unwrap_or(false)
}

/// Render the $geometry argument as mongod does (arrays as `{ 0: .., 1: .. }`).
fn geometry_arg_text(v: &Bson) -> String {
    match v {
        Bson::Array(a) => {
            let mut d = Document::new();
            for (i, e) in a.iter().enumerate() {
                d.insert(i.to_string(), e.clone());
            }
            fmt_doc(&d, 0)
        }
        _ => fmt_value(v, 0),
    }
}

/// Reason/message for an invalid $geometry point (N5).
fn geometry_refusal(v: &Bson) -> String {
    let it = geometry_arg_text(v);
    let case_a = matches!(v, Bson::Array(_)) || first_is_number(v);
    if case_a {
        let vs = vals(v);
        let tn = |o: Option<&&Bson>| match o {
            None => "missing",
            Some(x) => type_name(x),
        };
        // P read
        let reason = if vs.first().map(|x| is_number(x)) != Some(true) {
            Some(format!(
                "Point must only contain numeric elements, instead got type {}",
                tn(vs.first())
            ))
        } else if vs.get(1).map(|x| is_number(x)) != Some(true) {
            Some(format!(
                "Point must only contain numeric elements, instead got type {}",
                tn(vs.get(1))
            ))
        } else if !num_f64(vs[0]).unwrap().is_finite() || !num_f64(vs[1]).unwrap().is_finite() {
            Some("Point coordinates must be finite numbers".to_string())
        } else if vs.len() > 2 {
            Some("Point must only contain two numeric elements".to_string())
        } else {
            None
        };
        match reason {
            Some(r) => format!(
                "invalid point in geo near query $geometry argument: {}  {}",
                it, r
            ),
            None => format!("$near requires geojson point, given {}", it),
        }
    } else {
        let r = geojson_point_reason(v);
        format!(
            "invalid point in geo near query $geometry argument: {}  {}",
            it, r
        )
    }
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

/// Case B: v is a document without a leading number. Produce the J1/J2/J4 reason.
fn geojson_point_reason(v: &Bson) -> String {
    let d = match v {
        Bson::Document(d) => d,
        _ => return "Point must be an array or object, instead got type missing".to_string(),
    };
    if let Some(Bson::String(t)) = d.get("type") {
        if t != "Point" {
            let kind = if GEOJSON_TYPES.contains(&t.as_str()) {
                t.as_str()
            } else {
                "unknown"
            };
            return format!(
                "Expected geojson geometry with type Point, but got type {}",
                kind
            );
        }
    } else if d.get("type").is_some() {
        return "Expected geojson geometry with type Point, but got type unknown".to_string();
    }
    // J1 crs
    if let Err(r) = crs_check(d) {
        return r;
    }
    // J2 strict (type is Point here)
    if is_strict_crs(d) {
        return "Strict winding order CRS is only supported by polygon".to_string();
    }
    // J4 position on coordinates
    position_reason(d.get("coordinates"))
}

fn is_strict_crs(d: &Document) -> bool {
    if let Some(Bson::Document(cd)) = d.get("crs") {
        if let Some(Bson::Document(p)) = cd.get("properties") {
            if let Some(Bson::String(n)) = p.get("name") {
                return n == "urn:x-mongodb:crs:strictwinding:EPSG:4326";
            }
        }
    }
    false
}

fn crs_check(d: &Document) -> Result<(), String> {
    let crs = match d.get("crs") {
        None => return Ok(()),
        Some(c) => c,
    };
    let cd = match crs {
        Bson::Document(cd) => cd,
        other => {
            return Err(format!(
                "GeoJSON CRS must be an object, instead got type {}",
                type_name(other)
            ))
        }
    };
    match cd.get("type") {
        Some(Bson::String(s)) if s == "name" => {}
        _ => return Err("GeoJSON CRS must have field \"type\": \"name\"".to_string()),
    }
    let props = match cd.get("properties") {
        Some(Bson::Document(p)) => p,
        other => {
            let tn = other.map(type_name).unwrap_or("missing");
            return Err(format!(
                "CRS must have field \"properties\" which is an object, instead got type {}",
                tn
            ));
        }
    };
    let name = match props.get("name") {
        Some(Bson::String(s)) => s.as_str(),
        other => {
            let tn = other.map(type_name).unwrap_or("missing");
            return Err(format!(
                "In CRS, \"properties.name\" must be a string, instead got type {}",
                tn
            ));
        }
    };
    match name {
        "urn:ogc:def:crs:OGC:1.3:CRS84"
        | "EPSG:4326"
        | "urn:x-mongodb:crs:strictwinding:EPSG:4326" => Ok(()),
        other => Err(format!("Unknown CRS name: {}", other)),
    }
}

/// P + J4 range on a GeoJSON position; returns the reason text (empty if valid).
fn position_reason(coords: Option<&Bson>) -> String {
    let b = match coords {
        None => {
            return "Point must be an array or object, instead got type missing".to_string();
        }
        Some(b) => b,
    };
    if !is_box(b) {
        return format!(
            "Point must be an array or object, instead got type {}",
            type_name(b)
        );
    }
    let vs = vals(b);
    let tn = |o: Option<&&Bson>| match o {
        None => "missing",
        Some(x) => type_name(x),
    };
    if vs.first().map(|x| is_number(x)) != Some(true) {
        return format!(
            "Point must only contain numeric elements, instead got type {}",
            tn(vs.first())
        );
    }
    if vs.get(1).map(|x| is_number(x)) != Some(true) {
        return format!(
            "Point must only contain numeric elements, instead got type {}",
            tn(vs.get(1))
        );
    }
    let x = num_f64(vs[0]).unwrap();
    let y = num_f64(vs[1]).unwrap();
    if !x.is_finite() || !y.is_finite() {
        return "Point coordinates must be finite numbers".to_string();
    }
    if x < -180.0 || x > 180.0 || y < -90.0 || y > 90.0 {
        return format!(
            "Longitude/latitude is out of bounds, lng: {} lat: {}",
            super::textval::fmt_g(x, 6),
            super::textval::fmt_g(y, 6)
        );
    }
    String::new()
}

/// Inside-form distance check (N5): code 2, infinity also refused as non-negative.
fn inside_dist(v: &Bson, name: &str) -> Option<NearResult> {
    if !is_number(v) {
        return Some(NearResult::Refuse {
            code: 2,
            msg: format!("{} must be a number", name),
        });
    }
    let x = num_f64(v).unwrap();
    if !(x >= 0.0 && x.is_finite()) {
        return Some(NearResult::Refuse {
            code: 2,
            msg: format!("{} must be non-negative", name),
        });
    }
    None
}
