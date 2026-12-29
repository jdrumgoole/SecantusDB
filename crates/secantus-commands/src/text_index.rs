//! A text index's spec: what `createIndexes` refuses in one, the form the
//! catalog keeps, and what it answers beside an index that exists.
//!
//! mongod keeps `{a: "text", b: 1}` as the key pattern `{_fts: "text",
//! _ftsx: 1, b: 1}`, its text fields in `weights` with the ones that option
//! names, and every option written out (measured 8.2.11, 2026-12-28).

use bson::{Bson, Document};
use secantus_core::fts::{is_text_key, Language, SCORE_FIELD, TERM_FIELD, WILDCARD};

use crate::argtypes::render_stage_value;

/// The options a text index has of its own, in the order they are added.
const TEXT_OPTIONS: [&str; 4] = [
    "weights",
    "default_language",
    "language_override",
    "textIndexVersion",
];

/// A number as mongod reads an option as an int: a fraction cut off, one out
/// of range the nearest there is.
fn int(v: &Bson) -> Option<i32> {
    match v {
        Bson::Int32(n) => Some(*n),
        Bson::Int64(n) => Some((*n).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32),
        Bson::Double(d) => Some(*d as i32),
        Bson::Decimal128(d) => Some(d.to_string().parse::<f64>().map_or(0, |d| d as i32)),
        _ => None,
    }
}

/// What mongod refuses in a weighted field's name.
fn field_problem(field: &str) -> Option<&'static str> {
    if field.is_empty() {
        return Some("weight cannot be on an empty field");
    }
    if field == WILDCARD {
        return None;
    }
    field.split('.').find_map(|part| {
        if part.is_empty() {
            Some("weight cannot have empty path component")
        } else if part.starts_with('$') {
            Some("weight cannot have path component with $ prefix")
        } else {
            None
        }
    })
}

/// The catalog's key pattern for a requested `key`, and the text fields it
/// names (none in the catalog's own form).
fn catalog_key(key: &Document) -> Result<(Document, Vec<String>), String> {
    if key.get_str(SCORE_FIELD) == Ok("text") {
        return Err("expecting _ftsx:1".into());
    }
    let mut out = Document::new();
    let mut fields = Vec::new();
    let mut entries = key.iter().peekable();
    let mut seen_text = false;
    while let Some((field, value)) = entries.next() {
        if value.as_str() != Some("text") {
            if field == TERM_FIELD || field == SCORE_FIELD {
                return Err("text index with reserved fields _fts/_ftsx not allowed".into());
            }
            if !int(value).is_some_and(|n| n == 1 || n == -1) {
                return Err("expected value 1 or -1 for non-text key in compound index".into());
            }
            out.insert(field.clone(), value.clone());
            continue;
        }
        if seen_text {
            return Err("'text' fields in index must all be adjacent".into());
        }
        seen_text = true;
        // As it was written, `1.0` and all.
        let mut written = Bson::Int32(1);
        if field == TERM_FIELD {
            match entries.next() {
                Some((next, score)) if next == SCORE_FIELD => {
                    if secantus_core::order::cmp(score, &Bson::Int32(1)).is_ne() {
                        return Err("expecting _ftsx:1".into());
                    }
                    written = score.clone();
                }
                _ => return Err("expected _ftsx after _fts".into()),
            }
        } else {
            fields.push(field.clone());
            while let Some((next, _)) = entries.next_if(|(_, v)| v.as_str() == Some("text")) {
                fields.push(next.clone());
            }
        }
        out.insert(TERM_FIELD, "text");
        out.insert(SCORE_FIELD, written);
    }
    Ok((out, fields))
}

/// `spec` (a text index's, as `createIndexes` was given it) as the catalog
/// keeps it, or why mongod refuses it.
pub(crate) fn catalog_spec(spec: &Document) -> Result<Document, String> {
    let empty = Document::new();
    let (key, fields) = catalog_key(spec.get_document("key").unwrap_or(&empty))?;
    let mut weights: std::collections::BTreeMap<String, i32> =
        fields.into_iter().map(|f| (f, 1)).collect();
    match spec.get("weights") {
        None => {}
        Some(Bson::Document(given)) => {
            for (field, weight) in given {
                let Some(weight) = int(weight) else {
                    return Err("weight for text index needs numeric type".into());
                };
                weights.insert(field.clone(), weight);
            }
        }
        Some(Bson::String(all)) if all == WILDCARD => {
            weights.insert(WILDCARD.into(), 1);
        }
        Some(_) => return Err("text index option 'weights' must be an object".into()),
    }
    if weights.is_empty() {
        return Err("text index option 'weights' must specify fields or the wildcard".into());
    }
    for (field, weight) in &weights {
        if *weight <= 0 || *weight >= 100_000 {
            return Err(format!(
                "text index weight must be in the exclusive interval (0,100000) but found: {weight}"
            ));
        }
        if let Some(why) = field_problem(field) {
            return Err(why.into());
        }
    }
    let default_language = spec.get_str("default_language").unwrap_or("english");
    if Language::parse(default_language).is_none() {
        return Err("default_language is not valid".into());
    }
    let language_override = spec.get_str("language_override").unwrap_or("language");
    if language_override.is_empty()
        || language_override.starts_with('$')
        || language_override.contains('.')
    {
        return Err("language_override is not valid".into());
    }
    let version = spec.get("textIndexVersion").and_then(int).unwrap_or(3);
    if !(1..=3).contains(&version) {
        return Err(format!("bad textIndexVersion: {version}"));
    }
    let mut out = Document::new();
    for (option, value) in spec {
        match option.as_str() {
            "key" => {
                out.insert("key", key.clone());
            }
            "weights" | "textIndexVersion" => {}
            _ => {
                out.insert(option.clone(), value.clone());
            }
        }
    }
    let weights: Document = weights
        .into_iter()
        .map(|(field, weight)| (field, Bson::Int32(weight)))
        .collect();
    out.insert("weights", weights);
    if !out.contains_key("default_language") {
        out.insert("default_language", default_language);
    }
    if !out.contains_key("language_override") {
        out.insert("language_override", language_override);
    }
    out.insert("textIndexVersion", version);
    Ok(out)
}

/// mongod's refusal of a text or `2d` index with a collation, its own or the
/// collection's (measured 8.2.11, 2026-12-29). `spec` is the request's, with
/// the collation in full.
pub(crate) fn collation_problem(spec: &Document) -> Option<String> {
    let collation = spec.get_document("collation").ok()?;
    let kinds = spec.get_document("key").ok()?.values();
    let kind = kinds
        .filter_map(Bson::as_str)
        .find(|kind| matches!(*kind, "text" | "2d"))?;
    let mut shown: Document = spec.clone();
    shown.remove("collation");
    if !shown.contains_key("v") {
        shown.insert("v", 2);
    }
    shown.insert("collation", collation.clone());
    Some(format!(
        "Error in specification {} :: caused by :: Index type '{kind}' does not support collation: {}",
        render_stage_value(&Bson::Document(shown)),
        render_stage_value(&Bson::Document(collation.clone())),
    ))
}

/// How a requested text index stands to the ones there are: mongod's code
/// and message when it cannot be made. The key pattern, `unique`, `sparse`,
/// the partial filter say which index it is; the text options and the ones
/// any index may differ in do not, and `textIndexVersion` is not compared.
pub(crate) fn conflict<'a>(
    existing: impl Iterator<Item = &'a Document> + Clone,
    spec: &Document,
    options: impl Fn(&Document) -> Document,
    shown: impl Fn(&Document) -> String,
) -> Option<(i32, String)> {
    let name = |d: &Document| d.get_str("name").unwrap_or_default().to_string();
    let identity = |d: &Document| -> Document {
        let mut out: Document = options(d)
            .into_iter()
            .filter(|(k, _)| {
                !TEXT_OPTIONS.contains(&k.as_str())
                    && !matches!(
                        k.as_str(),
                        "expireAfterSeconds" | "hidden" | "prepareUnique" | "storageEngine"
                    )
            })
            .collect();
        out.insert("key", d.get_document("key").cloned().unwrap_or_default());
        out
    };
    let same_options = |d: &Document| -> bool {
        let sorted = |d: &Document| -> std::collections::BTreeMap<String, Bson> {
            options(d)
                .into_iter()
                .filter(|(k, _)| k != "textIndexVersion")
                .collect()
        };
        sorted(d) == sorted(spec)
    };
    if let Some(idx) = existing.clone().find(|d| name(d) == name(spec)) {
        if !crate::admin::docs_equal_by_value(&identity(idx), &identity(spec)) {
            return Some((
                86,
                format!(
                    "An existing index has the same name as the requested index. When index \
                     names are not specified, they are auto generated and can cause conflicts. \
                     Please refer to our documentation. Requested index: {}, existing index: {}",
                    shown(spec),
                    shown(idx),
                ),
            ));
        }
        return (!same_options(idx)).then(|| {
            (
                85,
                format!(
                    "An equivalent index already exists with the same name but different \
                     options. Requested index: {}, existing index: {}",
                    shown(spec),
                    shown(idx),
                ),
            )
        });
    }
    let mut texts = existing.filter(|d| d.get_document("key").is_ok_and(is_text_key));
    let first = texts.next()?;
    if let Some(idx) = std::iter::once(first)
        .chain(texts)
        .find(|d| crate::admin::docs_equal_by_value(&identity(d), &identity(spec)))
    {
        let why = if same_options(idx) {
            format!("Index already exists with a different name: {}", name(idx))
        } else {
            format!(
                "An equivalent index already exists with a different name and options. Requested \
                 index: {}, existing index: {}",
                shown(spec),
                shown(idx),
            )
        };
        return Some((85, why));
    }
    Some((
        67,
        format!(
            "only one text index per collection allowed, found existing text index \"{}\"",
            name(first)
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    #[test]
    fn a_text_spec_is_kept_as_mongod_keeps_it() {
        let kept = catalog_spec(&doc! {
            "key": {"p": -1, "b": "text", "a": "text", "s": 1}, "name": "n",
            "default_language": "fr", "weights": {"b": 2.9, "$**": 3},
        })
        .unwrap();
        assert_eq!(
            kept,
            doc! {
                "key": {"p": -1, "_fts": "text", "_ftsx": 1, "s": 1}, "name": "n",
                "default_language": "fr", "weights": {"$**": 3, "a": 1, "b": 2},
                "language_override": "language", "textIndexVersion": 3,
            }
        );
        // Its own form comes back as it is.
        assert_eq!(catalog_spec(&kept).unwrap(), kept);
    }

    #[test]
    fn a_text_spec_is_refused_in_mongods_words() {
        for (spec, why) in [
            (
                doc! {"key": {"a": "text", "s": 1, "b": "text"}},
                "'text' fields in index must all be adjacent",
            ),
            (
                doc! {"key": {"a": "text", "s": 2}},
                "expected value 1 or -1 for non-text key in compound index",
            ),
            (
                doc! {"key": {"a": "text"}, "weights": {"a": 0.5}},
                "text index weight must be in the exclusive interval (0,100000) but found: 0",
            ),
            (
                doc! {"key": {"a": "text"}, "language_override": "a.b"},
                "language_override is not valid",
            ),
        ] {
            assert_eq!(catalog_spec(&spec).unwrap_err(), why);
        }
    }
}
