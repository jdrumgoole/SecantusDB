//! `$fill` (5.3+): missing and null fields filled with a value, with the
//! last one seen (`locf`), or along a line between two (`linear`).
//!
//! mongod has no such stage: it parses a `$fill` into a `$setWindowFields`
//! of its methods (`$locf` and `$linearFill`, over the partition and the
//! sort) and then an `$addFields` of its values, each an `$ifNull` of the
//! field. So does this: what the two stages do, refuse and order by is what
//! a `$fill` does (measured 8.2.11, 2027-01-02).

use bson::{doc, Bson, Document};

use crate::fallback::Fallback;
use crate::vars::Vars;

/// The `$setWindowFields` a `$fill`'s methods are, when it has any, and the
/// `$addFields` its values are. A `$fill` of values only sorts nothing and
/// partitions nothing, and an output that names neither does nothing.
pub fn fill_stages(spec: &Document) -> (Option<Document>, Option<Document>) {
    let mut methods = Document::new();
    let mut values = Document::new();
    for (field, how) in spec.get_document("output").into_iter().flatten() {
        let Some(how) = how.as_document() else {
            continue;
        };
        let path = format!("${field}");
        if let Some(value) = how.get("value") {
            values.insert(field.clone(), doc! { "$ifNull": [path, value.clone()] });
        } else if let Ok(method) = how.get_str("method") {
            let op = if method == "linear" {
                "$linearFill"
            } else {
                "$locf"
            };
            methods.insert(field.clone(), doc! { op: path });
        }
    }
    let window = (!methods.is_empty()).then(|| {
        let mut window = Document::new();
        match spec.get("partitionBy") {
            Some(Bson::Null) | None => {
                if let Ok(fields) = spec.get_array("partitionByFields") {
                    let mut by = Document::new();
                    for field in fields.iter().filter_map(Bson::as_str) {
                        nest(&mut by, field, &format!("${field}"));
                    }
                    window.insert("partitionBy", by);
                }
            }
            Some(by) => {
                window.insert("partitionBy", by.clone());
            }
        }
        if let Some(sort_by) = spec.get("sortBy").filter(|by| **by != Bson::Null) {
            window.insert("sortBy", sort_by.clone());
        }
        window.insert("output", methods);
        window
    });
    (window, (!values.is_empty()).then_some(values))
}

/// `path` set to `value` in `out`, a document for each part of it.
fn nest(out: &mut Document, path: &str, value: &str) {
    match path.split_once('.') {
        None => {
            out.insert(path, value);
        }
        Some((head, rest)) => {
            if !matches!(out.get(head), Some(Bson::Document(_))) {
                out.insert(head, Document::new());
            }
            if let Some(Bson::Document(inner)) = out.get_mut(head) {
                nest(inner, rest, value);
            }
        }
    }
}

/// What a `$fill`'s own parse refuses: each output field in order, then both
/// partitions at once (measured 8.2.11, 2027-01-02).
pub fn fill_refusal(spec: &Document) -> Option<(i32, String)> {
    for (_, how) in spec.get_document("output").into_iter().flatten() {
        let Some(how) = how.as_document() else {
            return Some((
                6050200,
                "Each fill output specification must be an object with exactly one field".into(),
            ));
        };
        if let Some(field) = how
            .keys()
            .find(|k| !matches!(k.as_str(), "method" | "value"))
        {
            return Some((
                40415,
                format!("BSON field '$fill.{field}' is an unknown field."),
            ));
        }
        let method = how.get("method").filter(|m| **m != Bson::Null);
        if method.is_some() && how.contains_key("value") {
            return Some((
                6050201,
                "Each fill output specification must have exactly one of 'method' or 'value' \
                 fields, not both"
                    .into(),
            ));
        }
        if method.is_some_and(|m| !matches!(m.as_str(), Some("locf" | "linear"))) {
            return Some((6050202, "Method must be either locf or linear".into()));
        }
    }
    let given = |field: &str| !matches!(spec.get(field), None | Some(Bson::Null));
    (given("partitionBy") && given("partitionByFields")).then(|| {
        (
            6050204,
            "Maximum one of 'partitionBy' and 'partitionByFields can be specified in '$fill'"
                .into(),
        )
    })
}

/// A `$fill`, as the stages it is.
pub fn fill_stage(
    spec: &Bson,
    docs: Vec<Document>,
    vars: &Vars,
) -> Result<Vec<Document>, Fallback> {
    let spec = spec.as_document().ok_or(Fallback::Defer)?;
    if let Some((code, message)) = fill_refusal(spec) {
        return Err(Fallback::mongo(code, message));
    }
    let (window, values) = fill_stages(spec);
    let docs = match window {
        Some(window) => {
            crate::windowfields::set_window_fields_stage(&Bson::Document(window), docs, vars)?
        }
        None => docs,
    };
    match values {
        Some(values) => crate::aggregate::add_fields_stage(docs, &values, vars),
        None => Ok(docs),
    }
}
