//! `$fill`, as the stages mongod 8.2.11 parses it into (measured 2026-12-29):
//! a `$setWindowFields` of the outputs a `method` fills, then an `$addFields`
//! of `$ifNull`s for those a `value` does.

use bson::{doc, Bson, Document};

use crate::aggregate::add_fields_one;
use crate::fallback::Fallback;
use crate::vars::Vars;

type R<T> = Result<T, Fallback>;

/// The `$setWindowFields` that fills the outputs with a `method`, `None` when
/// there are none: its `partitionBy` (a `partitionByFields` as the object of
/// those paths) and its `sortBy`.
pub fn window(spec: &Document) -> Option<Document> {
    let mut output = Document::new();
    for (field, how) in spec.get_document("output").ok()? {
        let function = match how.as_document()?.get("method").and_then(Bson::as_str) {
            Some("linear") => "$linearFill",
            Some(_) => "$locf",
            None => continue,
        };
        output.insert(field, doc! { function: format!("${field}") });
    }
    if output.is_empty() {
        return None;
    }
    let mut window = Document::new();
    if let Some(by) = spec.get("partitionBy") {
        window.insert("partitionBy", by.clone());
    } else if let Ok(fields) = spec.get_array("partitionByFields") {
        let mut by = Document::new();
        for field in fields {
            let field = field.as_str()?;
            crate::paths::set_path(&mut by, field, format!("${field}").into()).ok()?;
        }
        window.insert("partitionBy", by);
    }
    // A null one is none (measured 8.2.11, 2026-12-29).
    if let Some(by) = spec.get("sortBy").filter(|by| **by != Bson::Null) {
        window.insert("sortBy", by.clone());
    }
    window.insert("output", output);
    Some(window)
}

/// The `$addFields` that fills the outputs with a `value`, `None` when there
/// are none.
pub fn values(spec: &Document) -> Option<Document> {
    let mut out = Document::new();
    for (field, how) in spec.get_document("output").ok()? {
        if let Some(value) = how.as_document()?.get("value") {
            out.insert(
                field,
                doc! { "$ifNull": [format!("${field}"), value.clone()] },
            );
        }
    }
    (!out.is_empty()).then_some(out)
}

/// `$fill {partitionBy?, partitionByFields?, sortBy?, output}`.
pub fn fill_stage(spec: &Bson, docs: Vec<Document>, vars: &Vars) -> R<Vec<Document>> {
    let spec = spec.as_document().ok_or(Fallback::Defer)?;
    let (window, values) = (window(spec), values(spec));
    if window.is_none() && values.is_none() {
        return Err(Fallback::Defer);
    }
    let docs = match window {
        Some(w) => crate::windowfields::set_window_fields_stage(&Bson::Document(w), docs, vars)?,
        None => docs,
    };
    match values {
        Some(fields) => docs
            .into_iter()
            .map(|d| add_fields_one(d, &fields, vars))
            .collect(),
        None => Ok(docs),
    }
}
