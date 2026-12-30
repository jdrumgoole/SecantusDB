//! Query matching — Rust port of `secantus.query.matches` (the field-level and
//! document-level operators), the second leaf engine of the rewrite.
//!
//! Design: faithful where it's cheap to be, **fall back to Python otherwise**.
//! Any construct this module can't reproduce byte-for-byte signals `Fallback`,
//! which the Python shim turns into "run the pure-Python matcher instead". That
//! keeps the port strictly correct: the operators handled here match the Python
//! implementation exactly (pinned by `tests/test_rust_query_parity.py`), and
//! everything else (geo, structural/compound equality, exotic BSON types) defers
//! to Python. `$jsonSchema` is translated into mongod's own match-expression
//! tree by `crate::jsonschema`, a port of its `JSONSchemaParser`. `$expr` is handled via
//! the Rust expression
//! evaluator; `$all` via its Python-`==`. A `collation` is threaded through
//! string comparisons and handled for the ASCII-safe cases (see
//! `crate::collation`), deferring non-ASCII / `numericOrdering` to Python.
//!
//! **Regex** (`$regex` + `$options`, and a bare BSON `RegularExpression` value)
//! is matched with `re.search` semantics (unanchored `is_match`; options
//! `i`/`m`/`s`/`x` map to flags; other flag chars are ignored, mirroring
//! Python's `_re_flags`). The linear `regex` crate is tried first (the fast
//! path for almost every pattern); patterns it can't compile — backreferences,
//! lookaround (e.g. the `^(?!system\.)` pymongo emits for listCollections), etc.
//! — fall back to the backtracking `fancy-regex`. Only patterns neither engine
//! compiles, or those over the 1000-char cap, signal `Fallback` (defer to
//! Python `re`). Known divergence from Python/PCRE on the linear path: the
//! crate's `$` matches only the end of the haystack, not before a trailing `\n`
//! (backlog §7).

use std::cmp::Ordering;

use crate::vars::Vars;
use bson::{Bson, Document, RawBsonRef, RawDocument};

use crate::collation::{self, Collation};
use crate::{expressions, numeric, regexutil};

/// Signal that the pure-Python matcher must handle this query/value.
pub use crate::fallback::Fallback;

type R = Result<bool, Fallback>;

/// Entry point. `Ok(b)` is the match result; `Err(Fallback::Defer)` means defer to
/// Python (the query uses something not ported yet). `vars` carries user vars
/// for `$expr`; `coll` is the active collation (or `None`).
pub fn matches(doc: &Document, query: &Document, vars: &Vars, coll: Option<&Collation>) -> R {
    // A caller with no collation of its own inherits the active one: an
    // `arrayFilters` or `$pull` condition inside a collated update, a
    // `$match` inside a collated pipeline.
    let inherited = if coll.is_none() {
        collation::active()
    } else {
        None
    };
    let coll = coll.or(inherited.as_ref());
    for (k, v) in query.iter() {
        if !match_clause(doc, k, v, vars, coll)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Raw-BSON entry point: match `query` against `raw` **without** materialising
/// the whole document into an owned `Document`. Only the fields the filter
/// actually reaches are decoded (`resolve_path_raw` converts just those leaves
/// to owned `Bson`), so a selective filter over a wide document skips decoding
/// every sibling field — the scan-path materialization tax
/// (`tasks/rust-perf-findings.md`, Finding 1). Result is identical to
/// `matches(&raw.to_document(), ...)`; the parity suite pins it bool-for-bool
/// against the owned matcher. `$expr` / `$jsonSchema` need the whole document,
/// so those single clauses fall back to a full decode. Any raw-parse hiccup
/// signals `Fallback` (defer to the pure-Python matcher), never a wrong answer.
pub fn matches_raw(
    raw: &RawDocument,
    query: &Document,
    vars: &Vars,
    coll: Option<&Collation>,
) -> R {
    let inherited = if coll.is_none() {
        collation::active()
    } else {
        None
    };
    let coll = coll.or(inherited.as_ref());
    for (k, v) in query.iter() {
        if !match_clause_raw(raw, k, v, vars, coll)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The array `$and` / `$or` / `$nor` require, or mongod's parse error. Both the
/// raw and the materialised matcher validate through this so they cannot drift.
fn doc_op_array<'a>(key: &str, cond: &'a Bson) -> Result<&'a Vec<Bson>, Fallback> {
    let Some(arr) = cond.as_array() else {
        return Err(Fallback::mongo(
            2,
            format!("{key} argument must be an array"),
        ));
    };
    if arr.is_empty() {
        return Err(Fallback::mongo(
            2,
            format!("{key} argument must be a non-empty array"),
        ));
    }
    Ok(arr)
}

fn match_clause_raw(
    raw: &RawDocument,
    key: &str,
    cond: &Bson,
    vars: &Vars,
    coll: Option<&Collation>,
) -> R {
    match key {
        "$and" => {
            for c in doc_op_array(key, cond)? {
                if !matches_raw(raw, as_doc_entry(key, c)?, vars, coll)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        "$or" => {
            for c in doc_op_array(key, cond)? {
                if matches_raw(raw, as_doc_entry(key, c)?, vars, coll)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        "$nor" => {
            for c in doc_op_array(key, cond)? {
                if matches_raw(raw, as_doc_entry(key, c)?, vars, coll)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        "$comment" => Ok(true),
        // These operators inspect the whole document, so there's nothing to save
        // by staying raw — decode once and delegate this clause to the owned
        // matcher.
        "$expr" | "$jsonSchema" | "$alwaysTrue" | "$alwaysFalse" | "$sampleRate" => {
            // Lossless, so a string that is not UTF-8 decodes (RM-222).
            let doc = crate::bsondoc::from_bytes(raw.as_bytes()).map_err(|_| Fallback::Defer)?;
            match_clause(&doc, key, cond, vars, coll)
        }
        // $where runs user JavaScript. SecantusDB embeds no script engine, and
        // mongod has a supported configuration with the same property --
        // `--noscripting` -- which refuses $where with exactly this code and
        // message (measured 8.2.11, 2026-09-29). Refusing as that mongod does
        // keeps the Rust server on a real mongod's error surface; `Defer` sent
        // it to the generic "construct the Rust server does not support"
        // BadValue, which is our implementation leaking onto the wire.
        "$where" => Err(where_refusal(cond)),
        // Each names a field wherever a query may name one, and what it is given
        // is a value whatever it looks like: `{$ref: {$in: ["x"]}}` compares
        // with that document (measured 8.2.11, 2026-12-30).
        _ if is_reference_field(key) => {
            let reached = resolve_path_raw(raw, key)?;
            let refs: Vec<Cand> = reached
                .iter()
                .map(|(o, expandable)| Cand::new(o.as_ref(), *expandable))
                .collect();
            eq_with_array(&refs, cond, coll, true)
        }
        // A top-level name mongod does not know is its own error (measured
        // 8.2.11, 2026-10-01); the other known ones still defer.
        _ if key.starts_with('$') && !KNOWN_TOP_LEVEL_OPERATORS.contains(&key) => {
            Err(unknown_top_level_operator(key))
        }
        "$text" => {
            let doc = crate::bsondoc::from_bytes(raw.as_bytes()).map_err(|_| Fallback::Defer)?;
            crate::fts::matches(&doc, cond).ok_or(Fallback::Defer)
        }
        _ if key.starts_with('$') => Err(Fallback::Defer),
        _ if internal_expr_split(cond).is_some() => {
            let doc = crate::bsondoc::from_bytes(raw.as_bytes()).map_err(|_| Fallback::Defer)?;
            match_clause(&doc, key, cond, vars, coll)
        }
        _ => {
            let reached = resolve_path_raw(raw, key)?;
            let refs: Vec<Cand> = reached
                .iter()
                .map(|(o, expandable)| Cand::new(o.as_ref(), *expandable))
                .collect();
            field_matches(&refs, cond, coll, key)
        }
    }
}

/// Raw-BSON [`resolve_path`]: the same dotted-path walk (into sub-documents by
/// key, into arrays by numeric index, fanning out over array elements for
/// non-index parts) over a [`RawDocument`], decoding **only** the reached values
/// into owned `Bson`. Returns `Fallback` on a raw-parse error so the caller
/// defers rather than guessing.
/// The raw-BSON twin of [`resolve_path`], returning owned values plus each
/// one's `expandable` flag (see [`Cand`]).
fn resolve_path_raw(raw: &RawDocument, path: &str) -> Result<Vec<(Option<Bson>, bool)>, Fallback> {
    match resolve_path_raw_strict(raw, path) {
        Ok(found) => Ok(found),
        // The crate's raw reader refuses a string or a name that is not
        // UTF-8 (RM-222). Decode the document keeping those bytes and walk
        // it as the owned matcher does; a document that does not decode at
        // all still defers.
        Err(Fallback::Defer) => {
            let doc = crate::bsondoc::from_bytes(raw.as_bytes()).map_err(|_| Fallback::Defer)?;
            Ok(resolve_path(&doc, path)
                .into_iter()
                .map(|c| (c.value.cloned(), c.expandable))
                .collect())
        }
        Err(e) => Err(e),
    }
}

fn resolve_path_raw_strict(
    raw: &RawDocument,
    path: &str,
) -> Result<Vec<(Option<Bson>, bool)>, Fallback> {
    let mut parts = path.split('.').peekable();
    let first = parts.next().unwrap_or("");
    let mut current: Vec<(Option<RawBsonRef>, bool)> =
        vec![(raw.get(first).map_err(|_| Fallback::Defer)?, true)];
    while let Some(part) = parts.next() {
        let last = parts.peek().is_none();
        let mut nxt: Vec<(Option<RawBsonRef>, bool)> = Vec::new();
        for (cur, expandable) in current.iter().copied() {
            match cur {
                Some(RawBsonRef::Document(d)) => {
                    nxt.push((d.get(part).map_err(|_| Fallback::Defer)?, true))
                }
                // A trailing EMPTY component over an array is no step at all
                // (see `resolve_path`).
                Some(a @ RawBsonRef::Array(_)) if part.is_empty() && last => {
                    nxt.push((Some(a), true))
                }
                Some(RawBsonRef::Array(arr)) => {
                    // A numeric component means BOTH readings, exactly as in
                    // `resolve_path`: the element at that INDEX and the field of
                    // that name in each element. This path is the raw-BSON fast
                    // lane, so it must agree with the owned one or the same
                    // query answers differently depending on which ran.
                    let numeric = is_array_index(part);
                    if numeric {
                        let idx: usize = part.parse().map_err(|_| Fallback::Defer)?;
                        // The INDEX reading, marked so the matcher does not
                        // expand it again; an absent position is no
                        // candidate (RM-1049, see `resolve_path`).
                        if let Some(at) = arr.get(idx).map_err(|_| Fallback::Defer)? {
                            nxt.push((Some(at), false));
                        }
                    }
                    for elem in arr {
                        if let RawBsonRef::Document(ed) = elem.map_err(|_| Fallback::Defer)? {
                            nxt.push((ed.get(part).map_err(|_| Fallback::Defer)?, true));
                        }
                    }
                }
                // A scalar reached by position has nothing further (RM-1049).
                _ if !expandable => {}
                _ => nxt.push((None, true)),
            }
        }
        current = nxt;
    }
    current
        .into_iter()
        .map(|(o, expandable)| match o {
            Some(rbr) => Bson::try_from(rbr)
                .map(|b| (Some(b), expandable))
                .map_err(|_| Fallback::Defer),
            None => Ok((None, expandable)),
        })
        .collect()
}

/// One `$and` / `$or` / `$nor` entry, which must be a document.
/// What mongod 8.2.11 does with `{$expr: {$in: ["$field", [constants]]}}`
/// under a collation, reproduced because it changes the documents returned.
///
/// mongod adds a plain `{field: {$in: [...]}}` beside such an `$expr` so an
/// index can serve it, and that added predicate compares by VALUE, ignoring
/// the collation. Both must hold, so the collation never widens the match:
/// with strength 2, `{$expr: {$in: ["$s", ["B"]]}}` finds `"B"` and not
/// `"b"`, while `{$expr: {$eq: ["$s", "B"]}}` finds both. Measured
/// 2026-10-10 for a field path or `$$ROOT.path` against an array (or a
/// `$literal` array) of scalars, at the top of the `$expr` or under its
/// `$and`. Under `$or` / `$not`, with a computed left side, or with an array
/// among the constants, the collation applies and this is not reached.
fn expr_in_by_value(doc: &Document, expr: &Bson, vars: &Vars, coll: Option<&Collation>) -> R {
    if coll.is_none() {
        return Ok(true);
    }
    let Bson::Document(e) = expr else {
        return Ok(true);
    };
    if let Some(Bson::Array(parts)) = e.get("$and") {
        for p in parts {
            if !expr_in_by_value(doc, p, vars, coll)? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    let Some(Bson::Array(pair)) = e.get("$in").filter(|_| e.len() == 1) else {
        return Ok(true);
    };
    let [Bson::String(path), list] = pair.as_slice() else {
        return Ok(true);
    };
    let path = path
        .strip_prefix("$$ROOT.")
        .or_else(|| path.strip_prefix('$').filter(|p| !p.starts_with('$')));
    let list = match list {
        Bson::Array(a) => a,
        Bson::Document(d) if d.len() == 1 => match d.get("$literal") {
            Some(Bson::Array(a)) => a,
            _ => return Ok(true),
        },
        _ => return Ok(true),
    };
    let constant = |v: &Bson| match v {
        Bson::Array(_) | Bson::Document(_) => false,
        Bson::String(s) => !s.starts_with('$'),
        _ => true,
    };
    let Some(path) = path.filter(|_| list.iter().all(constant)) else {
        return Ok(true);
    };
    let _binary = collation::activate(None);
    let mut by_value = Document::new();
    by_value.insert(path, bson::doc! { "$in": list.clone() });
    match_field_binary(doc, &by_value, vars)
}

/// `matches` with no collation at all, the active one included.
fn match_field_binary(doc: &Document, query: &Document, vars: &Vars) -> R {
    for (k, v) in query.iter() {
        if !match_clause(doc, k, v, vars, None)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn as_doc_entry<'a>(key: &str, b: &'a Bson) -> Result<&'a Document, Fallback> {
    match b {
        Bson::Document(d) => Ok(d),
        _ => Err(Fallback::mongo(
            2,
            format!("{key} argument's entries must be objects"),
        )),
    }
}

fn match_clause(
    doc: &Document,
    key: &str,
    cond: &Bson,
    vars: &Vars,
    coll: Option<&Collation>,
) -> R {
    match key {
        "$and" => {
            let arr = doc_op_array(key, cond)?;
            for c in arr {
                if !matches(doc, as_doc_entry(key, c)?, vars, coll)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        "$or" => {
            let arr = doc_op_array(key, cond)?;
            for c in arr {
                if matches(doc, as_doc_entry(key, c)?, vars, coll)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        "$nor" => {
            let arr = doc_op_array(key, cond)?;
            for c in arr {
                if matches(doc, as_doc_entry(key, c)?, vars, coll)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        "$comment" => Ok(true),
        "$expr" => {
            // _truthy(evaluate(cond, doc, vars)); the evaluator defers (and so
            // do we) for any expression operator it doesn't yet handle.
            // The expression engine reads the ACTIVE collation, so the one
            // this match was given is made active for the evaluation.
            let value = {
                let _on = coll.map(|c| collation::activate(Some(c)));
                let _filter = expressions::enter_query_filter();
                expressions::evaluate(doc, cond, vars)?
            };
            Ok(expressions::truthy(&value) && expr_in_by_value(doc, cond, vars, coll)?)
        }
        // A schema compares by value alone: `enum: ["A"]` does not admit
        // `"a"` under any collation (measured 8.2.11, 2026-10-10).
        "$jsonSchema" => {
            let _binary = collation::activate(None);
            crate::jsonschema::parse_top(cond)?.eval(doc)
        }
        // mongod rewrites `{$sampleRate: p}` to `{$expr: {$lt: [{$rand: {}},
        // p]}}`: each document matches with probability p, drawn afresh
        // (measured 8.2.11, 2026-10-22).
        "$sampleRate" => Ok(rand::random::<f64>() < sample_rate(cond)?),
        // `$alwaysTrue: 1` / `$alwaysFalse: 1`; any other value is refused.
        "$alwaysTrue" | "$alwaysFalse" => {
            // Any number equal to 1, a Decimal128 included (measured 8.2.11,
            // 2026-10-22).
            let one = match cond {
                Bson::Int32(1) | Bson::Int64(1) => true,
                Bson::Double(d) => *d == 1.0,
                Bson::Decimal128(_) => crate::decimal::decimal_to_i64_exact(cond) == Some(1),
                _ => false,
            };
            if !one {
                return Err(Fallback::mongo(
                    9,
                    format!("{key} must be an integer value of 1"),
                ));
            }
            Ok(key == "$alwaysTrue")
        }
        // $where runs user JavaScript. SecantusDB embeds no script engine, and
        // mongod has a supported configuration with the same property --
        // `--noscripting` -- which refuses $where with exactly this code and
        // message (measured 8.2.11, 2026-09-29). Refusing as that mongod does
        // keeps the Rust server on a real mongod's error surface; `Defer` sent
        // it to the generic "construct the Rust server does not support"
        // BadValue, which is our implementation leaking onto the wire.
        "$where" => Err(where_refusal(cond)),
        // Each names a field wherever a query may name one, and what it is given
        // is a value whatever it looks like: `{$ref: {$in: ["x"]}}` compares
        // with that document (measured 8.2.11, 2026-12-30).
        _ if is_reference_field(key) => eq_with_array(&resolve_path(doc, key), cond, coll, true),
        // A top-level name mongod does not know is its own error (measured
        // 8.2.11, 2026-10-01); the other known ones still defer.
        _ if key.starts_with('$') && !KNOWN_TOP_LEVEL_OPERATORS.contains(&key) => {
            Err(unknown_top_level_operator(key))
        }
        // With the collection's text index, which the command layer puts in.
        "$text" => crate::fts::matches(doc, cond).ok_or(Fallback::Defer),
        _ if key.starts_with('$') => Err(Fallback::Defer),
        _ => match internal_expr_split(cond) {
            Some((internal, rest)) => {
                if !internal
                    .iter()
                    .all(|(op, arg)| internal_expr_matches(doc, key, op, arg))
                {
                    return Ok(false);
                }
                match rest {
                    Some(rest) => field_matches(&resolve_path(doc, key), &rest, coll, key),
                    None => Ok(true),
                }
            }
            None => field_matches(&resolve_path(doc, key), cond, coll, key),
        },
    }
}

/// The `$_internalExpr*` comparisons of a field condition, and what else it
/// holds (`internal_expr_split`).
type InternalExprSplit<'a> = (Vec<(&'a str, &'a Bson)>, Option<Bson>);

/// A field condition's `$_internalExpr*` comparisons and what else it holds
/// (`None` when nothing else), when it has any: mongod parses them as the
/// path-accepting operators they are (`InternalExprComparisonMatchExpression`).
fn internal_expr_split(cond: &Bson) -> Option<InternalExprSplit<'_>> {
    let Bson::Document(d) = cond else {
        return None;
    };
    let is_internal = |k: &str| {
        matches!(
            k,
            "$_internalExprEq"
                | "$_internalExprGt"
                | "$_internalExprGte"
                | "$_internalExprLt"
                | "$_internalExprLte"
        )
    };
    if !d.keys().any(|k| is_internal(k)) {
        return None;
    }
    let internal = d
        .iter()
        .filter(|(k, _)| is_internal(k))
        .map(|(k, v)| (k.as_str(), v))
        .collect();
    let rest: Document = d
        .iter()
        .filter(|(k, _)| !is_internal(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    Some((internal, (!rest.is_empty()).then(|| Bson::Document(rest))))
}

/// One `$_internalExpr*` comparison of `path` in `doc` with `arg`: mongod's
/// comparison with no type bracketing, a missing field below everything, and
/// an array met on the path always matching.
pub fn internal_expr_matches(doc: &Document, path: &str, op: &str, arg: &Bson) -> bool {
    let mut at: Option<&Bson> = None;
    let mut current = doc;
    let last = path.split('.').count() - 1;
    for (n, part) in path.split('.').enumerate() {
        match current.get(part) {
            None => {
                at = None;
                break;
            }
            Some(Bson::Array(_)) => return true,
            Some(Bson::Document(d)) if n < last => current = d,
            Some(v) if n == last => at = Some(v),
            Some(_) => {
                at = None;
                break;
            }
        }
    }
    let ordering = match at {
        Some(v) => crate::order::cmp(v, arg),
        None => std::cmp::Ordering::Less,
    };
    match op {
        "$_internalExprEq" => ordering == std::cmp::Ordering::Equal,
        "$_internalExprGt" => ordering == std::cmp::Ordering::Greater,
        "$_internalExprGte" => ordering != std::cmp::Ordering::Less,
        "$_internalExprLt" => ordering == std::cmp::Ordering::Less,
        "$_internalExprLte" => ordering != std::cmp::Ordering::Greater,
        _ => true,
    }
}

/// mongod's 51091 for a pattern PCRE refuses (measured 8.2.11, 2026-10-01);
/// a pattern the checker does not recognise as malformed still defers.
fn invalid_regex(pattern: &Bson) -> Fallback {
    let pat = match pattern {
        Bson::String(s) => s.as_str(),
        Bson::RegularExpression(r) => r.pattern.as_str(),
        _ => return Fallback::Defer,
    };
    match regexutil::pcre_compile_error(pat) {
        Some(msg) => Fallback::mongo(51091, format!("Regular expression is invalid: {msg}")),
        None => Fallback::Defer,
    }
}

/// mongod's answer to `$where`: a string or JavaScript is parsed and then
/// refused as a `--noscripting` mongod refuses it (see the callers); anything
/// else is "$where got bad type" first (measured 8.2.11, 2026-10-22).
fn where_refusal(cond: &Bson) -> Fallback {
    if matches!(
        cond,
        Bson::String(_) | Bson::JavaScriptCode(_) | Bson::JavaScriptCodeWithScope(_)
    ) {
        Fallback::mongo(6108304, "no globalScriptEngine in $where parsing")
    } else {
        Fallback::mongo(2, "$where got bad type")
    }
}

/// `$elemMatch`'s object form, checked as mongod parses it, before any
/// element is tried: `$expr`, `$where` and `$text` belong to the top-level
/// document only, and a logical operator needs a non-empty array of
/// documents -- at any depth under `$and` / `$or` / `$nor` (measured 8.2.11,
/// 2026-10-22).
fn elem_match_object_check(cond: &Document) -> Result<(), Fallback> {
    for (key, value) in cond {
        match key.as_str() {
            "$where" if SCHEMAS_BARRED.with(std::cell::Cell::get) => {
                return Err(Fallback::mongo(2, "$where is not allowed in this context"))
            }
            "$expr" | "$where" | "$text" | "$sampleRate" => {
                return Err(Fallback::mongo(
                    2,
                    format!("{key} can only be applied to the top-level document"),
                ))
            }
            "$and" | "$or" | "$nor" => {
                for entry in doc_op_array(key, value)? {
                    elem_match_object_check(as_doc_entry(key, entry)?)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Top-level query operators mongod 8.2 recognises.
const KNOWN_TOP_LEVEL_OPERATORS: &[&str] = &[
    "$and",
    "$or",
    "$nor",
    "$expr",
    "$jsonSchema",
    "$where",
    "$comment",
    "$text",
    "$alwaysTrue",
    "$alwaysFalse",
    "$sampleRate",
];

/// mongod's refusal of the first top-level name it does not know in
/// `filter`, looking through `$and` / `$or` / `$nor`. mongod parses a query
/// before it plans one, so a caller that refuses for want of a plan asks
/// this first.
pub fn unknown_top_level_refusal(filter: &Document) -> Option<Fallback> {
    for (key, value) in filter {
        if matches!(key.as_str(), "$and" | "$or" | "$nor") {
            if let Bson::Array(branches) = value {
                for branch in branches {
                    if let Some(refusal) = branch.as_document().and_then(unknown_top_level_refusal)
                    {
                        return Some(refusal);
                    }
                }
            }
        } else if key.starts_with('$')
            && !KNOWN_TOP_LEVEL_OPERATORS.contains(&key.as_str())
            && !is_reference_field(key)
        {
            return Some(unknown_top_level_operator(key));
        }
    }
    None
}

fn unknown_top_level_operator(key: &str) -> Fallback {
    if key == "$not" {
        return Fallback::mongo(
            2,
            "unknown top level operator: $not. If you are trying to negate an entire \
             expression, use $nor.",
        );
    }
    Fallback::mongo(
        2,
        format!(
            "unknown top level operator: {key}. If you have a field name that starts with a \
             '$' symbol, consider using $getField or $setField."
        ),
    )
}

/// Resolve a dotted path into the list of values it reaches, mirroring
/// `secantus.query._resolve_path`: walks into maps and arrays, fans out over
/// array elements for non-index path parts, and yields `None` for MISSING.
/// One candidate value a path resolved to, plus whether the implicit
/// one-level array traversal applies to it.
///
/// `expandable` is FALSE for an array reached by a POSITIONAL index: mongod
/// spends the path step on the index, so `{"v.0": 1}` does NOT match
/// `{v: [[1, 2]]}` even though `1` is inside `v.0`. Every other value is
/// expandable, which is the behaviour every operator had before. Measured
/// 8.2.11, 2026-09-08.
#[derive(Clone, Copy)]
pub struct Cand<'a> {
    pub value: Option<&'a Bson>,
    expandable: bool,
}

impl<'a> Cand<'a> {
    pub fn plain(value: Option<&'a Bson>) -> Self {
        Self {
            value,
            expandable: true,
        }
    }

    /// Rebuild a candidate whose provenance was carried separately -- the raw
    /// path lane resolves into OWNED values, so it cannot hold a `Cand`.
    pub fn new(value: Option<&'a Bson>, expandable: bool) -> Self {
        Self { value, expandable }
    }

    fn positional(value: Option<&'a Bson>) -> Self {
        Self {
            value,
            expandable: false,
        }
    }

    /// The array to traverse into, or `None` when traversal does not apply.
    pub(crate) fn elements(&self, descend: bool) -> Option<&'a Vec<Bson>> {
        match (descend && self.expandable, self.value) {
            (true, Some(Bson::Array(a))) => Some(a),
            _ => None,
        }
    }
}

/// Whether a path component indexes an array: digits only, and no leading zero
/// unless it is `0` itself. `a.00` and `a.01` are field names on mongod, never
/// positions (measured 8.2.11, 2026-10-22).
fn is_array_index(part: &str) -> bool {
    !part.is_empty()
        && part.bytes().all(|b| b.is_ascii_digit())
        && (part == "0" || !part.starts_with('0'))
}

pub(crate) fn resolve_path<'a>(doc: &'a Document, path: &str) -> Vec<Cand<'a>> {
    // Borrow throughout — never clone the document or the values it reaches. The
    // root is always a document, so seed by resolving the first path component
    // against it directly; later components fan out over the borrowed values.
    let mut parts = path.split('.').peekable();
    let first = parts.next().unwrap_or("");
    let mut current: Vec<Cand<'a>> = vec![Cand::plain(doc.get(first))];
    while let Some(part) = parts.next() {
        let last = parts.peek().is_none();
        let mut nxt: Vec<Cand<'a>> = Vec::new();
        for cur in &current {
            match cur.value {
                Some(Bson::Document(d)) => nxt.push(Cand::plain(d.get(part))),
                // A TRAILING empty component over an array is no step at all:
                // the array again, traversed as usual, so `{"a.": 1}` matches
                // `a: [1, [2]]` and `{"a.": [2]}` the inner array. In the
                // middle of a path it is an ordinary field name, read from
                // each element: `{"a..b": 1}` matches `a: [{"": {b: 1}}]` and
                // not `a: [{b: 1}]`. Over a document it is the field named ""
                // (measured 8.2.11, 2026-10-22).
                Some(a @ Bson::Array(_)) if part.is_empty() && last => {
                    nxt.push(Cand::plain(Some(a)))
                }
                Some(Bson::Array(arr)) => {
                    let numeric = is_array_index(part);
                    if numeric {
                        // The INDEX reading. An array reached this way is not
                        // expanded again by the matcher.
                        // A position the array does not have is no
                        // candidate at all, not a missing one: mongod 8.2.11
                        // does not match `{"w.0": null}` to `{w: []}` (RM-1049).
                        if let Some(at) = part.parse::<usize>().ok().and_then(|i| arr.get(i)) {
                            nxt.push(Cand::positional(Some(at)));
                        }
                    }
                    // ... and the FIELD-of-that-name reading, which mongod tries
                    // alongside the index: `{"v.0": 9}` matches
                    // `{v: [{"0": 9}]}`. Skipping it missed those entirely.
                    for elem in arr {
                        if let Bson::Document(ed) = elem {
                            nxt.push(Cand::plain(ed.get(part)));
                        }
                    }
                }
                // A scalar reached BY POSITION (null included) has nothing
                // further: `{"w.0.y": null}` matches neither `{w: [5]}` nor
                // `{w: [null]}` on mongod 8.2.11, while a scalar reached by
                // field name still reads as missing (RM-1049).
                _ if !cur.expandable => {}
                _ => nxt.push(Cand::plain(None)),
            }
        }
        current = nxt;
    }
    current
}

/// Whether a condition document is operators rather than a value: mongod
/// decides by its FIRST key. `{$gt: 1, b: 2}` is operators -- and `b` an
/// unknown one -- while `{x: 1, $b: 2}` is a value, as is a DBRef. Measured
/// 8.2.11, 2026-10-22; requiring every key to start with `$` read the first as
/// a document to compare and the DBRef as unknown operators.
pub fn is_operator_dict(d: &Document) -> bool {
    d.keys().next().is_some_and(|k| k.starts_with('$')) && !is_dbref(d)
}

/// A field a DBRef has, which a query may name as any other field.
pub fn is_reference_field(key: &str) -> bool {
    matches!(key, "$ref" | "$id" | "$db")
}

/// A DBRef, which a query compares with as a value: it holds `$ref` and `$id`,
/// wherever they stand and whatever stands beside them. With one of the two it
/// is a condition, of an operator mongod does not know (measured 8.2.11,
/// 2026-12-30).
pub fn is_dbref(d: &Document) -> bool {
    d.contains_key("$ref") && d.contains_key("$id")
}

/// Field-level query operators this engine recognises (incl. the geo/regex
/// sub-operators handled specially). Used only for error messages — see
/// [`first_unknown_operator`].
const KNOWN_FIELD_OPS: &[&str] = &[
    "$eq",
    "$ne",
    "$gt",
    "$gte",
    "$lt",
    "$lte",
    "$in",
    "$nin",
    "$exists",
    "$not",
    "$type",
    "$size",
    "$all",
    "$elemMatch",
    "$mod",
    "$bitsAllSet",
    "$bitsAnySet",
    "$bitsAllClear",
    "$bitsAnyClear",
    "$geoWithin",
    "$within",
    "$geoIntersects",
    "$near",
    "$nearSphere",
    "$regex",
    "$options",
    "$geometry",
    "$center",
    "$centerSphere",
    "$box",
    "$polygon",
    "$minDistance",
    "$maxDistance",
];

/// The first unrecognised field-level operator in a filter (recursing through
/// `$and`/`$or`/`$nor`), e.g. `$badOperator` for `{x: {$badOperator: 1}}`. Lets
/// the command layer build mongod's "unknown operator"-style message (which the
/// drivers' error-document tests assert names the offending operator) instead of
/// a generic one. `None` when no field operator is unrecognised.
pub fn first_unknown_operator(filter: &Document) -> Option<String> {
    for (k, v) in filter.iter() {
        if k == "$and" || k == "$or" || k == "$nor" {
            if let Bson::Array(arr) = v {
                for sub in arr {
                    if let Bson::Document(d) = sub {
                        if let Some(op) = first_unknown_operator(d) {
                            return Some(op);
                        }
                    }
                }
            }
            continue;
        }
        if k.starts_with('$') {
            continue; // other document-level operators ($expr/$text/$comment/...)
        }
        if let Bson::Document(d) = v {
            if is_operator_dict(d) {
                for op in d.keys() {
                    if !KNOWN_FIELD_OPS.contains(&op.as_str()) {
                        return Some(op.clone());
                    }
                }
            }
        }
    }
    None
}

/// mongod's `$regex` `$options` validation: a string of only `imsxu`. A
/// non-string or an unknown flag defers so the pure engine raises the exact
/// error (BadValue "$options has to be a string" / Location51108).
fn regex_options_ok(arg: &Bson) -> Result<(), Fallback> {
    let Bson::String(s) = arg else {
        return Err(Fallback::mongo(2, "$options has to be a string"));
    };
    regex_flags_ok(s)
}

/// mongod's regex flags are `i m s x u`; anything else -- a NUL included --
/// is 51108, worded with mongod's own leading space (measured 8.2.11,
/// 2026-10-22).
fn regex_flags_ok(flags: &str) -> Result<(), Fallback> {
    match flags
        .chars()
        .find(|c| !matches!(c, 'i' | 'm' | 's' | 'x' | 'u'))
    {
        Some(bad) => Err(Fallback::mongo(
            51108,
            format!(" invalid flag in regex options: {bad}"),
        )),
        None => Ok(()),
    }
}

/// A condition's `$regex` / `$options` pair: `$options` needs a `$regex` and
/// a string of valid flags, and may not join a regex that has its own
/// (measured 8.2.11, 2026-10-22).
fn regex_pair_ok(d: &Document) -> Result<(), Fallback> {
    if let Some(opts) = d.get("$options") {
        if !d.contains_key("$regex") {
            return Err(Fallback::mongo(2, "$options needs a $regex"));
        }
        regex_options_ok(opts)?;
        if matches!(d.get("$regex"), Some(Bson::RegularExpression(r)) if !r.options.is_empty()) {
            return Err(Fallback::mongo(
                51075,
                "options set in both $regex and $options",
            ));
        }
    }
    if let Some(Bson::RegularExpression(r)) = d.get("$regex") {
        regex_flags_ok(&r.options)?;
    }
    Ok(())
}

/// Evaluate one field's condition against already-resolved candidates.
///
/// `pub(crate)` so the PROJECTION layer can reuse it for `$elemMatch`'s
/// element-value predicate, where the element must be tested with the implicit
/// one-level array traversal SUPPRESSED -- a `Cand` built with
/// `expandable: false`. Going through `matches` with a wrapper document cannot
/// express that.
pub(crate) fn field_matches(
    values: &[Cand],
    cond: &Bson,
    coll: Option<&Collation>,
    field: &str,
) -> R {
    field_matches_descend(values, cond, coll, field, true)
}

/// [`field_matches`] with the implicit one-level array traversal switchable.
///
/// mongod traverses an array ONCE per path step, and `$elemMatch` spends that
/// step choosing the element -- so inside it the element is a terminal value
/// and nothing below descends into it again. With `descend = true` this is
/// exactly `field_matches`; `op_elem_match` is the only caller that passes
/// `false`. Mirrors `secantus.query._field_matches(..., descend=)`.
fn field_matches_descend(
    values: &[Cand],
    cond: &Bson,
    coll: Option<&Collation>,
    field: &str,
    descend: bool,
) -> R {
    match cond {
        Bson::Undefined => Err(undefined_operand()),
        // A bare BSON regex literal: `{field: /pat/flags}` matches as a pattern,
        // its flags checked (an `$in` list's regexes are not).
        Bson::RegularExpression(r) => {
            regex_flags_ok(&r.options)?;
            op_regex(values, cond, None, descend)
        }
        Bson::Document(d) if is_operator_dict(d) => {
            // Before any operator can short-circuit the match.
            regex_pair_ok(d)?;
            // A `$near` has the condition document to itself: its distance
            // bounds are siblings, and nothing else may be.
            if let Some(near) = crate::geoshape::near_condition(d)? {
                return Ok(values
                    .iter()
                    .filter_map(|c| c.value)
                    .filter_map(|v| near.distance(v))
                    .any(|dist| near.admits(dist)));
            }
            for (op, arg) in d.iter() {
                match op.as_str() {
                    // `$options` is a sibling modifier of `$regex`, validated above.
                    "$options" => continue,
                    "$regex" => {
                        if !op_regex(values, arg, d.get("$options"), descend)? {
                            return Ok(false);
                        }
                    }
                    _ => {
                        if !op_matches(values, op, arg, coll, field, descend)? {
                            return Ok(false);
                        }
                    }
                }
            }
            Ok(true)
        }
        _ => eq_with_array(values, cond, coll, descend),
    }
}

/// A compiled `$regex`, for a caller that runs the pattern itself: the SBE
/// program's `PcreRegex` (RM-071).
pub struct Pcre(regexutil::CompiledRegex);

impl Pcre {
    /// `None` for a pattern that does not compile.
    pub fn new(pattern: &str, options: &str) -> Option<Pcre> {
        regexutil::compile(
            &Bson::String(pattern.to_string()),
            Some(&Bson::String(options.to_string())),
        )
        .ok()
        .map(Pcre)
    }

    /// Whether the pattern matches anywhere in `s`.
    pub fn is_match(&self, s: &str) -> bool {
        self.0.is_match(s)
    }
}

/// `$regex` / bare-regex matching, mirroring `secantus.query._op_regex`:
/// `re.search` over each string value (and over string elements of array
/// values). `pattern` is a `String` or a BSON `RegularExpression`; `options`
/// is the optional sibling `$options` string. A non-string pattern/options, or
/// a pattern neither regex engine can compile, signals `Fallback`.
fn op_regex(values: &[Cand], pattern: &Bson, options: Option<&Bson>, descend: bool) -> R {
    // A pattern that is not UTF-8 does not compile (measured 8.2.11,
    // 2026-10-27: 51091 with PCRE2's verdict; RM-222).
    if let Some(fault) = crate::bsondoc::as_invalid_utf8(pattern)
        .map(|b| crate::rawstr::pcre2_utf8_error(b).unwrap_or("UTF-8 error"))
    {
        return Err(Fallback::mongo(
            51091,
            format!("Regular expression is invalid: {fault}"),
        ));
    }
    // mongod takes a string or a BSON regex and nothing else.
    if !matches!(pattern, Bson::String(_) | Bson::RegularExpression(_)) {
        return Err(Fallback::mongo(2, "$regex has to be a string"));
    }
    let text = match pattern {
        Bson::String(s) => s.as_str(),
        Bson::RegularExpression(r) => r.pattern.as_str(),
        _ => "",
    };
    if text.contains('\0') {
        return Err(Fallback::mongo(
            2,
            "Regular expression cannot contain an embedded null byte",
        ));
    }
    let re = regexutil::compile_shared(pattern, options).map_err(|_| invalid_regex(pattern))?;
    // The regex this query denotes, for the stored-regex case below. `$regex`
    // with a separate `$options` participates too: `{$regex: "ab", $options:
    // "i"}` equals a stored `/ab/i` on mongod, while a bare `{$regex: "ab"}`
    // does not (probed 8.2.11).
    let want = match (pattern, options) {
        (Bson::RegularExpression(r), None) => Some(r.clone()),
        (Bson::RegularExpression(r), Some(Bson::String(o))) => Some(bson::Regex {
            pattern: r.pattern.clone(),
            options: format!("{}{o}", r.options),
        }),
        (Bson::String(p), None) => Some(bson::Regex {
            pattern: p.clone(),
            options: String::new(),
        }),
        (Bson::String(p), Some(Bson::String(o))) => Some(bson::Regex {
            pattern: p.clone(),
            options: o.clone(),
        }),
        _ => None,
    };
    let hit = |e: &Bson| match e {
        // mongod matches a regex against a STRING by pattern and against a
        // stored REGEX by equality. Without the equality arm `find({v: /ab/i})`
        // missed every document whose `v` IS that regex.
        // A Symbol is matched as the string it is, as on mongod.
        Bson::String(s) | Bson::Symbol(s) => re.is_match(s),
        Bson::RegularExpression(r) => want.as_ref().is_some_and(|w| regexutil::regex_eq(r, w)),
        _ => false,
    };
    for c in values {
        if c.value.is_some_and(hit) {
            return Ok(true);
        }
        if let Some(arr) = c.elements(descend) {
            if arr.iter().any(&hit) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// mongod's refusal of `undefined` as a comparison operand.
fn undefined_operand() -> Fallback {
    Fallback::mongo(2, "cannot compare to undefined")
}

fn op_matches(
    values: &[Cand],
    op: &str,
    arg: &Bson,
    coll: Option<&Collation>,
    field: &str,
    descend: bool,
) -> R {
    // mongod rejects a regex bound on a non-equality predicate at PARSE time
    // (probed 8.2.11, 2026-09-01) -- a regex is only meaningful under equality,
    // where it matches rather than compares. Answering an empty result set
    // instead hid a malformed query behind "nothing matched".
    if matches!(arg, Bson::RegularExpression(_)) {
        if matches!(op, "$gt" | "$gte" | "$lt" | "$lte") {
            return Err(Fallback::mongo(
                2,
                format!("Can't have RegEx as arg to non-equality predicate over field '{field}'."),
            ));
        }
        if op == "$ne" {
            return Err(Fallback::mongo(2, "Can't have regex as arg to $ne."));
        }
    }
    // An undefined operand is refused while parsing (measured 8.2.11,
    // 2026-10-22); `Defer` answered "not supported", and the four range
    // operators matched nothing.
    if matches!(arg, Bson::Undefined)
        && matches!(op, "$eq" | "$ne" | "$gt" | "$gte" | "$lt" | "$lte")
    {
        return Err(undefined_operand());
    }
    if matches!(op, "$in" | "$nin") {
        if let Bson::Array(a) = arg {
            if a.iter().any(|e| matches!(e, Bson::Undefined)) {
                return Err(Fallback::mongo(
                    2,
                    "Cannot insert undefined into InListData",
                ));
            }
        }
    }
    match op {
        "$eq" => eq_with_array(values, arg, coll, descend),
        "$ne" => Ok(!eq_with_array(values, arg, coll, descend)?),
        "$gt" => cmp_op(values, arg, coll, |o| o == Ordering::Greater, descend),
        // `$gte`/`$lte: null` match null + missing (like `$eq: null`); a plain
        // BSON-order compare against null would spuriously match everything.
        // A NaN bound: mongod's comparison order treats NaN as EQUAL to NaN --
        // which is why `find({x: NaN})` matches -- so an INCLUSIVE bound matches
        // it and a strict one (`$gt` / `$lt`, above and below) does not. IEEE
        // makes every NaN comparison false, so `cmp_op` answered nothing for all
        // four and `{x: {$gte: NaN}}` skipped the document holding the NaN
        // (probed 8.2.11, 2026-09-06). Same shape as the NaN gate on partial
        // indexes: NaN is inside the numeric bracket, and mongod's two orders
        // disagree about it.
        "$gte" | "$lte" if is_nan_bound(arg) => eq_with_array(values, arg, coll, descend),
        "$gte" if matches!(arg, Bson::Null) => eq_with_array(values, arg, coll, descend),
        "$gte" => cmp_op(values, arg, coll, |o| o != Ordering::Less, descend),
        "$lt" => cmp_op(values, arg, coll, |o| o == Ordering::Less, descend),
        "$lte" if matches!(arg, Bson::Null) => eq_with_array(values, arg, coll, descend),
        "$lte" => cmp_op(values, arg, coll, |o| o != Ordering::Greater, descend),
        "$in" => {
            let Some(arr) = arg.as_array() else {
                return Err(Fallback::mongo(2, "$in needs an array"));
            };
            if let Some(hit) = in_set_lookup(arr, values, coll, descend) {
                return Ok(hit);
            }
            in_elements_ok(arr)?;
            for cand in arr {
                if in_candidate_matches(values, cand, coll, descend)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        "$nin" => {
            let Some(arr) = arg.as_array() else {
                return Err(Fallback::mongo(2, "$nin needs an array"));
            };
            if let Some(hit) = in_set_lookup(arr, values, coll, descend) {
                return Ok(!hit);
            }
            in_elements_ok(arr)?;
            for cand in arr {
                if in_candidate_matches(values, cand, coll, descend)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        "$exists" => {
            let present = values.iter().any(|c| c.value.is_some());
            Ok(present == true_value(arg))
        }
        "$not" => {
            match arg {
                Bson::RegularExpression(_) => {}
                Bson::Document(d) if d.is_empty() => {
                    return Err(Fallback::mongo(
                        2,
                        "$not argument must be a non-empty object",
                    ));
                }
                Bson::Document(d) => {
                    // Every key must be an OPERATOR. Without this an ordinary
                    // field name degraded to an equality test that `$not` then
                    // negated, so `{v: {$not: {a: 1}}}` MATCHED where mongod
                    // refuses the query.
                    for key in d.keys() {
                        if !KNOWN_FIELD_OPERATORS.contains(&key.as_str()) {
                            return Err(Fallback::mongo(2, format!("unknown operator: {key}")));
                        }
                    }
                }
                _ => {
                    return Err(Fallback::mongo(
                        2,
                        "$not argument must be a regex or an object",
                    ));
                }
            }
            Ok(!field_matches_descend(values, arg, coll, field, descend)?)
        }
        "$type" => op_type(values, arg, field, descend),
        "$size" => op_size(values, arg),
        "$all" => op_all(values, arg, coll, field, descend),
        "$elemMatch" => {
            if !matches!(arg, Bson::Document(_)) {
                return Err(Fallback::mongo(2, "$elemMatch needs an Object"));
            }
            op_elem_match(values, arg, field)
        }
        "$mod" => op_mod(values, arg, descend),
        // all mask bits SET / any SET / all CLEAR / any CLEAR.
        "$bitsAllSet" => op_bits(values, arg, |b| b, true, op, field, descend),
        "$bitsAnySet" => op_bits(values, arg, |b| b, false, op, field, descend),
        "$bitsAllClear" => op_bits(values, arg, |b| !b, true, op, field, descend),
        "$bitsAnyClear" => op_bits(values, arg, |b| !b, false, op, field, descend),
        "$geoWithin" | "$within" => crate::geo::op_geo_within(values, arg, op),
        "$geoIntersects" => crate::geo::op_geo_intersects(values, arg),
        // The legacy 2d *sibling* `$maxDistance`/`$minDistance` form is handled in
        // `field_matches` (it needs the parent condition dict); here (e.g. under
        // `$elemMatch`/`$not`) only the self-contained list / GeoJSON form is seen.
        "$near" | "$nearSphere" | "$geoNear" => {
            let mut cond = bson::Document::new();
            cond.insert(op, arg.clone());
            match crate::geoshape::near_condition(&cond)? {
                Some(near) => Ok(values
                    .iter()
                    .filter_map(|c| c.value)
                    .filter_map(|v| near.distance(v))
                    .any(|dist| near.admits(dist))),
                None => Ok(false),
            }
        }
        // A name mongod does not know at all is its own error (measured 8.2.11,
        // 2026-10-01); a Defer reached the client as "query uses a construct
        // the Rust server does not support". A KNOWN operator this engine does
        // not evaluate still defers. $regex/$options are intercepted in
        // `field_matches` (they share a condition dict).
        _ if !KNOWN_FIELD_OPERATORS.contains(&op) => {
            Err(Fallback::mongo(2, format!("unknown operator: {op}")))
        }
        // Known names that are not operators here: `$comment` is a top-level
        // name, and `$maxDistance` / `$minDistance` only mean something beside
        // a `$near`, which takes the whole condition before this is reached.
        // mongod calls each an unknown operator (measured 8.2.11, 2026-10-22).
        "$comment" | "$maxDistance" | "$minDistance" | "$sampleRate" => {
            Err(Fallback::mongo(2, format!("unknown operator: {op}")))
        }
        _ => Err(Fallback::Defer),
    }
}

// --- equality -----------------------------------------------------------

fn is_exotic(b: &Bson) -> bool {
    matches!(
        b,
        Bson::JavaScriptCode(_)
            | Bson::JavaScriptCodeWithScope(_)
            | Bson::Symbol(_)
            | Bson::DbPointer(_)
            | Bson::Undefined
    )
}

// ---------------------------------------------------------------------------
// Hashed `$in` / `$nin` lists for a scan.
//
// The matcher interprets its filter afresh for every document, so a `$nin`
// of N values cost N comparisons per row -- O(rows x N) for a SQL `NOT IN`
// over a subquery's result. A scan prepares its filter ONCE (`InSets::
// prepare`) and installs it for the loop (`InSetsGuard`): each large list of
// plain scalars becomes a hash set of the values' sort keys, whose byte
// equality is the matcher's equality for those types (int / long / double
// collide on equal value, NaN equals NaN, -0 equals 0, bool never equals a
// number). A list is found again by its ADDRESS inside the filter, which
// cannot move or change while the borrowed filter drives the loop; the
// address is only compared, never dereferenced.
//
// Anything outside the plain scalars -- a Decimal128, a regex, null, a
// document or array, a value under a collation, a field holding an array --
// takes the ordinary element-by-element path, so the fast path can only
// agree with it.
// ---------------------------------------------------------------------------

/// The smallest list worth hashing.
const IN_SET_MIN: usize = 16;

/// A value whose matcher equality is its sort key's byte equality.
fn plain_scalar(v: &Bson) -> bool {
    matches!(
        v,
        Bson::Int32(_)
            | Bson::Int64(_)
            | Bson::Double(_)
            | Bson::String(_)
            | Bson::ObjectId(_)
            | Bson::DateTime(_)
            | Bson::Boolean(_)
            | Bson::Decimal128(_)
    )
}

/// A scan's hashed `$in` / `$nin` lists, by the list's address in its filter.
#[derive(Debug, Default)]
pub struct InSets {
    sets: std::collections::HashMap<usize, std::collections::HashSet<Vec<u8>>>,
}

impl InSets {
    /// Hash every `$in` / `$nin` list of `filter` that holds only plain
    /// scalars and is long enough to pay for it. `filter` must be the very
    /// document the scan then matches with, unmodified.
    pub fn prepare(filter: &Document) -> Self {
        fn walk(d: &Document, out: &mut InSets) {
            for (k, v) in d.iter() {
                match (k.as_str(), v) {
                    ("$in" | "$nin", Bson::Array(arr))
                        if arr.len() >= IN_SET_MIN && arr.iter().all(plain_scalar) =>
                    {
                        let keys = arr
                            .iter()
                            .map(|x| crate::sortkey::encode_value(x, None))
                            .collect::<Result<_, _>>();
                        if let Ok(keys) = keys {
                            out.sets.insert(arr.as_ptr() as usize, keys);
                        }
                    }
                    (_, Bson::Document(sub)) => walk(sub, out),
                    (_, Bson::Array(items)) => {
                        for it in items {
                            if let Bson::Document(sub) = it {
                                walk(sub, out);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut out = InSets::default();
        walk(filter, &mut out);
        out
    }

    pub fn is_empty(&self) -> bool {
        self.sets.is_empty()
    }
}

thread_local! {
    static IN_SETS: std::cell::Cell<*const InSets> = const { std::cell::Cell::new(std::ptr::null()) };
}

/// Installs a scan's `InSets` for this thread until dropped (restoring
/// whatever was installed before, so a nested scan's sets come and go
/// inside the outer one's).
pub struct InSetsGuard {
    previous: *const InSets,
}

impl InSetsGuard {
    pub fn install(sets: &InSets) -> Self {
        let previous = IN_SETS.with(|c| c.replace(sets as *const InSets));
        InSetsGuard { previous }
    }
}

impl Drop for InSetsGuard {
    fn drop(&mut self) {
        IN_SETS.with(|c| c.set(self.previous));
    }
}

/// A filter a plan keeps between documents, with its large `$in` / `$nin`
/// lists hashed at the first of them. The lists are found by their address,
/// so the two live and move together, the filter is never changed, and a copy
/// hashes its own.
#[derive(Debug, Default)]
pub struct Matcher {
    filter: Document,
    sets: std::sync::OnceLock<InSets>,
}

impl From<Document> for Matcher {
    fn from(filter: Document) -> Self {
        Matcher {
            filter,
            sets: std::sync::OnceLock::new(),
        }
    }
}

impl Clone for Matcher {
    fn clone(&self) -> Self {
        self.filter.clone().into()
    }
}

impl std::ops::Deref for Matcher {
    type Target = Document;

    fn deref(&self) -> &Document {
        &self.filter
    }
}

impl Matcher {
    /// [`matches_raw`] of this filter, with no collation.
    pub fn matches_raw(&self, doc: &bson::RawDocument, vars: &Vars) -> R {
        let sets = self.sets.get_or_init(|| InSets::prepare(&self.filter));
        let _sets = InSetsGuard::install(sets);
        matches_raw(doc, &self.filter, vars, None)
    }
}

/// `Some(any value is in the list)` when the list was hashed and every value
/// can be answered from the hash; `None` for the ordinary path.
fn in_set_lookup(
    arr: &[Bson],
    values: &[Cand],
    coll: Option<&Collation>,
    descend: bool,
) -> Option<bool> {
    if coll.is_some() {
        return None;
    }
    let sets = IN_SETS.with(|c| c.get());
    if sets.is_null() {
        return None;
    }
    // SAFETY: a non-null pointer is installed only by an `InSetsGuard`, whose
    // `InSets` outlives it (the guard borrows it for its whole life), and the
    // guard restores the previous pointer when it drops.
    let set = unsafe { &*sets }.sets.get(&(arr.as_ptr() as usize))?;
    // The list holds plain scalars alone, which no array or document equals.
    let holds = |v: &Bson| match v {
        Bson::Array(_) | Bson::Document(_) => Some(false),
        v if plain_scalar(v) => Some(set.contains(&crate::sortkey::encode_value(v, None).ok()?)),
        _ => None,
    };
    let mut hit = false;
    for c in values {
        let Some(v) = c.value else { continue };
        hit |= holds(v)?;
        for e in c.elements(descend).into_iter().flatten() {
            hit |= holds(e)?;
        }
    }
    Some(hit)
}

/// A single `$in` / `$nin` candidate. A regex candidate matches string values by
/// pattern (mongod semantics — bare equality would silently match nothing);
/// everything else is array-aware, collation-aware equality. Mirrors
/// `query._in_candidate_matches`.
/// mongod rejects a `$in` / `$nin` element that is a document with a
/// `$`-prefixed key ("cannot nest $ under $in", BadValue) — defer so Python
/// raises it. A BSON regex literal is fine (handled in `in_candidate_matches`).
fn in_elements_ok(arr: &[Bson]) -> Result<(), Fallback> {
    for el in arr {
        // By the first key, as everywhere: `{x: 1, $b: 2}` is a value.
        if let Bson::Document(d) = el {
            if is_operator_dict(d) {
                return Err(Fallback::mongo(2, "cannot nest $ under $in"));
            }
        }
    }
    Ok(())
}

/// mongod's refusal of a filter it cannot parse, found without a document.
/// mongod parses the whole filter before it reads anything, so a bad
/// argument is refused behind a clause that decides the match, in an `$or`
/// branch never reached, under an `$elemMatch` with no element to try, and
/// over an empty or missing collection (RM-420, RM-911, measured 8.2.11).
///
/// Each operator is tried alone, by the matcher's own code, over no values:
/// it checks its argument and has nothing to match. `$expr`, `$where` and
/// `$text` are the command layer's to check. What the matcher defers is not
/// a refusal.
pub fn parse_refusal(filter: &Document) -> Option<(i32, String)> {
    parse_refusal_with(filter, &|_| Ok(()))
}

/// [`parse_refusal`], with the caller's check of each `$expr` made where the
/// `$expr` stands: mongod names the first problem in the filter's order.
pub fn parse_refusal_with(filter: &Document, expr: ExprCheck) -> Option<(i32, String)> {
    filter_parses(filter, expr)
        .err()
        .and_then(|fault| fault.as_mongo().map(|(code, msg)| (code, msg.to_string())))
}

/// A caller's check of a `$expr`'s expression.
pub type ExprCheck<'a> = &'a dyn Fn(&Bson) -> Result<(), Fallback>;

/// The verdict of one check, a deferral counting as none.
fn refused(tried: R) -> Result<(), Fallback> {
    match tried {
        Err(Fallback::Defer) | Ok(_) => Ok(()),
        Err(fault) => Err(fault),
    }
}

/// The most components a filter's path may have: mongod's limit on the depth
/// of a stored document.
const MAX_MATCH_PATH_LENGTH: usize = 180;

/// Whether a filter refuses `path` for its length.
pub fn is_too_long_a_path(path: &str) -> bool {
    crate::expr_parse::longer_than(path, MAX_MATCH_PATH_LENGTH)
}

/// [`parse_refusal_with`], as the fault itself.
pub fn filter_parses(filter: &Document, expr: ExprCheck) -> Result<(), Fallback> {
    for (key, cond) in filter {
        match key.as_str() {
            "$and" | "$or" | "$nor" => {
                for entry in doc_op_array(key, cond)? {
                    filter_parses(as_doc_entry(key, entry)?, expr)?;
                }
            }
            "$jsonSchema" if SCHEMAS_BARRED.with(std::cell::Cell::get) => {
                return Err(Fallback::mongo(
                    224,
                    "$jsonSchema is not allowed in this context",
                ));
            }
            "$jsonSchema" => {
                if let Some((code, _, msg)) = json_schema_keyword_error(cond) {
                    return Err(Fallback::mongo(code, msg));
                }
            }
            "$expr" => expr(cond)?,
            "$where" | "$text" | "$comment" => {}
            k if k.starts_with('$') => {
                refused(match_clause(&Document::new(), k, cond, &Vars::new(), None))?;
            }
            // mongod reads the path before the condition on it (measured
            // 8.2.11, 2026-12-28).
            k if is_too_long_a_path(k) => {
                return Err(Fallback::mongo(
                    5_729_100,
                    crate::expr_parse::FIELD_PATH_TOO_LONG,
                ));
            }
            _ => match internal_expr_split(cond) {
                Some((_, Some(rest))) => condition_parses(&rest, key)?,
                Some((_, None)) => {}
                None => condition_parses(cond, key)?,
            },
        }
    }
    Ok(())
}

/// [`filter_parses`] of a filter that is no query of a collection: one a
/// stage or an update holds, where `$text`, `$where` and, unless `expr` is
/// given, `$expr` do not belong (measured 8.2.11, 2026-12-29).
pub fn inner_filter_parses(filter: &Document, expr: Option<ExprCheck>) -> Result<(), Fallback> {
    for (key, cond) in filter {
        match key.as_str() {
            "$and" | "$or" | "$nor" => {
                for entry in doc_op_array(key, cond)? {
                    inner_filter_parses(as_doc_entry(key, entry)?, expr)?;
                }
            }
            "$text" | "$where" | "$expr" if key != "$expr" || expr.is_none() => {
                let code = if key == "$expr" { 224 } else { 2 };
                return Err(Fallback::mongo(
                    code,
                    format!("{key} is not allowed in this context"),
                ));
            }
            _ => filter_parses(
                &bson::doc! { key.clone(): cond.clone() },
                expr.unwrap_or(&|_| Ok(())),
            )?,
        }
    }
    Ok(())
}

thread_local! {
    static SCHEMAS_BARRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `parse`, of a filter that may hold no `$jsonSchema` at any depth: one is
/// refused as it is met, before its own argument is read (measured 8.2.11,
/// 2026-12-30).
pub fn without_schemas<T>(parse: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            SCHEMAS_BARRED.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(SCHEMAS_BARRED.with(|c| c.replace(true)));
    parse()
}

/// mongod's refusal of a `$elemMatch` projection's condition as it parses
/// it (measured 8.2.11, 2026-12-29).
pub fn elem_match_projection_refusal(cond: &Document) -> Option<(i32, String)> {
    // `$where` is refused before its place is.
    let refused = match cond.keys().next().map(String::as_str) {
        Some("$where") => inner_filter_parses(cond, None),
        _ => {
            let cond = Bson::Document(bson::doc! { "$elemMatch": cond.clone() });
            without_schemas(|| condition_parses(&cond, ""))
        }
    };
    refused
        .err()
        .and_then(|fault| fault.as_mongo().map(|(code, msg)| (code, msg.to_string())))
}

/// [`filter_parses`] over one field's condition.
fn condition_parses(cond: &Bson, field: &str) -> Result<(), Fallback> {
    let d = match cond {
        Bson::Document(d) if is_operator_dict(d) => d,
        // A value, a regex or `undefined`.
        _ => return refused(field_matches(&[], cond, None, field)),
    };
    match crate::geoshape::near_condition(d) {
        // A `$near` has the condition to itself.
        Ok(Some(_)) | Err(Fallback::Defer) => return Ok(()),
        Ok(None) => {}
        Err(fault) => return Err(fault),
    }
    for (op, arg) in d {
        match op.as_str() {
            "$options" => regex_pair_ok(d)?,
            "$regex" => {
                regex_pair_ok(d)?;
                refused(op_regex(&[], arg, d.get("$options"), true))?;
            }
            _ => {
                refused(op_matches(&[], op, arg, None, field, true))?;
                operands_parse(op, arg, field)?;
            }
        }
    }
    Ok(())
}

/// The conditions nested in an operator's argument, which over no values
/// its own check did not all reach.
fn operands_parse(op: &str, arg: &Bson, field: &str) -> Result<(), Fallback> {
    match (op, arg) {
        ("$not", Bson::Document(_)) => condition_parses(arg, field),
        ("$elemMatch", Bson::Document(inner)) if elem_match_value_form(inner) => {
            condition_parses(arg, field)
        }
        // Its own check refused any `$expr`.
        ("$elemMatch", Bson::Document(inner)) => filter_parses(inner, &|_| Ok(())),
        ("$all", Bson::Array(items)) => items.iter().try_for_each(|item| match item {
            Bson::RegularExpression(_) => refused(op_regex(&[], item, None, true)),
            Bson::Document(d) => match d.get("$elemMatch") {
                Some(inner) if d.keys().next().is_some_and(|k| k == "$elemMatch") => {
                    refused(op_elem_match(&[], inner, field))?;
                    operands_parse("$elemMatch", inner, field)
                }
                _ => Ok(()),
            },
            _ => Ok(()),
        }),
        _ => Ok(()),
    }
}

fn in_candidate_matches(
    values: &[Cand],
    cand: &Bson,
    coll: Option<&Collation>,
    descend: bool,
) -> R {
    if matches!(cand, Bson::RegularExpression(_)) {
        op_regex(values, cand, None, descend)
    } else {
        eq_with_array(values, cand, coll, descend)
    }
}

fn eq_with_array(values: &[Cand], expected: &Bson, coll: Option<&Collation>, descend: bool) -> R {
    for c in values {
        match c.value {
            None => {
                if matches!(expected, Bson::Null) {
                    return Ok(true);
                }
            }
            Some(val) => {
                if eq_scalar(val, expected, coll)? {
                    return Ok(true);
                }
                if let Some(arr) = c.elements(descend) {
                    for e in arr {
                        if eq_scalar(e, expected, coll)? {
                            return Ok(true);
                        }
                    }
                }
            }
        }
    }
    Ok(false)
}

/// Element-wise array equality (same length, each pair `eq_scalar`-equal).
/// A `Document`/exotic element keeps `eq_scalar`'s `Fallback`, so arrays of such
/// elements still defer to Python rather than diverge.
fn array_eq(a: &[Bson], b: &[Bson], coll: Option<&Collation>) -> R {
    if a.len() != b.len() {
        return Ok(false);
    }
    for (x, y) in a.iter().zip(b.iter()) {
        if !eq_scalar(x, y, coll)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Embedded-document equality. mongod (and the Python oracle) compare embedded
/// documents ORDER-SENSITIVELY: `{w:21,h:14}` does not match a stored `{h:14,
/// w:21}`. So compare key/value pairs pairwise in field order.
fn doc_eq(a: &Document, b: &Document, coll: Option<&Collation>) -> R {
    if a.len() != b.len() {
        return Ok(false);
    }
    for ((ka, va), (kb, vb)) in a.iter().zip(b.iter()) {
        if ka != kb || !eq_scalar(va, vb, coll)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn eq_scalar(v: &Bson, expected: &Bson, coll: Option<&Collation>) -> R {
    // Array equality: `{field: [a, b, c]}` matches when the stored value is an
    // array equal element-by-element (same length, each pair `eq_scalar`-equal).
    // The "field-is-an-array-containing-this-array" nested case is handled by the
    // caller (`eq_with_array`), which also tries each element against `expected`.
    if let Bson::Array(exp) = expected {
        return match v {
            Bson::Array(val) => array_eq(val, exp, coll),
            _ => Ok(false),
        };
    }
    // Embedded-document equality: `{field: {a: 1}}` (a non-operator subdoc)
    // matches a stored document equal field-by-field. Python compares decoded
    // dicts with `==` (key-based, order-insensitive), so mirror that here.
    if let Bson::Document(exp) = expected {
        return match v {
            Bson::Document(val) => doc_eq(val, exp, coll),
            _ => Ok(false),
        };
    }
    // Symbol / JS-Code (with or without scope) match by value — mongod compares
    // them directly (mongo-node-driver's "handles BSON type inserts" queries on
    // a Symbol / Code value).
    match (v, expected) {
        (Bson::Symbol(a), Bson::Symbol(b)) => return Ok(a == b),
        (Bson::JavaScriptCode(a), Bson::JavaScriptCode(b)) => return Ok(a == b),
        (Bson::JavaScriptCodeWithScope(a), Bson::JavaScriptCodeWithScope(b)) => {
            return Ok(a.code == b.code && a.scope == b.scope)
        }
        // A Symbol IS a string to mongod, so the cross pair compares as text --
        // through the collation when there is one.
        (Bson::Symbol(x), Bson::String(y)) | (Bson::String(x), Bson::Symbol(y)) => {
            return Ok(match coll {
                Some(c) => collation::equal(x, y, c).ok_or(Fallback::Defer)?,
                None => x == y,
            });
        }
        // JavaScript is its own BSON type: it equals no value of another type.
        // This used to fall into the blanket defer below, and a defer here is
        // not local to the one document -- it errors the WHOLE query. So
        // `{v: Code("x=1")}` over a collection holding any non-Code document
        // answered "query uses a construct the Rust server does not support",
        // even though the matching document was right there.
        (_, Bson::JavaScriptCode(_) | Bson::JavaScriptCodeWithScope(_)) => return Ok(false),
        // Likewise a Symbol equals nothing but a Symbol or a string; it used to
        // fall to the defer below and fail the query (measured 8.2.11,
        // 2026-10-22).
        (_, Bson::Symbol(_)) => return Ok(false),
        _ => {}
    }
    // `$eq` with a regex operand is EQUALITY on mongod, never a pattern match:
    // `{v: {$eq: /ab/i}}` matches a stored `/ab/i` and does NOT match the
    // string "ab" (probed 8.2.11) -- the opposite of a BARE `/ab/i`, which
    // routes to `op_regex` before reaching here. This used to defer, which on
    // the standalone server is an error, so an ordinary `$eq` answered
    // `BadValue` for every document in the collection.
    if let Bson::RegularExpression(want) = expected {
        return Ok(match v {
            Bson::RegularExpression(got) => regexutil::regex_eq(got, want),
            _ => false,
        });
    }
    // DbPointer / undefined equality is genuinely unreproduced.
    if is_exotic(expected) {
        return Err(Fallback::Defer);
    }
    let v_bool = matches!(v, Bson::Boolean(_));
    let e_bool = matches!(expected, Bson::Boolean(_));
    if v_bool != e_bool {
        return Ok(false);
    }
    if let (Bson::Boolean(a), Bson::Boolean(b)) = (v, expected) {
        return Ok(a == b);
    }
    // NaN equals NaN for query purposes. IEEE says otherwise, and both
    // `fast_eq` and `numeric::eq` follow IEEE — correctly, because they also
    // drive ordering, where NaN must stay incomparable. Equality is the one
    // place mongod differs: it matches `{x: NaN}` against a stored NaN (probed
    // against 6.0.16). Without this a document written with `_id: NaN` is
    // accepted and then unreachable by its own key. Mirrors
    // `query.py::_eq_numeric_aware`.
    if is_nan_bson(v) && is_nan_bson(expected) {
        return Ok(true);
    }
    if let Some(r) = numeric::fast_eq(v, expected) {
        return Ok(r);
    }
    if let (Some(na), Some(nb)) = (numeric::classify(v), numeric::classify(expected)) {
        return Ok(numeric::eq(&na, &nb));
    }
    // Collation-aware string equality (defers to Python on non-ASCII /
    // numericOrdering); without a collation, plain byte equality.
    if let (Bson::String(a), Bson::String(b)) = (v, expected) {
        return match coll {
            Some(c) => collation::equal(a, b, c).ok_or(Fallback::Defer),
            None => Ok(a == b),
        };
    }
    Ok(match (v, expected) {
        (Bson::Null, Bson::Null) => true,
        (Bson::ObjectId(a), Bson::ObjectId(b)) => a == b,
        (Bson::DateTime(a), Bson::DateTime(b)) => a == b,
        (Bson::Timestamp(a), Bson::Timestamp(b)) => a == b,
        (Bson::Binary(a), Bson::Binary(b)) => a.subtype == b.subtype && a.bytes == b.bytes,
        (Bson::MinKey, Bson::MinKey) => true,
        (Bson::MaxKey, Bson::MaxKey) => true,
        _ => false,
    })
}

// --- comparison ---------------------------------------------------------

fn cmp_op(
    values: &[Cand],
    target: &Bson,
    coll: Option<&Collation>,
    pred: fn(Ordering) -> bool,
    descend: bool,
) -> R {
    for c in values {
        // An ABSENT field compares as NULL, which is what mongod's query
        // language treats it as. It used to be skipped outright, so
        // `{x: {$gt: MinKey()}}` and `{x: {$lt: MaxKey()}}` -- the two bounds
        // that DO compare against every type -- left out every document with no
        // `x` at all, where mongod returns them (probed 8.2.11, 2026-09-06;
        // four shapes, both servers).
        //
        // Safe for the ordinary bounds because the type bracketing already
        // excludes null from them: `{x: {$gt: 3}}` compares null against a
        // number, the brackets differ, and the document is dropped exactly as
        // before. Only a MinKey / MaxKey bound escapes the bracketing, and
        // those are precisely the two that should see it.
        let val = match c.value {
            Some(val) => val,
            None => &Bson::Null,
        };
        // Whole-value compare. For a scalar `val` this is the ordinary compare.
        // For an array `val`: against a *scalar* bound `compare_values` returns
        // None (Python's `[..] < 2` raises -> no match), so this is harmless; but
        // against an *array* bound it returns the lexicographic ordering, so an
        // array field vs an array bound matches (mongod / Python `list < list`).
        if let Some(o) = compare_values(val, target, coll)? {
            if pred(o) {
                return Ok(true);
            }
        }
        if let Some(arr) = c.elements(descend) {
            // Multikey field: also match if any *element* satisfies the bound
            // (a scalar-bound query against an array-valued field). The
            // whole-array compare above covers the array-bound case.
            for e in arr {
                if let Some(o) = compare_values(e, target, coll)? {
                    if pred(o) {
                        return Ok(true);
                    }
                }
            }
        }
    }
    Ok(false)
}

/// Ordering between two values, or `None` when not comparable (Python's
/// comparison raises `TypeError`, which the matcher treats as no-match).
/// Arrays are compared element-wise / lexicographically (mirroring Python's
/// native `list < list`); a document operand or an array-vs-scalar pair is
/// not comparable (`None`). `Err(Fallback::Defer)` only for the exotic BSON types
/// (JS code, symbol, dbpointer, undefined) whose ordering we don't reproduce.
fn compare_values(
    a: &Bson,
    b: &Bson,
    coll: Option<&Collation>,
) -> Result<Option<Ordering>, Fallback> {
    // mongod's ONE exception to type bracketing: a `MinKey` / `MaxKey` BOUND
    // compares against every type, through the full cross-type order. Only the
    // bound -- a document whose VALUE is a MaxKey stays bracketed out of
    // `{v: {$gt: 3}}`. These used to fall through to the "not comparable"
    // catch-all, so `{v: {$lt: MaxKey()}}` matched NOTHING where mongod matches
    // everything but the MaxKey itself (probed 8.2.11, 2026-09-01).
    if matches!(b, Bson::MinKey | Bson::MaxKey) {
        let ord = if crate::order::bson_lt(a, b).ok_or(Fallback::Defer)? {
            Ordering::Less
        } else if crate::order::bson_lt(b, a).ok_or(Fallback::Defer)? {
            Ordering::Greater
        } else {
            Ordering::Equal
        };
        return Ok(Some(ord));
    }
    // MongoDB ranks bool as its own type bracket: under range operators a bool
    // compares only with another bool, never with a number or any other type
    // (verified against mongod — `{a: {$gt: 0}}` skips a bool-valued `a`). A bool
    // operand therefore yields an ordering only when BOTH sides are bool; against
    // anything else it's not comparable (no match), mirroring Python's matcher,
    // whose bool-vs-non-bool range compare is guarded to no-match.
    if matches!(a, Bson::Boolean(_)) || matches!(b, Bson::Boolean(_)) {
        return Ok(match (a, b) {
            (Bson::Boolean(x), Bson::Boolean(y)) => Some(x.cmp(y)),
            _ => None,
        });
    }
    if let Some(r) = numeric::fast_cmp(a, b) {
        return Ok(r);
    }
    if let (Some(na), Some(nb)) = (numeric::classify(a), numeric::classify(b)) {
        return Ok(numeric::cmp(&na, &nb));
    }
    // Collation-aware string ordering (defers on non-ASCII / numericOrdering).
    if let (Some(c), Bson::String(x), Bson::String(y)) = (coll, a, b) {
        return Ok(Some(collation::compare(x, y, c).ok_or(Fallback::Defer)?));
    }
    // Two strings, one of them not UTF-8 (RM-222): byte order, as mongod
    // compares them, or the collation over their text.
    if let Some((x, y)) = crate::bsondoc::carrier_pair(a, b) {
        return Ok(Some(match coll {
            Some(c) => collation::compare(&crate::bsondoc::lossy(x), &crate::bsondoc::lossy(y), c)
                .ok_or(Fallback::Defer)?,
            None => x.cmp(y),
        }));
    }
    // A document or array compares its strings under the query's collation
    // (RM-1041): `order::bson_lt` reads the thread's active collation, which
    // only some callers (a `find`) had set, so `explain`'s matcher compared
    // `{a: "X"}` with `{a: "x"}` by code point.
    let _active = coll.map(|c| collation::activate(Some(c)));
    // A document operand: Python's `<` on dicts raises TypeError — i.e. no match —
    // and mongod's range operators ($gt/$lt/…) are type-bracketed, so a
    // document-valued field never satisfies a scalar bound (and a document bound
    // never matches a scalar field). Return None (no-match) rather than deferring:
    // this is what lets `$elemMatch: {$gt: n}` over an array of sub-documents, or a
    // plain `{a: {$gt: n}}` against a document-valued `a`, no-match cleanly on the
    // Rust server instead of erroring on an otherwise-fine cross-type query.
    match (a, b) {
        // Two embedded documents order field-by-field under range operators
        // (mongod: first differing key compares as a string, else recurse into
        // the value, else the shorter document sorts first). `order::bson_lt`
        // is exactly that comparator; `None` from it means a DBPointer sub-value
        // Python resolves with a type-name tiebreak — defer that rare case.
        (Bson::Document(_), Bson::Document(_)) => {
            let ord = if crate::order::bson_lt(a, b).ok_or(Fallback::Defer)? {
                Ordering::Less
            } else if crate::order::bson_lt(b, a).ok_or(Fallback::Defer)? {
                Ordering::Greater
            } else {
                Ordering::Equal
            };
            return Ok(Some(ord));
        }
        // A document vs a non-document is a different BSON type bracket, so a
        // document-valued field never satisfies a scalar bound (and vice versa):
        // a clean no-match, not an error.
        (Bson::Document(_), _) | (_, Bson::Document(_)) => return Ok(None),
        _ => {}
    }
    // Structural array ordering: Python compares lists element-wise /
    // lexicographically (`list < list`), which mongod's range operators mirror.
    match (a, b) {
        (Bson::Array(xs), Bson::Array(ys)) => {
            for (ea, eb) in xs.iter().zip(ys.iter()) {
                // Array elements compare by FULL BSON order (type rank first),
                // NOT the type-bracketed scalar compare above — mongod ranks a
                // string element above a number element, so `[1,"x"] > [1,2]`.
                // `order::bson_lt` is that full order (a DBPointer element
                // defers, via `None`).
                if crate::order::bson_lt(ea, eb).ok_or(Fallback::Defer)? {
                    return Ok(Some(Ordering::Less));
                }
                if crate::order::bson_lt(eb, ea).ok_or(Fallback::Defer)? {
                    return Ok(Some(Ordering::Greater));
                }
                // Equal — continue to the next element pair.
            }
            // One array is a prefix of the other: the shorter sorts first.
            return Ok(Some(xs.len().cmp(&ys.len())));
        }
        // Array vs scalar / doc: Python's `[..] < 2` raises TypeError -> no match.
        (Bson::Array(_), _) | (_, Bson::Array(_)) => return Ok(None),
        _ => {}
    }
    // Exotic BSON types under a range operator. A Symbol IS a string to mongod
    // (and pymongo decodes one as `str`), so it takes the string bracket and
    // the collation with it. JavaScript is its own bracket and compares only
    // with JavaScript -- comparing it with a String is how `{v: {$gt: "ab"}}`
    // matched a `Code` document -- and a collation has nothing to say about
    // code text, so it applies to neither side. A DBPointer has no ordering and
    // undefined decodes to nothing: not comparable, clean no-match.
    //
    // This whole branch used to DEFER whenever a collation was present, which
    // on the standalone Rust server answered "query uses a construct the Rust
    // server does not support" for an ordinary collated query over a collection
    // that merely happened to contain a JavaScript value.
    if is_exotic(a) || is_exotic(b) {
        fn string_text(v: &Bson) -> Option<&str> {
            match v {
                Bson::String(s) | Bson::Symbol(s) => Some(s),
                _ => None,
            }
        }
        // JavaScript and JavaScript-with-scope are two types to mongod, each
        // comparing only with itself; a scope compares as a document (RM-233).
        match (a, b) {
            (Bson::JavaScriptCode(x), Bson::JavaScriptCode(y)) => return Ok(Some(x.cmp(y))),
            (Bson::JavaScriptCodeWithScope(_), Bson::JavaScriptCodeWithScope(_)) => {
                return Ok(Some(crate::order::cmp(a, b)));
            }
            (Bson::JavaScriptCode(_) | Bson::JavaScriptCodeWithScope(_), _)
            | (_, Bson::JavaScriptCode(_) | Bson::JavaScriptCodeWithScope(_)) => return Ok(None),
            _ => {}
        }
        let (Some(x), Some(y)) = (string_text(a), string_text(b)) else {
            return Ok(None);
        };
        return Ok(Some(match coll {
            Some(c) => collation::compare(x, y, c).ok_or(Fallback::Defer)?,
            None => x.cmp(y),
        }));
    }
    Ok(match (a, b) {
        (Bson::String(x), Bson::String(y)) => Some(x.cmp(y)),
        (Bson::DateTime(x), Bson::DateTime(y)) => {
            Some(x.timestamp_millis().cmp(&y.timestamp_millis()))
        }
        (Bson::Timestamp(x), Bson::Timestamp(y)) => {
            Some((x.time, x.increment).cmp(&(y.time, y.increment)))
        }
        (Bson::ObjectId(x), Bson::ObjectId(y)) => Some(x.bytes().cmp(&y.bytes())),
        (Bson::Binary(x), Bson::Binary(y)) => Some(crate::order::bindata_cmp(x, y)),
        // Different (non-numeric) types or null-vs-null: not comparable.
        _ => None,
    })
}

// --- $exists / truthiness ----------------------------------------------

pub fn true_value(arg: &Bson) -> bool {
    match arg {
        Bson::Boolean(b) => *b,
        Bson::Int32(n) => *n != 0,
        Bson::Int64(n) => *n != 0,
        Bson::Double(d) => *d != 0.0, // NaN is true
        // Read as a decimal, not through a double: `1E-400` is not zero,
        // `-0` is, and NaN is true (measured 8.2.11).
        Bson::Decimal128(_) => !crate::decimal::from_bson(arg).is_some_and(|d| d.is_zero()),
        Bson::Null | Bson::Undefined => false,
        // An empty string, array or document is true.
        _ => true,
    }
}

// --- $type --------------------------------------------------------------

/// A NaN range bound, `f64` or `Decimal128` — the one numeric value the
/// comparison operators cannot rank, because IEEE says every comparison with it
/// is false. Mirrors `secantus.query._is_nan`.
fn is_nan_bound(v: &Bson) -> bool {
    match v {
        Bson::Double(d) => d.is_nan(),
        Bson::Decimal128(d) => {
            // `Decimal128` has no NaN predicate; its string form is the
            // canonical one bson-rust renders.
            let s = d.to_string();
            s.eq_ignore_ascii_case("nan") || s.eq_ignore_ascii_case("-nan")
        }
        _ => false,
    }
}

fn matches_type(v: &Bson, spec: &Bson) -> bool {
    let alias: Option<&str> = match spec {
        Bson::String(s) => Some(s.as_str()),
        _ => None,
    };
    let code: Option<i64> = match spec {
        Bson::Int32(n) => Some(*n as i64),
        Bson::Int64(n) => Some(*n),
        Bson::Double(d) if d.fract() == 0.0 => Some(*d as i64), // whole-double code
        // A whole Decimal128 code too: `Decimal128("2")` is string (measured
        // 8.2.11, 2026-10-22); `type_spec_valid` accepted it and this ignored it.
        Bson::Decimal128(_) => crate::decimal::decimal_to_i64_exact(spec),
        _ => None,
    };
    let is = |names: &[&str], codes: &[i64], hit: bool| -> bool {
        hit && (alias.map(|a| names.contains(&a)).unwrap_or(false)
            || code.map(|c| codes.contains(&c)).unwrap_or(false))
    };
    is(&["double"], &[1], matches!(v, Bson::Double(_)))
        || is(&["string"], &[2], crate::bsondoc::is_string(v))
        || is(
            &["object"],
            &[3],
            matches!(v, Bson::Document(_))
                && !crate::bsondoc::is_string(v)
                && crate::bsondoc::as_raw_text(v).is_none(),
        )
        || crate::bsondoc::as_raw_text(v).is_some_and(|(t, _)| {
            is(&[crate::bsondoc::raw_text_type_name(t)], &[i64::from(t)], true)
        })
        || is(&["array"], &[4], matches!(v, Bson::Array(_)))
        || is(&["binData"], &[5], matches!(v, Bson::Binary(_)))
        || is(&["objectId"], &[7], matches!(v, Bson::ObjectId(_)))
        || is(&["bool"], &[8], matches!(v, Bson::Boolean(_)))
        || is(&["date"], &[9], matches!(v, Bson::DateTime(_)))
        || is(&["null"], &[10], matches!(v, Bson::Null))
        || is(&["regex"], &[11], matches!(v, Bson::RegularExpression(_)))
        || is(&["int"], &[16], matches!(v, Bson::Int32(_)))
        || is(&["long"], &[18], matches!(v, Bson::Int64(_)))
        || is(&["decimal"], &[19], matches!(v, Bson::Decimal128(_)))
        // These eight were absent, so `$type` silently answered "no match" for
        // a value it should have found: `{x: {$type: "javascript"}}`,
        // `"minKey"` and `"maxKey"` each returned NOTHING where mongod returns
        // the document (measured 8.2.11, 2026-09-06). `type_spec_valid` above
        // already ACCEPTED every one of these aliases, which is what made the
        // gap invisible -- the argument parsed, the match just never fired.
        || is(&["undefined"], &[6], matches!(v, Bson::Undefined))
        || is(&["dbPointer"], &[12], matches!(v, Bson::DbPointer(_)))
        || is(&["javascript"], &[13], matches!(v, Bson::JavaScriptCode(_)))
        || is(&["symbol"], &[14], matches!(v, Bson::Symbol(_)))
        || is(
            &["javascriptWithScope"],
            &[15],
            matches!(v, Bson::JavaScriptCodeWithScope(_)),
        )
        || is(&["timestamp"], &[17], matches!(v, Bson::Timestamp(_)))
        || is(&["minKey"], &[-1], matches!(v, Bson::MinKey))
        || is(&["maxKey"], &[127], matches!(v, Bson::MaxKey))
        || is(
            &["number"],
            &[],
            matches!(
                v,
                Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
            ),
        )
}

/// mongod's BSON type-alias string for a value — fills `consideredType` in
/// document-validation failure details (`crud::validation_failure_details`).
/// Mirrors `query.bson_type_name`. The Rust `Bson` enum is disjoint, so a
/// straight match suffices (Python orders `bool`/`Int64` ahead of `int` only
/// because they're `int` subclasses there). Unknown variants → `"object"`,
/// matching Python's default.
/// Render a BSON value the way mongod echoes an offending one back in a parse
/// error. Its shell-ish form, NOT Rust's `Debug`: strings take DOUBLE quotes, a
/// document prints `{ a: 1 }` with inner spaces, a regex prints `/a/i`, a date
/// prints `new Date(<millis>)`. Probed across every BSON type against 8.2.11
/// (2026-09-01); mirrors `secantus.bsontypes.bson_value_repr`.
pub fn bson_value_repr(v: &Bson) -> String {
    repr_at(v, 1)
}

/// [`bson_value_repr`] for a document that is itself what the message quotes,
/// not the value of a field: one level more of it is printed.
pub fn bson_object_repr(d: &Document) -> String {
    repr_at(&Bson::Document(d.clone()), 0)
}

/// [`bson_value_repr`] for a value `level` containers down. mongod prints
/// what is over 100 down as `{ ... }` (measured 8.2.11, 2026-12-28).
fn repr_at(v: &Bson, level: usize) -> String {
    // A string that is not UTF-8 prints escaped (`bsondoc::escape_key`); a
    // reply's error message carries those bytes back out, as mongod quotes
    // them (RM-222).
    if let Some(b) = crate::bsondoc::as_invalid_utf8(v) {
        return format!("\"{}\"", crate::bsondoc::message_escape(b));
    }
    match v {
        Bson::Null | Bson::Undefined => "null".to_string(),
        Bson::Boolean(b) => (if *b { "true" } else { "false" }).to_string(),
        Bson::String(s) => format!("\"{s}\""),
        Bson::Symbol(s) => format!("\"{s}\""),
        Bson::JavaScriptCode(c) => c.clone(),
        Bson::JavaScriptCodeWithScope(c) => c.code.clone(),
        // A double in a PARSE error keeps its round-trip form -- `-1.0` stays
        // `-1.0`, where the arithmetic overflow messages would print `-1`.
        Bson::Double(d) => fmt_double_parse(*d),
        Bson::Decimal128(d) => d.to_string(),
        Bson::Int32(n) => n.to_string(),
        Bson::Int64(n) => n.to_string(),
        Bson::ObjectId(oid) => format!("ObjectId('{oid}')"),
        Bson::MinKey => "MinKey".to_string(),
        Bson::MaxKey => "MaxKey".to_string(),
        Bson::Timestamp(t) => format!("Timestamp({}, {})", t.time, t.increment),
        Bson::DateTime(dt) => format!("new Date({})", dt.timestamp_millis()),
        Bson::RegularExpression(r) => format!("/{}/{}", r.pattern, r.options),
        Bson::Binary(b) => format!(
            "BinData({}, {})",
            u8::from(b.subtype),
            b.bytes
                .iter()
                .map(|x| format!("{x:02X}"))
                .collect::<String>()
        ),
        Bson::Array(a) => {
            if a.is_empty() {
                "[]".to_string()
            } else if level > crate::depth::MAX_PRINTED {
                "[ ... ]".to_string()
            } else {
                format!(
                    "[ {} ]",
                    a.iter()
                        .map(|x| repr_at(x, level + 1))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        }
        Bson::Document(d) => {
            if d.is_empty() {
                "{}".to_string()
            } else if level > crate::depth::MAX_PRINTED {
                "{ ... }".to_string()
            } else {
                format!(
                    "{{ {} }}",
                    d.iter()
                        .map(|(k, val)| format!("{k}: {}", repr_at(val, level + 1)))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        }
        other => format!("{other}"),
    }
}

/// A double as mongod echoes it in a PARSE error: the shortest round-trip form,
/// keeping a whole double's `.0`. Rust's `{}` already drops nothing and prints
/// `1e20` as `100000000000000000000`, so the exponent form is applied by hand
/// at the same threshold Python's `repr` uses.
pub fn fmt_double_parse(d: f64) -> String {
    if d.is_nan() {
        return "nan".to_string();
    }
    if d.is_infinite() {
        return (if d > 0.0 { "inf" } else { "-inf" }).to_string();
    }
    let abs = d.abs();
    if d != 0.0 && !(1e-4..1e16).contains(&abs) {
        let text = format!("{d:e}");
        // Rust writes `1e20`; the form here is `1e+20`.
        return match text.split_once('e') {
            Some((m, exp)) if !exp.starts_with('-') => format!("{m}e+{exp}"),
            _ => text,
        };
    }
    let text = format!("{d}");
    if text.contains(['.', 'e']) {
        text
    } else {
        format!("{text}.0")
    }
}

pub fn bson_type_name(v: &Bson) -> &'static str {
    if let Some((t, _)) = crate::bsondoc::as_raw_text(v) {
        return crate::bsondoc::raw_text_type_name(t);
    }
    if crate::bsondoc::as_invalid_utf8(v).is_some() {
        return "string";
    }
    match v {
        Bson::Boolean(_) => "bool",
        Bson::Int64(_) => "long",
        Bson::Int32(_) => "int",
        Bson::Double(_) => "double",
        Bson::Decimal128(_) => "decimal",
        Bson::String(_) => "string",
        Bson::ObjectId(_) => "objectId",
        Bson::DateTime(_) => "date",
        Bson::Null => "null",
        Bson::RegularExpression(_) => "regex",
        Bson::Binary(_) => "binData",
        Bson::Array(_) => "array",
        // These four fell into the catch-all and reported "object" -- probed
        // 8.2.11 (2026-09-01): `{$bit: {n: MinKey()}}` names `minKey`.
        Bson::MinKey => "minKey",
        Bson::MaxKey => "maxKey",
        Bson::Timestamp(_) => "timestamp",
        Bson::Undefined => "undefined",
        Bson::JavaScriptCode(_) => "javascript",
        Bson::JavaScriptCodeWithScope(_) => "javascriptWithScope",
        Bson::Symbol(_) => "symbol",
        Bson::DbPointer(_) => "dbPointer",
        _ => "object",
    }
}

/// Whether `$jsonSchema`'s `enum` and `uniqueItems` call two values equal:
/// numbers by value across types, documents whatever their field order.
pub fn json_schema_values_equal(a: &Bson, b: &Bson) -> bool {
    crate::jsonschema::values_equal(a, b)
}

/// Whether `value` satisfies `multipleOf: divisor` (computed in Decimal128).
pub fn json_schema_multiple_of(value: &Bson, divisor: &Bson) -> bool {
    crate::jsonschema::multiple_of(value, divisor)
}

/// mongod's refusal of a malformed `$jsonSchema`, as `(code, codeName,
/// errmsg)`, or `None` for one it accepts. mongod translates the schema when it
/// parses the filter, so the command layer asks this up front: a bad schema is
/// refused even over an empty collection.
pub fn json_schema_keyword_error(schema: &Bson) -> Option<(i32, &'static str, String)> {
    let refusal = crate::jsonschema::parse_top(schema).err()?;
    let (code, msg) = refusal.as_mongo()?;
    let name = match code {
        2 => "BadValue",
        9 => "FailedToParse",
        14 => "TypeMismatch",
        _ => "Location",
    };
    Some((code, name, msg.to_string()))
}

/// A valid mongod $type argument: a known alias, or a numeric code in
/// {-1, 1..19, 127} (a whole double counts). Anything else -> defer so Python
/// raises the exact error (BadValue / TypeMismatch).
fn type_spec_valid(spec: &Bson) -> Result<(), Fallback> {
    const ALIASES: [&str; 22] = [
        "double",
        "string",
        "object",
        "array",
        "binData",
        "undefined",
        "objectId",
        "bool",
        "date",
        "null",
        "regex",
        "dbPointer",
        "javascript",
        "symbol",
        "javascriptWithScope",
        "int",
        "timestamp",
        "long",
        "decimal",
        "minKey",
        "maxKey",
        "number",
    ];
    let valid_code = |c: i64| c == -1 || c == 127 || (1..=19).contains(&c);
    // mongod distinguishes four ways a `$type` argument is wrong, and each has
    // its own code: a bool / document / date / JavaScript is TypeMismatch (14),
    // an unknown alias and a bad numeric code are BadValue (2), and code 0 gets
    // a hint pointing at `$exists`. A `Decimal128` IS a valid code.
    match spec {
        // `Code` is a distinct BSON type, not a string alias.
        Bson::JavaScriptCode(_) | Bson::JavaScriptCodeWithScope(_) | Bson::Boolean(_) => Err(
            Fallback::mongo(14, "type must be represented as a number or a string"),
        ),
        Bson::String(s) if ALIASES.contains(&s.as_str()) => Ok(()),
        Bson::String(s) => Err(Fallback::mongo(2, format!("Unknown type name alias: {s}"))),
        Bson::Double(d) if d.fract() != 0.0 => Err(Fallback::mongo(
            2,
            // The numeric-code message uses the %g form, unlike the parse
            // errors around it -- probed 8.2.11.
            format!("Invalid numerical type code: {}", format_g(*d)),
        )),
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_) => {
            let code = match spec {
                Bson::Int32(n) => *n as i64,
                Bson::Int64(n) => *n,
                Bson::Double(d) => *d as i64,
                Bson::Decimal128(d) => {
                    // `trunc_to_i64` TRUNCATES, so 1.5 would become the valid
                    // code 1 and the query would be accepted. Only a WHOLE
                    // decimal is a type code.
                    let text = d.to_string();
                    let parsed = crate::decimal::parse(&text);
                    match parsed
                        .as_ref()
                        .and_then(crate::decimal::trunc_to_i64)
                        .filter(|n| text.parse::<f64>().is_ok_and(|f| f == *n as f64))
                    {
                        Some(n) => n,
                        None => {
                            // Rendered through the double form like every other
                            // numeric code: `Decimal128("NaN")` prints `nan`.
                            return Err(Fallback::mongo(
                                2,
                                format!(
                                    "Invalid numerical type code: {}",
                                    format_g(text.parse::<f64>().unwrap_or(f64::NAN))
                                ),
                            ));
                        }
                    }
                }
                _ => unreachable!(),
            };
            if valid_code(code) {
                Ok(())
            } else {
                let suffix = if code == 0 {
                    ". Instead use {$exists:false}."
                } else {
                    ""
                };
                // Negative zero keeps its sign in the message, and `code` (an
                // i64) has already lost it -- render from the original.
                let rendered = match spec {
                    Bson::Double(d) => format_g(*d),
                    Bson::Decimal128(d) => {
                        format_g(d.to_string().parse::<f64>().unwrap_or(f64::NAN))
                    }
                    // An integer code is %g too: `Int64(2**40)` is
                    // `1.09951e+12` (measured 8.2.11, 2026-10-22).
                    _ => format_g(code as f64),
                };
                Err(Fallback::mongo(
                    2,
                    format!("Invalid numerical type code: {rendered}{suffix}"),
                ))
            }
        }
        _ => Err(Fallback::mongo(
            14,
            "type must be represented as a number or a string",
        )),
    }
}

/// A double in C++'s `ostream <<` default form -- six significant digits. Used
/// by the `$type` numeric-code message, which does NOT use the round-trip form
/// its neighbours do.
pub fn format_g(d: f64) -> String {
    // `{:.5e}` of a non-finite emits no exponent, so the `split_once('e')`
    // below panicked -- `{v: {$type: NaN}}` answered `1 internal server error`.
    if d.is_nan() {
        return "nan".to_string();
    }
    if d.is_infinite() {
        return (if d > 0.0 { "inf" } else { "-inf" }).to_string();
    }
    let text = format!("{:.5e}", d);
    let (mantissa, exp) = text.split_once('e').expect("scientific form");
    let exp: i32 = exp.parse().expect("integer exponent");
    if !(-4..6).contains(&exp) {
        let mantissa = if mantissa.contains('.') {
            mantissa.trim_end_matches('0').trim_end_matches('.')
        } else {
            mantissa
        };
        return format!(
            "{}e{}{:02}",
            mantissa,
            if exp < 0 { '-' } else { '+' },
            exp.abs()
        );
    }
    let text = format!("{:.*}", (5 - exp).max(0) as usize, d);
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        text
    }
}

fn op_type(values: &[Cand], spec: &Bson, field: &str, descend: bool) -> R {
    // spec is a single alias/code or an array of them. A non-alias/code spec
    // element (e.g. a float code) is pathological -> Python.
    let specs: Vec<&Bson> = match spec {
        Bson::Array(a) => a.iter().collect(),
        single => vec![single],
    };
    if matches!(spec, Bson::Array(a) if a.is_empty()) {
        // An empty alias list is a parse error, not "matches nothing".
        return Err(Fallback::mongo(
            9,
            format!("{field} must match at least one type"),
        ));
    }
    for s in &specs {
        type_spec_valid(s)?;
    }
    for c in values {
        let Some(val) = c.value else { continue };
        if specs.iter().any(|s| matches_type(val, s)) {
            return Ok(true);
        }
        if let Some(arr) = c.elements(descend) {
            for e in arr {
                if specs.iter().any(|s| matches_type(e, s)) {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

// --- $size --------------------------------------------------------------

/// mongod's path-accepting keywords: the operators its parser looks up under
/// a field (`queryOperatorMap` in `expression_parser.cpp`). `$not`, the geo
/// shape keys (`$geometry`, `$box`, ...) and the top-level operators are not
/// among them (measured 8.2.11, 2026-11-10).
pub(crate) const PATH_ACCEPTING_KEYWORDS: &[&str] = &[
    "$_internalEqHash",
    "$_internalExprEq",
    "$_internalExprGt",
    "$_internalExprGte",
    "$_internalExprLt",
    "$_internalExprLte",
    "$_internalSchemaAllElemMatchFromIndex",
    "$_internalSchemaBinDataEncryptedType",
    "$_internalSchemaBinDataSubType",
    "$_internalSchemaEq",
    "$_internalSchemaFmod",
    "$_internalSchemaMatchArrayIndex",
    "$_internalSchemaMaxItems",
    "$_internalSchemaMaxLength",
    "$_internalSchemaMinItems",
    "$_internalSchemaMinLength",
    "$_internalSchemaObjectMatch",
    "$_internalSchemaType",
    "$_internalSchemaUniqueItems",
    "$all",
    "$bitsAllClear",
    "$bitsAllSet",
    "$bitsAnyClear",
    "$bitsAnySet",
    "$elemMatch",
    "$eq",
    "$exists",
    "$geoIntersects",
    "$geoNear",
    "$geoWithin",
    "$gt",
    "$gte",
    "$in",
    "$lt",
    "$lte",
    "$mod",
    "$ne",
    "$near",
    "$nearSphere",
    "$nin",
    "$options",
    "$regex",
    "$size",
    "$type",
    "$within",
];

/// A document whose FIRST key is a path-accepting keyword: what mongod's
/// `$all` refuses as an element ("no $ expressions in $all").
fn opens_with_path_keyword(value: &Bson) -> bool {
    matches!(value, Bson::Document(d)
        if d.keys().next().is_some_and(|k| PATH_ACCEPTING_KEYWORDS.contains(&k.as_str())))
}

/// `$all`: every listed element holds of the field -- mongod parses
/// `{f: {$all: [x, y]}}` as `{$and: [{f: x}, {f: y}]}`, so each element is an
/// EQUALITY with all of equality's rules: `$all: [null]` matches a missing
/// field and a null, `$all: [[]]` an empty array, `$all: [5]` a 5 or an array
/// holding one (measured 8.2.11, 2026-10-15). A regex element matches as a
/// pattern, and a `{$elemMatch: ...}` element as that operator; mixing an
/// `$elemMatch` with anything else is refused, as mongod refuses it.
fn op_all(
    values: &[Cand],
    required: &Bson,
    coll: Option<&Collation>,
    field: &str,
    descend: bool,
) -> R {
    let Bson::Array(required) = required else {
        return Err(Fallback::mongo(2, "$all needs an array"));
    };
    // `$all: []` matches nothing (mongod), not everything.
    if required.is_empty() {
        return Ok(false);
    }
    // mongod decides by the FIRST element (measured 8.2.11, 2026-10-22): when
    // it is `{$elemMatch: ...}` every element must be one, with an object
    // argument; otherwise no element may open with a path-accepting keyword.
    // Any other `$`-prefixed document is an equality to that document (RM-421).
    let is_elemmatch = |e: &Bson| matches!(e, Bson::Document(d) if d.keys().next().is_some_and(|k| k == "$elemMatch"));
    if is_elemmatch(&required[0]) {
        for r in required {
            if !is_elemmatch(r) {
                return Err(Fallback::mongo(2, "$all/$elemMatch has to be consistent"));
            }
            if let Bson::Document(d) = r {
                if !matches!(d.get("$elemMatch"), Some(Bson::Document(_))) {
                    return Err(Fallback::mongo(2, "$elemMatch needs an Object"));
                }
            }
        }
    } else if required.iter().any(opens_with_path_keyword) {
        return Err(Fallback::mongo(2, "no $ expressions in $all"));
    } else if required.iter().any(|r| matches!(r, Bson::Undefined)) {
        return Err(undefined_operand());
    }
    for r in required {
        let holds = match r {
            Bson::Document(d) if is_elemmatch(r) => {
                op_elem_match(values, d.get("$elemMatch").unwrap_or(&Bson::Null), field)?
            }
            Bson::RegularExpression(_) => op_regex(values, r, None, descend)?,
            _ => eq_with_array(values, r, coll, descend)?,
        };
        if !holds {
            return Ok(false);
        }
    }
    Ok(true)
}

fn op_size(values: &[Cand], size: &Bson) -> R {
    // The shared ladder, under mongod's own prefix. A BadValue (2), not the
    // FailedToParse (9) the ladder uses elsewhere -- `$size` re-codes it.
    let prefix = "Failed to parse $size. ";
    let n = match coerce_int64_argument(size, "$size") {
        None => {
            return Err(crate::depth::quoting(size, 2, || {
                format!(
                    "{prefix}Expected a number in: $size: {}",
                    bson_value_repr(size)
                )
            }));
        }
        Some(Err(Fallback::Mongo { message, .. })) => {
            return Err(Fallback::mongo(2, format!("{prefix}{message}")));
        }
        Some(Err(other)) => return Err(other),
        Some(Ok(n)) => n,
    };
    // Then an int32, BEFORE the sign: `-2^63` says it cannot be an int
    // (measured 8.2.11, 2026-10-22).
    if i32::try_from(n).is_err() {
        let shown = match size {
            Bson::Double(d) => fmt_double_parse(*d),
            other => bson_value_repr(other),
        };
        return Err(Fallback::mongo(
            2,
            format!("{prefix}Cannot represent $size: {shown} in an int"),
        ));
    }
    if n < 0 {
        return Err(Fallback::mongo(
            2,
            format!(
                "{prefix}Expected a non-negative number in: $size: {}",
                bson_value_repr(size)
            ),
        ));
    }
    let n = n as usize;
    for c in values {
        if let Some(Bson::Array(arr)) = c.value {
            if arr.len() == n {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

// --- $elemMatch ---------------------------------------------------------

/// `$elemMatch`'s VALUE form: the first key is an operator that is not a
/// top-level one. `{$and: [...]}` / `{$or: ...}` / `{$nor: ...}` take the
/// element as a document (measured 8.2.11, 2026-10-22), and so does a
/// condition that names a field of a DBRef anywhere in it (2026-12-30).
pub fn elem_match_value_form(cond: &Document) -> bool {
    is_operator_dict(cond)
        && !cond.keys().any(|k| is_reference_field(k))
        && !cond
            .keys()
            .next()
            .is_some_and(|k| KNOWN_TOP_LEVEL_OPERATORS.contains(&k.as_str()))
}

fn op_elem_match(values: &[Cand], cond: &Bson, field: &str) -> R {
    let Bson::Document(condd) = cond else {
        return Ok(false); // Python: non-mapping condition -> False
    };
    let scalar_form = elem_match_value_form(condd);
    if !scalar_form {
        elem_match_object_check(condd)?;
    }
    // The element comparisons follow the collation the command runs under.
    let active = collation::active();
    for c in values {
        let Some(Bson::Array(arr)) = c.value else {
            continue;
        };
        for elem in arr {
            let hit = if scalar_form {
                element_value_matches(elem, cond, active.as_ref(), field)
            } else {
                element_document_matches(elem, condd, active.as_ref())
            };
            if hit? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Whether an array's `elem` passes the value form of an `$elemMatch`.
///
/// `descend = false`: the element is a TERMINAL value here. mongod traverses an
/// array once per path step and `$elemMatch` already spent it, so
/// `{$elemMatch: {$gt: 1}}` must not look inside an element that is itself an
/// array. It did, and matched `[[5]]` and `[1, [2, [3]]]`, which mongod matches
/// neither (probed 8.2.11, 2026-09-06).
pub fn element_value_matches(elem: &Bson, cond: &Bson, coll: Option<&Collation>, field: &str) -> R {
    field_matches_descend(&[Cand::plain(Some(elem))], cond, coll, field, false)
}

/// Whether an array's `elem` passes the object form of an `$elemMatch`.
pub fn element_document_matches(elem: &Bson, condd: &Document, coll: Option<&Collation>) -> R {
    match elem {
        Bson::Document(ed) => matches(ed, condd, &Vars::new(), coll),
        // An ARRAY element is matched as the document mongod stores it as,
        // keyed "0", "1", ...: `{$elemMatch: {"0": 1}}` matches `[[1, 2]]`,
        // `{x: null}` and `{$nor: [{x: 1}]}` match any array element, and
        // `{x: 1}` does not reach into `[[{x: 1}]]`, which `{"0.x": 1}` does
        // (measured 8.2.11, 2026-10-22).
        Bson::Array(ea) => {
            let as_doc: Document = ea
                .iter()
                .enumerate()
                .map(|(i, e)| (i.to_string(), e.clone()))
                .collect();
            matches(&as_doc, condd, &Vars::new(), coll)
        }
        _ => Ok(false),
    }
}

// --- $mod ---------------------------------------------------------------

/// The integer a value contributes to `$mod` (truncated toward zero), or None
/// if it isn't `$mod`-eligible. mongod (probed 7.0.12) truncates int / long /
/// double toward zero and **excludes bool** (bool is not a number for `$mod`).
/// Decimal128 defers to Python — `int(Decimal(...))` is exact to 34 digits,
/// which an `f64` truncation can't reproduce (the project's standing
/// Decimal128 precision-parity deferral).
pub fn mod_int(val: &Bson) -> Result<Option<i64>, Fallback> {
    Ok(match val {
        Bson::Int32(n) => Some(*n as i64),
        Bson::Int64(n) => Some(*n),
        // Truncated toward zero, and only when that fits an Int64: mongod
        // matches neither `3e250` nor `2^63` against any remainder (measured
        // 8.2.11, 2026-10-15), where a saturating cast read them as
        // `i64::MAX`.
        Bson::Double(d) => {
            let t = d.trunc();
            if d.is_nan()
                || !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&t)
            {
                None
            } else {
                Some(t as i64)
            }
        }
        // Truncated toward zero on the decimal digits, not through f64 --
        // this used to defer, which on the standalone Rust server made
        // `{dec: {$mod: [2, 0]}}` answer "query uses a construct the Rust
        // server does not support" for an ordinary query.
        Bson::Decimal128(d) => crate::decimal::parse(&d.to_string())
            .as_ref()
            .and_then(crate::decimal::trunc_to_i64),
        // bool and every non-numeric type: not eligible (no match), not an error.
        _ => None,
    })
}

/// mongod's numeric-argument ladder, shared by `$size`, `$pop` and the `$bits*`
/// mask. Four distinct failures in this order, differing only in the `label`
/// before the colon (probed 8.2.11, 2026-09-01):
///
/// ```text
/// NaN                       Expected an integer, but found NaN in: <label>: nan
/// non-finite / out of range Cannot represent as a 64-bit integer: <label>: 1e+20
/// fractional                Expected an integer: <label>: 1.5
/// non-integral Decimal128   Cannot represent as a 64-bit integer: <label>: 1.5
/// ```
///
/// A whole `Decimal128` is accepted. `None` means "not a numeric argument at
/// all", which each caller words differently. Mirrors
/// `secantus.bsontypes.coerce_int64_argument`.
pub(crate) fn coerce_int64_argument(value: &Bson, label: &str) -> Option<Result<i64, Fallback>> {
    let bad = |msg: String| Some(Err(Fallback::mongo(9, msg)));
    match value {
        Bson::Boolean(_) => None,
        Bson::Int32(n) => Some(Ok(*n as i64)),
        Bson::Int64(n) => Some(Ok(*n)),
        Bson::Double(d) => {
            if d.is_nan() {
                return bad(format!(
                    "Expected an integer, but found NaN in: {label}: nan"
                ));
            }
            // `i64::MAX as f64` is 2^63, one past int64.
            if !d.is_finite() || *d < i64::MIN as f64 || *d >= i64::MAX as f64 {
                return bad(format!(
                    "Cannot represent as a 64-bit integer: {label}: {}",
                    fmt_double_parse(*d)
                ));
            }
            if d.fract() != 0.0 {
                return bad(format!(
                    "Expected an integer: {label}: {}",
                    fmt_double_parse(*d)
                ));
            }
            Some(Ok(*d as i64))
        }
        Bson::Decimal128(d) => {
            let text = d.to_string();
            let whole = crate::decimal::parse(&text)
                .as_ref()
                .and_then(crate::decimal::trunc_to_i64)
                // Whole-ness is a NUMERIC question. Comparing the parsed
                // forms structurally said `-0` was not whole (its sign differs
                // from `0`'s), so every `Decimal128("-0")` argument was
                // rejected as unrepresentable where mongod accepts it.
                .filter(|as_int| text.parse::<f64>().is_ok_and(|f| f == *as_int as f64));
            match whole {
                Some(n) => Some(Ok(n)),
                None => bad(format!(
                    "Cannot represent as a 64-bit integer: {label}: {text}"
                )),
            }
        }
        _ => None,
    }
}

/// Every field-level operator `op_matches` dispatches, plus the sibling
/// modifiers that tune one. `$not` validates its inner document against this.
/// Mirrors `query._KNOWN_FIELD_OPERATORS`.
const KNOWN_FIELD_OPERATORS: [&str; 29] = [
    "$eq",
    "$ne",
    "$gt",
    "$gte",
    "$lt",
    "$lte",
    "$in",
    "$nin",
    "$exists",
    "$not",
    "$type",
    "$size",
    "$all",
    "$mod",
    "$elemMatch",
    "$regex",
    "$options",
    "$bitsAllSet",
    "$bitsAnySet",
    "$bitsAllClear",
    "$bitsAnyClear",
    "$geoWithin",
    "$within",
    "$geoIntersects",
    "$near",
    "$nearSphere",
    "$maxDistance",
    "$minDistance",
    "$comment",
];

/// A `$mod` argument (divisor or remainder) as an int64, the way mongod
/// coerces it: truncated toward zero, and refused -- after the type checks --
/// when it is NaN, an infinity or out of range. `which` is "divisor" or
/// "remainder".
fn mod_argument(v: &Bson, which: &str) -> Result<i64, Fallback> {
    let invalid = |why: &str| {
        Fallback::mongo(
            2,
            format!("malformed mod, {which} value is invalid :: caused by :: {why}"),
        )
    };
    let nan_inf = "Unable to coerce NaN/Inf to integral type";
    let bounds = "Out of bounds coercing to integral value";
    match v {
        Bson::Int32(n) => Ok(i64::from(*n)),
        Bson::Int64(n) => Ok(*n),
        Bson::Double(d) if !d.is_finite() => Err(invalid(nan_inf)),
        Bson::Double(d) => {
            let t = d.trunc();
            if (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&t) {
                Ok(t as i64)
            } else {
                Err(invalid(bounds))
            }
        }
        Bson::Decimal128(_) => {
            let dec = crate::decimal::from_bson(v).ok_or_else(|| invalid(nan_inf))?;
            if !matches!(dec, crate::decimal::Dec::Fin { .. }) {
                return Err(invalid(nan_inf));
            }
            crate::decimal::trunc_to_i64(&dec).ok_or_else(|| invalid(bounds))
        }
        _ => Err(Fallback::mongo(
            2,
            format!("malformed mod, {which} not a number"),
        )),
    }
}

/// `$mod: [divisor, remainder]`, as mongod 8.2.11 parses and runs it
/// (2026-10-22): an array, at least two elements, a numeric divisor and
/// remainder (a bool is not one), no more than two, then each coerced --
/// truncated, so `[2, 1.5]` is `[2, 1]` -- and a non-zero divisor. A stored
/// value is truncated too; `x % -1` is 0 for every x, `-2^63` included, which
/// Rust's `%` panics on.
fn op_mod(values: &[Cand], spec: &Bson, descend: bool) -> R {
    let Some(arr) = spec.as_array() else {
        return Err(Fallback::mongo(2, "malformed mod, needs to be an array"));
    };
    let numeric = |v: &Bson| {
        matches!(
            v,
            Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
        )
    };
    if arr.first().is_some_and(|divisor| !numeric(divisor)) {
        return Err(Fallback::mongo(2, "malformed mod, divisor not a number"));
    }
    if arr.len() < 2 {
        return Err(Fallback::mongo(2, "malformed mod, not enough elements"));
    }
    if !numeric(&arr[1]) {
        return Err(Fallback::mongo(2, "malformed mod, remainder not a number"));
    }
    if arr.len() > 2 {
        return Err(Fallback::mongo(2, "malformed mod, too many elements"));
    }
    let div = mod_argument(&arr[0], "divisor")?;
    let rem = mod_argument(&arr[1], "remainder")?;
    if div == 0 {
        return Err(Fallback::mongo(2, "divisor cannot be 0"));
    }
    let check = |val: &Bson| -> Result<bool, Fallback> {
        // Truncated modulo (the dividend's sign), as mongod's: `-5 % 2 == -1`.
        Ok(mod_int(val)?.is_some_and(|iv| iv.wrapping_rem(div) == rem))
    };
    for c in values {
        let Some(val) = c.value else { continue };
        if check(val)? {
            return Ok(true);
        }
        // One level into an array, and not at all where `$elemMatch` already
        // took the elements apart.
        if let Some(arr) = c.elements(descend) {
            for e in arr {
                if check(e)? {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

// --- $bits* -------------------------------------------------------------

/// A value's bits, for the `$bits*` operators.
///
/// Two representations because mongod accepts two shapes that no single integer
/// width covers: a NUMBER (int32 / int64 / whole double / whole Decimal128),
/// which is two's complement with infinite sign extension so `-1` has every bit
/// set however far you look; and BinData, which is an arbitrarily long
/// little-endian bit string, least-significant bit first within each byte.
#[derive(Debug)]
enum Bits {
    Num(i128),
    Bytes(Vec<u8>),
    /// A MASK given as a bit-position array, kept as the list: a position may
    /// be as large as int32 allows, and building a byte mask that wide
    /// allocated up to 2^28 bytes per position -- and, before positions were
    /// range-checked, as many as an int64 says, which aborted the process.
    Positions(Vec<usize>),
}

impl Bits {
    fn bit(&self, i: usize) -> bool {
        match self {
            // Past i128's width, a non-negative value reads 0 and a negative
            // one reads 1 -- that IS the sign extension.
            Bits::Num(v) => {
                if i < 127 {
                    (v >> i) & 1 == 1
                } else {
                    *v < 0
                }
            }
            Bits::Bytes(b) => b.get(i / 8).is_some_and(|byte| (byte >> (i % 8)) & 1 == 1),
            Bits::Positions(p) => p.contains(&i),
        }
    }

    /// The positions this value sets. Only meaningful for a MASK, which is
    /// always non-negative and finite, so the scan terminates.
    fn set_positions(&self) -> Vec<usize> {
        match self {
            Bits::Num(v) => (0..127).filter(|i| (v >> i) & 1 == 1).collect(),
            Bits::Bytes(b) => (0..b.len() * 8).filter(|i| self.bit(*i)).collect(),
            Bits::Positions(p) => p.clone(),
        }
    }
}

/// The bits a STORED value contributes, or `None` when it is not bit-eligible.
///
/// mongod accepts int32 / int64, a whole finite double in int64 range, a whole
/// Decimal128, and BinData -- and skips strings, bools, fractional doubles,
/// NaN / Infinity and out-of-range doubles. This used to accept int32 / int64
/// and nothing else, so a document holding `5.0` or `BinData(0x05)` was
/// invisible to `{v: {$bitsAllSet: 5}}`, and a negative value DEFERRED (an
/// error on the standalone server) rather than sign-extending.
fn bit_source(value: &Bson) -> Option<Bits> {
    match value {
        Bson::Boolean(_) => None,
        Bson::Int32(n) => Some(Bits::Num(*n as i128)),
        Bson::Int64(n) => Some(Bits::Num(*n as i128)),
        // `i64::MAX as f64` IS 2^63, which no int64 holds: mongod skips it.
        Bson::Double(d) => {
            if !d.is_finite() || d.fract() != 0.0 || *d < i64::MIN as f64 || *d >= i64::MAX as f64 {
                None
            } else {
                Some(Bits::Num(*d as i128))
            }
        }
        // A whole decimal by VALUE: `5.0`, `5E+1` and `-0` are read, as on
        // mongod; comparing parsed forms said they were not whole.
        Bson::Decimal128(_) => {
            crate::decimal::decimal_to_i64_exact(value).map(|n| Bits::Num(n as i128))
        }
        Bson::Binary(b) => Some(Bits::Bytes(b.bytes.clone())),
        _ => None,
    }
}

/// Build the `$bits*` mask: a bit-position array, a non-negative whole number,
/// or BinData. `field` names the field in mongod's type error.
fn resolve_bitmask(arg: &Bson, op: &str, field: &str) -> Result<Bits, Fallback> {
    if let Bson::Binary(b) = arg {
        return Ok(Bits::Bytes(b.bytes.clone()));
    }
    if let Bson::Array(a) = arg {
        return bit_positions(a).map(Bits::Positions);
    }
    let mask = match coerce_int64_argument(arg, op) {
        // Not a number at all (string, document, bool, ...).
        None => {
            return Err(Fallback::mongo(
                2,
                format!(
                    "{field} takes an Array, a number, or a BinData but received: {op}: {}",
                    bson_value_repr(arg)
                ),
            ));
        }
        Some(Err(e)) => return Err(e),
        Some(Ok(n)) => n,
    };
    if mask < 0 {
        return Err(Fallback::mongo(
            9,
            format!(
                "Expected a non-negative number in: {op}: {}",
                bson_value_repr(arg)
            ),
        ));
    }
    Ok(Bits::Num(mask as i128))
}

/// A `$bits*` bit-position array, as mongod 8.2.11 parses it (2026-10-22): each
/// element through the integer-argument parser (a whole Decimal128 counts, a
/// NaN, a fraction or an infinity does not), then non-negative and within
/// int32 -- `[2147483647]` is a position, `[2147483648]` is refused. Every
/// error is code 2, "Failed to parse bit position." before the parser's own
/// words, labelled by the element's index.
fn bit_positions(a: &[Bson]) -> Result<Vec<usize>, Fallback> {
    let fail = |msg: String| Fallback::mongo(2, format!("Failed to parse bit position. {msg}"));
    let shown = |v: &Bson| match v {
        Bson::Double(d) => fmt_double_parse(*d),
        other => bson_value_repr(other),
    };
    let mut out = Vec::with_capacity(a.len());
    for (i, bit) in a.iter().enumerate() {
        let label = i.to_string();
        let n = match coerce_int64_argument(bit, &label) {
            None => {
                return Err(crate::depth::quoting(bit, 2, || {
                    format!(
                        "Failed to parse bit position. Expected a number in: {label}: {}",
                        bson_value_repr(bit)
                    )
                }))
            }
            Some(Err(e)) => {
                return Err(fail(
                    e.as_mongo().map(|(_, m)| m.to_string()).unwrap_or_default(),
                ))
            }
            Some(Ok(n)) => n,
        };
        if n < 0 {
            return Err(fail(format!(
                "Expected a non-negative number in: {label}: {}",
                shown(bit)
            )));
        }
        if n > i64::from(i32::MAX) {
            return Err(fail(format!(
                "Cannot represent {label}: {} in an int",
                shown(bit)
            )));
        }
        out.push(n as usize);
    }
    Ok(out)
}

fn op_bits(
    values: &[Cand],
    arg: &Bson,
    pred: fn(bool) -> bool,
    all: bool,
    op: &str,
    field: &str,
    descend: bool,
) -> R {
    let mask = resolve_bitmask(arg, op, field)?;
    let positions = mask.set_positions();
    let test = |bits: &Bits| -> bool {
        if all {
            positions.iter().all(|i| pred(bits.bit(*i)))
        } else {
            positions.iter().any(|i| pred(bits.bit(*i)))
        }
    };
    for c in values {
        let Some(val) = c.value else { continue };
        if let Some(bits) = bit_source(val) {
            if test(&bits) {
                return Ok(true);
            }
        }
        // An ARRAY field matches element-wise, one level deep -- the multikey
        // rule every other operator follows. Without it a document holding
        // `[1, 4]` was skipped entirely.
        if let Some(arr) = c.elements(descend) {
            for elem in arr {
                if let Some(bits) = bit_source(elem) {
                    if test(&bits) {
                        return Ok(true);
                    }
                }
            }
        }
    }
    Ok(false)
}

/// A float or Decimal128 NaN.
///
/// Used by equality — ordering keeps IEEE semantics, where NaN is incomparable
/// with everything including itself — and by `secantus-storage`'s partial-index
/// implication check, which must refuse any RANGE bound involving a NaN: the
/// range operators exclude NaN outright while the sort key ranks it below
/// -Infinity, and taking the sort key for the answer lost rows (2026-09-03).
pub fn is_nan_bson(b: &Bson) -> bool {
    match b {
        Bson::Double(d) => d.is_nan(),
        // Decimal128's NaN is a bit pattern, not a value we can compare; parse
        // its string form, which is what the bson crate exposes portably.
        Bson::Decimal128(d) => {
            let s = d.to_string();
            s.eq_ignore_ascii_case("nan") || s.eq_ignore_ascii_case("-nan")
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    /// The `$_internalExpr*` comparisons mongod parses as path operators
    /// compare with no type bracketing; a missing field is below everything
    /// (measured 8.2.11, RM-701).
    #[test]
    fn internal_expr_comparisons_are_not_type_bracketed() {
        let d = doc! {"control": {"max": {"v": "x"}}, "n": 5i32};
        let m = |q: Document| matches(&d, &q, &Vars::new(), None).unwrap();
        assert!(m(doc! {"control.max.v": {"$_internalExprGt": 5i32}}));
        assert!(!m(doc! {"control.max.v": {"$_internalExprLt": 5i32}}));
        assert!(m(doc! {"n": {"$_internalExprGte": 5.0}}));
        assert!(!m(doc! {"n": {"$_internalExprGt": 5i32}}));
        assert!(m(doc! {"absent": {"$_internalExprLt": 0i32}}));
        assert!(!m(doc! {"absent": {"$_internalExprGte": 0i32}}));
        assert!(m(doc! {"n": {"$_internalExprEq": 5i32, "$gt": 4i32}}));
        assert!(!m(doc! {"n": {"$_internalExprEq": 5i32, "$gt": 5i32}}));
    }

    /// A MinKey / MaxKey bound compares against every type, an ABSENT field
    /// included -- mongod's query language treats a missing field as null,
    /// which ranks above MinKey and below MaxKey. The comparison skipped an
    /// absent field outright, so those two bounds dropped every document with
    /// no such field (probed 8.2.11, 2026-09-06).
    #[test]
    fn a_minkey_or_maxkey_bound_reaches_an_absent_field() {
        let empty = Document::new();
        let absent = doc! {"_id": 1i32};
        for (q, want) in [
            (doc! {"x": {"$gt": Bson::MinKey}}, true),
            (doc! {"x": {"$gte": Bson::MinKey}}, true),
            (doc! {"x": {"$lt": Bson::MaxKey}}, true),
            (doc! {"x": {"$lte": Bson::MaxKey}}, true),
            // The empty directions stay empty.
            (doc! {"x": {"$lt": Bson::MinKey}}, false),
            (doc! {"x": {"$gt": Bson::MaxKey}}, false),
        ] {
            assert_eq!(
                matches(&absent, &q, &Vars::from(&empty), None).unwrap(),
                want,
                "absent field vs {q:?}"
            );
        }
    }

    /// ...and an ORDINARY bound still must not reach it. That is what makes the
    /// change safe: the range operators are TYPE-BRACKETED, so comparing an
    /// absent field as null puts it in the null bracket, which every bound but
    /// MinKey / MaxKey excludes.
    #[test]
    fn an_ordinary_bound_still_excludes_an_absent_field() {
        let empty = Document::new();
        let absent = doc! {"_id": 1i32};
        for q in [
            doc! {"x": {"$gt": 3i32}},
            doc! {"x": {"$gte": 3i32}},
            doc! {"x": {"$lt": 3i32}},
            doc! {"x": {"$lte": 3i32}},
            doc! {"x": {"$gt": "a"}},
            doc! {"x": {"$lt": "z"}},
            // `$gt` / `$lt` null match nothing, as before.
            doc! {"x": {"$gt": Bson::Null}},
            doc! {"x": {"$lt": Bson::Null}},
        ] {
            assert!(
                !matches(&absent, &q, &Vars::from(&empty), None).unwrap(),
                "absent field must not match {q:?}"
            );
        }
        // `$gte` / `$lte` null DO match it -- their own rule, unchanged.
        assert!(matches(
            &absent,
            &doc! {"x": {"$gte": Bson::Null}},
            &Vars::from(&empty),
            None
        )
        .unwrap());
        assert!(matches(
            &absent,
            &doc! {"x": {"$lte": Bson::Null}},
            &Vars::from(&empty),
            None
        )
        .unwrap());
    }

    /// `$elemMatch` traverses an array ONCE. The operator form used to look
    /// inside an element that was itself an array, and the criteria form could
    /// not reach an array element at all. Probed 8.2.11 (2026-09-06).
    #[test]
    fn elem_match_treats_the_element_as_terminal() {
        let nested = doc! {"x": [[5]]};
        let flat = doc! {"x": [5]};
        let ragged = doc! {"x": [1, [2, [3]]]};
        let empty = Document::new();

        let q = |c: bson::Bson| doc! {"x": {"$elemMatch": c}};
        // The OPERATOR form: an array element is not > 1, so a nested array
        // must not match through it.
        for d in [&nested, &ragged] {
            assert!(
                !matches(d, &q(bson::bson!({"$gt": 1})), &Vars::from(&empty), None).unwrap(),
                "{d:?} must not match $elemMatch {{$gt: 1}}"
            );
        }
        assert!(matches(
            &flat,
            &q(bson::bson!({"$gt": 1})),
            &Vars::from(&empty),
            None
        )
        .unwrap());
        // ...but `$type` still sees the element as the array it is.
        assert!(matches(
            &nested,
            &q(bson::bson!({"$type": "array"})),
            &Vars::from(&empty),
            None
        )
        .unwrap());
        assert!(!matches(
            &flat,
            &q(bson::bson!({"$type": "array"})),
            &Vars::from(&empty),
            None
        )
        .unwrap());

        // The CRITERIA form: an empty criteria asks nothing, so an array
        // element satisfies it; a named field cannot.
        assert!(matches(&nested, &q(bson::bson!({})), &Vars::from(&empty), None).unwrap());
        assert!(!matches(&flat, &q(bson::bson!({})), &Vars::from(&empty), None).unwrap());
        let arr_of_doc = doc! {"x": [[{"y": 5}]]};
        assert!(matches(&arr_of_doc, &q(bson::bson!({})), &Vars::from(&empty), None).unwrap());
        assert!(
            !matches(
                &arr_of_doc,
                &q(bson::bson!({"y": 5})),
                &Vars::from(&empty),
                None
            )
            .unwrap(),
            "an ARRAY element has no field `y` for the criteria to name"
        );
        let doc_elem = doc! {"x": [{"y": 5}]};
        assert!(matches(
            &doc_elem,
            &q(bson::bson!({"y": 5})),
            &Vars::from(&empty),
            None
        )
        .unwrap());
    }

    /// The one-level descent OUTSIDE `$elemMatch` is untouched -- the flag
    /// defaults on, and a plain field predicate still traverses.
    #[test]
    fn the_ordinary_one_level_descent_is_unchanged() {
        let empty = Document::new();
        let d = doc! {"x": [5]};
        assert!(matches(&d, &doc! {"x": 5}, &Vars::from(&empty), None).unwrap());
        assert!(matches(&d, &doc! {"x": {"$gt": 4}}, &Vars::from(&empty), None).unwrap());
        assert!(matches(&d, &doc! {"x": {"$in": [5]}}, &Vars::from(&empty), None).unwrap());
        assert!(matches(
            &d,
            &doc! {"x": {"$type": "number"}},
            &Vars::from(&empty),
            None
        )
        .unwrap());
    }

    /// A NaN range bound. mongod treats NaN as EQUAL to NaN in its comparison
    /// order, so an INCLUSIVE bound matches it and a strict one does not
    /// (probed 8.2.11, 2026-09-06). IEEE makes every NaN comparison false, so
    /// all four used to answer nothing.
    #[test]
    fn a_nan_range_bound_is_recognised() {
        assert!(super::is_nan_bound(&Bson::Double(f64::NAN)));
        assert!(!super::is_nan_bound(&Bson::Double(5.0)));
        assert!(!super::is_nan_bound(&Bson::Double(f64::INFINITY)));
        assert!(!super::is_nan_bound(&Bson::Int32(5)));
        assert!(!super::is_nan_bound(&Bson::String("NaN".into())));
        let dnan: bson::Decimal128 = "NaN".parse().expect("a Decimal128 NaN");
        assert!(super::is_nan_bound(&Bson::Decimal128(dnan)));
        let d5: bson::Decimal128 = "5".parse().expect("a Decimal128 five");
        assert!(!super::is_nan_bound(&Bson::Decimal128(d5)));
    }

    /// `$type` accepted all 22 aliases and then matched nothing for eight of
    /// them, so a query naming one silently returned no documents.
    #[test]
    fn matches_type_covers_every_alias_it_accepts() {
        let cases: [(Bson, &str, i64); 6] = [
            (Bson::JavaScriptCode("f".into()), "javascript", 13),
            (Bson::MinKey, "minKey", -1),
            (Bson::MaxKey, "maxKey", 127),
            (
                Bson::Timestamp(bson::Timestamp {
                    time: 1,
                    increment: 1,
                }),
                "timestamp",
                17,
            ),
            (Bson::Undefined, "undefined", 6),
            (Bson::Symbol("s".into()), "symbol", 14),
        ];
        for (value, alias, code) in cases {
            assert!(
                super::matches_type(&value, &Bson::String(alias.to_string())),
                "$type {alias} must match {value:?}"
            );
            assert!(
                super::matches_type(&value, &Bson::Int32(code as i32)),
                "$type {code} must match {value:?}"
            );
            // ...and must NOT match an unrelated value.
            assert!(!matches_type(
                &Bson::Int32(5),
                &Bson::String(alias.to_string())
            ));
        }
    }

    use super::*;
    use bson::doc;

    /// mongod 8.2.11 (measured 2026-10-15): `$all` is an AND of equalities,
    /// so `[null]` matches a missing field and `[[]]` an empty array; `$mod`
    /// matches no number whose truncation does not fit an Int64.
    #[test]
    fn all_is_equalities_and_mod_needs_an_int64() {
        assert!(m(doc! {"b": 1}, doc! {"a": {"$all": [Bson::Null]}}));
        assert!(m(
            doc! {"a": Bson::Null},
            doc! {"a": {"$all": [Bson::Null, Bson::Null]}}
        ));
        assert!(m(
            doc! {"a": [Bson::Null]},
            doc! {"a": {"$all": [Bson::Null]}}
        ));
        assert!(!m(doc! {"a": 1}, doc! {"a": {"$all": [Bson::Null]}}));
        assert!(m(doc! {"a": []}, doc! {"a": {"$all": [[]]}}));
        assert!(!m(
            doc! {"b": [{"x": 1}]},
            doc! {"b.x": {"$all": [Bson::Null]}}
        ));
        assert!(m(doc! {"c": 1}, doc! {"b.x": {"$all": [Bson::Null]}}));
        assert!(m(doc! {"a": [5, 6]}, doc! {"a": {"$all": [5, 6]}}));
        assert!(!m(doc! {"a": [5]}, doc! {"a": {"$all": [5, 6]}}));
        assert!(!m(doc! {"a": []}, doc! {"a": {"$all": []}}));
        for (v, rem) in [(3e250, 1i32), (9.3e18, 1), (2f64.powi(63), 0), (-9.3e18, 0)] {
            assert!(!m(doc! {"a": v}, doc! {"a": {"$mod": [2, rem]}}), "{v}");
            assert!(!m(doc! {"a": v}, doc! {"a": {"$mod": [2, 0]}}), "{v}");
        }
        assert!(m(doc! {"a": 1e-300}, doc! {"a": {"$mod": [2, 0]}}));
        assert!(m(doc! {"a": -9.2e18}, doc! {"a": {"$mod": [2, 0]}}));
        assert!(m(doc! {"a": -5.5}, doc! {"a": {"$mod": [2, -1]}}));
    }

    /// `$all` refuses an element only when it opens with a path-accepting
    /// keyword; any other `$`-prefixed document is an equality (RM-421,
    /// measured 8.2.11).
    #[test]
    fn all_takes_a_dollar_object_that_is_no_keyword_as_a_value() {
        let x = doc! {"$x": 1};
        assert!(m(doc! {"a": x.clone()}, doc! {"a": {"$all": [x.clone()]}}));
        assert!(m(
            doc! {"a": [x.clone(), 2]},
            doc! {"a": {"$all": [2, x.clone()]}}
        ));
        assert!(!m(doc! {"a": [1]}, doc! {"a": {"$all": [x.clone()]}}));
        for first in [
            "$not",
            "$geometry",
            "$and",
            "$expr",
            "$_internalExprNe",
            "$",
        ] {
            assert!(
                !m(doc! {"a": 1}, doc! {"a": {"$all": [{first: 1}]}}),
                "{first}"
            );
        }
        for first in ["$eq", "$gt", "$geoNear", "$_internalSchemaEq", "$options"] {
            let err = matches(
                &doc! {"a": 1},
                &doc! {"a": {"$all": [2, {first: 1}]}},
                &Vars::new(),
                None,
            )
            .unwrap_err();
            assert_eq!(
                err.as_mongo(),
                Some((2, "no $ expressions in $all")),
                "{first}"
            );
        }
    }

    fn m(doc: Document, query: Document) -> bool {
        let owned = matches(&doc, &query, &Vars::new(), None).expect("should not fall back");
        // The raw-BSON matcher must agree with the owned one bool-for-bool
        // wherever the owned matcher succeeds — every query test here doubles as
        // a `matches_raw` parity check.
        let bytes = bson::to_vec(&doc).unwrap();
        let raw = RawDocument::from_bytes(&bytes).unwrap();
        let raw_res = matches_raw(raw, &query, &Vars::new(), None)
            .expect("matches_raw fell back where matches succeeded");
        assert_eq!(
            raw_res, owned,
            "matches_raw disagreed with matches for doc={doc:?} query={query:?}"
        );
        owned
    }

    #[test]
    fn nan_equals_nan_for_equality_but_not_ordering() {
        // mongod matches `{x: NaN}` against a stored NaN (probed against
        // 6.0.16). Without this, a document written with `_id: NaN` is accepted
        // and then unreachable by its own key.
        assert!(m(doc! {"x": f64::NAN}, doc! {"x": f64::NAN}));
        assert!(m(doc! {"_id": f64::NAN}, doc! {"_id": f64::NAN}));

        // No false positives in either direction.
        assert!(!m(doc! {"x": f64::NAN}, doc! {"x": 1}));
        assert!(!m(doc! {"x": 5}, doc! {"x": f64::NAN}));
        assert!(!m(doc! {"x": f64::NAN}, doc! {"x": f64::INFINITY}));

        // Infinity compares fine under IEEE and must be untouched.
        assert!(m(doc! {"x": f64::INFINITY}, doc! {"x": f64::INFINITY}));
        assert!(!m(doc! {"x": f64::INFINITY}, doc! {"x": f64::NEG_INFINITY}));

        // The rule is confined to equality: NaN stays incomparable for ranges,
        // which is what keeps sort order IEEE-correct.
        assert!(!m(doc! {"x": f64::NAN}, doc! {"x": {"$gt": f64::NAN}}));
        assert!(!m(doc! {"x": f64::NAN}, doc! {"x": {"$lt": 0}}));
    }

    #[test]
    fn equality_and_paths() {
        assert!(m(doc! {"a": 1}, doc! {"a": 1}));
        assert!(!m(doc! {"a": 1}, doc! {"a": 2}));
        assert!(m(doc! {"a": {"b": {"c": 5}}}, doc! {"a.b.c": 5}));
        assert!(m(doc! {"tags": ["red", "blue"]}, doc! {"tags": "red"}));
        assert!(m(doc! {"vals": [10, 20, 30]}, doc! {"vals.1": 20}));
    }

    #[test]
    fn comparison_and_in() {
        assert!(m(doc! {"age": 30}, doc! {"age": {"$gt": 20}}));
        assert!(!m(doc! {"age": 30}, doc! {"age": {"$lt": 30}}));
        assert!(m(doc! {"a": 2}, doc! {"a": {"$in": [1, 2, 3]}}));
        assert!(m(doc! {"a": 4}, doc! {"a": {"$nin": [1, 2, 3]}}));
    }

    #[test]
    fn null_and_exists() {
        assert!(m(doc! {}, doc! {"a": Bson::Null}));
        assert!(m(doc! {"a": Bson::Null}, doc! {"a": {"$exists": true}}));
        assert!(m(doc! {}, doc! {"a": {"$exists": false}}));
    }

    #[test]
    fn null_does_not_match_an_absent_array_position() {
        // mongod 8.2.11 (RM-1049): an absent position, or a scalar reached by
        // position, is no candidate; a scalar reached by field name is missing.
        assert!(!m(doc! {"w": []}, doc! {"w.0": Bson::Null}));
        assert!(!m(doc! {"w": [5]}, doc! {"w.0.y": Bson::Null}));
        assert!(!m(doc! {"w": [Bson::Null]}, doc! {"w.0.y": Bson::Null}));
        assert!(!m(doc! {"w": {"y": []}}, doc! {"w.y.0": Bson::Null}));
        assert!(m(doc! {"w": [{}]}, doc! {"w.0.y": Bson::Null}));
        assert!(m(doc! {"w": 5}, doc! {"w.0.y": Bson::Null}));
        assert!(m(doc! {"w": []}, doc! {"w.0": {"$ne": Bson::Null}}));
    }

    #[test]
    fn bool_distinct_from_int() {
        assert!(!m(doc! {"x": true}, doc! {"x": 1}));
        assert!(!m(doc! {"x": 1}, doc! {"x": true}));
    }

    #[test]
    fn bool_is_its_own_range_bracket() {
        // Under range operators bool compares only with bool (mongod brackets
        // bool away from numbers). A bool field never matches a numeric bound,
        // and a numeric field never matches a bool bound.
        assert!(!m(doc! {"x": true}, doc! {"x": {"$gt": 0}}));
        assert!(!m(doc! {"x": true}, doc! {"x": {"$lt": 2}}));
        assert!(!m(doc! {"x": false}, doc! {"x": {"$gte": 0}}));
        assert!(!m(doc! {"x": 5}, doc! {"x": {"$gt": false}}));
        assert!(!m(doc! {"x": 0}, doc! {"x": {"$lt": true}}));
        // bool-vs-bool still compares (True > False, False >= False).
        assert!(m(doc! {"x": true}, doc! {"x": {"$gt": false}}));
        assert!(m(doc! {"x": false}, doc! {"x": {"$gte": false}}));
        assert!(!m(doc! {"x": false}, doc! {"x": {"$gt": false}}));
    }

    #[test]
    fn expr_now_handled() {
        // $expr with supported operators is handled in Rust now (was a fallback).
        assert!(m(
            doc! {"a": 5, "b": 3},
            doc! {"$expr": {"$gt": ["$a", "$b"]}}
        ));
        assert!(!m(
            doc! {"a": 1, "b": 3},
            doc! {"$expr": {"$gt": ["$a", "$b"]}}
        ));
    }

    #[test]
    fn range_against_document_no_matches() {
        // mongod's range operators are type-bracketed: a document-valued field
        // never satisfies a *scalar* bound, and a scalar field never matches a
        // *document* bound (a clean no-match, not an error).
        assert!(!m(doc! {"a": {"x": 1}}, doc! {"a": {"$gt": 2}}));
        assert!(!m(doc! {"a": {"x": 1}}, doc! {"a": {"$lt": 2}}));
        assert!(!m(doc! {"a": 2}, doc! {"a": {"$gt": {"x": 1}}}));
        // Two documents in the SAME bracket DO order, field-by-field (verified
        // against mongod 7.0.12): {x:2} > {x:1}; {x:1,y:9} > {x:1} (longer wins
        // on a value tie); {y:1} > {x:1} (key "y" > "x"); {x:1} is not > {x:1}.
        assert!(m(doc! {"a": {"x": 2}}, doc! {"a": {"$gt": {"x": 1}}}));
        assert!(m(
            doc! {"a": {"x": 1, "y": 9}},
            doc! {"a": {"$gt": {"x": 1}}}
        ));
        assert!(m(doc! {"a": {"y": 1}}, doc! {"a": {"$gt": {"x": 1}}}));
        assert!(!m(doc! {"a": {"x": 1}}, doc! {"a": {"$gt": {"x": 1}}}));
        assert!(m(doc! {"a": {"x": 1}}, doc! {"a": {"$gte": {"x": 1}}}));
        assert!(m(doc! {"a": {"x": 0}}, doc! {"a": {"$lt": {"x": 1}}}));
        // The differential case: $elemMatch: {$gt: n} over an array of
        // sub-documents. Each element is a document, so every element no-matches
        // the scalar bound — the whole predicate is false, not an error.
        assert!(!m(
            doc! {"items": [{"k": 1}, {"k": 2}]},
            doc! {"items": {"$elemMatch": {"$gt": 2}}}
        ));
        // Sanity: a scalar-array element still matches via the multikey path.
        assert!(m(
            doc! {"items": [1, 2, 3]},
            doc! {"items": {"$elemMatch": {"$gt": 2}}}
        ));
    }

    #[test]
    fn array_vs_array_lexicographic_range() {
        // Verified against real mongod 6.0 with docs:
        //   {a:[1,3]} {a:[1,2]} {a:[1,2,3]} {a:5} {a:[2]}
        //   {a: {$gt:  [1,2]}} -> [1,3], [1,2,3], [2]
        //   {a: {$lt:  [1,3]}} -> [1,2], [1,2,3]
        //   {a: {$gte: [1,2]}} -> [1,3], [1,2], [1,2,3], [2]
        assert!(m(doc! {"a": [1, 3]}, doc! {"a": {"$gt": [1, 2]}}));
        assert!(!m(doc! {"a": [1, 2]}, doc! {"a": {"$gt": [1, 2]}}));
        assert!(m(doc! {"a": [1, 2, 3]}, doc! {"a": {"$gt": [1, 2]}}));
        assert!(!m(doc! {"a": 5}, doc! {"a": {"$gt": [1, 2]}}));
        assert!(m(doc! {"a": [2]}, doc! {"a": {"$gt": [1, 2]}}));

        assert!(!m(doc! {"a": [1, 3]}, doc! {"a": {"$lt": [1, 3]}}));
        assert!(m(doc! {"a": [1, 2]}, doc! {"a": {"$lt": [1, 3]}}));
        assert!(m(doc! {"a": [1, 2, 3]}, doc! {"a": {"$lt": [1, 3]}}));
        assert!(!m(doc! {"a": [2]}, doc! {"a": {"$lt": [1, 3]}}));

        assert!(m(doc! {"a": [1, 3]}, doc! {"a": {"$gte": [1, 2]}}));
        assert!(m(doc! {"a": [1, 2]}, doc! {"a": {"$gte": [1, 2]}}));
        assert!(m(doc! {"a": [1, 2, 3]}, doc! {"a": {"$gte": [1, 2]}}));
        assert!(m(doc! {"a": [2]}, doc! {"a": {"$gte": [1, 2]}}));

        // Prefix ordering: [1,2] < [1,2,3] (shorter array is Less).
        assert!(m(doc! {"a": [1, 2]}, doc! {"a": {"$lt": [1, 2, 3]}}));
        assert!(m(doc! {"a": [1, 2, 3]}, doc! {"a": {"$gt": [1, 2]}}));

        // Array-vs-scalar bound still works via the multikey element path:
        // {a:[1,3]} vs {$gt:2} matches because element 3 > 2 (the whole-array
        // compare against the scalar bound is None -> harmless no-match).
        assert!(m(doc! {"a": [1, 3]}, doc! {"a": {"$gt": 2}}));
        assert!(!m(doc! {"a": [1, 2]}, doc! {"a": {"$gt": 2}}));
    }

    #[test]
    fn array_vs_array_cross_type_element_ordering() {
        // Array elements order by FULL BSON order (type rank first), so a
        // cross-type element pair still orders — verified against mongod
        // 7.0.12: `[1, "x"]` has a string (rank 4) where `[1, 2]` has a number
        // (rank 3), so `[1, "x"] > [1, 2]`. (Previously both servers no-matched
        // this — Python's list `<` raises on str-vs-int.)
        assert!(m(doc! {"a": [1, "x"]}, doc! {"a": {"$gt": [1, 2]}}));
        assert!(!m(doc! {"a": [1, "x"]}, doc! {"a": {"$lt": [1, 2]}}));
        // A decisive difference before the cross-type element still orders.
        assert!(m(doc! {"a": [2, "x"]}, doc! {"a": {"$gt": [1, 2]}}));
    }

    fn re(pattern: &str, options: &str) -> Bson {
        Bson::RegularExpression(bson::Regex {
            pattern: pattern.into(),
            options: options.into(),
        })
    }

    #[test]
    fn regex_dollar_operator() {
        // $regex string form, unanchored search.
        assert!(m(doc! {"item": "paper"}, doc! {"item": {"$regex": "^p"}}));
        assert!(!m(
            doc! {"item": "journal"},
            doc! {"item": {"$regex": "^p"}}
        ));
        assert!(m(
            doc! {"item": "abc123"},
            doc! {"item": {"$regex": "[0-9]+"}}
        ));
        // $options: i (case-insensitive), s (dotall), m (multiline).
        assert!(m(
            doc! {"item": "Paper"},
            doc! {"item": {"$regex": "^p", "$options": "i"}}
        ));
        assert!(m(
            doc! {"x": "a\nb"},
            doc! {"x": {"$regex": "^b", "$options": "m"}}
        ));
        assert!(m(
            doc! {"x": "foobar"},
            doc! {"x": {"$regex": "o.b", "$options": "s"}}
        ));
        // array element matches.
        assert!(m(
            doc! {"tags": ["red", "blank"]},
            doc! {"tags": {"$regex": "^bl"}}
        ));
        assert!(!m(
            doc! {"tags": ["red", "blank"]},
            doc! {"tags": {"$regex": "^z"}}
        ));
    }

    #[test]
    fn regex_bare_literal() {
        assert!(m(doc! {"x": "hello"}, doc! {"x": re("^h", "")}));
        assert!(m(doc! {"x": "Hello"}, doc! {"x": re("^h", "i")}));
        assert!(!m(doc! {"x": "Hello"}, doc! {"x": re("^h", "")}));
    }

    #[test]
    fn regex_lookaround_and_backref_via_fancy() {
        // Backreferences / lookaround aren't compilable by the linear `regex`
        // crate, so they fall back to fancy-regex and evaluate (no Fallback).
        let m = |doc: Document, q: Document| {
            matches(&doc, &q, &Vars::new(), None).expect("fancy-regex should evaluate")
        };
        // backreference
        assert!(m(doc! {"x": "aa"}, doc! {"x": {"$regex": r"(a)\1"}}));
        assert!(!m(doc! {"x": "ab"}, doc! {"x": {"$regex": r"(a)\1"}}));
        // negative lookahead — the listCollections `^(?!system\.)` shape
        assert!(m(
            doc! {"x": "systemcoll"},
            doc! {"x": {"$regex": r"^(?!system\.)"}}
        ));
        assert!(!m(
            doc! {"x": "system.foo"},
            doc! {"x": {"$regex": r"^(?!system\.)"}}
        ));
        // lookbehind, and flags applied through the inline-prefix path
        assert!(m(
            doc! {"x": "xyzabc"},
            doc! {"x": {"$regex": r"(?<=xyz)abc"}}
        ));
        assert!(m(
            doc! {"x": "FOObar"},
            doc! {"x": {"$regex": r"foo(?!baz)", "$options": "i"}}
        ));
    }

    #[test]
    fn collation_orders_a_string_inside_a_document() {
        // RM-1041: with no collation active on the thread, a range compare
        // of two documents still collates their strings.
        let coll = collation::parse(&doc! {"locale": "en", "strength": 2}).unwrap();
        let q = doc! {"v": {"$gte": {"a": "x"}}};
        let d = doc! {"v": {"a": "X"}};
        assert!(matches(&d, &q, &Vars::new(), Some(&coll)).unwrap());
        assert!(!matches(&d, &q, &Vars::new(), None).unwrap());
        let q = doc! {"v": {"$gte": ["x"]}};
        assert!(matches(&doc! {"v": ["X"]}, &q, &Vars::new(), Some(&coll)).unwrap());
    }

    #[test]
    fn collation_ascii_case_insensitive() {
        let coll = collation::parse(&doc! {"locale": "en", "strength": 2}).unwrap();
        assert!(matches(
            &doc! {"n": "PING"},
            &doc! {"n": "ping"},
            &Vars::new(),
            Some(&coll)
        )
        .unwrap());
        // non-ASCII under a case-insensitive collation used to defer, which on
        // this server is an ERROR, not a fallback -- it surfaced as
        // `2 BadValue` for ordinary accented input. mongod 8.2.11 matches.
        assert!(matches(
            &doc! {"n": "café"},
            &doc! {"n": "CAFÉ"},
            &Vars::new(),
            Some(&coll)
        )
        .unwrap());
    }

    #[test]
    fn json_schema_unique_items_crosstype() {
        let schema = doc! {"$jsonSchema": {"properties": {"arr": {"uniqueItems": true}}}};
        // top-level cross-type-equal numerics collide
        assert!(!m(doc! {"arr": [1, 1.0]}, schema.clone()));
        assert!(m(doc! {"arr": [1, 2]}, schema.clone()));
        // nested cross-type-equal numerics collide ({a:1} == {a:1.0})
        assert!(!m(doc! {"arr": [{"a": 1}, {"a": 1.0}]}, schema.clone()));
        assert!(m(doc! {"arr": [{"a": 1}, {"a": 2}]}, schema.clone()));
        // exact duplicate documents collide
        assert!(!m(doc! {"arr": [{"a": 1}, {"a": 1}]}, schema.clone()));
        // recursively inside sub-arrays
        assert!(!m(doc! {"arr": [[1, 2], [1.0, 2.0]]}, schema.clone()));
        assert!(m(doc! {"arr": [[1, 2], [1, 3]]}, schema));
    }
}

/// `type` / `bsonType` names mongod refuses while parsing a `$jsonSchema`
/// (measured 8.2.11, 2026-09-30).
#[cfg(test)]
mod json_schema_type_name_tests {
    use super::json_schema_keyword_error;
    use bson::bson;

    fn code(schema: bson::Bson) -> Option<(i32, String)> {
        json_schema_keyword_error(&bson!({"properties": {"v": schema}})).map(|(c, _, m)| (c, m))
    }

    #[test]
    fn integer_is_not_supported_in_either_keyword() {
        let want = Some((
            9,
            "$jsonSchema type 'integer' is not currently supported.".to_string(),
        ));
        assert_eq!(code(bson!({"type": "integer"})), want);
        assert_eq!(code(bson!({"bsonType": "integer"})), want);
        // `integer` wins over an unknown name, wherever it sits.
        assert_eq!(code(bson!({"bsonType": ["int", "integer"]})), want);
        assert_eq!(code(bson!({"type": ["string", "integer"]})), want);
    }

    #[test]
    fn type_takes_only_json_names_and_bson_type_takes_aliases() {
        assert_eq!(
            code(bson!({"type": "int"})),
            Some((2, "Unknown type name alias: int".to_string()))
        );
        assert_eq!(
            code(bson!({"bsonType": "foo"})),
            Some((2, "Unknown type name alias: foo".to_string()))
        );
        assert_eq!(code(bson!({"bsonType": "int"})), None);
        assert_eq!(code(bson!({"type": "number"})), None);
    }
}

#[cfg(test)]
mod in_set_tests {
    use super::*;
    use bson::{doc, Bson, Decimal128};

    /// The hashed `$in` / `$nin` path must answer exactly what the
    /// element-by-element path answers, over the values where BSON equality
    /// is subtle.
    #[test]
    fn hashed_lists_agree_with_the_ordinary_path() {
        let mut list: Vec<Bson> = (0..20).map(Bson::Int32).collect();
        list.push(Bson::Double(f64::NAN));
        list.push(Bson::Double(2.5));
        list.push(Bson::String("x".into()));
        list.push(Bson::Int64(9_007_199_254_740_993));
        for d in ["1.50", "-0.25", "NaN", "1E+40", "0.1"] {
            list.push(Bson::Decimal128(d.parse::<Decimal128>().unwrap()));
        }
        let mut values = vec![
            Bson::Int32(3),
            Bson::Int64(3),
            Bson::Double(3.0),
            Bson::Double(-0.0),
            Bson::Double(f64::NAN),
            Bson::Double(2.5),
            Bson::Double(9_007_199_254_740_992.0),
            Bson::Int64(9_007_199_254_740_993),
            Bson::Boolean(true),
            Bson::Boolean(false),
            Bson::Null,
            Bson::String("x".into()),
            Bson::String("X".into()),
            Bson::Array(vec![Bson::Int32(99), Bson::Int32(4)]),
            Bson::Array(vec![]),
            Bson::Decimal128("3".parse::<Decimal128>().unwrap()),
            Bson::Int32(100),
        ];
        for d in [
            "1.5", "1.500", "-0.250", "NaN", "1E+40", "1.0E+40", "0.1", "0.10", "4", "-0",
            "Infinity",
        ] {
            values.push(Bson::Decimal128(d.parse::<Decimal128>().unwrap()));
        }
        values.push(Bson::Double(0.1));
        values.push(Bson::Double(1.5));
        values.push(Bson::Double(1e40));
        let empty = Document::new();
        // What no plain scalar equals, and what an array reaches of it.
        for v in [
            doc! { "v": { "x": 3 } },
            doc! { "v": [[3]] },
            doc! { "v": [{ "x": 3 }, 99] },
            doc! { "v": [{ "x": 3 }, 3] },
            doc! { "v": [null, 99] },
            doc! { "v": [[99], "x"] },
            doc! { "v": [{ "0": 3 }] },
        ] {
            values.push(v.get("v").unwrap().clone());
        }
        for (op, path) in [
            ("$in", "a"),
            ("$nin", "a"),
            ("$in", "a.0"),
            ("$nin", "a.0"),
            ("$in", "a.x"),
            ("$nin", "a.x"),
        ] {
            let filter = doc! { path: { op: list.clone() } };
            let sets = InSets::prepare(&filter);
            assert!(!sets.is_empty());
            let owned = Matcher::from(filter.clone());
            let mut docs: Vec<Document> = values.iter().map(|v| doc! { "a": v.clone() }).collect();
            docs.push(doc! { "b": 1 });
            for d in &docs {
                let plain = matches(d, &filter, &Vars::from(&empty), None).unwrap();
                let hashed = {
                    let _g = InSetsGuard::install(&sets);
                    matches(d, &filter, &Vars::from(&empty), None).unwrap()
                };
                assert_eq!(plain, hashed, "{op} at {path} over {d:?}");
                let raw = bson::RawDocumentBuf::from_document(d).unwrap();
                for m in [&owned, &owned.clone()] {
                    let kept = m.matches_raw(&raw, &Vars::from(&empty)).unwrap();
                    assert_eq!(plain, kept, "{op} at {path} over raw {d:?}");
                }
            }
        }
    }
}

#[cfg(test)]
mod nested_in_tests {
    use super::parse_refusal;
    use bson::doc;

    const NESTED: Option<(i32, &str)> = Some((2, "cannot nest $ under $in"));

    fn check(filter: bson::Document) -> Option<(i32, String)> {
        parse_refusal(&filter)
    }

    #[test]
    fn a_dollar_object_in_in_is_refused_wherever_it_sits() {
        for filter in [
            doc! {"_id": {"$in": [{"$x": 1}]}},
            doc! {"a": {"$nin": [1, {"$x": 1}]}},
            doc! {"a": {"$gt": 5, "$in": [{"$x": 1}]}},
            doc! {"$or": [{"_id": 1}, {"b": {"$in": [{"$x": 1}]}}]},
            doc! {"$and": [{"$nor": [{"b": {"$in": [{"$x": 1}]}}]}]},
            doc! {"a": {"$not": {"$in": [{"$x": 1}]}}},
            doc! {"a": {"$elemMatch": {"c": {"$in": [{"$x": 1}]}}}},
            doc! {"a": {"$elemMatch": {"$in": [{"$x": 1}]}}},
        ] {
            let got = check(filter.clone());
            assert_eq!(
                got.as_ref().map(|(c, m)| (*c, m.as_str())),
                NESTED,
                "{filter:?}"
            );
        }
    }

    #[test]
    fn values_that_are_not_operators_pass() {
        for filter in [
            doc! {"a": {"$in": [{"x": 1, "$y": 2}, 1, "s"]}},
            doc! {"a": {"$in": [{"$ref": "c", "$id": 1}]}},
            doc! {"a": {"$eq": {"$x": 1}}},
            doc! {"a": {"$all": [{"$x": 1}]}},
            doc! {"$expr": {"$in": [{"$literal": 1}, [1]]}},
            doc! {"a": {"x": {"$in": [{"$x": 1}]}}},
        ] {
            assert_eq!(check(filter.clone()), None, "{filter:?}");
        }
    }

    /// RM-911: no clause, branch or missing element hides a bad argument.
    #[test]
    fn a_bad_argument_is_refused_wherever_it_sits() {
        for filter in [
            doc! {"a": {"$type": []}},
            doc! {"z": 1, "a": {"$type": []}},
            doc! {"a": {"$gt": 5, "$type": []}},
            doc! {"$or": [{"z": bson::Bson::Null}, {"a": {"$type": []}}]},
            doc! {"$nor": [{"$and": [{"z": 1}, {"a": {"$type": []}}]}]},
            doc! {"a": {"$not": {"$gt": 5, "$type": []}}},
            doc! {"a": {"$elemMatch": {"$gt": 5, "$type": []}}},
            doc! {"b": {"$elemMatch": {"z": 1, "a": {"$type": []}}}},
            doc! {"b": {"$all": [{"$elemMatch": {"z": 1}}, {"$elemMatch": {"a": {"$type": []}}}]}},
        ] {
            assert_eq!(
                check(filter.clone()),
                Some((9, "a must match at least one type".into())),
                "{filter:?}"
            );
        }
        for filter in [
            doc! {"a": {"$regex": "x", "$options": "i", "$size": 1}},
            doc! {"a": {"$near": [0, 0], "$maxDistance": 1}},
            doc! {"$comment": 1, "$expr": {"$nope": 1}},
        ] {
            assert_eq!(check(filter.clone()), None, "{filter:?}");
        }
    }
}

/// The probability a `{$sampleRate: p}` stands for, or mongod 8.2.11's
/// refusal of it (BadValue), which it gives when it parses the filter.
pub fn sample_rate(cond: &Bson) -> Result<f64, Fallback> {
    let p = match cond {
        Bson::Decimal128(d) => d.to_string().parse::<f64>().ok(),
        Bson::Double(_) | Bson::Int32(_) | Bson::Int64(_) => crate::numeric::as_float_like(cond),
        _ => None,
    }
    .ok_or_else(|| Fallback::mongo(2, "argument to $sampleRate must be a numeric type"))?;
    if !(0.0..=1.0).contains(&p) {
        return Err(Fallback::mongo(
            2,
            "numeric argument to $sampleRate must be in [0, 1]",
        ));
    }
    Ok(p)
}

/// Refuse each `$sampleRate` in `filter` (under `$and` / `$or` / `$nor`
/// too) that mongod refuses to parse, before a document is read: over no
/// documents, as an `explain` runs, the matcher never meets it (RM-663).
pub fn check_sample_rates(filter: &Document) -> Result<(), Fallback> {
    for (k, v) in filter {
        match (k.as_str(), v) {
            ("$sampleRate", rate) => {
                sample_rate(rate)?;
            }
            ("$and" | "$or" | "$nor", Bson::Array(cs)) => {
                for c in cs.iter().filter_map(Bson::as_document) {
                    check_sample_rates(c)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}
