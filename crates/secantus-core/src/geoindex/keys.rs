//! The keys of a document in an index with a geo field.

use crate::geoindex::cells::sphere_keys;
use crate::geoindex::grid::Grid;
use crate::geoindex::measure::{Index, Kind};
use crate::geoindex::scan::{Key, KeyPart};
use crate::geoindex::shapes::{elements, flat_point, stored, P};
use bson::{Bson, Document};
use std::collections::BTreeSet;

/// The options of a 2dsphere index spec, already checked. What is absent has
/// its default.
pub fn sphere_options(spec: &Document) -> Kind {
    let level = |name: &str, absent: i32| match spec.get(name) {
        Some(Bson::Int32(i)) => *i,
        Some(Bson::Int64(i)) => i32::try_from(*i).unwrap_or(absent),
        Some(Bson::Double(d)) => *d as i32,
        Some(Bson::Decimal128(d)) => d.to_string().parse().map_or(absent, |d: f64| d as i32),
        _ => absent,
    };
    Kind::Sphere {
        finest: level("finestIndexedLevel", 16),
        coarsest: level("coarsestIndexedLevel", 2),
        max_cells: 20,
    }
}

static UNDEFINED: Bson = Bson::Undefined;

/// The values a dotted path reaches, in order, and at which components of the
/// path (0 is the first) an array was opened.
///
/// An array on the way gives its embedded documents that have the next name,
/// or, when that name is a number, the element with that number. With
/// `open_last` an array at the end gives its members, an empty one nothing or,
/// with `empty_as_undefined`, `Undefined`; without it the array is one value.
pub fn values_on_path<'a>(
    doc: &'a Document,
    path: &str,
    open_last: bool,
    empty_as_undefined: bool,
) -> (Vec<&'a Bson>, BTreeSet<usize>) {
    let mut opened = BTreeSet::new();
    let names: Vec<&str> = path.split('.').collect();
    let mut values: Vec<&Bson> = doc.get(names[0]).into_iter().collect();
    for (at, name) in names.iter().enumerate().skip(1) {
        let mut next = Vec::new();
        for value in values {
            match value {
                Bson::Document(d) => next.extend(d.get(name)),
                Bson::Array(a) => {
                    let number = name.bytes().all(|b| b.is_ascii_digit());
                    match name.parse::<usize>().ok().filter(|_| number) {
                        Some(number) => next.extend(a.get(number)),
                        None => {
                            opened.insert(at - 1);
                            let documents = a.iter().filter_map(Bson::as_document);
                            next.extend(documents.filter_map(|d| d.get(name)));
                        }
                    }
                }
                _ => {}
            }
        }
        values = next;
    }
    if open_last {
        let last = names.len() - 1;
        let mut members = Vec::new();
        for value in values {
            match value {
                Bson::Array(a) => {
                    opened.insert(last);
                    members.extend(a);
                    if a.is_empty() && empty_as_undefined {
                        members.push(&UNDEFINED);
                    }
                }
                _ => members.push(value),
            }
        }
        values = members;
    }
    (values, opened)
}

/// The keys of one document.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DocumentKeys {
    /// In key order for ascending fields, each once.
    pub keys: Vec<Key>,
    /// For each field, the components of its path that make a sphere index
    /// multikey. Not kept for a 2d index.
    pub multikey_paths: Vec<BTreeSet<usize>>,
}

impl DocumentKeys {
    /// Whether the document alone makes the index multikey.
    pub fn is_multikey(&self) -> bool {
        self.keys.len() > 1 || self.multikey_paths.iter().any(|p| !p.is_empty())
    }
}

/// The points of a value of a 2d field: a point, or a list of points. Values
/// that an insert refuses give none.
fn flat_points(v: &Bson) -> Vec<P> {
    let Some(all) = elements(v) else {
        return Vec::new();
    };
    match all.first() {
        Some(Bson::Array(_) | Bson::Document(_)) => {
            all.into_iter().filter_map(flat_point).collect()
        }
        _ => flat_point(v).into_iter().collect(),
    }
}

fn flat_hashes(grid: &Grid, values: &[&Bson]) -> BTreeSet<KeyPart> {
    let points = values.iter().flat_map(|v| flat_points(v));
    let cells = points.filter_map(|(x, y)| grid.cell(x, y));
    cells.map(|c| KeyPart::Hash(c.first())).collect()
}

/// What the place gives the keys of `doc`, and at which components of its path
/// it makes a sphere index multikey.
pub fn geo_parts(index: &Index, doc: &Document) -> (BTreeSet<KeyPart>, BTreeSet<usize>) {
    let path = &index.fields[index.geo_at];
    let (values, mut opened) = values_on_path(doc, path, false, false);
    let parts = match index.kind {
        Kind::Flat(grid) => flat_hashes(&grid, &values),
        Kind::Sphere {
            finest,
            coarsest,
            max_cells,
        } => {
            let mut cells = BTreeSet::new();
            for shape in values.iter().filter_map(|v| stored(v)) {
                let keys = sphere_keys(&shape, finest, coarsest, max_cells);
                if keys.len() > 1 {
                    opened.insert(path.split('.').count() - 1);
                }
                cells.extend(keys.into_iter().map(KeyPart::Cell));
            }
            cells
        }
    };
    (parts, opened)
}

/// The index keys of a document. `encode` gives bytes that sort as the values
/// do, and is called for null and `Undefined` as well. A document without a
/// place has no key.
pub fn document_keys(
    index: &Index,
    doc: &Document,
    encode: impl Fn(&Bson) -> Vec<u8>,
) -> DocumentKeys {
    let mut out = DocumentKeys::default();
    let mut fields: Vec<BTreeSet<KeyPart>> = Vec::new();
    let sphere = matches!(index.kind, Kind::Sphere { .. });
    for (i, path) in index.fields.iter().enumerate() {
        let (parts, opened) = if i == index.geo_at {
            geo_parts(index, doc)
        } else if sphere {
            let (mut values, opened) = values_on_path(doc, path, true, true);
            if values.is_empty() {
                values.push(&Bson::Null);
            }
            let parts = values.iter().map(|v| KeyPart::Value(encode(v)));
            (parts.collect(), opened)
        } else {
            let value = encode(&flat_value(doc, path));
            (BTreeSet::from([KeyPart::Value(value)]), BTreeSet::new())
        };
        fields.push(parts);
        if sphere {
            out.multikey_paths.push(opened);
        }
    }
    if fields.get(index.geo_at).is_some_and(|geo| !geo.is_empty()) {
        out.keys = fields.iter().fold(vec![Vec::new()], |keys, parts| {
            let longer = |key: &Key| {
                let key = key.clone();
                parts.iter().map(move |part| {
                    let mut key = key.clone();
                    key.push(part.clone());
                    key
                })
            };
            keys.iter().flat_map(longer).collect()
        });
    }
    out
}

/// The one value a 2d index keeps for another field: null, the value, or the
/// array of the values in order, equal ones once.
pub fn flat_value(doc: &Document, path: &str) -> Bson {
    let mut values = values_on_path(doc, path, true, false).0;
    values.sort_by(|a, b| crate::order::cmp(a, b));
    values.dedup_by(|a, b| crate::order::cmp(a, b).is_eq());
    match values.as_slice() {
        [] => Bson::Null,
        [one] => (*one).clone(),
        _ => Bson::Array(values.into_iter().cloned().collect()),
    }
}

/// For each field of a key pattern, whether it is held from high to low: a
/// negative number.
pub fn descending_fields(key: &Document) -> Vec<bool> {
    let negative = |v: &Bson| match v {
        Bson::Decimal128(d) => d.to_string().starts_with('-'),
        v => crate::geoindex::shapes::number(v).is_some_and(|n| n < 0.0),
    };
    key.values().map(negative).collect()
}
