//! `mapReduce` — the canonical count shape, without a JavaScript engine.
//!
//! `mapReduce` takes JavaScript function bodies, and SecantusDB ships no JS
//! runtime; evaluating arbitrary map/reduce is deliberately out of scope (the
//! command is deprecated in MongoDB 5.0 and slated for removal). What real
//! deployments overwhelmingly use it for is "count documents by field", which
//! has one canonical spelling:
//!
//! ```javascript
//! map:    function() { emit(this.<field>, 1); }
//! reduce: function(key, values) { return values.length; }
//! ```
//!
//! That shape is recognised and translated to a `$group` count, which the
//! aggregation engine already does correctly. Anything else is refused as a
//! mongod started with `--noscripting` refuses it (31264, measured 8.2.11).
//! It used to answer `ok: 1` with no results, a silent wrong answer.
//!
//! Ported from `commands.py::_map_reduce`: the pattern match and the
//! double-typed `value`. A named `out` is refused with 31264, as a
//! `--noscripting` mongod refuses it (the Python server answers 9).

use bson::{doc, Bson, Document};

use crate::util::{command_error, decode_docs};
use crate::{CommandContext, CommandError, HandlerResult};

/// The field name in `emit(this.<field>, 1)`, or None when `map` is not the
/// canonical count shape.
///
/// Hand-parsed rather than pulled in as a regex dependency: the accepted shape
/// is fixed and narrow, so the scan is a few `find`s. Whitespace is allowed
/// anywhere the JS tokeniser would allow it (`emit ( this . x , 1 )`).
fn emitted_count_field(map_fn: &str) -> Option<String> {
    let after_emit = {
        let at = map_fn.find("emit")?;
        let rest = map_fn[at + "emit".len()..].trim_start();
        rest.strip_prefix('(')?.trim_start()
    };
    let after_this = after_emit.strip_prefix("this")?.trim_start();
    let after_dot = after_this.strip_prefix('.')?.trim_start();
    let end = after_dot
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(after_dot.len());
    let field = &after_dot[..end];
    if field.is_empty() {
        return None;
    }
    // ... , 1 )
    let rest = after_dot[end..].trim_start();
    let rest = rest.strip_prefix(',')?.trim_start();
    let rest = rest.strip_prefix('1')?.trim_start();
    rest.strip_prefix(')')?;
    Some(field.to_string())
}

/// Whether `reduce` is the canonical "count the values" body.
fn reduces_by_counting(reduce_fn: &str) -> bool {
    reduce_fn.contains("values.length")
}

/// Whether `v` is JavaScript as `mapReduce` takes it: a string, or code that
/// carries no scope of its own.
fn is_code(v: &Bson) -> bool {
    matches!(v, Bson::String(_) | Bson::JavaScriptCode(_))
}

fn bad(message: impl Into<String>) -> CommandError {
    CommandError::new(2, "BadValue", message)
}

/// One of `mapReduce`'s own fields, as mongod parses it.
pub(crate) fn field(key: &str, value: &Bson) -> Result<(), CommandError> {
    let typed = |fits: bool, expected: &str| {
        if fits || matches!(value, Bson::Null) {
            return Ok(());
        }
        Err(CommandError::new(
            14,
            "TypeMismatch",
            format!(
                "BSON field 'mapReduce.{key}' is the wrong type '{}', expected {expected}",
                secantus_core::query::bson_type_name(value)
            ),
        ))
    };
    match key {
        "finalize" if matches!(value, Bson::Null) => Ok(()),
        "map" | "reduce" | "finalize" if !is_code(value) => {
            Err(bad(format!("'{key}' must be of string or code type")))
        }
        "out" => out(value),
        "scope" if !matches!(value, Bson::Null | Bson::Document(_)) => {
            Err(bad("'scope' must be an object"))
        }
        "query" | "sort" | "collation" => {
            typed(matches!(value, Bson::Document(_)), "type 'object'")
        }
        "limit" => typed(
            matches!(
                value,
                Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
            ),
            "types '[decimal, int, long, double]'",
        ),
        "jsMode" | "verbose" | "bypassDocumentValidation" => {
            typed(matches!(value, Bson::Boolean(_)), "type 'bool'")
        }
        _ => Ok(()),
    }
}

/// `out`: a collection's name, or how the results go into one.
fn out(value: &Bson) -> Result<(), CommandError> {
    const KINDS: [&str; 3] = ["replace", "merge", "reduce"];
    let out = match value {
        Bson::String(_) => return Ok(()),
        Bson::Document(out) => out,
        _ => return Err(bad("'out' must be either a string or an object")),
    };
    if let Some(inline) = out.get("inline") {
        if out.len() > 1 {
            return Err(CommandError::new(
                72,
                "InvalidOptions",
                "'inline' must be specified alone",
            ));
        }
        // Compared by value: `as_i64` reads `1.5` as 1.
        let numeric = !matches!(inline, Bson::Boolean(_)) && crate::util::as_i64(inline).is_some();
        if !numeric || secantus_core::order::cmp(inline, &Bson::Int32(1)).is_ne() {
            return Err(bad("'inline' takes only numeric '1'"));
        }
        return Ok(());
    }
    let Some(kind) = out.keys().find(|k| KINDS.contains(&k.as_str())) else {
        return Err(bad("'out' requires 'replace', 'merge' or 'reduce'"));
    };
    if !matches!(out.get(kind), Some(Bson::String(_))) {
        return Err(bad(format!(
            "'{kind}' supports only string consisting of output collection name"
        )));
    }
    if !matches!(out.get("db"), None | Some(Bson::String(_))) {
        return Err(bad("db field value must be string"));
    }
    for flag in ["sharded", "nonAtomic"] {
        if !matches!(out.get(flag), None | Some(Bson::Boolean(true))) {
            return Err(bad(format!("{flag} field value must be true")));
        }
    }
    let taken = |k: &String| k == kind || matches!(k.as_str(), "db" | "sharded" | "nonAtomic");
    if !out.keys().all(taken) {
        return Err(bad(
            "'out' supports only output type with collection name, optional 'sharded' and \
             optional 'db'",
        ));
    }
    Ok(())
}

/// What mongod checks of a parsed `mapReduce` before it runs any of it.
fn refusal(doc: &Document, coll: &str, ctx: &CommandContext) -> Result<(), CommandError> {
    let storage = ctx.storage()?;
    if crate::views::is_view(storage, &ctx.db_name, coll)
        || crate::ts_store::layout_of(storage, &ctx.db_name, coll).is_some()
    {
        return Err(CommandError::new(
            166,
            "CommandNotSupportedOnView",
            "mapReduce on a view is not supported",
        ));
    }
    let named = match doc.get("out") {
        Some(Bson::String(target)) => Some((ctx.db_name.as_str(), target.as_str())),
        Some(Bson::Document(out)) => ["replace", "merge", "reduce"]
            .iter()
            .find_map(|kind| out.get_str(kind).ok())
            .map(|target| (out.get_str("db").unwrap_or(&ctx.db_name), target)),
        _ => None,
    };
    if let Some((db, target)) = named {
        if target.is_empty() || db.is_empty() || db.contains('.') {
            return Err(CommandError::new(
                73,
                "InvalidNamespace",
                format!("Invalid output namespace {db} for MapReduce"),
            ));
        }
        let internal = matches!(db, "admin" | "config" | "local");
        if internal && db == ctx.db_name {
            return Err(CommandError::new(
                31321,
                "Location31321",
                format!("Can't output mapReduce results to internal DB {db}"),
            ));
        }
        if internal {
            return Err(CommandError::new(
                115,
                "CommandNotSupported",
                "cannot target internal database as output",
            ));
        }
    }
    crate::util::requested_collation(doc)?;
    if doc.get_document("sort").is_ok_and(Document::is_empty) {
        return Err(CommandError::new(
            15976,
            "Location15976",
            "The mapReduce sort option must have at least one sort key",
        ));
    }
    let limit = doc.get("limit").and_then(crate::util::as_i64);
    if limit.is_some_and(|n| n <= 0) {
        return Err(CommandError::new(
            15958,
            "Location15958",
            "The limit specified to mapReduce must be positive",
        ));
    }
    let problem = doc
        .get_document("query")
        .ok()
        .and_then(secantus_core::query::parse_refusal)
        .or_else(|| {
            doc.get_document("sort")
                .ok()
                .and_then(crate::argtypes::sort_spec_problem)
        });
    // There are no sharded collections here, and it makes none.
    let out = doc.get_document("out").ok();
    let problem = problem.or_else(|| {
        let out = out.filter(|out| out.contains_key("sharded"))?;
        let why = if out.contains_key("replace") {
            "Combination of 'out.sharded' and 'replace' output mode is not supported. Cannot \
             replace an existing sharded collection or create a new sharded collection. Please \
             create the sharded collection first and use a different output mode or consider \
             using an unsharded collection."
        } else {
            "Cannot use mapReduce to create a new sharded collection. Please create and shard \
             the target collection before proceeding."
        };
        Some((72, why.to_string()))
    });
    match problem {
        Some((code, why)) => Err(CommandError::new(
            code,
            crate::util::error_code_name(code),
            format!("MapReduce internal error :: caused by :: {why}"),
        )),
        None => Ok(()),
    }
}

pub fn map_reduce(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    let coll = match doc.get("mapReduce").or_else(|| doc.get("mapreduce")) {
        Some(Bson::String(s)) if s.is_empty() => {
            return Err(CommandError::new(
                73,
                "InvalidNamespace",
                format!("Invalid namespace specified: {}", ctx.db_name),
            ))
        }
        Some(Bson::String(s)) => s.clone(),
        other => {
            return Err(CommandError::new(
                73,
                "InvalidNamespace",
                format!(
                    "Collection name has invalid type {}",
                    other.map_or("missing", secantus_core::query::bson_type_name)
                ),
            ))
        }
    };
    refusal(doc, &coll, ctx)?;

    // Only inline output of the one recognised shape runs. Writing a result
    // into a collection would need the real map/reduce semantics, and the
    // count shape written there alone would be a stand-in (Joe,
    // 2026-10-16): anything else is what a mongod with no JavaScript engine
    // answers (`--noscripting`, measured 8.2.11, a named `out` included,
    // 2026-10-20).
    let inline = matches!(doc.get("out"), Some(Bson::Document(d)) if d.contains_key("inline"));
    let map_fn = js_body(doc.get("map"));
    let reduce_fn = js_body(doc.get("reduce"));
    // A `finalize` is JavaScript too, and a collation would decide which
    // values are one key.
    let more = !matches!(doc.get("finalize"), None | Some(Bson::Null))
        || doc.get_document("collation").is_ok_and(|c| !c.is_empty());

    let Some(field) =
        emitted_count_field(&map_fn).filter(|_| inline && !more && reduces_by_counting(&reduce_fn))
    else {
        return Ok(CommandError::new(
            31264,
            "Location31264",
            format!(
                "Executor error during MapReduce command on namespace: {}.{coll} :: caused by \
                 :: Cannot run server-side javascript without the javascript engine enabled",
                ctx.db_name
            ),
        )
        .into_reply());
    };

    let storage = ctx.storage()?;
    let query = doc.get_document("query").cloned().unwrap_or_default();
    let batch = storage
        .find(&ctx.db_name, &coll, &query, None, None)
        .map_err(command_error)?;
    let docs = decode_docs(batch)?;

    let mut stages = Vec::new();
    if let Ok(sort) = doc.get_document("sort") {
        stages.push(Bson::Document(doc! {"$sort": sort.clone()}));
    }
    if let Some(limit) = doc.get("limit").and_then(crate::util::as_i64) {
        stages.push(Bson::Document(doc! {"$limit": limit}));
    }
    stages.push(Bson::Document(doc! {
        "$group": { "_id": format!("${field}"), "value": { "$sum": 1 } }
    }));
    let grouped = secantus_core::aggregate::apply_pipeline(
        docs,
        &stages,
        &secantus_core::vars::Vars::new(),
        None,
    )
    .map_err(|_| {
        CommandError::new(
            2,
            "BadValue",
            "mapReduce could not evaluate the map function",
        )
    })?;

    // Real mongod always returns `value` as a double — its JS engine has no
    // integer type — and drivers decode it as one. The Java driver's
    // `readDouble` throws outright on an Int32, so the cast is load-bearing,
    // not cosmetic.
    let results: Vec<Bson> = grouped
        .into_iter()
        .map(|mut d| {
            if let Some(v) = d.get("value").and_then(count_as_double) {
                d.insert("value", Bson::Double(v));
            }
            // So with an int32 key: an int64 alone keeps its type there.
            if let Some(Bson::Int32(key)) = d.get("_id") {
                d.insert("_id", Bson::Double(f64::from(*key)));
            }
            Bson::Document(d)
        })
        .collect();

    Ok(doc! { "results": Bson::Array(results), "ok": 1.0 })
}

/// A `$sum` count as an `f64`, or None when the value is already a double (or
/// something else we should leave alone). Booleans are not counts.
fn count_as_double(v: &Bson) -> Option<f64> {
    match v {
        Bson::Int32(i) => Some(f64::from(*i)),
        Bson::Int64(i) => Some(*i as f64),
        _ => None,
    }
}

/// The JS source of a `map` / `reduce` argument. Drivers may send it as a
/// string or as BSON `Code`; both carry the same body.
fn js_body(v: Option<&Bson>) -> String {
    match v {
        Some(Bson::String(s)) => s.clone(),
        Some(Bson::JavaScriptCode(s)) => s.clone(),
        Some(Bson::JavaScriptCodeWithScope(cws)) => cws.code.clone(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{RawHint, Storage, StorageError, UpdateOutcome};
    use std::sync::Arc;

    /// A collection of fixed documents — enough to drive the handler's one
    /// storage call (`find` with an empty filter).
    struct Docs(Vec<Document>);

    impl Storage for Docs {
        fn find(
            &self,
            _db: &str,
            _coll: &str,
            _filter: &Document,
            _sort: Option<&Document>,
            _hint: Option<RawHint<'_>>,
        ) -> Result<Vec<Vec<u8>>, StorageError> {
            Ok(self
                .0
                .iter()
                .map(|d| bson::to_vec(d).expect("encodable"))
                .collect())
        }
        fn insert(
            &self,
            _db: &str,
            _coll: &str,
            _docs: Vec<Vec<u8>>,
            _ordered: bool,
        ) -> Result<(usize, Vec<Document>), StorageError> {
            Ok((0, Vec::new()))
        }
        fn update_matching(
            &self,
            _db: &str,
            _coll: &str,
            _filter: &Document,
            _update: &Document,
            _multi: bool,
            _upsert: bool,
        ) -> Result<UpdateOutcome, StorageError> {
            Ok(UpdateOutcome::default())
        }
        fn delete_matching(
            &self,
            _db: &str,
            _coll: &str,
            _filter: &Document,
            _limit: usize,
        ) -> Result<usize, StorageError> {
            Ok(0)
        }
        fn count_matching(
            &self,
            _db: &str,
            _coll: &str,
            _filter: &Document,
        ) -> Result<usize, StorageError> {
            Ok(0)
        }
    }

    fn ctx_with(docs: Vec<Document>) -> CommandContext {
        let mut ctx = CommandContext::new(1);
        ctx.db_name = "db".to_string();
        ctx.storage = Some(Arc::new(Docs(docs)) as Arc<dyn Storage>);
        ctx
    }

    fn run(cmd: Document, docs: Vec<Document>) -> Document {
        let mut ctx = ctx_with(docs);
        map_reduce(&cmd, &mut ctx).expect("handler returns a reply")
    }

    const MAP: &str = "function() { emit(this.tag, 1); }";
    const REDUCE: &str = "function(key, values) { return values.length; }";

    #[test]
    fn counts_by_the_emitted_field() {
        let reply = run(
            doc! {"mapReduce": "c", "map": MAP, "reduce": REDUCE, "out": {"inline": 1}},
            vec![doc! {"tag": "a"}, doc! {"tag": "b"}, doc! {"tag": "a"}],
        );
        assert_eq!(reply.get_f64("ok").unwrap(), 1.0);
        let mut got: Vec<(String, f64)> = reply
            .get_array("results")
            .unwrap()
            .iter()
            .map(|b| {
                let d = b.as_document().unwrap();
                (
                    d.get_str("_id").unwrap().to_string(),
                    // The count MUST be a double: the Java driver's readDouble
                    // throws on an Int32, which is what made this a gauge
                    // failure rather than a cosmetic difference.
                    d.get_f64("value").expect("value is a double"),
                )
            })
            .collect();
        got.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(got, vec![("a".to_string(), 2.0), ("b".to_string(), 1.0)]);
    }

    #[test]
    fn both_spellings_reach_the_handler_through_dispatch() {
        // Registration is as load-bearing as the handler: an unregistered name
        // is `59 CommandNotFound`, which is what the Java gauge saw. mongod
        // accepts the lowercase alias too.
        assert!(crate::lookup_for_test("mapReduce").is_some());
        assert!(crate::lookup_for_test("mapreduce").is_some());
    }

    #[test]
    fn non_inline_output_is_refused() {
        let reply = run(
            doc! {"mapReduce": "c", "map": MAP, "reduce": REDUCE, "out": "results_coll"},
            vec![doc! {"tag": "a"}],
        );
        // As a mongod with no JavaScript engine refuses it (8.2.11).
        assert_eq!(reply.get_f64("ok").unwrap(), 0.0);
        assert_eq!(reply.get_i32("code").unwrap(), 31264);
    }

    #[test]
    fn an_unevaluatable_body_is_refused_as_without_javascript() {
        // An empty `ok: 1` was a silent wrong answer; a mongod started with
        // `--noscripting` answers 31264 (8.2.11).
        let reply = run(
            doc! {
                "mapReduce": "c",
                "map": "function() { emit(this.a + this.b, 1); }",
                "reduce": REDUCE,
                "out": {"inline": 1},
            },
            vec![doc! {"a": 1, "b": 2}],
        );
        assert_eq!(reply.get_f64("ok").unwrap(), 0.0);
        assert_eq!(reply.get_i32("code").unwrap(), 31264);
        assert!(reply
            .get_str("errmsg")
            .unwrap()
            .ends_with("Cannot run server-side javascript without the javascript engine enabled"));
    }

    #[test]
    fn recognises_the_canonical_emit_shape() {
        assert_eq!(
            emitted_count_field("function() { emit(this.name, 1); }").as_deref(),
            Some("name")
        );
        // Whitespace anywhere the JS tokeniser allows it.
        assert_eq!(
            emitted_count_field("function () { emit ( this . user_id , 1 ) ; }").as_deref(),
            Some("user_id")
        );
    }

    #[test]
    fn rejects_shapes_it_cannot_evaluate() {
        // A different emitted value, a computed key, a non-`this` source, and a
        // body with no emit at all must all decline rather than silently count.
        for src in [
            "function() { emit(this.name, 2); }",
            "function() { emit(this.name.toLowerCase(), 1); }",
            "function() { emit(key, 1); }",
            "function() { return 1; }",
            "",
        ] {
            assert!(
                emitted_count_field(src).is_none(),
                "should not be read as a count: {src}"
            );
        }
    }

    #[test]
    fn only_the_counting_reduce_qualifies() {
        assert!(reduces_by_counting(
            "function(key, values) { return values.length; }"
        ));
        assert!(!reduces_by_counting(
            "function(key, values) { return Array.sum(values); }"
        ));
    }

    #[test]
    fn counts_are_doubles_ints_only() {
        assert_eq!(count_as_double(&Bson::Int32(3)), Some(3.0));
        assert_eq!(count_as_double(&Bson::Int64(3)), Some(3.0));
        assert_eq!(count_as_double(&Bson::Double(3.0)), None);
        assert_eq!(count_as_double(&Bson::Boolean(true)), None);
    }

    #[test]
    fn js_body_accepts_string_and_code() {
        assert_eq!(js_body(Some(&Bson::String("x".into()))), "x");
        assert_eq!(js_body(Some(&Bson::JavaScriptCode("y".into()))), "y");
        assert_eq!(js_body(None), "");
    }
}
