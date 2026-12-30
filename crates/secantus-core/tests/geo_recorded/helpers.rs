//! What the caller of the crate does: reading cases, values at a path, keys.

use bson::{Bson, Document};
use secantus_core::geoindex::grid::Grid;
use secantus_core::geoindex::keys::{document_keys, sphere_options, values_on_path, DocumentKeys};
use secantus_core::geoindex::near::{
    Candidate, Index, Kind, Measure, Near, RingCounts, Source, Walk,
};
use secantus_core::geoindex::scan::FieldBounds;
use secantus_core::geoindex::shapes::{EARTH_RADIUS, P};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader};

pub fn read(name: &str) -> impl Iterator<Item = Document> {
    let own = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/mongod_recorded/geo"
    );
    // A larger set of cases, when one is at hand.
    let from = std::env::var("SECANTUS_GEO_CASES").unwrap_or_else(|_| own.to_string());
    let path = format!("{from}/{name}");
    let file = std::fs::File::open(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    BufReader::new(file).lines().map(|line| {
        let json: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
        match Bson::try_from(json).unwrap() {
            Bson::Document(d) => d,
            other => panic!("not a document: {other}"),
        }
    })
}

/// Cases right, wrong and not checked, by kind.
#[derive(Default)]
pub struct Tally {
    right: BTreeMap<String, usize>,
    skipped: BTreeMap<(String, &'static str), usize>,
    pub wrong: Vec<(String, String, String)>,
}

pub enum Outcome {
    Right,
    Wrong(String),
    NotChecked(&'static str),
}

impl Tally {
    pub fn add(&mut self, case: &Document, outcome: Outcome) {
        let kind = case.get_str("kind").unwrap().to_string();
        let id = case.get_str("id").unwrap().to_string();
        match outcome {
            Outcome::Right => *self.right.entry(kind).or_default() += 1,
            Outcome::Wrong(why) => self.wrong.push((kind, id, why)),
            Outcome::NotChecked(why) => *self.skipped.entry((kind, why)).or_default() += 1,
        }
    }

    pub fn print(&self) {
        for (kind, n) in &self.right {
            println!("{kind:18} right {n:6}");
        }
        for ((kind, why), n) in &self.skipped {
            println!("{kind:18} not checked {n}: {why}");
        }
        for (kind, id, why) in &self.wrong {
            let why: String = why.chars().take(400).collect();
            println!("{kind:18} WRONG {id}: {why}");
        }
    }

    /// The misses must be the known ones, no more and no fewer.
    pub fn check(&self, known: &[&str]) {
        self.print();
        let wrong: BTreeSet<&str> = self.wrong.iter().map(|w| w.1.as_str()).collect();
        assert_eq!(wrong, known.iter().copied().collect(), "wrong cases");
    }
}

pub fn num(v: &Bson) -> f64 {
    match v {
        Bson::Double(d) => *d,
        Bson::Int32(i) => f64::from(*i),
        Bson::Int64(i) => *i as f64,
        Bson::Decimal128(d) => d.to_string().parse().unwrap(),
        other => panic!("not a number: {other}"),
    }
}

pub fn point(v: &Bson) -> P {
    let a = v.as_array().unwrap();
    (num(&a[0]), num(&a[1]))
}

/// The values at a dotted path; an array at its end is one value.
pub fn at_path(doc: &Document, path: &str) -> Vec<Bson> {
    let (values, _) = values_on_path(doc, path, false, false);
    values.into_iter().cloned().collect()
}

/// Bytes that sort as the values of the cases do.
pub fn encode(v: &Bson) -> Vec<u8> {
    let mut out = Vec::new();
    match v {
        Bson::Undefined => out.push(1),
        Bson::Null => out.push(2),
        Bson::String(s) => {
            out.push(4);
            out.extend(s.bytes());
            out.push(0);
        }
        Bson::Document(d) => {
            out.push(5);
            for (name, v) in d {
                out.extend(encode(v));
                out.extend(name.bytes());
                out.push(0);
            }
            out.push(0);
        }
        Bson::Array(a) => {
            out.push(6);
            out.extend(a.iter().flat_map(encode));
            out.push(0);
        }
        number => {
            let bits = (num(number) + 0.0).to_bits();
            let sign = 1 << 63;
            out.push(3);
            let sorted = if bits & sign == 0 { bits | sign } else { !bits };
            out.extend(sorted.to_be_bytes());
        }
    }
    out
}

pub fn grid_of(options: &Document) -> Grid {
    Grid::from_options(options).unwrap()
}

pub struct Collection {
    pub docs: Vec<Document>,
    pub indexes: Vec<Index>,
    /// The keys of every document, by index.
    pub keys: Vec<Vec<DocumentKeys>>,
}

pub fn index_of(pattern: &Bson, options: &Document) -> Index {
    let mut index = Index {
        kind: Kind::Flat(Grid::new(26, -180.0, 180.0)),
        fields: Vec::new(),
        geo_at: 0,
        descending: Vec::new(),
    };
    for (i, field) in pattern.as_array().unwrap().iter().enumerate() {
        let field = field.as_array().unwrap();
        index.fields.push(field[0].as_str().unwrap().to_string());
        index.descending.push(false);
        match &field[1] {
            Bson::String(s) => {
                index.geo_at = i;
                index.kind = match s.as_str() {
                    "2d" => Kind::Flat(grid_of(options)),
                    _ => sphere_options(options),
                };
            }
            v => index.descending[i] = num(v) < 0.0,
        }
    }
    index
}

impl Collection {
    pub fn new(docs: Vec<Document>, indexes: Vec<Index>) -> Collection {
        let keys = |index| {
            docs.iter()
                .map(|d| document_keys(index, d, encode))
                .collect()
        };
        Collection {
            keys: indexes.iter().map(keys).collect(),
            docs,
            indexes,
        }
    }
}

/// A line of a file of collections: name, indexes, documents.
pub fn collection(c: &Document) -> (String, Collection) {
    let index = |ix: &Bson| {
        let ix = ix.as_array().unwrap();
        index_of(&ix[0], ix[1].as_document().unwrap())
    };
    let docs = c.get_array("docs").unwrap().iter();
    let docs = docs.map(|d| d.as_document().unwrap().clone()).collect();
    let indexes = c.get_array("indexes").unwrap().iter().map(index).collect();
    let name = c.get_str("coll").unwrap().to_string();
    (name, Collection::new(docs, indexes))
}

pub fn collections() -> HashMap<String, Collection> {
    read("collections.jsonl").map(|c| collection(&c)).collect()
}

/// The bounds a condition on another field gives. Of two ends on a multikey
/// field only the upper one bounds.
pub fn field_bounds(condition: Option<&Bson>, multikey: bool) -> FieldBounds {
    let Some(condition) = condition else {
        return FieldBounds::Full;
    };
    let Bson::Document(d) = condition else {
        return FieldBounds::Point(encode(condition));
    };
    let end = |x: f64| (encode(&Bson::Double(x)), true);
    let (mut low, mut high) = (end(f64::NEG_INFINITY), end(f64::INFINITY));
    let two = d.len() > 1;
    for (op, v) in d {
        match op.as_str() {
            "$exists" => return FieldBounds::Full,
            "$in" => {
                let mut keys: Vec<_> = v.as_array().unwrap().iter().map(encode).collect();
                keys.sort();
                keys.dedup();
                let range = |k: Vec<u8>| (k.clone(), true, k, true);
                return FieldBounds::Ranges(keys.into_iter().map(range).collect());
            }
            "$gt" | "$gte" if multikey && two => {}
            "$gt" | "$gte" => low = (encode(v), op == "$gte"),
            "$lt" | "$lte" => high = (encode(v), op == "$lte"),
            other => panic!("{other}"),
        }
    }
    let empty = low.0 > high.0 || (low.0 == high.0 && !(low.1 && high.1));
    let range = (low.0, low.1, high.0, high.1);
    FieldBounds::Ranges(if empty { vec![] } else { vec![range] })
}

/// The bounds of every field of an index; the geo field's are open.
pub fn all_bounds(index: &Index, filter: &Document, multikey: &[bool]) -> Vec<FieldBounds> {
    let bounds = |(i, name): (usize, &String)| match i == index.geo_at {
        true => FieldBounds::Full,
        false => field_bounds(filter.get(name), multikey.get(i) == Some(&true)),
    };
    index.fields.iter().enumerate().map(bounds).collect()
}

/// A near query's field and what it asks; `unit` turns the walk's metres
/// into the reported distance.
pub struct Query {
    pub field: String,
    pub sphere: bool,
    pub near: Near,
    pub unit: f64,
}

/// `$near` and `$nearSphere` of one field. `spherical` indexes are wanted for
/// a GeoJSON centre and, when the field has one, for `$nearSphere`.
pub fn near_query(field: &str, ask: &Document, has_sphere: bool) -> Option<Query> {
    let (op, centre) = ask.iter().find(|(k, _)| k.starts_with("$near"))?;
    if let Bson::Document(inner) = centre {
        let geometry = inner.get_document("$geometry").ok()?;
        return Some(Query {
            field: field.to_string(),
            sphere: true,
            near: Near {
                centre: point(geometry.get("coordinates")?),
                spherical: true,
                min: inner.get("$minDistance").map(num),
                max: inner.get("$maxDistance").map(num),
            },
            unit: 1.0,
        });
    }
    let spherical = op == "$nearSphere";
    let unit = if spherical { EARTH_RADIUS } else { 1.0 };
    let bound = |name| ask.get(name).map(|v| num(v) * unit);
    Some(Query {
        field: field.to_string(),
        sphere: spherical && has_sphere,
        near: Near {
            centre: point(centre),
            spherical,
            min: bound("$minDistance"),
            max: bound("$maxDistance"),
        },
        unit,
    })
}

pub struct Fixed(pub Vec<Candidate<usize>>);

impl Source<usize> for Fixed {
    type Error = std::convert::Infallible;
    fn candidates(&mut self) -> Result<&[Candidate<usize>], Self::Error> {
        Ok(&self.0)
    }
}

pub struct Answer {
    pub docs: Vec<usize>,
    pub distances: Vec<f64>,
    /// The nearest member of each document's place.
    pub nearest: Vec<Bson>,
    pub rings: Vec<RingCounts>,
}

/// Walks a query to its end or limit. None: the index does not answer it.
pub fn walk(
    coll: &Collection,
    query: &Query,
    filter: &Document,
    limit: Option<usize>,
) -> Option<Answer> {
    let at = coll.indexes.iter().position(|ix| {
        ix.fields[ix.geo_at] == query.field
            && matches!(ix.kind, Kind::Sphere { .. }) == query.sphere
    })?;
    let index = &coll.indexes[at];
    let measure = Measure::new(index, &query.near)?;
    let mut all = Vec::new();
    for (i, doc) in coll.docs.iter().enumerate() {
        let values = at_path(doc, &query.field);
        all.push(measure.candidate(
            i as i64,
            &values.iter().collect::<Vec<_>>(),
            coll.keys[at][i].keys.clone(),
            true,
            i,
        ));
    }
    let mut walk = Walk::new(measure, all_bounds(index, filter, &[]));
    let mut source = Fixed(all);
    let mut answer = Answer {
        docs: Vec::new(),
        distances: Vec::new(),
        nearest: Vec::new(),
        rings: Vec::new(),
    };
    while limit.is_none_or(|l| answer.docs.len() < l) {
        let Ok(next) = walk.next(&mut source);
        let Some((_, doc)) = next else { break };
        answer.docs.push(doc);
        answer.distances.push(walk.distance() / query.unit);
        let (value, member) = source.0[doc].nearest().unwrap();
        let mut loc = at_path(&coll.docs[doc], &query.field).remove(value);
        if let Some(member) = member {
            loc = loc.as_array().unwrap()[member].clone();
        }
        answer.nearest.push(loc);
    }
    answer.rings = walk.rings().to_vec();
    Some(answer)
}

/// The first difference of two lists.
pub fn differ<T: PartialEq + std::fmt::Debug>(what: &str, got: &[T], want: &[T]) -> Option<String> {
    if got == want {
        return None;
    }
    let at = got.iter().zip(want).take_while(|(a, b)| a == b).count();
    Some(format!(
        "{what}: {} for {}, at {at}: {:?} for {:?}",
        got.len(),
        want.len(),
        got.get(at),
        want.get(at)
    ))
}
