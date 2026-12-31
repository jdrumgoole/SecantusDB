//! BSON values: their bytes, their order, and the key of a metaField value.

use std::cmp::Ordering;
use std::collections::HashMap;

use bson::spec::BinarySubtype;
use bson::{Bson, Document};

use super::number;

/// The type byte.
pub fn type_of(v: &Bson) -> u8 {
    v.element_type() as u8
}

/// The length of the bytes of a value, without type and name.
pub fn len(v: &Bson) -> usize {
    match v {
        Bson::Double(_) | Bson::DateTime(_) | Bson::Timestamp(_) | Bson::Int64(_) => 8,
        Bson::String(text) | Bson::JavaScriptCode(text) | Bson::Symbol(text) => text.len() + 5,
        Bson::Document(object) => len_of_document(object),
        Bson::Array(array) => {
            let digits = |i: usize| i.checked_ilog10().unwrap_or(0) as usize + 1;
            let items = array.iter().enumerate();
            5 + items.map(|(i, v)| 2 + digits(i) + len(v)).sum::<usize>()
        }
        Bson::Binary(binary) => {
            let again = if binary.subtype == BinarySubtype::BinaryOld {
                4
            } else {
                0
            };
            5 + again + binary.bytes.len()
        }
        Bson::ObjectId(_) => 12,
        Bson::Boolean(_) => 1,
        Bson::Null | Bson::Undefined | Bson::MinKey | Bson::MaxKey => 0,
        Bson::RegularExpression(regex) => regex.pattern.len() + regex.options.len() + 2,
        Bson::JavaScriptCodeWithScope(code) => {
            4 + 5 + code.code.len() + len_of_document(&code.scope)
        }
        Bson::Int32(_) => 4,
        Bson::Decimal128(_) => 16,
        Bson::DbPointer(_) => {
            let mut out = Vec::new();
            write(v, &mut out);
            out.len()
        }
    }
}

pub fn len_of_document(document: &Document) -> usize {
    let fields = document.iter();
    5 + fields
        .map(|(name, v)| 2 + name.len() + len(v))
        .sum::<usize>()
}

/// Appends the bytes of a value, without type and name.
pub fn write(v: &Bson, out: &mut Vec<u8>) {
    match v {
        Bson::Double(v) => out.extend_from_slice(&v.to_le_bytes()),
        Bson::DateTime(v) => out.extend_from_slice(&v.timestamp_millis().to_le_bytes()),
        Bson::Int64(v) => out.extend_from_slice(&v.to_le_bytes()),
        Bson::Int32(v) => out.extend_from_slice(&v.to_le_bytes()),
        Bson::Timestamp(v) => {
            out.extend_from_slice(&v.increment.to_le_bytes());
            out.extend_from_slice(&v.time.to_le_bytes());
        }
        Bson::String(text) | Bson::JavaScriptCode(text) | Bson::Symbol(text) => {
            write_text(text, out);
        }
        Bson::Document(object) => {
            write_fields(object.iter().map(|(name, v)| (name.as_str(), v)), out);
        }
        Bson::Array(array) => with_length(out, |out| {
            for (i, v) in array.iter().enumerate() {
                write_field(&i.to_string(), v, out);
            }
            out.push(0);
        }),
        Bson::Binary(binary) => {
            let old = binary.subtype == BinarySubtype::BinaryOld;
            let length = binary.bytes.len() as i32;
            let whole = if old { length + 4 } else { length };
            out.extend_from_slice(&whole.to_le_bytes());
            out.push(binary.subtype.into());
            if old {
                out.extend_from_slice(&length.to_le_bytes());
            }
            out.extend_from_slice(&binary.bytes);
        }
        Bson::ObjectId(id) => out.extend_from_slice(&id.bytes()),
        Bson::Boolean(v) => out.push((*v).into()),
        Bson::Null | Bson::Undefined | Bson::MinKey | Bson::MaxKey => {}
        Bson::RegularExpression(regex) => {
            for text in [&regex.pattern, &regex.options] {
                out.extend_from_slice(text.as_bytes());
                out.push(0);
            }
        }
        Bson::JavaScriptCodeWithScope(code) => with_length(out, |out| {
            write_text(&code.code, out);
            write_fields(code.scope.iter().map(|(name, v)| (name.as_str(), v)), out);
        }),
        Bson::Decimal128(v) => out.extend_from_slice(&v.bytes()),
        // Its parts are not public. A document around it has 4 bytes of length, a type and a name before it.
        Bson::DbPointer(_) => {
            let around = Document::from_iter([(String::new(), v.clone())]);
            let bytes = crate::bsondoc::to_vec(&around).unwrap_or_default();
            out.extend_from_slice(bytes.get(6..bytes.len().max(7) - 1).unwrap_or_default());
        }
    }
}

fn with_length(out: &mut Vec<u8>, write: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend_from_slice(&[0; 4]);
    write(out);
    let length = (out.len() - start) as i32;
    out[start..start + 4].copy_from_slice(&length.to_le_bytes());
}

fn write_text(text: &str, out: &mut Vec<u8>) {
    out.extend_from_slice(&(text.len() as i32 + 1).to_le_bytes());
    out.extend_from_slice(text.as_bytes());
    out.push(0);
}

fn write_field(name: &str, v: &Bson, out: &mut Vec<u8>) {
    out.push(type_of(v));
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    write(v, out);
}

fn write_fields<'a>(fields: impl Iterator<Item = (&'a str, &'a Bson)>, out: &mut Vec<u8>) {
    with_length(out, |out| {
        for (name, v) in fields {
            write_field(name, v, out);
        }
        out.push(0);
    });
}

/// The value with the fields of every object in it sorted by name.
pub fn sorted(v: &Bson) -> Bson {
    match v {
        Bson::Document(object) => {
            let mut fields: Vec<_> = object.iter().collect();
            fields.sort_unstable_by_key(|(name, _)| *name);
            let fields = fields.into_iter();
            Bson::Document(fields.map(|(name, v)| (name.clone(), sorted(v))).collect())
        }
        Bson::Array(array) => Bson::Array(array.iter().map(sorted).collect()),
        _ => v.clone(),
    }
}

/// Type and bytes of the sorted value: equal for measurements of one series. Empty when it is missing.
pub fn series_key(meta: Option<&Bson>) -> Vec<u8> {
    let Some(meta) = meta else {
        return Vec::new();
    };
    let mut key = vec![type_of(meta)];
    match meta {
        Bson::Document(_) | Bson::Array(_) => write(&sorted(meta), &mut key),
        _ => write(meta, &mut key),
    }
    key
}

/// A type, with all numbers as one.
fn class(v: &Bson) -> u8 {
    match v {
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_) => 1,
        _ => type_of(v),
    }
}

/// Whether two values of one field, or of a field inside it, differ in their class.
pub fn conflict(seen: &Bson, new: &Bson) -> bool {
    match (seen, new) {
        (Bson::Document(seen), Bson::Document(new)) => new
            .iter()
            .any(|(name, v)| seen.get(name).is_some_and(|seen| conflict(seen, v))),
        (Bson::Array(seen), Bson::Array(new)) => {
            seen.iter().zip(new).any(|(seen, v)| conflict(seen, v))
        }
        _ => class(seen) != class(new),
    }
}

/// Which of two values a merge keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    Least,
    Greatest,
}

/// Merges `new` into `kept`: objects field by field, arrays position by position. Of equal values the first
/// stays.
pub fn merge(kept: &mut Bson, new: &Bson, keep: Keep) {
    match (&mut *kept, new) {
        (Bson::Document(kept), Bson::Document(new)) => merge_fields(kept, new.iter(), keep),
        (Bson::Array(kept), Bson::Array(new)) => {
            for (kept, v) in kept.iter_mut().zip(new) {
                merge(kept, v, keep);
            }
            let more = new.iter().skip(kept.len()).cloned();
            kept.extend(more);
        }
        (old, new) => {
            let wanted = match keep {
                Keep::Least => Ordering::Less,
                Keep::Greatest => Ordering::Greater,
            };
            if compare(new, old) == wanted {
                *kept = new.clone();
            }
        }
    }
}

/// A new name comes right after the name that stands before it in `new`, or first.
///
/// Linear in the number of fields: a field is found through an index rather
/// than by a scan, and the new names are spliced in by one rebuild rather than
/// by a shift for each (which made a measurement of many fields take time
/// squared in their number).
pub fn merge_fields<'a>(
    kept: &mut Document,
    new: impl Iterator<Item = (&'a String, &'a Bson)>,
    keep: Keep,
) {
    let mut fields: Vec<(String, Bson)> = std::mem::take(kept).into_iter().collect();
    let index: HashMap<String, usize> = fields
        .iter()
        .enumerate()
        .map(|(at, (name, _))| (name.clone(), at))
        .collect();
    // Each new name with the name before it in `new` (`None` for the first),
    // keyed by that predecessor so it can be spliced in right after it.
    let mut after: HashMap<Option<String>, (&'a String, &'a Bson)> = HashMap::new();
    let mut before: Option<String> = None;
    for (name, v) in new {
        match index.get(name.as_str()) {
            Some(&at) => merge(&mut fields[at].1, v, keep),
            None => {
                after.insert(before.clone(), (name, v));
            }
        }
        before = Some(name.clone());
    }
    if after.is_empty() {
        *kept = fields.into_iter().collect();
        return;
    }
    let mut result: Vec<(String, Bson)> = Vec::with_capacity(fields.len() + after.len());
    // Push a new name and the chain of new names anchored to it.
    let mut chain = |result: &mut Vec<(String, Bson)>, mut anchor: Option<String>| {
        while let Some((name, v)) = after.remove(&anchor) {
            result.push((name.clone(), v.clone()));
            anchor = Some(name.clone());
        }
    };
    chain(&mut result, None);
    for (name, value) in fields {
        let key = name.clone();
        result.push((name, value));
        chain(&mut result, Some(key));
    }
    *kept = result.into_iter().collect();
}

/// Makes `stored` equal to `new`, which has all of its names and positions. New names go to the end.
pub fn bring_to(stored: &mut Bson, new: &Bson) {
    match (&mut *stored, new) {
        (Bson::Document(stored), Bson::Document(new)) => bring_fields_to(stored, new),
        (Bson::Array(stored), Bson::Array(new)) => {
            for (stored, v) in stored.iter_mut().zip(new) {
                bring_to(stored, v);
            }
            let more = new.iter().skip(stored.len()).cloned();
            stored.extend(more);
        }
        (old, new) => {
            if *old != *new {
                *stored = new.clone();
            }
        }
    }
}

pub fn bring_fields_to(stored: &mut Document, new: &Document) {
    // Linear in the number of fields: each stored field is found through an
    // index rather than by a scan (a scan per field made a measurement of many
    // fields take time squared in their number).
    let mut fields: Vec<(String, Bson)> = std::mem::take(stored).into_iter().collect();
    let index: HashMap<String, usize> = fields
        .iter()
        .enumerate()
        .map(|(at, (name, _))| (name.clone(), at))
        .collect();
    for (name, v) in new {
        match index.get(name.as_str()) {
            Some(&at) => bring_to(&mut fields[at].1, v),
            None => fields.push((name.clone(), v.clone())),
        }
    }
    *stored = fields.into_iter().collect();
}

/// The place of a type in the order of BSON types.
fn rank(v: &Bson) -> u8 {
    match v {
        Bson::MinKey => 0,
        Bson::Undefined => 1,
        Bson::Null => 2,
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_) => 3,
        Bson::String(_) | Bson::Symbol(_) => 4,
        Bson::Document(_) => 5,
        Bson::Array(_) => 6,
        Bson::Binary(_) => 7,
        Bson::ObjectId(_) => 8,
        Bson::Boolean(_) => 9,
        Bson::DateTime(_) => 10,
        Bson::Timestamp(_) => 11,
        Bson::RegularExpression(_) => 12,
        Bson::DbPointer(_) => 13,
        Bson::JavaScriptCode(_) => 14,
        Bson::JavaScriptCodeWithScope(_) => 15,
        Bson::MaxKey => 16,
    }
}

/// The order of values as `find` has it: numbers by value whatever their type.
pub fn compare(a: &Bson, b: &Bson) -> Ordering {
    match (a, b) {
        // Two strings compare by the active collation (the collection's, during
        // an insert) as `mongod` computes a bucket's string min/max; otherwise
        // by code point.
        (Bson::String(a) | Bson::Symbol(a), Bson::String(b) | Bson::Symbol(b)) => {
            crate::collation::active_compare(a, b)
        }
        (Bson::JavaScriptCode(a), Bson::JavaScriptCode(b)) => a.cmp(b),
        (Bson::Document(a), Bson::Document(b)) => compare_documents(a, b),
        (Bson::Array(a), Bson::Array(b)) => {
            let pairs = a.iter().zip(b).map(|(a, b)| compare(a, b));
            first_difference(pairs).then(a.len().cmp(&b.len()))
        }
        (Bson::Binary(a), Bson::Binary(b)) => {
            let key = |v: &bson::Binary| (v.bytes.len(), u8::from(v.subtype));
            key(a).cmp(&key(b)).then_with(|| a.bytes.cmp(&b.bytes))
        }
        (Bson::ObjectId(a), Bson::ObjectId(b)) => a.cmp(b),
        (Bson::Boolean(a), Bson::Boolean(b)) => a.cmp(b),
        (Bson::DateTime(a), Bson::DateTime(b)) => a.cmp(b),
        (Bson::Timestamp(a), Bson::Timestamp(b)) => {
            (a.time, a.increment).cmp(&(b.time, b.increment))
        }
        (Bson::RegularExpression(a), Bson::RegularExpression(b)) => {
            (&a.pattern, &a.options).cmp(&(&b.pattern, &b.options))
        }
        (Bson::JavaScriptCodeWithScope(a), Bson::JavaScriptCodeWithScope(b)) => {
            let code = a.code.cmp(&b.code);
            code.then_with(|| compare_documents(&a.scope, &b.scope))
        }
        (Bson::DbPointer(_), Bson::DbPointer(_)) => series_key(Some(a)).cmp(&series_key(Some(b))),
        _ => number::compare(a, b).unwrap_or_else(|| rank(a).cmp(&rank(b))),
    }
}

fn compare_documents(a: &Document, b: &Document) -> Ordering {
    let pairs = a.iter().zip(b).map(|((a_name, a), (b_name, b))| {
        let ranks = rank(a).cmp(&rank(b));
        ranks
            .then_with(|| a_name.cmp(b_name))
            .then_with(|| compare(a, b))
    });
    first_difference(pairs).then(a.len().cmp(&b.len()))
}

fn first_difference(mut orders: impl Iterator<Item = Ordering>) -> Ordering {
    orders.find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
}

/// Whether the stored metaField value is one that `find` takes for `wanted`, where `None` looks only for
/// missing. A regular expression is not run: any text passes.
pub fn found_by(wanted: Option<&Bson>, stored: Option<&Bson>) -> bool {
    let Some(wanted) = wanted else {
        return stored.is_none();
    };
    let Some(stored) = stored else {
        return *wanted == Bson::Null;
    };
    let one = |stored: &Bson| {
        let text = matches!(stored, Bson::String(_) | Bson::Symbol(_));
        let by_regex = text && matches!(wanted, Bson::RegularExpression(_));
        by_regex || compare(wanted, stored).is_eq()
    };
    one(stored) || matches!(stored, Bson::Array(items) if items.iter().any(one))
}

#[cfg(test)]
mod tests {
    use bson::oid::ObjectId;
    use bson::{bson, doc, Binary, JavaScriptCodeWithScope, Regex, Timestamp};

    use super::*;

    fn one_of_each() -> Document {
        let pointer = [
            &[37, 0, 0, 0, 0x0c, b'p', 0, 4, 0, 0, 0, b'a', b'.', b'b', 0][..],
            &[7; 12],
            &[0x0a, b'n', 0, 0x10, b'i', 0, 1, 0, 0, 0, 0][..],
        ]
        .concat();
        let mut length = pointer.clone();
        length[0] = pointer.len() as u8;
        let pointer = crate::bsondoc::from_bytes(length.as_slice()).unwrap();
        let old = Binary {
            subtype: BinarySubtype::BinaryOld,
            bytes: vec![1, 2],
        };
        let code = JavaScriptCodeWithScope {
            code: "f".into(),
            scope: doc! {"a": 1},
        };
        doc! {
            "a": 1, "b": 1i64, "c": 1.5, "d": "text", "e": {"x": [1, "ä", {}], "": {}}, "f": Bson::Null,
            "g": Binary { subtype: BinarySubtype::Uuid, bytes: vec![1; 16] }, "h": old, "i": true,
            "j": ObjectId::from_bytes([3; 12]), "k": bson::DateTime::from_millis(-5),
            "l": Timestamp { time: 7, increment: 9 }, "m": Bson::MinKey, "n": Bson::MaxKey,
            "o": Regex { pattern: "a.".into(), options: "i".into() }, "p": Bson::JavaScriptCode("g".into()),
            "q": code, "r": Bson::Symbol("s".into()), "s": Bson::Undefined, "t": pointer.get("p").unwrap(),
            "u": "12.50".parse::<bson::Decimal128>().unwrap(), "v": (0..11).collect::<Vec<i32>>(),
        }
    }

    #[test]
    fn bytes_are_those_of_the_crate() {
        let document = one_of_each();
        let mut out = Vec::new();
        write(&Bson::Document(document.clone()), &mut out);
        assert_eq!(out, bson::to_vec(&document).unwrap());
        assert_eq!(out.len(), len_of_document(&document));
        for (name, v) in &document {
            let mut out = Vec::new();
            write(v, &mut out);
            assert_eq!(out.len(), len(v), "{name}");
        }
    }

    #[test]
    fn keys_of_series() {
        let key = |v: Bson| series_key(Some(&v));
        assert_eq!(
            key(bson!({"a": 1, "b": [{"d": 1, "c": 2}]})),
            key(bson!({"b": [{"c": 2, "d": 1}], "a": 1}))
        );
        let all = [
            bson!(1),
            bson!(1i64),
            bson!(1.0),
            bson!(0.0),
            bson!(-0.0),
            bson!([1, 2]),
            bson!([2, 1]),
            Bson::Null,
        ];
        for (i, a) in all.iter().enumerate() {
            assert!(all[i + 1..]
                .iter()
                .all(|b| key(a.clone()) != key(b.clone())));
            assert_ne!(key(a.clone()), series_key(None));
        }
    }

    #[test]
    fn merged_values() {
        let merged = |a: Bson, b: Bson, keep| {
            let mut kept = a;
            merge(&mut kept, &b, keep);
            kept
        };
        let (a, b) = (bson!({"a": 1, "b": 5}), bson!({"b": 1, "c": 2, "a": 7}));
        assert_eq!(
            merged(a.clone(), b.clone(), Keep::Least),
            bson!({"a": 1, "b": 1, "c": 2})
        );
        assert_eq!(
            merged(a, b, Keep::Greatest),
            bson!({"a": 7, "b": 5, "c": 2})
        );
        let (a, b) = (bson!([1, 9]), bson!([3, 2, 4]));
        assert_eq!(merged(a, b, Keep::Greatest), bson!([3, 9, 4]));
        assert_eq!(merged(bson!(1), bson!(1.0), Keep::Greatest), bson!(1));
    }

    #[test]
    fn conflicts() {
        assert!(!conflict(&bson!({"a": 1}), &bson!({"b": "x", "a": 1.5})));
        assert!(conflict(&bson!({"a": [1, 2]}), &bson!({"a": [1, "x"]})));
        assert!(!conflict(&bson!([1]), &bson!([1, "x"])));
        assert!(conflict(&Bson::Null, &bson!(1)));
        assert!(conflict(&bson!({}), &bson!([])));
    }

    #[test]
    fn what_find_takes() {
        let regex = Bson::RegularExpression(Regex {
            pattern: "a".into(),
            options: String::new(),
        });
        assert!(found_by(Some(&bson!(1)), Some(&bson!(1.0))));
        assert!(found_by(Some(&bson!(1)), Some(&bson!([2, 1]))));
        assert!(found_by(Some(&Bson::Null), None));
        assert!(!found_by(None, Some(&Bson::Null)));
        assert!(found_by(Some(&regex), Some(&bson!("a"))));
        assert!(!found_by(Some(&regex), Some(&bson!(1))));
        assert!(!found_by(
            Some(&bson!({"a": 1, "b": 1})),
            Some(&bson!({"b": 1, "a": 1}))
        ));
    }
}
