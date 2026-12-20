//! The indexes of a collection, and the plan of a query on it
//! (`routers/indexes.py`).
//!
//! An index is created from what the form holds, passed to the server as
//! given: the key, and each option that was filled in. Whether this server
//! has that kind of index, or takes that option, is the server's to say,
//! and what it says is shown in its words.
//!
//! The explain page shows the server's whole reply, and above it what can
//! be read off the reply's own fields: the stages of the winning plan, the
//! indexes they name, and what running the query examined. Nothing there
//! is inferred: a field the reply does not have is a line the page does
//! not show.

use super::writes::{field, see_other, write_refusal};
use super::*;
use crate::extjson;

/// The one index a collection always has, which cannot be dropped.
const ID_INDEX: &str = "_id_";

/// A key as the list shows it: `{ a: 1, b: -1 }`, a kind in quotes.
fn key_text(key: &Document) -> String {
    let part = |value: &Bson| match value {
        Bson::Int32(n) => n.to_string(),
        Bson::Int64(n) => n.to_string(),
        Bson::Double(n) => n.to_string(),
        Bson::String(s) => format!("{s:?}"),
        other => other.to_string(),
    };
    let fields: Vec<String> = key
        .iter()
        .map(|(name, value)| format!("{name}: {}", part(value)))
        .collect();
    if fields.is_empty() {
        "{ }".to_string()
    } else {
        format!("{{ {} }}", fields.join(", "))
    }
}

/// Whether an option of an index is set: `true`, or a number that is not 0.
fn is_set(value: Option<&Bson>) -> bool {
    match value {
        Some(Bson::Boolean(b)) => *b,
        Some(Bson::Int32(n)) => *n != 0,
        Some(Bson::Int64(n)) => *n != 0,
        Some(Bson::Double(n)) => *n != 0.0,
        _ => false,
    }
}

/// What an index is, beyond its key, in a few words each.
fn badges(index: &Document) -> Vec<String> {
    let mut badges = Vec::new();
    for flag in ["unique", "sparse", "hidden"] {
        if is_set(index.get(flag)) {
            badges.push(flag.to_string());
        }
    }
    if index.contains_key("partialFilterExpression") {
        badges.push("partial".to_string());
    }
    match index.get("expireAfterSeconds") {
        Some(Bson::Int32(n)) => badges.push(format!("TTL {n}s")),
        Some(Bson::Int64(n)) => badges.push(format!("TTL {n}s")),
        Some(Bson::Double(n)) => badges.push(format!("TTL {n}s")),
        _ => {}
    }
    if let Ok(collation) = index.get_document("collation") {
        let locale = collation.get_str("locale").unwrap_or("?");
        badges.push(match collation.get("strength") {
            Some(Bson::Int32(n)) => format!("collation {locale}/{n}"),
            Some(Bson::Int64(n)) => format!("collation {locale}/{n}"),
            _ => format!("collation {locale}"),
        });
    }
    // The kind of a key that is not ascending or descending, once each.
    if let Ok(key) = index.get_document("key") {
        for value in key.values() {
            if let Bson::String(kind) = value {
                if !badges.contains(kind) {
                    badges.push(kind.clone());
                }
            }
        }
    }
    badges
}

/// The list's rows.
fn rows(indexes: &[Document]) -> Vec<Value> {
    indexes
        .iter()
        .map(|index| {
            let name = index.get_str("name").unwrap_or_default();
            let key = index.get_document("key").cloned().unwrap_or_default();
            json!({
                "name": name,
                "key_str": key_text(&key),
                "badges": badges(index),
                "droppable": name != ID_INDEX,
            })
        })
        .collect()
}

/// The index the create form describes, as `createIndexes` takes it.
/// Every problem with what was typed, at once.
fn index_spec(form: &[(String, String)]) -> Result<Document, Vec<String>> {
    let mut errors = Vec::new();
    let mut spec = Document::new();
    let key = field(form, "key");
    if key.trim().is_empty() {
        errors.push("Key spec is required.".to_string());
    } else {
        match extjson::parse_document(key, "Key spec") {
            Ok(key) if key.is_empty() => {
                errors.push("Key spec must be a non-empty JSON object.".to_string());
            }
            Ok(key) => {
                spec.insert("key", key);
            }
            Err(e) => errors.push(e),
        }
    }
    // A name is taken as typed: the server is the judge of one.
    let name = field(form, "name");
    if !name.is_empty() {
        spec.insert("name", name);
    }
    for flag in ["unique", "sparse"] {
        if !field(form, flag).is_empty() {
            spec.insert(flag, true);
        }
    }
    for (name, option, what) in [
        ("partial", "partialFilterExpression", "Partial filter"),
        ("collation", "collation", "Collation"),
    ] {
        let raw = field(form, name);
        if raw.trim().is_empty() {
            continue;
        }
        match extjson::parse_document(raw, what) {
            Ok(doc) => {
                spec.insert(option, doc);
            }
            Err(e) => errors.push(e),
        }
    }
    let ttl = field(form, "ttl_seconds").trim();
    if !ttl.is_empty() {
        // A number of seconds; whether it is one a TTL index may have is
        // the server's to say.
        match ttl.parse::<i64>() {
            Ok(seconds) => match i32::try_from(seconds) {
                Ok(seconds) => spec.insert("expireAfterSeconds", seconds),
                Err(_) => spec.insert("expireAfterSeconds", seconds),
            },
            Err(_) => {
                errors.push("TTL must be a whole number of seconds.".to_string());
                None
            }
        };
    }
    let options = field(form, "options");
    if !options.trim().is_empty() {
        match extjson::parse_document(options, "Other options") {
            Ok(options) => {
                for (name, value) in options {
                    if spec.contains_key(&name) {
                        errors.push(format!(
                            "Other options names {name:?}, which the form's own fields already give."
                        ));
                    } else {
                        spec.insert(name, value);
                    }
                }
            }
            Err(e) => errors.push(e),
        }
    }
    if errors.is_empty() {
        Ok(spec)
    } else {
        Err(errors)
    }
}

/// The stages under `stage`, in the order the reply gives them.
fn inputs(stage: &Document) -> Vec<&Document> {
    let mut inputs = Vec::new();
    for (name, value) in stage {
        match value {
            // `inputStage`, and the two-sided ones: `outerStage` /
            // `innerStage`, `thenStage` / `elseStage`.
            Bson::Document(input) if name.ends_with("Stage") => inputs.push(input),
            Bson::Array(several) if name == "inputStages" => {
                inputs.extend(several.iter().filter_map(Bson::as_document));
            }
            _ => {}
        }
    }
    inputs
}

/// The tree of stages a winning plan is. A plan the slot-based engine runs
/// (`explainVersion: "2"`) has it under `queryPlan`, beside the engine's
/// own `slotBasedPlan`; a classic one is the tree itself.
fn plan_root(winning: &Document) -> &Document {
    winning.get_document("queryPlan").unwrap_or(winning)
}

/// What a line of the plan says of its stage.
const STAGE_DETAILS: [&str; 5] = [
    "indexName",
    "direction",
    "keyPattern",
    "indexBounds",
    "filter",
];

fn detail_text(value: &Bson) -> String {
    match value {
        Bson::String(s) => s.clone(),
        Bson::Document(doc) => extjson::relaxed_compact(doc).unwrap_or_else(|_| doc.to_string()),
        other => other.to_string(),
    }
}

/// The plan as lines, each stage under the one it feeds, with how deep it
/// is. `names` collects the stages' names, and `indexes` the indexes they
/// name, in that order.
fn flatten(
    stage: &Document,
    depth: usize,
    rows: &mut Vec<Value>,
    names: &mut Vec<String>,
    indexes: &mut Vec<String>,
) {
    // A reply nested deeper than any plan is not walked to its end.
    if depth > 64 {
        return;
    }
    let name = stage.get_str("stage").unwrap_or("?");
    names.push(name.to_string());
    if let Ok(index) = stage.get_str("indexName") {
        if !indexes.iter().any(|known| known == index) {
            indexes.push(index.to_string());
        }
    }
    let details: Vec<Value> = STAGE_DETAILS
        .iter()
        .filter_map(|key| {
            stage
                .get(*key)
                .map(|value| json!({"name": key, "value": detail_text(value)}))
        })
        .collect();
    let class: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    rows.push(json!({
        "depth": depth,
        "stage": name,
        "stage_class": class,
        "details": details,
    }));
    for input in inputs(stage) {
        flatten(input, depth + 1, rows, names, indexes);
    }
}

/// A number of the reply as text, or nothing if it is not one.
fn number(value: Option<&Bson>) -> Option<String> {
    match value {
        Some(Bson::Int32(n)) => Some(format::format_count(i64::from(*n))),
        Some(Bson::Int64(n)) => Some(format::format_count(*n)),
        Some(Bson::Double(n)) => Some(n.to_string()),
        _ => None,
    }
}

/// What the page says above the reply: the plan's lines, and the summary's
/// `(label, value)` pairs. Read from the reply's own fields only.
fn summary(reply: &Document) -> (Vec<Value>, Vec<Value>) {
    let mut rows = Vec::new();
    let mut items: Vec<(&str, String)> = Vec::new();
    let planner = reply.get_document("queryPlanner").ok();
    if let Some(winning) = planner.and_then(|p| p.get_document("winningPlan").ok()) {
        let (mut names, mut indexes) = (Vec::new(), Vec::new());
        flatten(plan_root(winning), 0, &mut rows, &mut names, &mut indexes);
        items.push(("Winning plan", names.join(" → ")));
        items.push((
            "Index used",
            if indexes.is_empty() {
                "none".to_string()
            } else {
                indexes.join(", ")
            },
        ));
        if winning.contains_key("slotBasedPlan") {
            items.push(("Engine", "slot-based (SBE)".to_string()));
        }
    }
    if let Some(rejected) = planner.and_then(|p| p.get_array("rejectedPlans").ok()) {
        items.push(("Rejected plans", rejected.len().to_string()));
    }
    if let Ok(stats) = reply.get_document("executionStats") {
        for (label, key) in [
            ("Documents returned", "nReturned"),
            ("Keys examined", "totalKeysExamined"),
            ("Documents examined", "totalDocsExamined"),
        ] {
            if let Some(n) = number(stats.get(key)) {
                items.push((label, n));
            }
        }
        if let Some(ms) = number(stats.get("executionTimeMillis")) {
            items.push(("Execution time", format!("{ms} ms")));
        }
    }
    if let Ok(version) = reply.get_str("explainVersion") {
        items.push(("Explain version", version.to_string()));
    }
    let items = items
        .into_iter()
        .map(|(label, value)| json!({"label": label, "value": value}))
        .collect();
    (rows, items)
}

/// The explain form's hint: an index's name, or its key as a document.
fn parse_hint(raw: &str) -> Result<Option<Bson>, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if text.starts_with('{') {
        return extjson::parse_document(text, "Hint").map(|key| Some(Bson::Document(key)));
    }
    // A name, with or without the quotes of a JSON string around it.
    match serde_json::from_str::<Value>(text) {
        Ok(Value::String(name)) => Ok(Some(Bson::String(name))),
        _ => Ok(Some(Bson::String(text.to_string()))),
    }
}

impl Pages {
    /// The indexes page, with whatever a request left to say on it.
    #[allow(clippy::too_many_arguments)]
    fn indexes_rendered(
        &self,
        visit: &Visit,
        status: u16,
        db: &str,
        coll: &str,
        form: &[(String, String)],
        mut errors: Vec<String>,
        notice: Option<&str>,
    ) -> Result<Response, PageError> {
        let mut status = status;
        let rows = match client::list_indexes(visit.conn, db, coll) {
            Ok(indexes) => rows(&indexes),
            Err(e) => {
                let (refused, message) = refusal(e)?;
                log::warn!(
                    "admin console: the indexes of {db:?}.{coll:?} could not be listed: {message:?}"
                );
                if status == 200 {
                    status = refused;
                }
                errors.push(message);
                Vec::new()
            }
        };
        self.page(
            visit,
            status,
            "pages/indexes.html",
            &format!("Indexes on {db}.{coll}"),
            "databases",
            json!({
                "db_name": db,
                "coll_name": coll,
                "rows": rows,
                "errors": errors,
                "notice": notice,
                "form": {
                    "key": field(form, "key"),
                    "name": field(form, "name"),
                    "ttl_seconds": field(form, "ttl_seconds"),
                    "unique": !field(form, "unique").is_empty(),
                    "sparse": !field(form, "sparse").is_empty(),
                    "partial": field(form, "partial"),
                    "collation": field(form, "collation"),
                    "options": field(form, "options"),
                },
            }),
        )
    }

    /// `GET /db/{db}/{coll}/indexes`.
    pub(super) fn indexes_page(
        &self,
        visit: &Visit,
        db: &str,
        coll: &str,
    ) -> Result<Response, PageError> {
        self.indexes_rendered(visit, 200, db, coll, &[], Vec::new(), None)
    }

    /// `GET /db/{db}/{coll}/indexes/_rows`: the table's body, which
    /// fetches itself again when an index was created or dropped.
    pub(super) fn indexes_rows(
        &self,
        visit: &Visit,
        db: &str,
        coll: &str,
    ) -> Result<Response, PageError> {
        let indexes = client::list_indexes(visit.conn, db, coll).map_err(PageError::from_client)?;
        self.templates
            .render(
                "partials/indexes_rows.html",
                &json!({"db_name": db, "coll_name": coll, "rows": rows(&indexes)}),
            )
            .map(|html| Response::html(200, html))
            .map_err(PageError::internal)
    }

    /// `POST /db/{db}/{coll}/indexes`: create the index the form describes.
    ///
    /// To htmx, which submits the form and swaps nothing: an empty reply
    /// that announces `indexes-changed`, or the reason as plain text with
    /// a 4xx status, which the form shows. To a browser without script:
    /// the page again.
    pub(super) fn create_index(
        &self,
        request: &Request,
        visit: &Visit,
        db: &str,
        coll: &str,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let scripted = request.header("HX-Request") == Some("true");
        let created = match index_spec(form) {
            Ok(spec) => match client::create_index(visit.conn, db, coll, spec) {
                Ok(()) => Ok(()),
                Err(e) => {
                    let (status, message) = write_refusal(e)?;
                    log::warn!(
                        "admin console: an index on {db:?}.{coll:?} was refused: {message:?}"
                    );
                    Err((status, vec![message]))
                }
            },
            Err(errors) => Err((400, errors)),
        };
        let here = format!(
            "/db/{}/{}/indexes",
            crate::render::encode_segment(db),
            crate::render::encode_segment(coll)
        );
        match created {
            Ok(()) => {
                log::info!("admin console: an index on {db:?}.{coll:?} created");
                if scripted {
                    Ok(Response::html(200, String::new())
                        .with_header("HX-Trigger", "indexes-changed"))
                } else {
                    Ok(see_other(&here))
                }
            }
            Err((status, errors)) if scripted => Ok(Response::text(status, &errors.join("\n"))),
            Err((status, errors)) => {
                self.indexes_rendered(visit, status, db, coll, form, errors, None)
            }
        }
    }

    /// `GET /db/{db}/{coll}/indexes/{name}/drop-confirm`: the modal that
    /// asks for the index's name before it is dropped.
    pub(super) fn index_drop_confirm(
        &self,
        visit: &Visit,
        db: &str,
        coll: &str,
        name: &str,
    ) -> Result<Response, PageError> {
        let _ = visit;
        if name == ID_INDEX {
            return Err(PageError {
                status: 400,
                summary: "The _id_ index cannot be dropped.".to_string(),
                detail: None,
            });
        }
        self.templates
            .render(
                "partials/index_drop_modal.html",
                &json!({"db_name": db, "coll_name": coll, "index_name": name}),
            )
            .map(|html| Response::html(200, html))
            .map_err(PageError::internal)
    }

    /// `DELETE /db/{db}/{coll}/indexes/{name}`: drop it. The reply is
    /// empty and announces `indexes-changed`; a refusal is the error
    /// modal, in the server's words.
    pub(super) fn drop_index(
        &self,
        visit: &Visit,
        db: &str,
        coll: &str,
        name: &str,
    ) -> Result<Response, PageError> {
        match client::drop_index(visit.conn, db, coll, name) {
            Ok(()) => {
                log::info!("admin console: the index {name:?} of {db:?}.{coll:?} dropped");
                Ok(Response::html(200, String::new()).with_header("HX-Trigger", "indexes-changed"))
            }
            Err(e) => {
                let (status, message) = write_refusal(e)?;
                log::warn!(
                    "admin console: dropping the index {name:?} of {db:?}.{coll:?} was refused: \
                     {message:?}"
                );
                Ok(self.error_modal(&PageError {
                    status,
                    summary: message,
                    detail: None,
                }))
            }
        }
    }

    /// `GET /db/{db}/{coll}/explain?filter=&sort=&hint=`: how the server
    /// would run that `find`, and what running it examined.
    pub(super) fn explain(
        &self,
        visit: &Visit,
        request: &Request,
        db: &str,
        coll: &str,
    ) -> Result<Response, PageError> {
        let raw = |name: &str| request.query(name).unwrap_or_default().to_string();
        let (raw_filter, raw_sort, raw_hint) = (raw("filter"), raw("sort"), raw("hint"));
        let mut errors = Vec::new();
        let mut document = |text: &str, what: &str| {
            if text.trim().is_empty() {
                return Document::new();
            }
            extjson::parse_document(text, what).unwrap_or_else(|e| {
                errors.push(e);
                Document::new()
            })
        };
        let filter = document(&raw_filter, "Filter");
        let sort = document(&raw_sort, "Sort");
        let hint = parse_hint(&raw_hint).unwrap_or_else(|e| {
            errors.push(e);
            None
        });
        let mut status = 200;
        let mut reply = None;
        if errors.is_empty() {
            match client::explain_find(visit.conn, db, coll, &filter, Some(&sort), hint.as_ref()) {
                Ok(explained) => reply = Some(explained),
                Err(e) => {
                    // What was typed is what was refused: the operator's
                    // request, in the server's words.
                    let (refused, message) = write_refusal(e)?;
                    log::warn!(
                        "admin console: an explain on {db:?}.{coll:?} was refused: {message:?}"
                    );
                    status = refused;
                    errors.push(message);
                }
            }
        } else {
            status = 400;
        }
        let (plan_rows, items, namespace, reply_json) = match &reply {
            Some(reply) => {
                let (plan_rows, items) = summary(reply);
                let namespace = reply
                    .get_document("queryPlanner")
                    .ok()
                    .and_then(|p| p.get_str("namespace").ok())
                    .map_or_else(|| format!("{db}.{coll}"), str::to_string);
                let text = extjson::canonical_pretty(reply).map_err(PageError::internal)?;
                (plan_rows, items, namespace, text)
            }
            None => (Vec::new(), Vec::new(), String::new(), String::new()),
        };
        self.page(
            visit,
            status,
            "pages/explain.html",
            &format!("Explain on {db}.{coll}"),
            "databases",
            json!({
                "db_name": db,
                "coll_name": coll,
                "raw_filter": raw_filter,
                "raw_sort": raw_sort,
                "raw_hint": raw_hint,
                "errors": errors,
                "summary": items,
                "plan_rows": plan_rows,
                "namespace": namespace,
                "reply_json": reply_json,
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn form(fields: &[(&str, &str)]) -> Vec<(String, String)> {
        fields
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn a_key_reads_as_the_shell_writes_it() {
        assert_eq!(key_text(&doc! {"a": 1, "b": -1}), "{ a: 1, b: -1 }");
        assert_eq!(key_text(&doc! {"loc": "2dsphere"}), "{ loc: \"2dsphere\" }");
        assert_eq!(key_text(&doc! {"a": 1_i64, "b": 1.0}), "{ a: 1, b: 1 }");
        assert_eq!(key_text(&doc! {}), "{ }");
    }

    #[test]
    fn an_index_is_badged_by_what_its_spec_says() {
        assert!(badges(&doc! {"v": 2, "key": {"_id": 1}, "name": "_id_"}).is_empty());
        assert_eq!(
            badges(&doc! {
                "key": {"a": 1, "loc": "2dsphere"}, "name": "x", "unique": true, "sparse": true,
                "hidden": true, "partialFilterExpression": {"a": 1}, "expireAfterSeconds": 3600,
                "collation": {"locale": "en", "strength": 2}, "2dsphereIndexVersion": 3,
            }),
            [
                "unique",
                "sparse",
                "hidden",
                "partial",
                "TTL 3600s",
                "collation en/2",
                "2dsphere"
            ]
        );
        assert_eq!(
            badges(&doc! {"key": {"a": "hashed"}, "unique": false, "collation": {"locale": "fr"}}),
            ["collation fr", "hashed"]
        );
    }

    #[test]
    fn the_form_becomes_the_spec_as_given() {
        let spec = index_spec(&form(&[
            ("key", r#"{"b": 1, "a": -1}"#),
            ("name", " by b "),
            ("unique", "true"),
            ("partial", r#"{"qty": {"$gt": 1}}"#),
            ("ttl_seconds", "60"),
            ("collation", r#"{"strength": 2}"#),
            ("options", r#"{"hidden": true, "weights": {"t": 10}}"#),
        ]))
        .unwrap();
        // The key's order, and the name untrimmed; a collation without a
        // locale is the server's to refuse.
        assert_eq!(
            spec,
            doc! {
                "key": {"b": 1, "a": -1}, "name": " by b ", "unique": true,
                "partialFilterExpression": {"qty": {"$gt": 1}}, "collation": {"strength": 2},
                "expireAfterSeconds": 60, "hidden": true, "weights": {"t": 10},
            }
        );
        let keys: Vec<&str> = spec
            .get_document("key")
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["b", "a"]);
        // Nothing that was not asked for.
        assert_eq!(
            index_spec(&form(&[("key", r#"{"loc": "2dsphere"}"#)])).unwrap(),
            doc! {"key": {"loc": "2dsphere"}}
        );
        // A negative TTL is a number: the server says what is wrong with it.
        assert_eq!(
            index_spec(&form(&[("key", r#"{"a": 1}"#), ("ttl_seconds", "-5")])).unwrap(),
            doc! {"key": {"a": 1}, "expireAfterSeconds": -5}
        );
    }

    #[test]
    fn what_is_wrong_with_the_form_is_said_all_at_once() {
        assert_eq!(
            index_spec(&form(&[])).unwrap_err(),
            ["Key spec is required."]
        );
        assert_eq!(
            index_spec(&form(&[("key", "{}")])).unwrap_err(),
            ["Key spec must be a non-empty JSON object."]
        );
        let errors = index_spec(&form(&[
            ("key", "[1]"),
            ("partial", "{nope"),
            ("ttl_seconds", "soon"),
            ("collation", "3"),
            ("options", "[]"),
        ]))
        .unwrap_err();
        assert_eq!(errors.len(), 5, "{errors:?}");
        assert_eq!(errors[0], "Key spec must be a JSON object.");
        assert!(
            errors[1].starts_with("Partial filter is not valid Extended JSON: "),
            "{errors:?}"
        );
        assert_eq!(errors[2], "Collation must be a JSON object.");
        assert_eq!(errors[3], "TTL must be a whole number of seconds.");
        assert_eq!(errors[4], "Other options must be a JSON object.");
        // An option given twice is not silently one or the other.
        let errors = index_spec(&form(&[
            ("key", r#"{"a": 1}"#),
            ("unique", "true"),
            ("options", r#"{"unique": false}"#),
        ]))
        .unwrap_err();
        assert_eq!(
            errors,
            ["Other options names \"unique\", which the form's own fields already give."]
        );
    }

    #[test]
    fn a_hint_is_a_name_or_a_key() {
        assert_eq!(parse_hint("  ").unwrap(), None);
        assert_eq!(
            parse_hint("qty_1").unwrap(),
            Some(Bson::String("qty_1".into()))
        );
        assert_eq!(
            parse_hint("\"qty_1\"").unwrap(),
            Some(Bson::String("qty_1".into()))
        );
        assert_eq!(
            parse_hint(r#"{"qty": 1}"#).unwrap(),
            Some(Bson::Document(doc! {"qty": 1}))
        );
        assert!(parse_hint("{qty")
            .unwrap_err()
            .starts_with("Hint is not valid Extended JSON"));
    }

    /// The replies below are this server's own (`secantusd-mdb`,
    /// 2026-12-20), cut down to the fields the summary reads.
    #[test]
    fn a_classic_plan_is_summarised_from_its_reply() {
        let reply = doc! {
            "explainVersion": "1",
            "queryPlanner": {
                "namespace": "shop.orders",
                "winningPlan": {
                    "isCached": false,
                    "stage": "SUBPLAN",
                    "inputStage": {
                        "stage": "FETCH",
                        "inputStage": {
                            "stage": "OR",
                            "inputStages": [
                                {"stage": "IXSCAN", "keyPattern": {"qty": 1}, "indexName": "qty_1",
                                 "direction": "forward", "indexBounds": {"qty": ["[1, 1]"]}},
                                {"stage": "IXSCAN", "keyPattern": {"name": 1, "qty": -1},
                                 "indexName": "name_1_qty_-1", "direction": "forward"},
                            ],
                        },
                    },
                },
                "rejectedPlans": [],
            },
            "executionStats": {
                "executionSuccess": true, "nReturned": 30, "executionTimeMillis": 0,
                "totalKeysExamined": 30, "totalDocsExamined": 1200_i64,
            },
        };
        let (rows, items) = summary(&reply);
        let lines: Vec<(u64, &str)> = rows
            .iter()
            .map(|row| {
                (
                    row["depth"].as_u64().unwrap(),
                    row["stage"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            lines,
            [
                (0, "SUBPLAN"),
                (1, "FETCH"),
                (2, "OR"),
                (3, "IXSCAN"),
                (3, "IXSCAN")
            ]
        );
        assert_eq!(rows[3]["stage_class"], "ixscan");
        assert_eq!(
            rows[3]["details"],
            json!([
                {"name": "indexName", "value": "qty_1"},
                {"name": "direction", "value": "forward"},
                {"name": "keyPattern", "value": "{\"qty\":1}"},
                {"name": "indexBounds", "value": "{\"qty\":[\"[1, 1]\"]}"},
            ])
        );
        let said: Vec<(&str, &str)> = items
            .iter()
            .map(|item| {
                (
                    item["label"].as_str().unwrap(),
                    item["value"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            said,
            [
                ("Winning plan", "SUBPLAN → FETCH → OR → IXSCAN → IXSCAN"),
                ("Index used", "qty_1, name_1_qty_-1"),
                ("Rejected plans", "0"),
                ("Documents returned", "30"),
                ("Keys examined", "30"),
                ("Documents examined", "1,200"),
                ("Execution time", "0 ms"),
                ("Explain version", "1"),
            ]
        );
    }

    #[test]
    fn a_slot_based_plan_is_read_from_its_query_plan() {
        let reply = doc! {
            "explainVersion": "2",
            "queryPlanner": {
                "winningPlan": {
                    "isCached": false,
                    "queryPlan": {
                        "stage": "SORT", "planNodeId": 2,
                        "inputStage": {"stage": "COLLSCAN", "planNodeId": 1, "direction": "forward",
                                       "filter": {"x": {"$eq": 1}}},
                    },
                    "slotBasedPlan": {"slots": "$$RESULT=s5", "stages": "[2] sort ..."},
                },
            },
        };
        let (rows, items) = summary(&reply);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1]["stage"], "COLLSCAN");
        assert_eq!(items[0]["value"], "SORT → COLLSCAN");
        assert_eq!(items[1]["value"], "none");
        assert_eq!(
            items[2],
            json!({"label": "Engine", "value": "slot-based (SBE)"})
        );
        assert_eq!(items[3], json!({"label": "Explain version", "value": "2"}));
    }

    #[test]
    fn a_reply_without_a_plan_has_no_summary_of_one() {
        let (rows, items) = summary(&doc! {"ok": 1.0});
        assert!(rows.is_empty() && items.is_empty());
        // A stage named with markup is a class of letters and digits.
        let (rows, _) = summary(&doc! {
            "queryPlanner": {"winningPlan": {"stage": "X\" onload=\"y <b>"}},
        });
        assert_eq!(rows[0]["stage_class"], "xonloadyb");
    }
}
