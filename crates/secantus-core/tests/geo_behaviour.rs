//! What no recorded case covers: odd input, a collection that changes, speed.

use bson::{bson, Bson};
use secantus_core::geoindex::grid::Grid;
use secantus_core::geoindex::near::{
    sphere_keys, Candidate, Index, Kind, Measure, Near, Source, Walk,
};
use secantus_core::geoindex::scan::{
    scan_order, sort_entries, FieldBounds, IndexScan, Key, KeyPart, Step,
};
use secantus_core::geoindex::shapes::{stored, P};

fn sphere() -> Index {
    index(Kind::Sphere {
        finest: 16,
        coarsest: 2,
        max_cells: 20,
    })
}

fn index(kind: Kind) -> Index {
    Index {
        kind,
        fields: vec!["g".into()],
        geo_at: 0,
        descending: vec![false],
    }
}

fn near(centre: P, spherical: bool) -> Near {
    Near {
        centre,
        spherical,
        min: None,
        max: None,
    }
}

fn candidate(index: &Index, measure: &Measure, rid: i64, p: P) -> Candidate<()> {
    let value = bson!([p.0, p.1]);
    let part = match index.kind {
        Kind::Flat(grid) => KeyPart::Hash(grid.cell(p.0, p.1).unwrap().first()),
        Kind::Sphere { .. } => KeyPart::Cell(sphere_keys(&stored(&value).unwrap(), 16, 2, 20)[0]),
    };
    measure.candidate(rid, &[&value], vec![vec![part]], true, ())
}

/// A collection that fails when told to.
struct Docs(Vec<Candidate<()>>, bool);

impl Source<()> for Docs {
    type Error = &'static str;
    fn candidates(&mut self) -> Result<&[Candidate<()>], Self::Error> {
        if self.1 {
            return Err("gone");
        }
        Ok(&self.0)
    }
}

fn rest(walk: &mut Walk<()>, docs: &mut Docs) -> Vec<i64> {
    std::iter::from_fn(|| walk.next(docs).unwrap())
        .map(|d| d.0)
        .collect()
}

#[test]
fn a_walk_goes_on_after_an_error_and_sees_what_was_added() {
    for (index, spherical) in [
        (sphere(), true),
        (index(Kind::Flat(Grid::new(26, -180.0, 180.0))), true),
        (index(Kind::Flat(Grid::new(26, -180.0, 180.0))), false),
    ] {
        let measure = Measure::new(&index, &near((0.0, 0.0), spherical)).unwrap();
        let mut docs = Docs(
            vec![
                candidate(&index, &measure, 1, (0.1, 0.0)),
                candidate(&index, &measure, 2, (20.0, 0.0)),
            ],
            true,
        );
        let mut walk = Walk::new(measure.clone(), vec![FieldBounds::Full]);
        assert_eq!(walk.next(&mut docs), Err("gone"));
        docs.1 = false;
        assert_eq!(walk.next(&mut docs), Ok(Some((1, ()))));
        assert!(walk.distance() > 0.0 && !walk.is_done());
        docs.0.push(candidate(&index, &measure, 3, (15.0, 0.0)));
        assert_eq!(rest(&mut walk, &mut docs), [3, 2]);
        assert!(walk.is_done());
        assert_eq!(walk.next(&mut docs), Ok(None));
    }
}

#[test]
fn a_document_turned_away_does_not_reach_the_pool() {
    let index = sphere();
    let measure = Measure::new(&index, &near((0.0, 0.0), true)).unwrap();
    let place = bson!([1.0, 1.0]);
    let key = vec![vec![KeyPart::Cell(
        sphere_keys(&stored(&place).unwrap(), 16, 2, 20)[0],
    )]];
    let away = measure.candidate(1, &[&place], key.clone(), false, ());
    let nowhere = measure.candidate(2, &[&bson!("here")], key, true, ());
    assert_eq!(nowhere.distance(), None);
    let mut walk = Walk::new(measure, vec![FieldBounds::Full]);
    let mut docs = Docs(vec![away, nowhere], false);
    assert!(rest(&mut walk, &mut docs).is_empty());
    assert!(walk.rings().iter().all(|r| r.buffered == 0));
}

#[test]
fn odd_bounds_and_centres_end_the_walk() {
    let odd = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0, 0.0, 1e300];
    let grids = [Grid::new(26, -180.0, 180.0), Grid::new(1, -1e200, 1e200)];
    let flat = |g| index(Kind::Flat(g));
    for index in [sphere(), flat(grids[0]), flat(grids[1])] {
        for spherical in [true, false] {
            for x in odd {
                for y in odd {
                    assert!(
                        Measure::new(&index, &near((x, 0.0), spherical)).is_none()
                            || x.abs() <= 1e200
                    );
                    let mut ask = near((3.0, 0.0), spherical);
                    (ask.min, ask.max) = (Some(x), Some(y));
                    let Some(measure) = Measure::new(&index, &ask) else {
                        continue;
                    };
                    let all = [(3.0, 0.0), (4.0, 1.0)];
                    let all = all.map(|p| candidate(&index, &measure, p.0 as i64, p));
                    let mut walk = Walk::new(measure, vec![FieldBounds::Full]);
                    rest(&mut walk, &mut Docs(all.to_vec(), false));
                    assert!(walk.is_done());
                }
            }
        }
    }
}

#[test]
fn ten_thousand_points_are_walked_quickly() {
    let kinds = [
        (sphere(), true),
        (index(Kind::Flat(Grid::new(26, -180.0, 180.0))), true),
        (index(Kind::Flat(Grid::new(26, -180.0, 180.0))), false),
    ];
    for (index, spherical) in kinds {
        let measure = Measure::new(&index, &near((1.0, 2.0), spherical)).unwrap();
        let mut state = 1u64;
        let mut random = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 11) as f64 / (1u64 << 53) as f64
        };
        let points = (0..10_000).map(|i| (i, (random() * 60.0, random() * 60.0)));
        let all: Vec<_> = points
            .map(|(i, p)| candidate(&index, &measure, i, p))
            .collect();
        let mut distances: Vec<f64> = all.iter().map(|c| c.distance().unwrap()).collect();
        distances.sort_by(f64::total_cmp);
        let mut docs = Docs(all, false);
        let start = std::time::Instant::now();
        let mut walk = Walk::new(measure, vec![FieldBounds::Full]);
        let mut found = Vec::new();
        while walk.next(&mut docs).unwrap().is_some() {
            found.push(walk.distance());
        }
        println!("{:?} for {} rings", start.elapsed(), walk.rings().len());
        assert!(start.elapsed().as_secs() < 2);
        assert_eq!(found, distances);
    }
}

fn geojson(kind: &str, coordinates: Bson) -> Bson {
    bson!({"type": kind, "coordinates": coordinates, "crs": {}, "more": 1})
}

fn square(low: f64, high: f64) -> Bson {
    bson!([
        [low, low],
        [high, low],
        [high, high],
        [low, high],
        [low, low]
    ])
}

#[test]
fn stored_shapes() {
    let far = |v: &Bson, c: P| stored(v).unwrap().distance_metres(c);
    let holed = geojson("Polygon", bson!([square(0.0, 10.0), square(4.0, 6.0)]));
    assert_eq!(far(&holed, (1.0, 1.0)), 0.0);
    assert!(far(&holed, (5.0, 5.0)) > 100_000.0);
    // The smaller side, whichever way the ring runs.
    let Bson::Array(mut ring) = square(0.0, 10.0) else {
        unreachable!()
    };
    ring.reverse();
    let turned = geojson("Polygon", bson!([ring]));
    assert_eq!(far(&turned, (1.0, 1.0)), 0.0);
    assert!(far(&turned, (50.0, 1.0)) > 0.0);

    let lines = geojson(
        "MultiLineString",
        bson!([[[0, 0], [1, 0]], [[9, 0], [9, 5]]]),
    );
    assert_eq!(far(&lines, (9.0, 0.0)), 0.0);
    let areas = geojson(
        "MultiPolygon",
        bson!([[square(0.0, 1.0)], [square(5.0, 6.0)]]),
    );
    assert_eq!(far(&areas, (5.5, 5.5)), 0.0);
    let several = bson!({"type": "GeometryCollection", "geometries": [lines, areas]});
    assert_eq!(far(&several, (5.5, 5.5)), 0.0);
    assert!(!sphere_keys(&stored(&several).unwrap(), 16, 2, 20).is_empty());
    assert!(far(&several, (f64::NAN, 0.0)).is_nan());

    assert!(stored(&bson!({"lng": 1, "lat": 2_i64})).is_some());
    for bad in [
        bson!([1]),
        bson!([1, "2"]),
        bson!([200, 0]),
        bson!([f64::NAN, 0]),
        bson!({}),
        Bson::Null,
        geojson("Point", bson!([1])),
        geojson("Circle", bson!([1, 2])),
        geojson("LineString", bson!([[1, 2]])),
        geojson("LineString", bson!([])),
        geojson("Polygon", bson!([])),
        geojson("Polygon", bson!([[[0, 0], [1, 0], [1, 1]]])),
        geojson("Polygon", bson!([[[0, 0], [1, 1], [1, 0], [0, 1], [0, 0]]])),
        geojson("Polygon", bson!([square(0.0, 1.0), square(4.0, 6.0)])),
    ] {
        assert!(stored(&bad).is_none(), "{bad}");
    }
}

#[test]
fn a_large_ring_is_read_quickly() {
    let turn = |i: i32| f64::from(i % 20_000) / 20_000.0 * std::f64::consts::TAU;
    let round = |lon: f64| {
        let point = move |i| bson!([lon + 10.0 * turn(i).cos(), 10.0 * turn(i).sin()]);
        (0..=20_000).map(point).collect::<Vec<Bson>>()
    };
    let parallel = |i: i32| bson!([f64::from(i % 20_000) * 0.018 - 180.0, 80.0]);
    // Round the x axis, the y axis and the pole.
    let rings = [
        round(0.0),
        round(90.0),
        (0..=20_000).map(parallel).collect(),
    ];
    for ring in rings {
        let start = std::time::Instant::now();
        assert!(stored(&geojson("Polygon", bson!([ring]))).is_some());
        assert!(start.elapsed().as_secs() < 2);
    }
}

fn steps(scan: &mut IndexScan) -> Vec<usize> {
    let mut out = Vec::new();
    loop {
        match scan.step() {
            Step::Advanced(i) => out.push(i),
            Step::NeedTime => {}
            Step::Done => return out,
        }
    }
}

/// A scan step by step finds what the plain test of every key finds.
#[test]
fn skipping_scans_lose_nothing() {
    let v = |x: u8| vec![x];
    let docs: Vec<Vec<Key>> = (0..200u32)
        .map(|i| {
            let part = |m: u32| (i * 7 + i / m) % 10;
            let hash = KeyPart::Hash(u64::from(part(3)));
            let value = |m| KeyPart::Value(v(part(m) as u8));
            vec![vec![value(7), hash, value(11)]]
        })
        .collect();
    let choices = [
        FieldBounds::Full,
        FieldBounds::Point(v(3)),
        FieldBounds::Ranges(vec![]),
        FieldBounds::Ranges(vec![(v(1), false, v(3), true), (v(5), true, v(8), false)]),
    ];
    let hashes = [
        FieldBounds::Full,
        FieldBounds::Hashes(vec![(2, 2), (4, 6), (7, 8)]),
    ];
    for descending in [[false; 3], [true, false, true]] {
        let mut entries: Vec<(&Key, usize)> = docs.iter().map(|k| &k[0]).zip(0..).collect();
        sort_entries(&mut entries, &descending);
        for a in &choices {
            for h in &hashes {
                for b in &choices {
                    let bounds = [a.clone(), h.clone(), b.clone()];
                    let mut scan = IndexScan::new(&entries, &bounds, &descending, None, false);
                    let want = scan_order(&docs, &bounds, &descending);
                    assert_eq!(steps(&mut scan), want, "{bounds:?}");
                    let counts = scan.counts();
                    assert_eq!(counts.works, counts.advanced + counts.need_time + 1);
                    let odd = |k: &Key, _| k[2] < KeyPart::Value(vec![5]);
                    let mut scan =
                        IndexScan::new(&entries, &bounds, &descending, Some(Box::new(odd)), false);
                    assert!(steps(&mut scan).len() <= want.len());
                }
            }
        }
    }
    let nothing: [(&Key, usize); 0] = [];
    assert!(steps(&mut IndexScan::new(&nothing, &[], &[], None, true)).is_empty());
}
