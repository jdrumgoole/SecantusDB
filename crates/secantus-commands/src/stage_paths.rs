//! The field paths a stage names outside its expressions.
//!
//! mongod builds a `FieldPath` of each as it parses the stage, which refuses
//! an empty path (40352), a trailing dot (40353), more than 200 components
//! (15), an empty component (15998) and one that begins with `$` (16410).
//! The order of the checks, and the envelopes, were measured against mongod
//! 8.2.11 on 2026-12-28.

use bson::{Bson, Document};
use secantus_core::expr_parse::{self, field_path_error, sort_path_error};
use secantus_core::fallback::Fallback;

type Checked = Result<(), Fallback>;

fn path(p: &str) -> Checked {
    field_path_error(p).map_or(Ok(()), Err)
}

fn refuse(code: i32, message: impl Into<String>) -> Checked {
    Err(Fallback::mongo(code, message).bare())
}

fn text<'a>(spec: &'a Document, field: &str) -> Option<&'a str> {
    spec.get(field).and_then(Bson::as_str)
}

fn strings(v: Option<&Bson>) -> impl Iterator<Item = &str> {
    v.and_then(Bson::as_array)
        .into_iter()
        .flatten()
        .filter_map(Bson::as_str)
}

/// What mongod refuses about the paths `stage` names, with the stage its
/// message is wrapped for, if any. A field of the wrong type is left to the
/// check of the stage's fields.
pub(crate) fn check(name: &str, spec: &Bson) -> Result<(), (Option<&'static str>, Fallback)> {
    let bare = |f| (None, f);
    match (name, spec) {
        ("$unwind", _) => unwind(spec).map_err(bare),
        ("$unset", Bson::String(p)) => path(p).map_err(|f| (Some("$unset"), f)),
        ("$unset", Bson::Array(_)) => strings(Some(spec))
            .try_for_each(path)
            .map_err(|f| (Some("$unset"), f)),
        ("$count", Bson::String(field)) => count(field).map_err(bare),
        ("$graphLookup", Bson::Document(s)) => graph_lookup(s).map_err(bare),
        ("$geoNear", Bson::Document(s)) => geo_near(s).map_err(bare),
        ("$densify", Bson::Document(s)) => densify(s).map_err(bare),
        ("$merge", Bson::Document(s)) => match s.get("on") {
            Some(Bson::String(p)) => path(p),
            on => strings(on).try_for_each(path),
        }
        .map_err(bare),
        ("$fill", Bson::Document(s)) => fill(s),
        ("$group" | "$bucket" | "$bucketAuto" | "$sortByCount", _) => {
            expr_parse::field_paths(spec).map_err(bare)
        }
        _ => Ok(()),
    }
}

fn unwind(spec: &Bson) -> Checked {
    let of = |p: &str| p.strip_prefix('$').map_or(Ok(()), path);
    let s = match spec {
        Bson::String(p) => return of(p),
        Bson::Document(s) => s,
        _ => return Ok(()),
    };
    // An empty index and one that begins with `$` are refused with the
    // stage's fields, in the order they come (`argtypes::unwind_problem`).
    text(s, "path").map_or(Ok(()), of)?;
    text(s, "includeArrayIndex").map_or(Ok(()), path)
}

fn count(field: &str) -> Checked {
    if field.starts_with('$') {
        return refuse(40158, "the count field cannot be a $-prefixed path");
    }
    if field.contains('.') {
        return refuse(40160, "the count field cannot contain '.'");
    }
    Ok(())
}

fn graph_lookup(s: &Document) -> Checked {
    for (field, value) in s {
        match (field.as_str(), value) {
            ("startWith", v) => expr_parse::operand(v)?,
            ("depthField", Bson::String(p)) => path(p)?,
            ("restrictSearchWithMatch", Bson::Document(filter)) => {
                if let Some((code, why)) = secantus_core::query::parse_refusal(filter) {
                    return refuse(
                        code,
                        format!(
                            "Failed to parse 'restrictSearchWithMatch' option to $graphLookup \
                             :: caused by :: {why}"
                        ),
                    );
                }
            }
            _ => {}
        }
    }
    let named = ["as", "connectFromField", "connectToField"];
    if named.iter().any(|f| text(s, f) == Some("")) {
        return refuse(
            40105,
            "$graphLookup requires 'from', 'as', 'startWith', 'connectFromField', and \
             'connectToField' to be specified.",
        );
    }
    named.iter().filter_map(|f| text(s, f)).try_for_each(path)
}

fn geo_near(s: &Document) -> Checked {
    for field in ["distanceField", "includeLocs", "key"] {
        match text(s, field) {
            // These two have refusals of their own for an empty string.
            Some("") if field != "includeLocs" => {}
            Some(p) => path(p)?,
            None => {}
        }
    }
    // The query the stage makes on it is a filter's.
    match text(s, "key") {
        Some(key) => secantus_core::query::filter_parses(&bson::doc! { key: 1 }, &|_| Ok(())),
        None => Ok(()),
    }
}

fn densify(s: &Document) -> Checked {
    let Some(field) = text(s, "field") else {
        return Ok(());
    };
    for by in strings(s.get("partitionByFields")) {
        // mongod compares the names as text, not as paths.
        if by.starts_with(field) {
            return refuse(
                8_993_000,
                format!(
                    "partitionByFields '{by}' cannot include field '{field}' that is being \
                     densified."
                ),
            );
        }
        if field.starts_with(by) {
            return refuse(
                9_554_500,
                format!(
                    "field '{field}' that is being densified cannot include partitionByFields \
                     '{by}'."
                ),
            );
        }
        path(by)?;
    }
    path(field)
}

fn has_field(how: &Bson, field: &str) -> bool {
    how.as_document().is_some_and(|d| {
        !matches!(d.get(field), None | Some(Bson::Null))
            || field == "value" && d.contains_key(field)
    })
}

/// `$fill` parses as the stages it stands for: a `$setWindowFields` for its
/// methods, over the partition and the sort, then an `$addFields` for its
/// values, whose envelope the values' refusals have.
fn fill(s: &Document) -> Result<(), (Option<&'static str>, Fallback)> {
    let bare = |f| (None, f);
    let methods = s
        .get_document("output")
        .is_ok_and(|o| o.values().any(|how| has_field(how, "method")));
    if !methods {
        // With no window to hand them to, the sort is read on its own, as
        // one of any length, and then the partition, which is no constant
        // string (8.2.11, 2027-01-02).
        if let Some(Bson::Document(sort)) = s.get("sortBy") {
            if let Some((code, message)) = crate::argtypes::sort_keys_problem(sort) {
                return refuse(code, message).map_err(bare);
            }
        }
        if let Some(Bson::String(by)) = s.get("partitionBy") {
            if !by.starts_with('$') {
                let why = format!("FieldPath '{by}' doesn't start with $");
                return refuse(16873, why).map_err(bare);
            }
        }
    }
    for by in strings(s.get("partitionByFields")) {
        path(by).map_err(bare)?;
        if secantus_core::aggregate::at_path_limit(by) {
            return refuse(5_984_700, secantus_core::aggregate::PATH_LIMIT).map_err(bare);
        }
    }
    if let Some(by) = s.get("partitionBy") {
        expr_parse::operand(by).map_err(bare)?;
    }
    let output = || {
        s.get("output")
            .and_then(Bson::as_document)
            .into_iter()
            .flatten()
    };
    if let Some(Bson::Document(sort)) = s.get("sortBy") {
        for by in sort.keys() {
            let refused = if methods {
                sort_path_error(by)
            } else {
                field_path_error(by)
            };
            refused.map_or(Ok(()), Err).map_err(bare)?;
        }
    }
    for (field, _) in output().filter(|(_, how)| has_field(how, "method")) {
        expr_parse::operand(&Bson::String(format!("${field}"))).map_err(bare)?;
        if let Some(variable) = field.strip_prefix('$') {
            let variable = variable.split('.').next().unwrap_or(variable);
            return refuse(17276, format!("Use of undefined variable: {variable}")).map_err(bare);
        }
    }
    for (field, _) in output().filter(|(_, how)| has_field(how, "value")) {
        path(field)
            // The value stands in for a missing `$field`.
            .and_then(|()| sort_path_error(field).map_or(Ok(()), Err))
            .map_err(|f| (Some("$addFields"), f))?;
    }
    Ok(())
}

/// The names of a `$facet`'s pipelines, each one component of a path.
pub(crate) fn facet_name(name: &str) -> Checked {
    let (code, why) = if name.is_empty() {
        (
            15998,
            "FieldPath field names may not be empty strings.".into(),
        )
    } else if name.starts_with('$') {
        (
            16410,
            format!("FieldPath field names may not start with '$', given '{name}'."),
        )
    } else if name.contains('.') {
        (
            16412,
            format!("FieldPath field names may not contain '.', given '{name}'."),
        )
    } else {
        return Ok(());
    };
    refuse(
        code,
        format!(
            "$facet pipeline names must follow the naming rules of field path expressions. :: \
             caused by :: {why}"
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::{bson, doc};

    fn code(name: &str, spec: Bson) -> i32 {
        check(name, &spec)
            .err()
            .and_then(|(_, f)| f.as_mongo().map(|(c, _)| c))
            .unwrap_or(0)
    }

    #[test]
    fn a_stage_refuses_the_paths_a_field_path_does() {
        for (bad, want) in [("z.", 40353), ("z..y", 15998), ("z.$y", 16410)] {
            assert_eq!(code("$unset", bson!(bad)), want);
            assert_eq!(code("$unset", bson!(["a", bad])), want);
            assert_eq!(code("$unwind", bson!(format!("${bad}"))), want);
            assert_eq!(code("$densify", bson!({"field": bad})), want);
            assert_eq!(code("$merge", bson!({"into": "m", "on": bad})), want);
            assert_eq!(code("$group", bson!({"_id": format!("${bad}")})), want);
            assert_eq!(code("$count", bson!(bad)), 40160);
        }
        assert_eq!(code("$unset", bson!("a.b")), 0);
        assert_eq!(code("$group", bson!({"_id": {"$literal": "$z."}})), 0);
    }

    #[test]
    fn a_path_has_200_components_and_one_read_through_current_199() {
        let long = |n: usize| vec!["z"; n].join(".");
        assert_eq!(code("$unset", bson!(long(200))), 0);
        assert_eq!(code("$unset", bson!(long(201))), 15);
        assert_eq!(code("$sortByCount", bson!(format!("${}", long(199)))), 0);
        assert_eq!(code("$sortByCount", bson!(format!("${}", long(200)))), 15);
        let fill = |how: Document| {
            let mut out = Document::new();
            out.insert(long(200), how);
            code("$fill", bson!({"output": out, "sortBy": {"a": 1}}))
        };
        assert_eq!(fill(doc! {"value": 1}), 15);
        assert_eq!(fill(doc! {"method": "locf"}), 15);
    }

    #[test]
    fn densify_compares_its_fields_as_text() {
        let d = |field: &str, by: &str| {
            code(
                "$densify",
                bson!({"field": field, "partitionByFields": [by]}),
            )
        };
        assert_eq!(d("a", "a"), 8_993_000);
        assert_eq!(d("a", "ab"), 8_993_000);
        assert_eq!(d("ab", "a"), 9_554_500);
        assert_eq!(d("a", "b"), 0);
    }
}
