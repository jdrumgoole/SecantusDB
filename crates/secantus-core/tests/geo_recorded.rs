//! The recorded answers against the crate's.

#[path = "geo_recorded/counts.rs"]
mod counts;
#[path = "geo_recorded/helpers.rs"]
mod helpers;

use bson::{Bson, Document};
use helpers::*;
use secantus_core::geoindex::grid::{in_box, in_cap, in_circle, in_polygon, Region};
use secantus_core::geoindex::keys::document_keys;
use secantus_core::geoindex::near::{cover_query, Index, Kind, RingCounts};
use secantus_core::geoindex::scan::{
    scan_order, sort_entries, FieldBounds, IndexScan, Key, KeyPart, Step,
};
use secantus_core::geoindex::shapes::{stored, P};
use secantus_core::s2legacy as s2;
use std::collections::HashMap;

/// The points of a region of a query, or its polygon's.
fn region(shape: &Document) -> Region {
    let (name, v) = shape.iter().next().unwrap();
    let a = v.as_array().unwrap();
    match name.as_str() {
        "$box" => Region::Box(point(&a[0]), point(&a[1])),
        "$center" => Region::Circle(point(&a[0]), num(&a[1])),
        "$centerSphere" => Region::Cap(point(&a[0]), num(&a[1])),
        "$polygon" => Region::Polygon(a.iter().map(point).collect()),
        other => panic!("{other}"),
    }
}

fn matches(region: &Region, p: P) -> bool {
    match region {
        Region::Box(a, b) => in_box(p, *a, *b),
        Region::Circle(c, r) => in_circle(p, *c, *r),
        Region::Polygon(ps) => in_polygon(p, ps),
        Region::Cap(c, r) => in_cap(p, *c, *r),
    }
}

/// `[BinData(128, X), BinData(128, Y)]` or a pair of strings.
fn hash_range(v: &Bson) -> (u64, u64) {
    let hex = |s: &str| u64::from_str_radix(s, 16).unwrap();
    if let Bson::Array(a) = v {
        return (hex(a[0].as_str().unwrap()), hex(a[1].as_str().unwrap()));
    }
    let s = v.as_str().unwrap();
    let ends: Vec<u64> = s.split("128, ").skip(1).map(|p| hex(&p[..16])).collect();
    (ends[0], ends[1])
}

fn hash_ranges(v: &Bson) -> Vec<(u64, u64)> {
    v.as_array().unwrap().iter().map(hash_range).collect()
}

fn verdict(problems: impl IntoIterator<Item = Option<String>>) -> Outcome {
    let found: Vec<String> = problems.into_iter().flatten().collect();
    match found.is_empty() {
        true => Outcome::Right,
        false => Outcome::Wrong(found.join("; ")),
    }
}

fn ids(v: &Bson) -> Vec<i64> {
    let all = v.as_array().unwrap().iter();
    all.map(|v| num(v) as i64).collect()
}

fn option_case(case: &Document) -> Outcome {
    let answer = case.get_document("answer").unwrap();
    let got =
        secantus_core::geoindex::grid::Grid::from_options(case.get_document("options").unwrap());
    let Ok(want) = answer.get_document("stored") else {
        let code = answer.get("code").map(num).unwrap() as i32;
        if ![72, 4_799_400].contains(&code) {
            return Outcome::NotChecked("refused before the grid is made");
        }
        let want = (code, answer.get_str("errmsg").unwrap().to_string());
        return verdict([(got != Err(want.clone())).then(|| format!("{got:?} for {want:?}"))]);
    };
    let got = got.map(|g| [("bits", f64::from(g.bits)), ("min", g.min), ("max", g.max)]);
    let same = got.as_ref().is_ok_and(|all| {
        all.iter()
            .all(|(name, v)| want.get(name).is_none_or(|w| num(w) == *v))
    });
    verdict([(!same).then(|| format!("{got:?} for {want:?}"))])
}

/// A recorded key as this crate and `encode` write it.
fn recorded_key(values: impl Iterator<Item = Bson>, index: &Index) -> Key {
    let part = |(i, v): (usize, Bson)| match (&index.kind, v) {
        (Kind::Sphere { .. }, Bson::Int64(cell)) if i == index.geo_at => KeyPart::Cell(cell),
        (Kind::Flat(_), Bson::Binary(b)) if i == index.geo_at => {
            KeyPart::Hash(u64::from_be_bytes(b.bytes.try_into().unwrap()))
        }
        // `Undefined` was written as a document.
        (_, Bson::Document(d)) if d.contains_key("undefined") => {
            KeyPart::Value(encode(&Bson::Undefined))
        }
        (_, v) => KeyPart::Value(encode(&v)),
    };
    values.enumerate().map(part).collect()
}

fn doc_case(case: &Document) -> Outcome {
    let answer = case.get_document("answer").unwrap();
    let Ok(keys) = answer.get_array("returnKey") else {
        return Outcome::NotChecked("a refused document");
    };
    let index = index_of(case.get("pattern").unwrap(), &Document::new());
    let got = document_keys(&index, case.get_document("doc").unwrap(), encode).keys;
    let count = answer.get("keys").map(num).unwrap() as usize;
    // One key is shown for a document.
    let shown = keys.first().map(|k| {
        let k = k.as_document().unwrap();
        recorded_key(k.values().cloned(), &index)
    });
    let found = shown.is_none_or(|k| got.contains(&k));
    verdict([(got.len() != count || !found).then(|| format!("{got:x?} for {answer}"))])
}

fn cell_case(case: &Document) -> Outcome {
    let (x, y) = point(case.get("point").unwrap());
    let got = grid_of(case.get_document("index").unwrap()).cell(x, y);
    let got = got.map(|c| c.first());
    let want = match case.get("answer").unwrap() {
        Bson::Binary(b) => Some(u64::from_be_bytes(b.bytes.clone().try_into().unwrap())),
        _ => None,
    };
    verdict([(got != want).then(|| format!("{got:x?} for {want:x?}"))])
}

fn range_case(case: &Document) -> Outcome {
    let grid = grid_of(case.get_document("index").unwrap());
    let limit = case.get("cells").map(num).unwrap() as usize;
    let got = grid.cover(&region(case.get_document("shape").unwrap()), limit);
    let want = hash_ranges(case.get("answer").unwrap());
    verdict([differ("ranges", &got, &want)])
}

/// The documents a scan of the grid finds, with what the scan counted.
fn flat_scan(
    case: &Document,
    points: &[Vec<P>],
) -> (Vec<i64>, secantus_core::geoindex::scan::ScanCounts) {
    let grid = grid_of(case.get_document("index").unwrap_or(&Document::new()));
    let region = region(case.get_document("shape").unwrap());
    let bounds = [FieldBounds::Hashes(grid.cover(&region, 16))];
    let keys: Vec<Vec<Key>> = points
        .iter()
        .map(|ps| {
            let key = |p: &P| vec![KeyPart::Hash(grid.cell(p.0, p.1).unwrap().first())];
            ps.iter().map(key).collect()
        })
        .collect();
    let mut entries: Vec<(&Key, usize)> = Vec::new();
    for (i, keys) in keys.iter().enumerate() {
        entries.extend(keys.iter().map(|k| (k, i)));
    }
    sort_entries(&mut entries, &[]);
    let multikey = keys.iter().any(|k| k.len() > 1);
    let mut scan = IndexScan::new(&entries, &bounds, &[], None, multikey);
    let mut order = Vec::new();
    loop {
        match scan.step() {
            Step::Advanced(i) => order.push(i),
            Step::NeedTime => {}
            Step::Done => break,
        }
    }
    assert_eq!(order, scan_order(&keys, &bounds, &[]));
    order.retain(|i| points[*i].iter().any(|p| matches(&region, *p)));
    (order.into_iter().map(|i| i as i64).collect(), scan.counts())
}

fn case_points(case: &Document) -> Vec<Vec<P>> {
    let points = case.get_array("points").unwrap().iter();
    points.map(|p| vec![point(p)]).collect()
}

fn scan_case(case: &Document) -> Outcome {
    let (found, counts) = flat_scan(case, &case_points(case));
    let answer = case.get_document("answer").unwrap();
    let got = [
        counts.keys_examined,
        counts.seeks,
        counts.advanced,
        found.len() as i64,
    ];
    let want = ["keysExamined", "seeks", "docsExamined", "nReturned"];
    let want = want.map(|n| num(answer.get(n).unwrap()) as i64);
    verdict([differ("counts", &got, &want)])
}

fn match_problems(case: &Document, points: &[Vec<P>]) -> [Option<String>; 2] {
    let answer = case.get_document("answer").unwrap();
    let region = region(case.get_document("shape").unwrap());
    let all = 0..points.len();
    let matching = all.filter(|i| points[*i].iter().any(|p| matches(&region, *p)));
    let scan: Vec<i64> = matching.map(|i| i as i64).collect();
    let (mut index, _) = flat_scan(case, points);
    index.sort_unstable();
    let sorted = |name| {
        let mut all = ids(answer.get(name).unwrap());
        all.sort_unstable();
        all
    };
    [
        differ("scan", &scan, &sorted("scan")),
        differ("index", &index, &sorted("index")),
    ]
}

fn multi_case(case: &Document) -> Outcome {
    let docs = case.get_array("docs").unwrap().iter();
    let docs: Vec<Document> = docs.map(|d| d.as_document().unwrap().clone()).collect();
    let points = docs.iter().map(|d| {
        let all = d.get_array("p").unwrap().iter();
        all.map(point).collect::<Vec<P>>()
    });
    let mut problems = match_problems(case, &points.collect::<Vec<_>>()).to_vec();
    let op = match case.get_bool("spherical").unwrap() {
        true => "$nearSphere",
        false => "$near",
    };
    let ask = bson::doc! {op: case.get("near").unwrap().clone()};
    let answer = near_docs(docs, &Document::new(), &ask);
    let near = case.get_document("answer").unwrap();
    let want = near.get_array("near").unwrap().iter();
    let want: Vec<(i64, f64)> = want
        .map(|v| v.as_array().unwrap())
        .map(|v| (num(&v[0]) as i64, num(&v[1])))
        .collect();
    let got = answer.docs.iter().map(|d| *d as i64);
    let got: Vec<_> = got.zip(answer.distances).collect();
    problems.push(differ("near", &got, &want));
    verdict(problems)
}

/// A near query on field `p` of documents with a 2d index of its own.
fn near_docs(docs: Vec<Document>, options: &Document, ask: &Document) -> Answer {
    let index = index_of(&bson::bson!([["p", "2d"]]), options);
    let coll = Collection::new(docs, vec![index]);
    let query = near_query("p", ask, false).unwrap();
    walk(&coll, &query, &Document::new(), None).unwrap()
}

fn flat_near_case(case: &Document) -> Outcome {
    let points = case.get_array("points").unwrap().iter();
    let docs = points.map(|p| bson::doc! {"p": p.clone()}).collect();
    let answer = case.get_document("answer").unwrap();
    let options = case.get_document("index").unwrap();
    let got = near_docs(docs, options, case.get_document("query").unwrap());
    let docs: Vec<i64> = got.docs.iter().map(|d| *d as i64).collect();
    let rings: Vec<_> = got
        .rings
        .iter()
        .map(|r| (r.lo, r.hi, r.closed, r.returned))
        .collect();
    let want = answer.get_array("intervals").unwrap().iter();
    let want: Vec<_> = want
        .map(|v| v.as_document().unwrap())
        .map(|d| {
            let n = |name: &str| num(d.get(name).unwrap());
            let closed = d.get_bool("maxInclusive").unwrap();
            let returned = n("nReturned") as i64;
            (n("minDistance"), n("maxDistance"), closed, returned)
        })
        .collect();
    verdict([
        differ("ids", &docs, &ids(answer.get("ids").unwrap())),
        differ("rings", &rings, &want),
        ranges_differ(&got.rings, usize::MAX, answer.get_array("ranges").unwrap()),
    ])
}

/// Ranges are recorded of the `first` rings only.
fn ranges_differ(rings: &[RingCounts], first: usize, want: &[Bson]) -> Option<String> {
    if rings.len().min(first) != want.len() {
        return Some(format!(
            "ranges of {} rings for {}",
            rings.len(),
            want.len()
        ));
    }
    let mut each = rings.iter().zip(want).enumerate();
    each.find_map(|(i, (ring, want))| {
        let found = bounds_differ(&ring.bounds, want)?;
        Some(format!("ring {i} [{}, {}): {found}", ring.lo, ring.hi))
    })
}

fn bounds_differ(got: &FieldBounds, want: &Bson) -> Option<String> {
    match got {
        FieldBounds::Hashes(got) => differ("ranges", got, &hash_ranges(want)),
        FieldBounds::Cells(got) => {
            let all = want.as_array().unwrap().iter();
            let end = |v: &Bson| v.as_i64().unwrap();
            let want: Vec<(i64, i64)> = all
                .map(|r| r.as_array().unwrap())
                .map(|r| (end(&r[0]), end(&r[1])))
                .collect();
            differ("ranges", got, &want)
        }
        _ => None,
    }
}

#[test]
fn cases_2d() {
    let mut tally = Tally::default();
    for case in read("cases-2d.jsonl") {
        let outcome = match case.get_str("kind").unwrap() {
            "option" => option_case(&case),
            "doc" => doc_case(&case),
            "cell" => cell_case(&case),
            "range" => range_case(&case),
            "scan" => scan_case(&case),
            "match" => verdict(match_problems(&case, &case_points(&case))),
            "multi" => multi_case(&case),
            "near" => flat_near_case(&case),
            "pattern" => Outcome::NotChecked("no function reads key patterns"),
            "plan" => Outcome::NotChecked("no function plans"),
            "error" => Outcome::NotChecked("no function reads query shapes"),
            other => panic!("{other}"),
        };
        tally.add(&case, outcome);
    }
    tally.check(&[]);
}

fn near_case(case: &Document, coll: &Collection) -> Outcome {
    let q = case.get_document("q").unwrap();
    let answer = case.get_document("a").unwrap();
    let Some(want) = answer.get("ids") else {
        return Outcome::NotChecked("no function reads query arguments");
    };
    let Some((query, filter)) = read_query(q, coll) else {
        panic!("{q}");
    };
    let limit = q.get("limit").map(|l| num(l) as usize);
    let Some(got) = walk(coll, &query, &filter, limit) else {
        return Outcome::Wrong("no walk".into());
    };
    let id = |d: &usize| num(coll.docs[*d].get("_id").unwrap()) as i64;
    let mut problems = vec![differ(
        "ids",
        &got.docs.iter().map(id).collect::<Vec<_>>(),
        &ids(want),
    )];
    if let Ok(want) = answer.get_array("dist") {
        let times = q.get("multiplier").map_or(1.0, num);
        let got: Vec<f64> = got.distances.iter().map(|d| d * times).collect();
        let want: Vec<f64> = want.iter().map(num).collect();
        problems.push(differ("dist", &got, &want));
    }
    if let Ok(want) = answer.get_array("intervals") {
        let got: Vec<_> = got
            .rings
            .iter()
            .map(|r| (r.lo, r.hi, r.closed, r.buffered, r.returned))
            .collect();
        let want: Vec<_> = want
            .iter()
            .map(|v| v.as_array().unwrap())
            .map(|v| {
                let n = |i: usize| num(&v[i]);
                (
                    n(0),
                    n(1),
                    v[2].as_bool().unwrap(),
                    n(3) as i64,
                    n(4) as i64,
                )
            })
            .collect();
        problems.push(differ("rings", &got, &want));
    }
    if let Ok(want) = answer.get_array("ranges") {
        problems.push(ranges_differ(&got.rings, 4, want));
    }
    if let Ok(want) = answer.get_array("loc") {
        problems.push(differ("loc", &got.nearest, want));
    }
    verdict(problems)
}

fn has(coll: &Collection, field: &str, sphere: bool) -> bool {
    coll.indexes
        .iter()
        .any(|ix| ix.fields[ix.geo_at] == field && matches!(ix.kind, Kind::Sphere { .. }) == sphere)
}

fn read_query(q: &Document, coll: &Collection) -> Option<(Query, Document)> {
    if let Ok(filter) = q.get_document("filter") {
        let query = filter
            .iter()
            .find_map(|(field, ask)| near_query(field, ask.as_document()?, has(coll, field, true)));
        return Some((query?, filter.clone()));
    }
    // `$geoNear`: without a key one 2d index is taken before any other.
    let stage = q.get_document("geoNear").ok()?;
    let flat = coll
        .indexes
        .iter()
        .find(|ix| matches!(ix.kind, Kind::Flat(_)));
    let default = flat.or(coll.indexes.first())?;
    let field = stage
        .get_str("key")
        .unwrap_or(&default.fields[default.geo_at]);
    let ask = match stage.get("near")? {
        Bson::Document(near) => bson::doc! {"$near": {"$geometry": near.clone()}},
        near if stage.get_bool("spherical") == Ok(true) => bson::doc! {"$nearSphere": near.clone()},
        near => bson::doc! {"$near": near.clone()},
    };
    let query = near_query(field, &ask, has(coll, field, true))?;
    Some((query, Document::new()))
}

/// The region of a sphere query, and whether a stored point is in it.
fn sphere_region(ask: &Document) -> s2::Region {
    let shape = ask.values().next().unwrap().as_document().unwrap();
    if let Ok(geometry) = shape.get("$geometry").ok_or(()) {
        return stored(geometry).unwrap().region();
    }
    let a = shape.get_array("$centerSphere").unwrap();
    let c = point(&a[0]);
    s2::Region::Cap(s2::Cap::from_axis_angle(
        s2::latlng_point(c.0, c.1),
        num(&a[1]),
    ))
}

fn geo_scan_case(case: &Document, coll: &Collection) -> Outcome {
    let filter = case
        .get_document("q")
        .unwrap()
        .get_document("filter")
        .unwrap();
    let answer = case.get_document("a").unwrap();
    let (field, ask) = filter
        .iter()
        .find_map(|(f, v)| {
            let ask = v.as_document()?;
            ask.keys().next()?.starts_with("$geo").then_some((f, ask))
        })
        .unwrap();
    let sphere = case.get_str("kind").unwrap().starts_with("scan.sphere");
    let at = coll.indexes.iter().position(|ix| {
        ix.fields[ix.geo_at] == *field && matches!(ix.kind, Kind::Sphere { .. }) == sphere
    });
    let at = at.unwrap();
    let index = &coll.indexes[at];
    let mut bounds = all_bounds(index, filter, &[]);
    let inside: Box<dyn Fn(&Bson) -> bool> = match index.kind {
        Kind::Sphere { .. } => {
            let region = sphere_region(ask);
            bounds[index.geo_at] = FieldBounds::Cells(cover_query(&region));
            Box::new(move |v| match stored(v).unwrap().region() {
                s2::Region::Cell(leaf) => region.may_intersect(&leaf),
                _ => panic!("not a point"),
            })
        }
        Kind::Flat(grid) => {
            let region = region(ask.values().next().unwrap().as_document().unwrap());
            bounds[index.geo_at] = FieldBounds::Hashes(grid.cover(&region, 16));
            Box::new(move |v| matches(&region, point(v)))
        }
    };
    let keys = coll.keys[at]
        .iter()
        .map(|k| k.keys.clone())
        .collect::<Vec<_>>();
    let mut got = scan_order(&keys, &bounds, &index.descending);
    got.retain(|i| at_path(&coll.docs[*i], field).iter().any(&inside));
    let id = |d: &usize| num(coll.docs[*d].get("_id").unwrap()) as i64;
    verdict([
        differ(
            "ids",
            &got.iter().map(id).collect::<Vec<_>>(),
            &ids(answer.get("ids").unwrap()),
        ),
        bounds_differ(&bounds[index.geo_at], answer.get("ranges").unwrap()),
    ])
}

#[test]
fn cases_near() {
    let collections: HashMap<String, Collection> = collections();
    let mut tally = Tally::default();
    for case in read("cases-near.jsonl") {
        let coll = &collections[case.get_str("coll").unwrap()];
        let outcome = match case.get_str("kind").unwrap() {
            kind if kind.starts_with("scan") => geo_scan_case(&case, coll),
            _ => near_case(&case, coll),
        };
        tally.add(&case, outcome);
    }
    tally.check(&[]);
}

#[test]
fn cases_counts() {
    counts::check();
}
