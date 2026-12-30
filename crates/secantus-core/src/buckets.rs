//! What a document must hold to be stored among a time-series collection's
//! buckets, whoever writes it.

use std::cmp::Ordering;

use bson::spec::{BinarySubtype, ElementType};
use bson::{doc, Bson, Document};

use crate::bsoncolumn;

/// What keeps mongod from storing `doc` as a bucket: it keys one by
/// `control.min.<time>` as well as its `_id` (measured 8.2.11, 2026-12-29).
/// A document that passes the buckets' validator has that date;
/// `bypassDocumentValidation` lets others come this far. mongod's code and
/// message, or `None` for a document it stores.
pub fn key_problem(doc: &Document, time: &str) -> Option<(i32, &'static str)> {
    let Ok(control) = doc.get_document("control") else {
        return Some((
            6781400,
            "Time series bucket document is missing 'control' field",
        ));
    };
    let Ok(min) = control.get_document("min") else {
        return Some((
            6781401,
            "Time series bucket document is missing 'control.min' field",
        ));
    };
    match min.get(time) {
        Some(Bson::DateTime(_)) => None,
        _ => Some((
            6781402,
            "Time series bucket document does not have a valid min time element",
        )),
    }
}

/// `v` with the keys of every document in it sorted, as `mongod` keeps a
/// meta value: `{b: 1, a: 2}` and `{a: 2, b: 1}` are one series.
pub fn sorted_keys(v: &Bson) -> Bson {
    match v {
        Bson::Document(d) => {
            let mut keys: Vec<&String> = d.keys().collect();
            keys.sort();
            let mut out = Document::new();
            for k in keys {
                out.insert(k.clone(), sorted_keys(&d[k]));
            }
            Bson::Document(out)
        }
        Bson::Array(a) => Bson::Array(a.iter().map(sorted_keys).collect()),
        other => other.clone(),
    }
}

/// Fold `v` into a bucket's running minimum (or maximum) for one field.
/// Documents fold field by field and arrays element by element, as `mongod`
/// computes `control.min` / `control.max`; anything else is compared whole.
pub fn fold(acc: Option<Bson>, v: &Bson, want_max: bool) -> Bson {
    let Some(acc) = acc else {
        return v.clone();
    };
    match (acc, v) {
        (Bson::Document(mut a), Bson::Document(b)) => {
            for (k, bv) in b {
                // A field keeps the place it first came in.
                match a.get_mut(k) {
                    Some(slot) => {
                        let held = std::mem::replace(slot, Bson::Null);
                        *slot = fold(Some(held), bv, want_max);
                    }
                    None => {
                        a.insert(k.clone(), bv.clone());
                    }
                }
            }
            Bson::Document(a)
        }
        (Bson::Array(a), Bson::Array(b)) => {
            let mut a = a.into_iter();
            let mut out = Vec::new();
            for bv in b {
                out.push(fold(a.next(), bv, want_max));
            }
            out.extend(a);
            Bson::Array(out)
        }
        (acc, v) => {
            let wanted = if want_max {
                Ordering::Greater
            } else {
                Ordering::Less
            };
            if crate::order::cmp(v, &acc) == wanted {
                v.clone()
            } else {
                acc
            }
        }
    }
}

/// The key of the document that stands for a bucket collection's validator:
/// `mongod`'s strict bucket validation ([`inconsistency`]) with the
/// collection's bucketing in it. Not a validator a client can give.
const STRICT: &str = "$_secantusBucketConsistency";

/// The validator that holds a bucket to its own contents. `collation` is the
/// collection's default, which orders the values.
pub fn strict_validator(
    time: &str,
    rounding_ms: i64,
    span_ms: i64,
    collation: Option<&Document>,
) -> Document {
    let mut spec = doc! { "time": time, "rounding": rounding_ms, "span": span_ms };
    if let Some(c) = collation {
        spec.insert("collation", c.clone());
    }
    doc! { STRICT: spec }
}

/// Whether `validator` is [`strict_validator`]'s.
pub fn is_strict(validator: &Document) -> bool {
    validator.contains_key(STRICT)
}

/// How a value prints in a refusal: `BSONElement::toString` without its name.
pub type Printer<'a> = &'a dyn Fn(&Bson) -> String;

/// What `validator` finds wrong with the bucket `doc`: `None` when it is not
/// [`strict_validator`]'s, `Some(None)` for a consistent bucket.
pub fn strict_verdict(
    validator: &Document,
    doc: &Document,
    print: Printer<'_>,
) -> Option<Option<String>> {
    let spec = validator.get_document(STRICT).ok()?;
    let rules = Rules {
        time: spec.get_str("time").unwrap_or_default(),
        rounding_ms: spec.get_i64("rounding").unwrap_or(1).max(1),
        span_ms: spec.get_i64("span").unwrap_or(i64::MAX),
        print,
    };
    let collation = spec
        .get_document("collation")
        .ok()
        .and_then(crate::collation::parse);
    let _active = crate::collation::activate(collation.as_ref());
    Some(rules.check(doc).err().map(|(name, why)| {
        let id = match doc.get("_id") {
            Some(Bson::ObjectId(id)) => id.to_hex(),
            _ => "0".repeat(24),
        };
        format!("{name}: Bucket _id: {id} :: caused by :: {why}")
    }))
}

/// A refusal: the error's name and its message.
type Refusal = (String, String);

fn bad(why: String) -> Refusal {
    ("BadValue".to_string(), why)
}

fn type_name(v: Option<&Bson>) -> &'static str {
    match v {
        None => "missing",
        Some(Bson::Double(_)) => "double",
        Some(Bson::String(_)) => "string",
        Some(Bson::Document(_)) => "object",
        Some(Bson::Array(_)) => "array",
        Some(Bson::Binary(_)) => "binData",
        Some(Bson::Undefined) => "undefined",
        Some(Bson::ObjectId(_)) => "objectId",
        Some(Bson::Boolean(_)) => "bool",
        Some(Bson::DateTime(_)) => "date",
        Some(Bson::Null) => "null",
        Some(Bson::RegularExpression(_)) => "regex",
        Some(Bson::DbPointer(_)) => "dbPointer",
        Some(Bson::JavaScriptCode(_)) => "javascript",
        Some(Bson::Symbol(_)) => "symbol",
        Some(Bson::JavaScriptCodeWithScope(_)) => "javascriptWithScope",
        Some(Bson::Int32(_)) => "int",
        Some(Bson::Timestamp(_)) => "timestamp",
        Some(Bson::Int64(_)) => "long",
        Some(Bson::Decimal128(_)) => "decimal",
        Some(Bson::MinKey) => "minKey",
        Some(Bson::MaxKey) => "maxKey",
    }
}

/// `BSONElement::chk`: the element is not of the type asked for.
fn wrong_type(name: &str, v: Option<&Bson>, wanted: &str) -> Refusal {
    let why = match v {
        None => format!("field not found, expected type {wanted}"),
        Some(_) => format!("wrong type for field ({name}) {} != {wanted}", type_name(v)),
    };
    ("Location13111".to_string(), why)
}

/// `BSONElement::Date`.
fn date(name: &str, v: Option<&Bson>) -> Result<i64, Refusal> {
    match v {
        Some(Bson::DateTime(t)) => Ok(t.timestamp_millis()),
        _ => Err(wrong_type(name, v, "date")),
    }
}

/// `BSONElement::Obj`: the fields of a document, or of an array by position.
fn fields(name: &str, v: Option<&Bson>) -> Result<Vec<(String, Bson)>, Refusal> {
    match v {
        Some(Bson::Document(d)) => Ok(d.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
        Some(Bson::Array(a)) => Ok(a
            .iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v.clone()))
            .collect()),
        _ => {
            let name = if v.is_some() { name } else { "" };
            Err((
                "Location10065".to_string(),
                format!("invalid parameter: expected an object ({name})"),
            ))
        }
    }
}

fn get<'a>(fields: &'a [(String, Bson)], name: &str) -> Option<&'a Bson> {
    fields.iter().find(|(k, _)| k == name).map(|(_, v)| v)
}

/// `BSONElement::numberInt`, as `mongod`'s x86-64 build converts a double
/// that is not an int.
fn number_int(v: Option<&Bson>) -> i32 {
    let of_double = |d: f64| {
        let whole = d.trunc();
        if whole >= f64::from(i32::MIN) && whole <= f64::from(i32::MAX) {
            whole as i32
        } else {
            i32::MIN
        }
    };
    match v {
        Some(Bson::Int32(n)) => *n,
        Some(Bson::Int64(n)) => *n as i32,
        Some(Bson::Double(d)) => of_double(*d),
        Some(Bson::Decimal128(d)) => d.to_string().parse::<f64>().map_or(0, |d| d as i32),
        _ => 0,
    }
}

/// `BSONElement::safeNumberInt`: a number outside an int's range is the
/// nearest int, a NaN 0.
fn safe_number_int(v: Option<&Bson>) -> i32 {
    match v {
        Some(Bson::Int64(n)) => (*n).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        Some(Bson::Double(d)) => *d as i32,
        other => number_int(other),
    }
}

/// The int a measurement's key names (`std::from_chars`), `i32::MIN` for a
/// key that is not one.
fn index_of(key: &str) -> i32 {
    if key.starts_with('+') {
        return i32::MIN;
    }
    key.parse().unwrap_or(i32::MIN)
}

/// The lowest and highest of a column's values.
struct Bounds {
    min: Option<Bson>,
    max: Option<Bson>,
}

impl Bounds {
    /// `MinMax`: documents field by field, arrays element by element.
    fn merged<'a>(values: impl Iterator<Item = &'a Bson>) -> Bounds {
        let mut out = Bounds {
            min: None,
            max: None,
        };
        for v in values {
            out.min = Some(fold(out.min.take(), v, false));
            out.max = Some(fold(out.max.take(), v, true));
        }
        out
    }

    /// `bsoncolumn::minmax`: every value compared whole.
    fn whole(values: &[Bson]) -> Bounds {
        let pick = |wanted: Ordering| {
            values
                .iter()
                .fold(None, |held: Option<&Bson>, v| match held {
                    Some(h) if crate::order::cmp(v, h) != wanted => Some(h),
                    _ => Some(v),
                })
        };
        Bounds {
            min: pick(Ordering::Less).cloned(),
            max: pick(Ordering::Greater).cloned(),
        }
    }
}

/// Equal but for the order of the fields.
fn same(a: Option<&Bson>, b: &Bson) -> bool {
    a.is_some_and(|a| crate::order::cmp(&sorted_keys(a), &sorted_keys(b)) == Ordering::Equal)
}

/// What a bucket is held to, and how its values print.
struct Rules<'a> {
    time: &'a str,
    rounding_ms: i64,
    span_ms: i64,
    print: Printer<'a>,
}

impl Rules<'_> {
    /// `mongod` 8.2.12's `validateBucketConsistency` (SERVER-118985): the
    /// checks, their order and their messages (measured 8.2.12, 2026-12-29).
    /// `mongod` walks the data fields in the order of a hash table seeded at
    /// random; here they come in the document's order.
    fn check(&self, doc: &Document) -> Result<(), Refusal> {
        let id = match doc.get("_id") {
            Some(Bson::ObjectId(id)) => id,
            other => return Err(wrong_type("_id", other, "objectId")),
        };
        let control = fields("control", doc.get("control"))?;
        let data = fields("data", doc.get("data"))?;
        let min = fields("min", get(&control, "min"))?;
        let max = fields("max", get(&control, "max"))?;
        let version = match get(&control, "version") {
            v @ Some(Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)) => {
                number_int(v)
            }
            _ => i32::MIN,
        };
        if !(1..=3).contains(&version) {
            return Err(bad(format!(
                "Invalid value for 'control.version'. Expected 1, 2, or 3, but got {version}."
            )));
        }

        let low = date(self.time, get(&min, self.time))?;
        let seconds = i32::from_be_bytes(id.bytes()[..4].try_into().expect("four bytes"));
        let stamp = i64::from(seconds) * 1000;
        // A date an ObjectId cannot hold is not compared with one.
        let standard = (0..=0x7FFF_FFFF).contains(&low.div_euclid(1000));
        if low != stamp && standard {
            return Err(bad(format!(
                "Mismatch between the embedded timestamp {} in the time-series bucket '_id' \
                 field and the timestamp {} in 'control.min' field.",
                crate::logtime::log_timestamp(stamp),
                crate::logtime::log_timestamp(low)
            )));
        }
        let high = date(self.time, get(&max, self.time))?;
        let span = high.wrapping_sub(low);
        if span >= self.span_ms {
            return Err(bad(format!(
                "Time span of measurements in the bucket is too large. The difference between \
                 control.max and control.min is {span} ms, but the maximum allowed span is {} \
                 seconds.",
                self.span_ms / 1000
            )));
        }

        for part in [&data, &min, &max] {
            let mut seen = std::collections::HashSet::new();
            if let Some((name, _)) = part.iter().find(|(name, _)| !seen.insert(name)) {
                return Err(bad(format!("Duplicate field '{name}' detected in bucket.")));
            }
        }
        if data.len() != min.len() || min.len() != max.len() {
            return Err(bad(format!(
                "Mismatch between the number of time-series control fields and the number of \
                 data fields. Control had {} min fields and {} max fields, but observed data \
                 had {} fields.",
                min.len(),
                max.len(),
                data.len()
            )));
        }
        if version == 1 {
            self.uncompressed(&data, &min, &max)
        } else {
            let count = number_int(get(&control, "count"));
            if count != safe_number_int(get(&control, "count")) {
                return Err(bad(
                    "Unexpected control.count value, undefined integer representation".to_string(),
                ));
            }
            self.compressed(&data, &min, &max, count)
        }
    }

    fn bound<'b>(
        &self,
        bounds: &'b [(String, Bson)],
        which: &str,
        name: &str,
    ) -> Result<&'b Bson, Refusal> {
        get(bounds, name)
            .ok_or_else(|| bad(format!("Field '{name}' is missing from control.{which}")))
    }

    fn uncompressed(
        &self,
        data: &[(String, Bson)],
        min: &[(String, Bson)],
        max: &[(String, Bson)],
    ) -> Result<(), Refusal> {
        // mongod's own message says `control.max` for the data field.
        let times = self.bound(data, "max", self.time)?;
        let low = self.bound(min, "min", self.time)?;
        let high = self.bound(max, "max", self.time)?;
        let times = fields(self.time, Some(times))?;
        for (at, (key, _)) in times.iter().enumerate() {
            let index = index_of(key);
            if usize::try_from(index) != Ok(at) {
                return Err(bad(format!(
                    "Time-series time field '{key}' is not in consecutively increasing order. \
                     Got index '{index}' when '{at}' is expected."
                )));
            }
        }
        let bounds = Bounds::merged(times.iter().map(|(_, v)| v));
        self.times(self.time, &bounds, low, high, |v| self.object(self.time, v))?;

        for (name, column) in data {
            if name == self.time {
                continue;
            }
            let low = self.bound(min, "min", name)?;
            let high = self.bound(max, "max", name)?;
            let values = fields(name, Some(column))?;
            let mut previous = i32::MIN;
            for (key, _) in &values {
                let index = index_of(key);
                let wrong = if index <= previous {
                    "is not in increasing order"
                } else if usize::try_from(index).is_ok_and(|i| i > times.len()) {
                    "is out of range"
                } else if index < 0 {
                    "is negative or non-numerical"
                } else {
                    previous = index;
                    continue;
                };
                return Err(bad(format!(
                    "The index '{key}' in time-series bucket data field '{name}' {wrong}"
                )));
            }
            let bounds = Bounds::merged(values.iter().map(|(_, v)| v));
            self.objects(name, &bounds, low, high)?;
        }
        Ok(())
    }

    fn compressed(
        &self,
        data: &[(String, Bson)],
        min: &[(String, Bson)],
        max: &[(String, Bson)],
        count: i32,
    ) -> Result<(), Refusal> {
        for (name, column) in data {
            let low = self.bound(min, "min", name)?;
            let high = self.bound(max, "max", name)?;
            let is_time = name == self.time;
            let Bson::Binary(column) = column else {
                return Err(if is_time {
                    // mongod reads the time column as binary data unchecked.
                    (
                        "UnknownError".to_string(),
                        "assertion src/mongo/bson/bsonelement.h:658".to_string(),
                    )
                } else {
                    bad(format!(
                        "Invalid bucket data type. Expected binData, but got {}.",
                        column.element_type() as u8 as i8
                    ))
                });
            };
            if column.subtype != BinarySubtype::Column {
                return Err(bad(format!(
                    "Invalid bucket data binData subtype. Expected 7, but got {}.",
                    u8::from(column.subtype)
                )));
            }
            let (found, values) = column_values(&column.bytes)?;
            if i64::from(count) != i64::from(found as i32) {
                return Err(bad(format!(
                    "Incorrect column data count for field '{name}'. Expected {count}, but \
                     found {found}."
                )));
            }
            let nested = |v: &Bson| {
                matches!(
                    v.element_type(),
                    ElementType::EmbeddedDocument | ElementType::Array
                )
            };
            if is_time {
                let bounds = Bounds::whole(&values);
                self.times("", &bounds, low, high, |v| self.element("", v))?;
            } else if nested(low) || nested(high) {
                self.objects(name, &Bounds::merged(values.iter()), low, high)?;
            } else {
                let bounds = Bounds::whole(&values);
                for (which, held, given) in [("min", &bounds.min, low), ("max", &bounds.max, high)]
                {
                    if !same(held.as_ref(), given) {
                        return Err(self.differs(
                            name,
                            which,
                            self.element("", held.as_ref()),
                            self.element(name, Some(given)),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// The time column against its bounds: a delete can leave the first time
    /// later than `control.min`, and a time before 1970 can leave the last
    /// earlier than `control.max`.
    fn times(
        &self,
        name: &str,
        bounds: &Bounds,
        low: &Bson,
        high: &Bson,
        show: impl Fn(Option<&Bson>) -> String,
    ) -> Result<(), Refusal> {
        let first = date(name, bounds.min.as_ref())?;
        let round = |ms: i64| ms.div_euclid(self.rounding_ms);
        let low_ms = date(self.time, Some(low))?;
        let last = date(name, bounds.max.as_ref())?;
        let high_ms = date(self.time, Some(high))?;
        let ends = if first < 0 {
            high_ms >= last
        } else {
            high_ms == last
        };
        if round(first) >= round(low_ms) && ends {
            return Ok(());
        }
        Err(bad(format!(
            "Mismatch between time-series control and observed min or max for field {}. Control \
             had min {} and max {}, but observed data had min {} and max {}.",
            self.time,
            self.element(self.time, Some(low)),
            self.element(self.time, Some(high)),
            show(bounds.min.as_ref()),
            show(bounds.max.as_ref()),
        )))
    }

    /// A column's merged bounds against `control`'s, shown as documents.
    fn objects(&self, name: &str, bounds: &Bounds, low: &Bson, high: &Bson) -> Result<(), Refusal> {
        for (which, held, given) in [("min", &bounds.min, low), ("max", &bounds.max, high)] {
            if !same(held.as_ref(), given) {
                return Err(self.differs(
                    name,
                    which,
                    self.object(name, held.as_ref()),
                    self.object(name, Some(given)),
                ));
            }
        }
        Ok(())
    }

    /// mongod's message says "Data min" for the maximum too.
    fn differs(&self, name: &str, which: &str, held: String, given: String) -> Refusal {
        bad(format!(
            "Incorrect column data {which} for field '{name}'. Data min '{held}' is different \
             than control.{which} '{given}'."
        ))
    }

    fn element(&self, name: &str, v: Option<&Bson>) -> String {
        v.map_or_else(
            || "EOO".to_string(),
            |v| format!("{name}: {}", (self.print)(v)),
        )
    }

    fn object(&self, name: &str, v: Option<&Bson>) -> String {
        v.map_or_else(
            || "{}".to_string(),
            |v| format!("{{ {name}: {} }}", (self.print)(v)),
        )
    }
}

/// How many values a column stands for, those left out included, and the
/// values themselves. A few bytes can stand for millions of repeats, so a
/// value equal to the one before it is counted and not kept.
fn column_values(bytes: &[u8]) -> Result<(usize, Vec<Bson>), Refusal> {
    let undecodable = |e: bsoncolumn::DecodeError| match e.code {
        364 => ("InvalidBSONColumn".to_string(), e.message.to_string()),
        code => (format!("Location{code}"), e.message.to_string()),
    };
    let mut found = 0;
    let mut values = Vec::new();
    let mut last: Option<bsoncolumn::Value> = None;
    for v in bsoncolumn::Values::new(bytes).map_err(undecodable)? {
        found += 1;
        let Some(v) = v.map_err(undecodable)? else {
            continue;
        };
        if last.as_ref() == Some(&v) {
            continue;
        }
        values.push(v.to_bson().ok_or_else(|| {
            (
                "InvalidBSONColumn".to_string(),
                "Invalid BSON Column encoding".to_string(),
            )
        })?);
        last = Some(v);
    }
    Ok((found, values))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::{oid::ObjectId, DateTime};

    fn check(changes: impl FnOnce(&mut Document)) -> Option<Option<String>> {
        let at = 1_704_067_200_000_i64;
        let t = DateTime::from_millis(at);
        let mut id = [0_u8; 12];
        id[..4].copy_from_slice(&((at / 1000) as u32).to_be_bytes());
        let mut doc = doc! {
            "_id": ObjectId::from_bytes(id),
            "control": {"version": 1, "min": {"t": t, "x": 1}, "max": {"t": t, "x": 5}},
            "data": {"t": {"0": t, "1": t}, "x": {"0": 5, "1": 1}},
        };
        changes(&mut doc);
        strict_verdict(
            &strict_validator("t", 60_000, 3_600_000, None),
            &doc,
            &|v: &Bson| v.to_string(),
        )
    }

    #[test]
    fn a_bucket_is_held_to_its_contents() {
        assert_eq!(check(|_| ()), Some(None));
        let wrong = |path: &'static str, v: Bson| {
            check(move |d| {
                let control = d.get_document_mut("control").unwrap();
                control.get_document_mut(path).unwrap().insert("x", v);
            })
            .flatten()
        };
        assert!(wrong("min", Bson::Int32(0)).is_some());
        assert!(wrong("max", Bson::Int32(4)).is_some());
        assert!(wrong("max", Bson::Int32(5)).is_none());
    }

    #[test]
    fn another_validator_is_not_this_ones_to_judge() {
        assert_eq!(
            strict_verdict(&doc! {"x": 1}, &doc! {}, &|v: &Bson| v.to_string()),
            None
        );
    }

    #[test]
    fn a_folded_document_keeps_its_first_order() {
        let first = fold(None, &Bson::Document(doc! {"a": 3, "b": 2}), false);
        let both = fold(Some(first), &Bson::Document(doc! {"b": 5, "a": 1}), false);
        let Bson::Document(both) = both else {
            panic!("a document")
        };
        assert_eq!(
            both.into_iter().collect::<Vec<_>>(),
            [
                ("a".to_string(), Bson::Int32(1)),
                ("b".to_string(), Bson::Int32(2))
            ]
        );
    }
}
