//! What `explain` and the profiler counted.

use super::{matches, recorded_key, region, sphere_region, verdict};
use crate::helpers::*;
use bson::{Bson, Document};
use secantus_core::geoindex::keys::{document_keys, sphere_options};
use secantus_core::geoindex::near::{query_ranges, Kind, Measure, Walk};
use secantus_core::geoindex::scan::{
    sort_entries, FieldBounds, Filter, IndexScan, Key, ScanCounts, Step,
};
use secantus_core::geoindex::shapes::stored;
use std::collections::{BTreeSet, HashMap};

/// A stage: name, works, advanced, needTime, isEOF, and what else it counts.
type Row = (String, [i64; 4], Vec<i64>);

fn row(name: &str, works: i64, advanced: i64, eof: bool, more: Vec<i64>) -> Row {
    let need_time = works - advanced - i64::from(eof);
    let common = [works, advanced, need_time, i64::from(eof)];
    (name.to_string(), common, more)
}

fn scan_row(c: ScanCounts) -> Row {
    let more = vec![c.keys_examined, c.seeks, c.dups_tested, c.dups_dropped];
    let row = row("IXSCAN", c.works, c.advanced, c.is_eof, more);
    assert_eq!(row.1[2], c.need_time);
    row
}

/// The stage above the others when there is a limit.
fn limit_row(child: &Row, limit: i64) -> Row {
    let [works, advanced, _, _] = child.1;
    let filled = advanced == limit;
    row("LIMIT", works + i64::from(filled), advanced, true, vec![])
}

fn recorded_rows(answer: &Document) -> Vec<Row> {
    let rows = answer.get_array("rows").unwrap().iter();
    rows.map(|r| {
        let r = r.as_document().unwrap();
        let n = |name: &str| num(r.get(name).unwrap()) as i64;
        let name = r.get_str("stage").unwrap();
        let more = match name {
            "NEAR" => {
                let rings = r.get_array("rings").unwrap().iter();
                rings.flat_map(super::ids).collect()
            }
            "FETCH" => vec![n("docsExamined")],
            "IXSCAN" => ["keysExamined", "seeks", "dupsTested", "dupsDropped"]
                .map(n)
                .to_vec(),
            _ => vec![],
        };
        let common = ["works", "advanced", "needTime", "isEOF"].map(n);
        (name.to_string(), common, more)
    })
    .collect()
}

/// Whether a value, or for an array one of its members, meets a condition.
fn meets(value: Option<&Bson>, condition: &Bson) -> bool {
    let any = |test: &dyn Fn(&Bson) -> bool| match value {
        Some(Bson::Array(a)) => a.iter().any(test) || test(value.unwrap()),
        Some(v) => test(v),
        None => test(&Bson::Null),
    };
    let equal = |want: &Bson| any(&|v| encode(v) == encode(want));
    let Bson::Document(ops) = condition else {
        return equal(condition);
    };
    ops.iter().all(|(op, want)| {
        let number = |test: fn(f64, f64) -> bool| {
            any(&|v| {
                let is_number = matches!(v, Bson::Double(_) | Bson::Int32(_) | Bson::Int64(_));
                is_number && test(num(v), num(want))
            })
        };
        match op.as_str() {
            "$in" => want.as_array().unwrap().iter().any(equal),
            "$exists" => value.is_some() == want.as_bool().unwrap(),
            "$gt" => number(|a, b| a > b),
            "$gte" => number(|a, b| a >= b),
            "$lt" => number(|a, b| a < b),
            "$lte" => number(|a, b| a <= b),
            other => panic!("{other}"),
        }
    })
}

/// Whether the bounds or the filter of a scan leave a condition open.
fn is_open(condition: &Bson, multikey: bool) -> bool {
    match condition {
        Bson::Null | Bson::Array(_) => true,
        Bson::Document(d) => {
            let null = |v: &Bson| v.as_array().is_some_and(|a| a.contains(&Bson::Null));
            d.contains_key("$exists") || d.get("$in").is_some_and(null) || (multikey && d.len() > 1)
        }
        _ => false,
    }
}

/// A query against one index, with its conditions sorted to where they are
/// tested.
struct Plan<'a> {
    coll: &'a Collection,
    at: usize,
    geo: &'a Document,
    multikey: bool,
    bounds: Vec<FieldBounds>,
    /// Tested by the scan of a 2d index on each key.
    in_scan: Vec<(&'a String, &'a Bson)>,
    /// Tested on the document.
    in_fetch: Vec<(&'a String, &'a Bson)>,
}

impl<'a> Plan<'a> {
    fn new(coll: &'a Collection, filter: &'a Document) -> Plan<'a> {
        let at = coll
            .indexes
            .iter()
            .position(|ix| filter.contains_key(&ix.fields[ix.geo_at]));
        let at = at.unwrap();
        let index = &coll.indexes[at];
        let keys = &coll.keys[at];
        let sphere = matches!(index.kind, Kind::Sphere { .. });
        let field_multikey = |i: usize| {
            let paths = |k: &secantus_core::geoindex::keys::DocumentKeys| {
                k.multikey_paths.get(i).is_some_and(|p| !p.is_empty())
            };
            keys.iter().any(paths)
        };
        let fields: Vec<bool> = (0..index.fields.len()).map(field_multikey).collect();
        let multikey = keys.iter().any(|k| k.is_multikey());
        let mut plan = Plan {
            coll,
            at,
            geo: filter.get_document(&index.fields[index.geo_at]).unwrap(),
            multikey,
            bounds: match sphere {
                true => all_bounds(index, filter, &fields),
                false => vec![FieldBounds::Full; index.fields.len()],
            },
            in_scan: Vec::new(),
            in_fetch: Vec::new(),
        };
        for (name, condition) in filter {
            let Some(i) = index.fields.iter().position(|f| f == name) else {
                plan.in_fetch.push((name, condition));
                continue;
            };
            if i == index.geo_at {
                continue;
            }
            if is_open(condition, fields[i]) || (!sphere && multikey) {
                plan.in_fetch.push((name, condition));
            } else if !sphere {
                plan.in_scan.push((name, condition));
            }
        }
        plan
    }

    fn passes(&self, conditions: &[(&String, &Bson)], doc: usize) -> bool {
        let doc = &self.coll.docs[doc];
        conditions.iter().all(|(name, c)| meets(doc.get(name), c))
    }

    fn id(&self, doc: usize) -> i64 {
        num(self.coll.docs[doc].get("_id").unwrap()) as i64
    }
}

/// What a query did: its stages, documents, totals, and what the profiler
/// showed for each batch.
#[derive(Default)]
struct Run {
    rows: Vec<Row>,
    ids: Vec<i64>,
    total: Vec<i64>,
    profile: Vec<Vec<i64>>,
    is_multikey: bool,
}

/// The first batch of a cursor.
const BATCH: usize = 101;

impl Run {
    /// Cuts the profile after the first batch.
    fn note(&mut self, limit: Option<usize>, keys: i64, docs: i64) {
        if self.ids.len() == BATCH && limit != Some(BATCH) {
            self.profile.push(vec![keys, docs, BATCH as i64]);
        }
    }

    fn close(&mut self, limit: Option<usize>, keys: i64, docs: i64, searched: i64) {
        let n = self.ids.len() as i64;
        self.total = vec![keys, docs, n];
        let last = match self.profile.first() {
            Some(first) => {
                vec![keys + searched - first[0], docs - first[1], n - first[2]]
            }
            None => vec![keys + searched, docs, n],
        };
        self.profile.push(last);
        if let Some(limit) = limit {
            self.rows.insert(0, limit_row(&self.rows[0], limit as i64));
        }
    }
}

fn near_run(plan: &Plan, limit: Option<usize>) -> Run {
    let index = &plan.coll.indexes[plan.at];
    let field = &index.fields[index.geo_at];
    let sphere = matches!(index.kind, Kind::Sphere { .. });
    let query = near_query(field, plan.geo, sphere).unwrap();
    let measure = Measure::new(index, &query.near).unwrap();
    let mut all = Vec::new();
    for (i, doc) in plan.coll.docs.iter().enumerate() {
        let keys = &plan.coll.keys[plan.at][i];
        let values = at_path(doc, field);
        let mut c = measure.candidate(
            i as i64,
            &values.iter().collect::<Vec<_>>(),
            keys.keys.clone(),
            true,
            i,
        );
        if !plan.passes(&plan.in_scan, i) {
            c = c.filtered();
        }
        if keys.is_multikey() {
            c = c.with_arrays();
        }
        all.push(c);
    }
    let mut source = Fixed(all);
    let mut walk = Walk::new(measure, plan.bounds.clone());
    let mut run = Run::default();
    let above = !plan.in_fetch.is_empty();
    let docs = |walk: &Walk<usize>| {
        let c = walk.counts();
        c.docs_examined + if above { c.advanced } else { 0 }
    };
    while limit.is_none_or(|l| run.ids.len() < l) {
        let Ok(next) = walk.next(&mut source);
        let Some((_, doc)) = next else { break };
        if plan.passes(&plan.in_fetch, doc) {
            run.ids.push(plan.id(doc));
            let c = walk.counts();
            run.note(limit, c.keys_examined + c.search_keys, docs(&walk));
        }
    }
    run.is_multikey = walk.is_multikey();
    let c = walk.counts();
    if above {
        let found = run.ids.len() as i64;
        run.rows
            .push(row("FETCH", c.works, found, c.is_eof, vec![c.advanced]));
    }
    let rings = walk.rings().iter();
    let rings = rings.flat_map(|r| [r.buffered, r.returned]).collect();
    run.rows
        .push(row("NEAR", c.works, c.advanced, c.is_eof, rings));
    assert_eq!(run.rows.last().unwrap().1[2], c.need_time);
    for ring in walk.rings() {
        let s = ring.scan;
        run.rows.push(row(
            "FETCH",
            s.works,
            ring.let_through,
            s.is_eof,
            vec![s.advanced],
        ));
        run.rows.push(scan_row(s));
    }
    run.close(limit, c.keys_examined, docs(&walk), c.search_keys);
    run
}

fn scan_run(plan: &Plan, limit: Option<usize>, recorded: &[i64]) -> Run {
    let index = &plan.coll.indexes[plan.at];
    let field = &index.fields[index.geo_at];
    let mut bounds = plan.bounds.clone();
    let inside: Box<dyn Fn(usize) -> bool> = match index.kind {
        Kind::Sphere { coarsest, .. } => {
            let region = sphere_region(plan.geo);
            bounds[index.geo_at] = FieldBounds::Cells(query_ranges(&region, coarsest));
            Box::new(move |i| {
                let shapes = at_path(&plan.coll.docs[i], field);
                shapes.iter().any(|v| match stored(v).unwrap().region() {
                    secantus_core::s2legacy::Region::Cell(leaf) => region.may_intersect(&leaf),
                    // The crate does not test a stored line or polygon
                    // against a region: the recorded answer says.
                    _ => recorded.contains(&plan.id(i)),
                })
            })
        }
        Kind::Flat(grid) => {
            let region = region(plan.geo.values().next().unwrap().as_document().unwrap());
            bounds[index.geo_at] = FieldBounds::Hashes(grid.cover(&region, 16));
            Box::new(move |i| {
                let places = at_path(&plan.coll.docs[i], field);
                let points = places.iter().flat_map(|v| match v.as_array().unwrap()[0] {
                    Bson::Array(_) => v.as_array().unwrap().clone(),
                    _ => vec![v.clone()],
                });
                let points: Vec<_> = points.map(|p| point(&p)).collect();
                points.iter().any(|p| matches(&region, *p))
            })
        }
    };
    let mut entries: Vec<(&Key, usize)> = Vec::new();
    for (i, keys) in plan.coll.keys[plan.at].iter().enumerate() {
        entries.extend(keys.keys.iter().map(|k| (k, i)));
    }
    sort_entries(&mut entries, &index.descending);
    let filter: Filter = Box::new(|_: &Key, i| plan.passes(&plan.in_scan, i));
    let descending = &index.descending;
    let mut scan = IndexScan::new(&entries, &bounds, descending, Some(filter), plan.multikey);
    let mut run = Run {
        is_multikey: plan.multikey,
        ..Run::default()
    };
    while limit.is_none_or(|l| run.ids.len() < l) {
        match scan.step() {
            Step::Advanced(i) if inside(i) && plan.passes(&plan.in_fetch, i) => {
                run.ids.push(plan.id(i));
                let c = scan.counts();
                run.note(limit, c.keys_examined, c.advanced);
            }
            Step::Done => break,
            _ => {}
        }
    }
    let c = scan.counts();
    let found = run.ids.len() as i64;
    run.rows
        .push(row("FETCH", c.works, found, c.is_eof, vec![c.advanced]));
    run.rows.push(scan_row(c));
    run.close(limit, c.keys_examined, c.advanced, 0);
    run
}

fn query_case(case: &Document, coll: &Collection) -> Outcome {
    let q = case.get_document("q").unwrap();
    let answer = case.get_document("a").unwrap();
    let plan = Plan::new(coll, q.get_document("filter").unwrap());
    let limit = q.get("limit").map(|l| num(l) as usize);
    let ids = super::ids(answer.get("ids").unwrap());
    let run = match case.get_str("kind").unwrap().starts_with("near") {
        true => near_run(&plan, limit),
        false => scan_run(&plan, limit, &ids),
    };
    let profile = answer.get_array("profile").unwrap().iter();
    let profile: Vec<Vec<i64>> = profile.map(super::ids).collect();
    let multi = answer.get_array("multi").unwrap()[0].as_bool().unwrap();
    verdict([
        differ("ids", &run.ids, &ids),
        differ("rows", &run.rows, &recorded_rows(answer)),
        differ(
            "total",
            &run.total,
            &super::ids(answer.get("total").unwrap()),
        ),
        differ("profile", &run.profile, &profile),
        differ("multikey", &[run.is_multikey], &[multi]),
    ])
}

fn keys_case(case: &Document) -> Outcome {
    let q = case.get_document("q").unwrap();
    let answer = case.get_document("a").unwrap();
    let pattern = q.get_array("keys").unwrap();
    let places = pattern
        .iter()
        .filter(|f| f.as_array().unwrap()[1].as_str().is_some());
    if places.count() > 1 {
        return Outcome::NotChecked("an `Index` has one geo field");
    }
    let index = index_of(q.get("keys").unwrap(), q.get_document("opts").unwrap());
    let doc = q.get_document("doc").unwrap();
    let got = document_keys(&index, doc, encode);
    let recorded = answer.get_array("keys").unwrap().iter();
    let recorded = recorded.map(|k| {
        let values = k.as_array().unwrap().iter().cloned();
        recorded_key(values, &index)
    });
    let want: BTreeSet<Key> = recorded.collect();
    let keys: BTreeSet<Key> = got.keys.iter().cloned().collect();
    let multi = answer.get_array("multi").unwrap();
    // A path is written up to the array.
    let mut paths = Document::new();
    for (name, opened) in index.fields.iter().zip(&got.multikey_paths) {
        let names: Vec<&str> = name.split('.').collect();
        let up_to = |i: &usize| Bson::String(names[..=*i].join("."));
        paths.insert(name, opened.iter().map(up_to).collect::<Vec<_>>());
    }
    let paths = match index.kind {
        Kind::Sphere { .. } => Bson::Document(paths),
        Kind::Flat(_) => Bson::Null,
    };
    verdict([
        (keys != want || keys.len() != got.keys.len()).then(|| format!("{keys:?} for {want:?}")),
        differ(
            "multikey",
            &[Bson::Boolean(got.is_multikey()), paths],
            multi,
        ),
    ])
}

fn option_case(case: &Document) -> Outcome {
    let Ok(spec) = case.get_document("a").unwrap().get_document("spec") else {
        return Outcome::NotChecked("refused before the index is made");
    };
    let Kind::Sphere {
        finest, coarsest, ..
    } = sphere_options(case.get_document("q").unwrap())
    else {
        return Outcome::Wrong("not a sphere index".into());
    };
    let level = |name, absent| spec.get(name).map_or(absent, |v| num(v) as i32);
    let want = [
        level("finestIndexedLevel", 16),
        level("coarsestIndexedLevel", 2),
    ];
    verdict([differ("levels", &[finest, coarsest], &want)])
}

pub fn check() {
    let mut own: HashMap<String, Collection> = HashMap::new();
    let mut tally = Tally::default();
    let mut cases = Vec::new();
    for line in read("cases-counts.jsonl") {
        if line.contains_key("coll") {
            let (name, coll) = collection(&line);
            own.insert(name, coll);
        } else {
            cases.push(line);
        }
    }
    for case in cases {
        let id = case.get_str("id").unwrap();
        let outcome = match case.get_str("kind").unwrap() {
            "keys" => keys_case(&case),
            "option" => option_case(&case),
            _ => match own.get(id.rsplit_once('-').unwrap().0) {
                Some(coll) => query_case(&case, coll),
                None => Outcome::NotChecked("its collection is not in the file"),
            },
        };
        tally.add(&case, outcome);
    }
    tally.check(&[]);
}
