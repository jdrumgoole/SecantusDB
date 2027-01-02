//! Moving a pipeline's `$match` stages to its front, as mongod's pipeline
//! optimizer does before it plans the read of the collection.

use bson::{doc, Bson, Document};

/// The field paths an aggregation expression reads, or `None` when it reads
/// the whole document (`$$ROOT`, `$$CURRENT`).
pub(crate) fn expr_paths(v: &Bson, out: &mut Vec<String>) -> Option<()> {
    match v {
        Bson::String(s) if s.starts_with("$$") => {
            let mut parts = s[2..].splitn(2, '.');
            let var = parts.next().unwrap_or("");
            if var == "ROOT" || var == "CURRENT" {
                // `$$CURRENT.x` reads `x`; the bare variable, everything.
                out.push(parts.next()?.to_string());
            }
            Some(())
        }
        Bson::String(s) if s.starts_with('$') => {
            out.push(s[1..].to_string());
            Some(())
        }
        Bson::Array(items) => items.iter().try_for_each(|i| expr_paths(i, out)),
        Bson::Document(d) if d.contains_key("$literal") => Some(()),
        // A `$getField` of no `input` reads the document itself.
        Bson::Document(d) if d.len() == 1 && d.contains_key("$getField") => {
            match d.get("$getField") {
                Some(Bson::Document(args)) if args.contains_key("input") => {
                    args.values().try_for_each(|i| expr_paths(i, out))
                }
                _ => None,
            }
        }
        // `distinct` through a view reads its key by name.
        Bson::Document(d) if d.len() == 1 && d.contains_key("$_internalFindAllValuesAtPath") => {
            match d.get("$_internalFindAllValuesAtPath") {
                Some(Bson::String(path)) => {
                    out.push(path.clone());
                    Some(())
                }
                _ => None,
            }
        }
        Bson::Document(d) => d.values().try_for_each(|i| expr_paths(i, out)),
        _ => Some(()),
    }
}

/// The field paths a filter clause reads, or `None` when it may read the
/// whole document (`$where`, `$jsonSchema`, `$$ROOT`, an operator this does
/// not know).
fn clause_paths(key: &str, value: &Bson, out: &mut Vec<String>) -> Option<()> {
    match key {
        "$and" | "$or" | "$nor" => value
            .as_array()?
            .iter()
            .try_for_each(|c| filter_paths(c.as_document()?, out)),
        "$expr" => expr_paths(value, out),
        "$comment" | "$alwaysTrue" | "$alwaysFalse" => Some(()),
        k if k.starts_with('$') => None,
        k => {
            out.push(k.to_string());
            Some(())
        }
    }
}

pub(crate) fn filter_paths(filter: &Document, out: &mut Vec<String>) -> Option<()> {
    filter.iter().try_for_each(|(k, v)| clause_paths(k, v, out))
}

/// Whether two dotted paths name the same field or one inside the other.
fn paths_overlap(a: &str, b: &str) -> bool {
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    long == short || long.starts_with(&format!("{short}."))
}

fn as_sort(stage: &Bson) -> Option<&Document> {
    let d = stage.as_document().filter(|d| d.len() == 1)?;
    d.get_document("$sort")
        .or_else(|_| d.get_document(super::shape::WINDOW_SORT))
        .ok()
}

pub(crate) fn as_match(stage: &Bson) -> Option<&Document> {
    let d = stage.as_document().filter(|d| d.len() == 1)?;
    d.get_document("$match")
        .or_else(|_| d.get_document(PUSHED_MATCH))
        .ok()
}

/// A `$match` mongod moved ahead of a `$replaceRoot` and rewrote, which
/// `explain` lists as it stands -- its clauses in the order the rewrite left
/// them, not sorted again -- and which runs as the `$match` it is.
pub(crate) const PUSHED_MATCH: &str = "$_secantusPushedMatch";

/// Whether a stage is a [`PUSHED_MATCH`].
fn is_pushed(stage: &Bson) -> bool {
    stage
        .as_document()
        .is_some_and(|d| d.contains_key(PUSHED_MATCH))
}

/// The field a `$replaceRoot` / `$replaceWith` makes the document, when its
/// new root is a plain field path (`"$x.y"`; not `$$ROOT`, not a computed
/// document).
fn new_root_path(stage: &Bson) -> Option<&str> {
    let d = stage.as_document().filter(|d| d.len() == 1)?;
    // The `$replaceRoot` a fusion ends on is carried past the score
    // metadata, which a `$match` moving ahead of it does not see.
    let d = match d.get_document("$_secantusCarry") {
        Ok(carry) => carry.get_document("stage").ok().filter(|d| d.len() == 1)?,
        Err(_) => d,
    };
    let root = match (d.get_document("$replaceRoot"), d.get("$replaceWith")) {
        (Ok(spec), _) => spec.get_str("newRoot").ok()?,
        (_, Some(Bson::String(root))) => root.as_str(),
        _ => return None,
    };
    // `$$ROOT.x` and `$$CURRENT.x` read the same field as `$x` (measured
    // 8.2.11, RM-662: a `$match` behind `$$ROOT.x` moves renamed onto `x`).
    let path = ["$$ROOT.", "$$CURRENT."]
        .iter()
        .find_map(|v| root.strip_prefix(v))
        .or_else(|| root.strip_prefix('$'))?;
    Some(path).filter(|p| !p.is_empty() && !p.starts_with('$'))
}

/// A stage that turns each document into one other (mongod's
/// `DocumentSourceSingleDocumentTransformation`), which a `$skip` behind it
/// moves ahead of.
fn transforms_one_by_one(stage: &Bson) -> bool {
    stage
        .as_document()
        .filter(|d| d.len() == 1)
        .and_then(|d| d.keys().next())
        .is_some_and(|k| {
            matches!(
                k.as_str(),
                "$project" | "$addFields" | "$set" | "$unset" | "$replaceRoot" | "$replaceWith"
            )
        })
}

/// Each `$match` and each stage that transforms one by one right behind a
/// `$unionWith` moved ahead of it, with a copy at the end of its
/// sub-pipeline, as mongod's `DocumentSourceUnionWith::doOptimizeAt` does
/// (measured 8.2.11, 2026-12-03, RM-1007: `[$unionWith, {$set: {q: 1}},
/// {$match: {a: 1}}, {$limit: 1}]` lists `$set`, the `$unionWith` with
/// both in its pipeline, then `$limit`; a `$sort`, `$limit` or `$redact`
/// stays behind it).
fn unions_take_stages(stages: &mut [Bson]) {
    for at in 1..stages.len() {
        let moves = as_match(&stages[at]).is_some() || transforms_one_by_one(&stages[at]);
        let spec = match stages[at - 1].as_document().filter(|d| d.len() == 1) {
            Some(d) if moves => match d.get("$unionWith") {
                Some(Bson::String(coll)) => doc! { "coll": coll, "pipeline": [] },
                Some(Bson::Document(spec)) => spec.clone(),
                _ => continue,
            },
            _ => continue,
        };
        let mut spec = spec;
        let mut pipeline = match spec.get("pipeline") {
            Some(Bson::Array(p)) => p.clone(),
            _ => Vec::new(),
        };
        pipeline.push(stages[at].clone());
        spec.insert("pipeline", pipeline);
        stages[at - 1] = stages[at].clone();
        stages[at] = Bson::Document(doc! { "$unionWith": spec });
    }
}

fn is_skip(stage: &Bson) -> bool {
    stage
        .as_document()
        .is_some_and(|d| d.len() == 1 && d.contains_key("$skip"))
}

/// Whether mongod renames a parsed filter onto the field a `$replaceRoot`
/// reads (measured 8.2.11): not one that is only `$alwaysTrue` or
/// `$alwaysFalse`, nor one that holds an `$expr`, an `$elemMatch` or a
/// clause that is not on a path.
fn renameable(parsed: &Document) -> bool {
    fn clause(key: &str, value: &Bson) -> bool {
        match key {
            "$and" | "$or" | "$nor" => value.as_array().is_some_and(|cs| {
                cs.iter().all(|c| {
                    c.as_document()
                        .is_some_and(|d| d.iter().all(|(k, v)| clause(k, v)))
                })
            }),
            "$alwaysTrue" | "$alwaysFalse" => true,
            k if k.starts_with('$') => false,
            _ => !holds_elem_match(value),
        }
    }
    fn holds_elem_match(value: &Bson) -> bool {
        match value {
            Bson::Document(d) => d
                .iter()
                .any(|(k, v)| k == "$elemMatch" || (k == "$not" && holds_elem_match(v))),
            _ => false,
        }
    }
    let lone_constant = parsed.len() == 1
        && (parsed.contains_key("$alwaysTrue") || parsed.contains_key("$alwaysFalse"));
    !lone_constant && parsed.iter().all(|(k, v)| clause(k, v))
}

/// `filter` with each path under `root`.
fn under_root(filter: &Document, root: &str) -> Document {
    filter
        .iter()
        .map(|(k, v)| match (k.as_str(), v) {
            ("$and" | "$or" | "$nor", Bson::Array(cs)) => (
                k.clone(),
                Bson::Array(
                    cs.iter()
                        .map(|c| match c {
                            Bson::Document(d) => Bson::Document(under_root(d, root)),
                            other => other.clone(),
                        })
                        .collect(),
                ),
            ),
            (k, _) if k.starts_with('$') => (k.to_string(), v.clone()),
            (k, _) => (format!("{root}.{k}"), v.clone()),
        })
        .collect()
}

/// A `$match` behind a `$replaceRoot` whose new root is the field `root`,
/// as mongod 8.2 moves it ahead (`ReplaceRootTransformation`, measured
/// 8.2.11): the filter, parsed, reads its paths under `root`, in an `$or`
/// with the tests that let through what the `$replaceRoot` then refuses (an
/// array, or not a document) so that the error still comes. The `$or` takes
/// in the branches of a renamed `$or`, and its equalities and regexes go
/// last (mongod's `$or` optimisation keeps them for an `$in`). An empty
/// filter moves as it is; `None`: it stays behind. `pushed`: the filter is
/// one an earlier `$replaceRoot` already rewrote.
fn through_replace_root(filter: &Document, pushed: bool, root: &str) -> Option<Document> {
    let filter = if pushed {
        filter.clone()
    } else {
        super::parsed::parsed_match_stage(filter)
    };
    if filter.is_empty() {
        return Some(filter);
    }
    if !pushed && !renameable(&filter) {
        return None;
    }
    let renamed = under_root(&filter, root);
    let mut branches: Vec<Document> = match renamed.get_array("$or") {
        Ok(cs) if renamed.len() == 1 => cs.iter().filter_map(Bson::as_document).cloned().collect(),
        _ => vec![renamed],
    };
    branches.push(doc! { root: { "$type": [4] } });
    branches.push(doc! { root: { "$not": { "$type": [3] } } });
    let (equalities, mut out): (Vec<Document>, Vec<Document>) = branches
        .into_iter()
        .partition(super::parsed::is_or_equality);
    out.extend(equalities);
    Some(doc! { "$or": out.into_iter().map(Bson::Document).collect::<Vec<_>>() })
}

/// What a stage a `$match` can move ahead of does to the fields.
enum Reshape {
    /// It writes or removes the paths `written` and leaves the rest, and
    /// names fields for others in `renamed` (an `$addFields` / `$set` of
    /// `{w: "$x"}`: `w` is `x`).
    Writes {
        written: Vec<String>,
        renamed: Vec<(String, String)>,
    },
    /// It keeps only these paths (an inclusion `$project`), and names these
    /// fields for others (`{w: "$x"}`: `w` is `x`).
    Keeps {
        kept: Vec<String>,
        renamed: Vec<(String, String)>,
    },
    /// A `$group`: it keeps no field, its key's plain field paths are
    /// renames, and `id_fields` are the key's own paths (`_id`, or `_id.k`
    /// for each field of a document key).
    Groups {
        renamed: Vec<(String, String)>,
        id_fields: Vec<String>,
    },
}

/// The renames a `$group` key makes (mongod 8.2
/// `ExpressionFieldPath::getComputedPaths`): a field path of one component
/// (`$x`, `$$ROOT.x`, `$$CURRENT.x`) names the field it reads, inside a
/// document key too; a dotted `$a.b` can reshape arrays and is no rename.
fn key_renames(path: &str, key: &Bson, out: &mut Vec<(String, String)>) {
    match key {
        Bson::String(s) => {
            let field = s
                .strip_prefix("$$CURRENT.")
                .or_else(|| s.strip_prefix("$$ROOT."))
                .or_else(|| s.strip_prefix('$').filter(|f| !f.starts_with('$')));
            if let Some(f) = field.filter(|f| !f.is_empty() && !f.contains('.')) {
                out.push((path.to_string(), f.to_string()));
            }
        }
        Bson::Document(d) if !is_operator(d) => {
            for (k, v) in d {
                key_renames(&format!("{path}.{k}"), v, out);
            }
        }
        _ => {}
    }
}

/// Whether a document is an operator expression rather than a document of
/// fields: its first field names an operator.
fn is_operator(d: &Document) -> bool {
    d.keys().next().is_some_and(|k| k.starts_with('$'))
}

/// A `$group`'s effect on the fields (mongod 8.2
/// `DocumentSourceGroupBase::getModifiedPaths`).
fn groups(stage: &Bson) -> Option<Reshape> {
    let id = stage
        .as_document()
        .filter(|d| d.len() == 1)?
        .get_document("$group")
        .ok()?
        .get("_id")?;
    let mut renamed = Vec::new();
    key_renames("_id", id, &mut renamed);
    let id_fields = match id {
        Bson::Document(d) if !d.is_empty() && !is_operator(d) => {
            d.keys().map(|k| format!("_id.{k}")).collect()
        }
        _ => vec!["_id".to_string()],
    };
    Some(Reshape::Groups { renamed, id_fields })
}

/// Whether a filter holds one of `ops` on a path at or under `under`'s
/// (mongod 8.2 `expression::hasPredicateOnPaths`: an `$elemMatch` carries
/// its path down to the predicates inside it).
fn has_predicate(
    filter: &Document,
    prefix: Option<&str>,
    ops: &[&str],
    under: &dyn Fn(&str) -> bool,
) -> bool {
    filter.iter().any(|(k, v)| match k.as_str() {
        "$and" | "$or" | "$nor" => v.as_array().is_some_and(|cs| {
            cs.iter()
                .filter_map(Bson::as_document)
                .any(|c| has_predicate(c, prefix, ops, under))
        }),
        k if k.starts_with('$') => false,
        k => {
            let path = prefix.map_or_else(|| k.to_string(), |p| format!("{p}.{k}"));
            value_has_predicate(&path, v, ops, under)
        }
    })
}

fn value_has_predicate(path: &str, v: &Bson, ops: &[&str], under: &dyn Fn(&str) -> bool) -> bool {
    let Some(d) = v.as_document().filter(|d| is_operator(d)) else {
        return false;
    };
    d.iter().any(|(op, arg)| match op.as_str() {
        "$not" => value_has_predicate(path, arg, ops, under),
        "$elemMatch" => match arg.as_document() {
            Some(inner) if is_operator(inner) => value_has_predicate(path, arg, ops, under),
            Some(inner) => has_predicate(inner, Some(path), ops, under),
            None => false,
        },
        op => ops.contains(&op) && under(path),
    })
}

/// Whether mongod refuses to move any of a `$match` ahead of a `$group`
/// (8.2 `groupMatchSwapVerified`): a `$type` on the key can tell apart
/// values the group takes as one, and an `$exists` on a key of one field
/// cannot see the null a missing field groups as.
fn group_refuses(filter: &Document, id_fields: &[String]) -> bool {
    let under = |p: &str| {
        id_fields
            .iter()
            .any(|f| p == f || p.starts_with(&format!("{f}.")))
    };
    let ops: &[&str] = if id_fields.len() == 1 {
        &["$type", "$exists"]
    } else {
        &["$type"]
    };
    has_predicate(filter, None, ops, &under)
}

/// Clauses as one filter: one document where their keys differ, else an
/// `$and` of them.
fn conjoin(parts: Vec<Document>) -> Document {
    let mut one = Document::new();
    for (k, v) in parts.iter().flatten() {
        if one.insert(k.clone(), v.clone()).is_some() {
            return doc! { "$and": parts.into_iter().map(Bson::Document).collect::<Vec<_>>() };
        }
    }
    one
}

/// A whole filter as `movable` moves it, or `None` when any clause stays.
fn move_whole(
    filter: &Document,
    movable: &dyn Fn(&str, &Bson) -> Option<Document>,
) -> Option<Document> {
    let parts = filter
        .iter()
        .map(|(k, v)| movable(k, v))
        .collect::<Option<Vec<_>>>()?;
    Some(conjoin(parts))
}

/// A `$match` clause split into what moves ahead of a stage and what stays
/// (mongod 8.2 `splitMatchExpressionByFunction`): an `$and`'s children
/// split one by one, a `$nor`'s wholly movable children move as a `$nor`
/// of their own, and anything else moves whole or not at all.
fn split_clause(
    key: &str,
    value: &Bson,
    movable: &dyn Fn(&str, &Bson) -> Option<Document>,
    moved: &mut Vec<Document>,
    kept: &mut Vec<Document>,
) {
    let children = value
        .as_array()
        .and_then(|cs| cs.iter().map(Bson::as_document).collect::<Option<Vec<_>>>());
    match (key, children) {
        ("$and", Some(cs)) => {
            for c in cs {
                for (k, v) in c {
                    split_clause(k, v, movable, moved, kept);
                }
            }
        }
        ("$nor", Some(cs)) => {
            let (mut go, mut stay) = (Vec::new(), Vec::new());
            for c in cs {
                match move_whole(c, movable) {
                    Some(m) => go.push(Bson::Document(m)),
                    None => stay.push(Bson::Document(c.clone())),
                }
            }
            if !go.is_empty() {
                moved.push(doc! { "$nor": go });
            }
            if !stay.is_empty() {
                kept.push(doc! { "$nor": stay });
            }
        }
        _ => match movable(key, value) {
            Some(clause) => moved.push(clause),
            None => kept.push(doc! { key: value.clone() }),
        },
    }
}

/// An aggregation expression as it reads ahead of a stage that keeps `kept`
/// and renames `renamed`, or `None` when it reads something the stage does
/// not keep (mongod 8.2 `ExpressionFieldPath::copyWithSubstitution`).
fn expr_through_projection(
    v: &Bson,
    kept: &[String],
    renamed: &[(String, String)],
) -> Option<Bson> {
    let within = |r: &str, p: &str| r == p || r.starts_with(&format!("{p}."));
    let path_to = |p: &str| -> Option<String> {
        if kept.iter().any(|k| within(p, k)) {
            return Some(p.to_string());
        }
        let (new, old) = renamed.iter().find(|(new, _)| within(p, new))?;
        Some(format!("{old}{}", &p[new.len()..]))
    };
    expr_rewritten(v, &path_to)
}

/// An aggregation expression with each field path it reads as `path_to`
/// gives it ahead of a stage, or `None` when it reads one the stage makes,
/// reads the whole document, or draws a random number: mongod moves no
/// predicate that does (8.2 `expression::isIndependentOf`, measured 8.2.11:
/// `{$sampleRate: 0.5}` stays behind a `$set`, `$project` or `$sort`).
fn expr_rewritten(v: &Bson, path_to: &dyn Fn(&str) -> Option<String>) -> Option<Bson> {
    match v {
        Bson::String(s) if s.starts_with("$$") => {
            let rest = &s[2..];
            let (var, path) = match rest.split_once('.') {
                Some((var, path)) => (var, Some(path)),
                None => (rest, None),
            };
            if var != "ROOT" && var != "CURRENT" {
                return Some(v.clone());
            }
            let path = path?;
            let to = path_to(path)?;
            Some(if to == path {
                v.clone()
            } else {
                Bson::String(format!("${to}"))
            })
        }
        Bson::String(s) if s.starts_with('$') => {
            Some(Bson::String(format!("${}", path_to(&s[1..])?)))
        }
        Bson::Array(items) => items
            .iter()
            .map(|i| expr_rewritten(i, path_to))
            .collect::<Option<Vec<_>>>()
            .map(Bson::Array),
        Bson::Document(d) if d.contains_key("$literal") => Some(v.clone()),
        Bson::Document(d) if d.contains_key("$rand") => None,
        // A `$getField` of no `input` reads the document as this stage has it.
        Bson::Document(d)
            if d.contains_key("$getField") && expr_paths(v, &mut vec![]).is_none() =>
        {
            None
        }
        Bson::Document(d) if d.contains_key("$_internalFindAllValuesAtPath") => {
            let mut read = Vec::new();
            expr_paths(v, &mut read)?;
            read.iter()
                .all(|r| path_to(r).as_deref() == Some(r.as_str()))
                .then(|| v.clone())
        }
        Bson::Document(d) => {
            let mut out = Document::new();
            for (k, i) in d {
                out.insert(k.clone(), expr_rewritten(i, path_to)?);
            }
            Some(Bson::Document(out))
        }
        _ => Some(v.clone()),
    }
}

/// A stage that writes `written` and renames nothing.
fn writes(written: Vec<String>) -> Reshape {
    Reshape::Writes {
        written,
        renamed: Vec::new(),
    }
}

/// Whether `path` reads one of the hidden fields that stand for a fusion's
/// score metadata (`secantus_core::hybrid::SCORE`).
fn reads_score(path: &str) -> bool {
    [
        secantus_core::hybrid::SCORE,
        secantus_core::hybrid::SCORE_DETAILS,
    ]
    .iter()
    .any(|hidden| path.strip_prefix('$') == Some(hidden))
}

fn reshapes(stage: &Bson) -> Option<Reshape> {
    let d = stage.as_document().filter(|d| d.len() == 1)?;
    if let Some(unwind) = d.get("$unwind") {
        return unwind_paths(unwind).map(writes);
    }
    // The score a fusion sets as metadata is no field, but for the hidden
    // ones that stand for it, which a `$match` that reads them stays behind.
    if d.contains_key("$_secantusSetMetadata") {
        return Some(writes(vec![
            secantus_core::hybrid::SCORE.to_string(),
            secantus_core::hybrid::SCORE_DETAILS.to_string(),
        ]));
    }
    // A `$lookup` writes only its `as` field (mongod 8.2
    // `DocumentSourceLookUp::getModifiedPaths`): a `$match` that does not
    // read it moves ahead (measured 8.2.11, RM-828).
    if let Ok(spec) = d.get_document("$lookup") {
        return spec.get_str("as").ok().map(|a| writes(vec![a.to_string()]));
    }
    if let Ok(spec) = d
        .get_document("$addFields")
        .or_else(|_| d.get_document("$set"))
    {
        // A field set to a field path of one component renames it (mongod
        // 8.2 `ExpressionFieldPath::getComputedPaths`, as a `$group` key's;
        // measured 8.2.11: `{$set: {q: "$b"}}` moves `{q: 1}` ahead as `{b:
        // 1}`, `{q: "$x.a"}` and `{q: {r: "$b"}}` move nothing).
        let mut renamed = Vec::new();
        for (k, v) in spec {
            // The hidden field that stands for the score is read as
            // `{$meta: "score"}` was written, which names no field.
            if !k.contains('.') && matches!(v, Bson::String(s) if !reads_score(s)) {
                key_renames(k, v, &mut renamed);
            }
        }
        return Some(Reshape::Writes {
            written: spec.keys().cloned().collect(),
            renamed,
        });
    }
    match d.get("$unset")? {
        Bson::String(p) => return Some(writes(vec![p.clone()])),
        Bson::Array(ps) => {
            return ps
                .iter()
                .map(|p| p.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
                .map(writes)
        }
        _ => {}
    }
    None
}

/// A `$project`'s effect on the fields (measured 8.2.11 by `explain`: a
/// `$match` moves ahead of one that keeps every field it reads, and onto
/// the field a rename names).
fn projects(stage: &Bson) -> Option<Reshape> {
    let spec = stage
        .as_document()
        .filter(|d| d.len() == 1)?
        .get_document("$project")
        .ok()?;
    let flag = |v: &Bson| match v {
        Bson::Boolean(b) => Some(*b),
        Bson::Int32(n) => Some(*n != 0),
        Bson::Int64(n) => Some(*n != 0),
        Bson::Double(n) => Some(*n != 0.0),
        _ => None,
    };
    let excluding = spec
        .iter()
        .filter(|(k, _)| k.as_str() != "_id")
        .all(|(_, v)| flag(v) == Some(false));
    if excluding {
        let removed = spec
            .iter()
            .filter(|(_, v)| flag(v) == Some(false))
            .map(|(k, _)| k.clone())
            .collect();
        return Some(writes(removed));
    }
    let mut kept = Vec::new();
    let mut renamed = Vec::new();
    // `_id` is kept unless the projection drops it.
    if !spec.contains_key("_id") {
        kept.push("_id".to_string());
    }
    for (k, v) in spec {
        match (flag(v), v) {
            (Some(true), _) => kept.push(k.clone()),
            (Some(false), _) => {}
            (None, Bson::String(path))
                if path.starts_with('$') && !path.starts_with("$$") && !reads_score(path) =>
            {
                renamed.push((k.clone(), path[1..].to_string()));
            }
            // A computed field is the stage's own.
            _ => {}
        }
    }
    Some(Reshape::Keeps { kept, renamed })
}

/// `clause` as it reads ahead of a stage that keeps `kept` and renames
/// `renamed`, or `None` when it reads something the stage does not keep.
fn through_projection(
    key: &str,
    value: &Bson,
    kept: &[String],
    renamed: &[(String, String)],
) -> Option<Document> {
    let within = |r: &str, p: &str| r == p || r.starts_with(&format!("{p}."));
    if !key.starts_with('$') {
        if kept.iter().any(|p| within(key, p)) {
            return Some(doc! { key: value.clone() });
        }
        // A rename: the clause reads the field it names.
        let (new, old) = renamed.iter().find(|(new, _)| within(key, new))?;
        return Some(doc! { format!("{old}{}", &key[new.len()..]): value.clone() });
    }
    // A logical clause moves whole, its children renamed (mongod 8.2
    // `applyRenamesToExpression`); so does an `$expr`.
    match key {
        "$and" | "$or" | "$nor" => {
            let children = value
                .as_array()?
                .iter()
                .map(|c| {
                    move_whole(c.as_document()?, &|k, v| {
                        through_projection(k, v, kept, renamed)
                    })
                    .map(Bson::Document)
                })
                .collect::<Option<Vec<_>>>()?;
            return Some(doc! { key: children });
        }
        "$expr" => {
            return expr_through_projection(value, kept, renamed).map(|e| doc! { "$expr": e });
        }
        _ => {}
    }
    let mut read = Vec::new();
    clause_paths(key, value, &mut read)?;
    read.iter()
        .all(|r| kept.iter().any(|p| within(r, p)))
        .then(|| doc! { key: value.clone() })
}

/// `clause` as it reads ahead of a stage that writes `written` and renames
/// `renamed` ([`Reshape::Writes`]), or `None` when it reads something the
/// stage writes and does not rename: a clause on a renamed field reads the
/// field it names, inside a logical clause or an `$expr` too (mongod 8.2
/// `applyRenamesToExpression`; measured 8.2.11).
fn through_writes(
    key: &str,
    value: &Bson,
    written: &[String],
    renamed: &[(String, String)],
) -> Option<Document> {
    let within = |r: &str, p: &str| r == p || r.starts_with(&format!("{p}."));
    let path_to = |p: &str| -> Option<String> {
        if !written.iter().any(|w| paths_overlap(p, w)) {
            return Some(p.to_string());
        }
        let (new, old) = renamed.iter().find(|(new, _)| within(p, new))?;
        Some(format!("{old}{}", &p[new.len()..]))
    };
    if !key.starts_with('$') {
        return Some(doc! { path_to(key)?: value.clone() });
    }
    match key {
        "$and" | "$or" | "$nor" => {
            let children = value
                .as_array()?
                .iter()
                .map(|c| {
                    move_whole(c.as_document()?, &|k, v| {
                        through_writes(k, v, written, renamed)
                    })
                    .map(Bson::Document)
                })
                .collect::<Option<Vec<_>>>()?;
            return Some(doc! { key: children });
        }
        "$expr" => return expr_rewritten(value, &path_to).map(|e| doc! { "$expr": e }),
        _ => {}
    }
    let mut read = Vec::new();
    clause_paths(key, value, &mut read)?;
    read.iter()
        .all(|r| path_to(r).as_deref() == Some(r.as_str()))
        .then(|| doc! { key: value.clone() })
}

/// Whether a filter draws a random number (an `$expr` of `$rand`, a
/// `$sampleRate`), which mongod never moves ([`expr_rewritten`]).
fn draws_random(filter: &Document) -> bool {
    filter.iter().any(|(k, v)| match k.as_str() {
        "$expr" => secantus_core::expr_rewrite::draws_random(v),
        "$sampleRate" => true,
        "$and" | "$or" | "$nor" => v
            .as_array()
            .is_some_and(|cs| cs.iter().filter_map(Bson::as_document).any(draws_random)),
        _ => false,
    })
}

/// `filter` with each `$sampleRate` the clause mongod parses it into
/// ([`secantus_core::expr_rewrite::sample_rate_clause`]): mongod moves and
/// lists the parsed clause, `{$expr: {$lt: [{$rand: {}}, p]}}`, which a
/// rate of 0 makes `{$alwaysFalse: 1}` and a rate of 1 nothing (measured
/// 8.2.11, RM-538). A rate the run refuses is left for it to refuse.
fn sample_rates_parsed(filter: &Document) -> Document {
    let mut out = Document::new();
    let mut more: Vec<Document> = Vec::new();
    for (k, v) in filter {
        match (k.as_str(), v) {
            ("$sampleRate", rate) => {
                let Some(parsed) = secantus_core::expr_rewrite::sample_rate_clause(rate) else {
                    out.insert(k.clone(), v.clone());
                    continue;
                };
                for (pk, pv) in parsed {
                    if out.contains_key(&pk) || filter.contains_key(&pk) {
                        more.push(doc! { pk: pv });
                    } else {
                        out.insert(pk, pv);
                    }
                }
            }
            ("$and" | "$or" | "$nor", Bson::Array(cs)) => {
                let cs: Vec<Bson> = cs
                    .iter()
                    .map(|c| match c {
                        Bson::Document(d) => Bson::Document(sample_rates_parsed(d)),
                        other => other.clone(),
                    })
                    .collect();
                out.insert(k.clone(), cs);
            }
            _ => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    if more.is_empty() {
        return out;
    }
    more.insert(0, out);
    doc! { "$and": more.into_iter().map(Bson::Document).collect::<Vec<_>>() }
}

/// Whether a stage is a `$replaceRoot` / `$replaceWith` of the document
/// itself (`$$ROOT`, `$$CURRENT`), which mongod's optimizer drops (measured
/// 8.2.11, RM-538: `[{$replaceWith: "$$ROOT"}, {$match: {a: 1}}]` is the
/// query `{a: {$eq: 1}}` and no stage).
pub(crate) fn replaces_with_itself(stage: &Bson) -> bool {
    let Some(d) = stage.as_document().filter(|d| d.len() == 1) else {
        return false;
    };
    let root = match (d.get_document("$replaceRoot"), d.get("$replaceWith")) {
        (Ok(spec), _) if spec.len() == 1 => spec.get("newRoot"),
        (Err(_), Some(root)) => Some(root),
        _ => None,
    };
    matches!(root, Some(Bson::String(s)) if s == "$$ROOT" || s == "$$CURRENT")
}

/// A stage that takes a `$limit` behind it as its own (mongod 8.2
/// `DocumentSourceSort::doOptimizeAt`): a `$sort`, and the `$sort` that a
/// `$sortByCount` or a `$bucket` ends with.
fn takes_limit(stage: &Bson) -> bool {
    stage
        .as_document()
        .filter(|d| d.len() == 1)
        .is_some_and(|d| {
            matches!(d.get("$sort"), Some(Bson::Document(_)))
                || d.contains_key("$sortByCount")
                || d.contains_key("$bucket")
        })
}

/// Each `$sort` moved ahead of the stages right before it that mongod's
/// optimizer swaps it with, wherever they stand in the pipeline:
///
/// - an `$unwind` the sort reads nothing of ([`sort_passes_unwind`]),
///   behind a `$redact`, `$sample`, `$bucketAuto`, `$unionWith`, `$facet`,
///   `$densify`, `$setWindowFields` or a `$limit` too (measured 8.2.11
///   2026-12-01, RM-912);
/// - a `$lookup` or `$graphLookup` no key of the sort is the `as` of, below
///   it or above it (measured 8.2.11, RM-827 and RM-912: `[$lookup, {$sort:
///   {a: 1}}]` sorts the query under the join, through two `$lookup`s too,
///   a `let` / `pipeline` one included; a sort on `z`, `z.b` or `{a: 1, z:
///   1}` with `as: "z"` stays behind it, as does one behind an
///   `$addFields`). A `$graphLookup`'s `depthField` is inside its `as`. A
///   sort with a key of `$meta` stays behind a `$graphLookup` (measured)
///   and, not measured, a `$lookup`.
///
/// Neither moves past an `$unwind` of the join's `as` right behind it,
/// which the join has absorbed by then (`[$lookup as z, {$unwind: "$z"},
/// {$sort: {n: 1}}]` sorts last); `explain` hoists again once it has folded
/// the two into a `$lookup` with `unwinding`, which nothing passes either.
fn sorts_move_ahead(out: &mut [Bson]) {
    let free_of = |sort: &Document, path: &str| {
        sort.iter()
            .all(|(k, v)| !matches!(v, Bson::Document(_)) && !paths_overlap(k, path))
    };
    let mut at = 1;
    while at < out.len() {
        let before = &out[at - 1];
        let unwinds = sort_passes_unwind(out, at);
        let joins = as_sort(&out[at])
            .zip(join_as(before))
            .is_some_and(|(sort, path)| free_of(sort, path));
        if unwinds || joins {
            out.swap(at - 1, at);
            at = (at - 1).max(1);
        } else {
            at += 1;
        }
    }
}

/// A stage a `$limit` moves ahead of, to the `$sort` before it
/// (`canSwapWithSkippingOrLimitingStage`): one that hands on one document
/// for each it reads (measured 8.2.11: a `$project`, `$addFields`, `$set`,
/// `$replaceRoot`, a `$lookup`; not an `$unwind`, `$group` or `$match`).
fn limit_passes(stage: &Bson) -> bool {
    transforms_one_by_one(stage)
        || stage
            .as_document()
            .filter(|d| d.len() == 1)
            .and_then(|d| d.get("$lookup"))
            .is_some_and(|spec| {
                // One that absorbed an `$unwind` changes the count.
                !spec
                    .as_document()
                    .is_some_and(|l| l.contains_key("unwinding"))
            })
}

fn paging_amount(stage: &Bson, name: &str) -> Option<i64> {
    stage
        .as_document()
        .filter(|d| d.len() == 1)
        .and_then(|d| d.get(name))
        .and_then(crate::util::as_i64)
}

/// Each `$limit` right behind an `$unwind` that keeps every document copied
/// ahead of it, and `$limit`s side by side made the smaller one, as mongod's
/// optimizer leaves them (measured 8.2.11 2026-12-01 by explain, RM-903:
/// `[$unwind a, $unwind b, {$limit: 50}]` runs a `$limit: 50` ahead of each
/// and behind the last). Not where its copy is there already, nor where
/// a join absorbed the `$unwind`. A pipeline hoisted before comes out as it
/// went in: a copy the query took through a `$lookup` is not made again.
fn limits_pass_unwinds(stages: &mut Vec<Bson>) {
    let limit = |s: &Bson| paging_amount(s, "$limit");
    let mut at = 1;
    while at < stages.len() {
        let Some(n) = limit(&stages[at]) else {
            at += 1;
            continue;
        };
        if let Some(before) = limit(&stages[at - 1]) {
            stages.remove(if before <= n { at } else { at - 1 });
            at = (at - 1).max(1);
            continue;
        }
        if secantus_core::aggregate::unwind_keeps_all(&stages[at - 1])
            && !unwind_absorbed(stages, at - 1)
            && !limited_ahead(&stages[..at - 1], n)
        {
            let unwind = at - 1;
            match unwind.checked_sub(1).and_then(|i| limit(&stages[i])) {
                // The copy meets a `$limit` right ahead and the two merge
                // into the smaller; the `$unwind` remembers it pushed `n`
                // and does not push it again (RM-1079).
                Some(m) => {
                    if m > n {
                        stages[unwind - 1] = stages[at].clone();
                        at = (unwind - 1).max(1);
                    } else {
                        at += 1;
                    }
                }
                None => {
                    let copy = stages[at].clone();
                    stages.insert(unwind, copy);
                    at = unwind.max(1);
                }
            }
        } else {
            at += 1;
        }
    }
}

/// Whether the copy of a `$limit: n` an `$unwind` pushed before stands
/// ahead of the one-for-one stages that end `ahead` (a pipeline hoisted
/// again). mongod's `$unwind` remembers the smallest limit it pushed
/// (`DocumentSourceUnwind::_smallestLimitPushedDown`); side-by-side limits
/// merge into the smaller, so that copy equals the `$limit` behind it. A
/// smaller `$limit` the user wrote there does not stop the copy (measured
/// 8.2.11, RM-1079).
fn limited_ahead(ahead: &[Bson], n: i64) -> bool {
    let passed = ahead.iter().rev().take_while(|s| limit_passes(s)).count();
    ahead[..ahead.len() - passed]
        .last()
        .and_then(|s| paging_amount(s, "$limit"))
        .is_some_and(|m| m == n)
}

/// `stages` with each `$limit` a `$sort` takes moved to stand right behind
/// it, as mongod 8.2's `$sort` absorbs it (`DocumentSourceSort::doOptimizeAt`,
/// measured 8.2.11, RM-538): over the stages a limit passes
/// ([`limit_passes`]) and over a `$skip`, whose amount the limit then
/// counts too (`[$sort, $skip: 1, $limit: 2]` is `$sort` with `limit: 3`,
/// then the `$skip`), the smallest limit kept when there are several. An
/// `explain` lists the `$sort` and the `$limit` behind it as one
/// (`shape::fold_sort_limits`).
fn sorts_take_limits(stages: &mut Vec<Bson>) {
    let mut i = 0;
    while i < stages.len() {
        if !takes_limit(&stages[i]) {
            i += 1;
            continue;
        }
        let mut taken: Option<i64> = None;
        let mut j = i + 1;
        let mut skipped = 0_i64;
        while j < stages.len() {
            if let Some(n) = paging_amount(&stages[j], "$skip") {
                match skipped.checked_add(n) {
                    Some(sum) => {
                        skipped = sum;
                        j += 1;
                        continue;
                    }
                    None => break,
                }
            }
            if let Some(n) = paging_amount(&stages[j], "$limit") {
                let Some(total) = n.checked_add(skipped) else {
                    break;
                };
                stages.remove(j);
                let limit = taken.map_or(total, |t| t.min(total));
                let stage = Bson::Document(doc! { "$limit": Bson::Int64(limit) });
                if taken.is_some() {
                    stages[i + 1] = stage;
                } else {
                    stages.insert(i + 1, stage);
                }
                taken = Some(limit);
                j = i + 2;
                skipped = 0;
                continue;
            }
            // Over a `$graphLookup` too, which a `$sort` moves ahead of
            // (measured 8.2.11, RM-912: `[$graphLookup, $sort, {$limit:
            // 3}]` is a top-3 sort under the join).
            let graph = stages[j]
                .as_document()
                .is_some_and(|d| d.len() == 1 && d.contains_key("$graphLookup"));
            if !graph && !limit_passes(&stages[j]) {
                break;
            }
            j += 1;
        }
        i += if taken.is_some() { 2 } else { 1 };
    }
}

/// The pipeline as mongod reorders its front: a `$match` behind an
/// `$addFields` / `$set` moves ahead of it, the clauses that read nothing
/// the stage writes, and the `$match`es that lead are joined into one, which
/// the read of the collection then takes (measured 8.2.11 by `explain`:
/// `[{$addFields: {z: 1}}, {$match: {b: 2, z: 1}}]` reads `{b: 2}` and leaves
/// `{z: 1}` behind the stage), and one behind a `$group` moves ahead of it
/// onto the fields its key renames (RM-311). A `$match` also moves ahead of
/// a `$replaceRoot` of a field path, rewritten ([`through_replace_root`]),
/// and a `$skip` ahead of a stage that transforms each document into one,
/// over a collection as after a pipeline's own source (`$documents`, which
/// is a `$replaceRoot` from `_tempDocumentsField` by then): measured 8.2.11,
/// RM-414 and RM-536. A `$match` moved ahead of a `$replaceRoot` is a
/// [`PUSHED_MATCH`]; [`runnable`] makes it the `$match` it is.
pub(crate) fn hoist_matches(pipeline: &[Bson]) -> Vec<Bson> {
    hoist(pipeline)
}

/// A `$facet` sub-pipeline as mongod's optimizer leaves it, for `explain`
/// to list: reordered as a pipeline is ([`hoist`]), so a `$match` or a
/// `$skip` moves ahead of a `$project` (measured 8.2.11, RM-1005), without
/// a `$replaceRoot` of the document itself, with each `$limit` its `$sort`
/// takes behind it (RM-538), and with exclusions in a row as one (RM-941).
/// Its windows, fills and densifies are the stages they parse into.
pub(crate) fn optimized_sub_pipeline(stages: &[Bson]) -> Vec<Bson> {
    runnable(hoist(&super::shape::desugared(stages)))
}

/// The fields a stage drops, when it is an exclusion (`$project` or
/// `$unset`) of top-level fields only. `None` for any other stage, one a
/// path or a nested document is in, and one mongod refuses.
fn plain_exclusion(stage: &Bson) -> Option<Vec<&str>> {
    let d = stage.as_document().filter(|d| d.len() == 1)?;
    let names: Vec<&str> = match d.iter().next()? {
        (name, Bson::String(field)) if name == "$unset" => vec![field],
        (name, Bson::Array(fields)) if name == "$unset" => {
            fields.iter().map(Bson::as_str).collect::<Option<_>>()?
        }
        (name, Bson::Document(spec))
            if name == "$project" && secantus_core::sbe::is_exclusion(spec) =>
        {
            let mut names = Vec::new();
            for (k, v) in spec {
                if secantus_core::sbe::falsy(v) {
                    names.push(k.as_str());
                } else if k != "_id" || !secantus_core::sbe::is_flag(v) || v.as_document().is_some()
                {
                    return None;
                }
            }
            names
        }
        _ => return None,
    };
    let plain = |(i, n): (usize, &&str)| {
        !n.is_empty() && !n.starts_with('$') && !n.contains('.') && !names[..i].contains(n)
    };
    (!names.is_empty() && names.iter().enumerate().all(plain)).then_some(names)
}

/// Makes one `$project` of exclusions in a row, as mongod's optimizer does
/// once the stages between them have moved: the fields of the first as
/// written, then those each one after it adds, in byte order. Only exclusions of top-level fields merge; one
/// with a path in it stays apart from its neighbours, even where none of
/// their fields meet (measured 8.2.11, 2026-12-01, RM-941).
fn merge_exclusions(stages: &mut Vec<Bson>) {
    let mut at = 1;
    while at < stages.len() {
        let merged = plain_exclusion(&stages[at - 1])
            .zip(plain_exclusion(&stages[at]))
            .map(|(first, mut second)| {
                second.sort_unstable();
                first
                    .into_iter()
                    .chain(second)
                    .map(|name| (name.to_string(), Bson::Boolean(false)))
                    .collect::<Document>()
            });
        if let Some(spec) = merged {
            stages[at - 1] = Bson::Document(doc! { "$project": spec });
            stages.remove(at);
        } else {
            at += 1;
        }
    }
}

/// [`hoist_matches`], for a caller that runs the stages rather than lists
/// them: each [`PUSHED_MATCH`] the `$match` it is.
pub(crate) fn hoist_runnable(pipeline: &[Bson]) -> Vec<Bson> {
    runnable(hoist(pipeline))
}

/// `stages` with each [`PUSHED_MATCH`] the `$match` it runs as.
pub(crate) fn runnable(stages: Vec<Bson>) -> Vec<Bson> {
    stages
        .into_iter()
        .map(|stage| {
            let pushed = as_match(&stage).filter(|_| is_pushed(&stage)).cloned();
            let pushed = pushed.or_else(|| {
                let d = stage.as_document()?;
                d.get_document(REDACT_MATCH).ok().cloned()
            });
            pushed.map_or(stage, |filter| Bson::Document(doc! { "$match": filter }))
        })
        .collect()
}

/// `pipeline` without each `$sort` a later one overrides, as mongod's
/// optimizer erases it (measured 8.2.11, RM-524): a `$sort` directly ahead
/// of another goes, and so does one the later `$sort` reaches over stages
/// mongod moves out from between them -- a `$match`, which goes ahead of a
/// `$sort`, and ahead of an `$unwind` when it reads nothing the `$unwind`
/// writes; a `$skip` of 0, which it erases; an `$unwind` the later `$sort`
/// reads nothing of, which that `$sort` goes ahead of. A `$setWindowFields`
/// is a `$sort` on its partition and `sortBy` first
/// ([`super::shape::desugared_window`]), so it overrides as one, unless a
/// computed partition puts an `$addFields` ahead of that `$sort`. Any other
/// stage between keeps both: `[{$sort: {k: 1}}, {$limit: 10}, {$sort: {n:
/// 1}}]` sorts twice. The ties of the later `$sort` then come in the order
/// the documents had before the earlier one, not in its order.
pub(crate) fn drop_overridden_sorts(pipeline: &[Bson]) -> Vec<Bson> {
    // From the front on, as mongod's optimizer goes: a window whose `$sort` a
    // densify ahead of it made needless has none to take in the next
    // (`[$densify, W{n}, W{n}]` lists a `$sort` between the windows; measured
    // 8.2.11, 2027-01-02).
    let pipeline = &windows_absorb_sorts(&drop_densified_sorts(pipeline.to_vec()));
    pipeline
        .iter()
        .enumerate()
        .filter(|(i, stage)| {
            let sort = stage
                .as_document()
                .filter(|d| d.len() == 1)
                .is_some_and(|d| matches!(d.get("$sort"), Some(Bson::Document(_))));
            !(sort && overridden(&pipeline[i + 1..]))
        })
        .map(|(_, stage)| stage.clone())
        .collect()
}

/// `pipeline` without each `$sort` a `$_internalDensify` right ahead of it
/// has made needless: one whose key its output's order starts with. That is
/// the order of the `$sort` it runs behind, except with a partition and
/// `bounds: "full"`, whose output is in no order (measured 8.2.11). A
/// `$sort` on a longer key stays as it is, and so does one with a stage
/// between; a second densify's `$sort` and a window's go alike.
fn drop_densified_sorts(pipeline: Vec<Bson>) -> Vec<Bson> {
    let mut out: Vec<Bson> = Vec::with_capacity(pipeline.len());
    for (at, stage) in pipeline.iter().enumerate() {
        let sort = stage.as_document().filter(|d| d.len() == 1).and_then(|d| {
            d.get_document("$sort")
                .or_else(|_| d.get_document(super::shape::WINDOW_SORT))
                .ok()
        });
        if let Some(sort) = sort {
            let skips = out.iter().rev().take_while(|s| skips_none(s)).count();
            let ordered = (out.len() - skips)
                .checked_sub(1)
                .and_then(|i| densified_order(&out[i]));
            if ordered.is_some_and(|order| starts_with(&order, sort)) {
                out.truncate(out.len() - skips);
                continue;
            }
        }
        out.push(pipeline[at].clone());
    }
    out
}

/// The sort key a `$_internalDensify`'s output is in the order of.
fn densified_order(stage: &Bson) -> Option<Document> {
    let spec = stage
        .as_document()
        .filter(|d| d.len() == 1)?
        .get_document("$_internalDensify")
        .ok()?;
    let parted = spec
        .get_array("partitionByFields")
        .is_ok_and(|p| !p.is_empty());
    if parted && spec.get_document("range").ok()?.get_str("bounds") == Ok("full") {
        return None;
    }
    let [sort, _] = <[Document; 2]>::try_from(super::shape::desugared_densify(spec)).ok()?;
    sort.get_document("$sort").ok().cloned()
}

/// Whether `order` starts with the keys of `sort`, each the same way.
fn starts_with(order: &Document, sort: &Document) -> bool {
    super::order::plain_sort(sort) && order.len() >= sort.len() && {
        let (a, b) = (directions(order), directions(sort));
        a[..b.len()] == b[..]
    }
}

/// Each key of a `$sort` with its direction.
fn directions(sort: &Document) -> Vec<(String, i64)> {
    let dir = |v: &Bson| match v {
        Bson::Int32(n) => i64::from(n.signum()),
        Bson::Int64(n) => n.signum(),
        Bson::Double(d) => *d as i64,
        _ => 0,
    };
    sort.iter().map(|(k, v)| (k.clone(), dir(v))).collect()
}

/// Whether `stage` is a `$skip` of 0, which mongod erases.
fn skips_none(stage: &Bson) -> bool {
    stage
        .as_document()
        .filter(|d| d.len() == 1)
        .and_then(|d| d.get("$skip"))
        .is_some_and(|v| match v {
            Bson::Int32(0) | Bson::Int64(0) => true,
            Bson::Double(d) => *d == 0.0,
            _ => false,
        })
}

/// `pipeline` with each `$sort` right behind a window taken into the
/// `$sort` the window runs behind, when either key is a prefix of the
/// other: that `$sort` takes the longer key, and the one behind goes
/// (measured 8.2.11, RM-639: `[{$set}, {$setWindowFields: {sortBy: {n:
/// 1}}}, {$sort: {n: 1, _id: 1}}]` lists `$sort` `{n: 1, _id: 1}` ahead of
/// a `$_internalSetWindowFields` whose `sortBy` is still `{n: 1}`, and
/// nothing behind it). mongod does it on the stages a window parses into
/// ([`super::shape::desugared_window`]), `[$sort, $_internalSetWindowFields,
/// $sort]`, so not with any stage between, nor where the window's `$sort`
/// has gone ahead of an `$unwind` first (an `$unwind` behind only
/// `$match`es, whose paths that `$sort` does not read). A second
/// window's `$sort` is taken in alike, leaving that window none to take
/// in the `$sort` behind it (`[$set, W{n}, W{n}, $sort{n}]` lists no
/// `$sort` between the windows, and keeps the last).
fn windows_absorb_sorts(pipeline: &[Bson]) -> Vec<Bson> {
    let mut out = pipeline.to_vec();
    let mut i = 0;
    while i < out.len() {
        // A `$sort` that took one in is tried again where it stands, as
        // mongod's optimizer does (`[$set, W{n}, $sort{n}, W{n},
        // $sort{n}]` lists one `$sort` ahead of both windows, one behind).
        if let Some((merged, taken)) = absorbed(&out[..i], &out[i..]) {
            out[i] = merged;
            // The `$sort` taken in, and the `$skip`s of 0 mongod erased
            // ahead of it (measured 8.2.11).
            out.drain(i + 2..=i + taken);
        } else {
            i += 1;
        }
    }
    out
}

/// The window `$sort` at the head of `at` with the longer of its key and
/// that of the `$sort` two stages on, when it takes that one in
/// ([`windows_absorb_sorts`]); `before` is the stages ahead of it.
fn absorbed(before: &[Bson], at: &[Bson]) -> Option<(Bson, usize)> {
    let [first, window, rest @ ..] = at else {
        return None;
    };
    let skipped = rest.iter().take_while(|s| skips_none(s)).count();
    let next = rest.get(skipped)?;
    let single = |s: &Bson, name: &str| -> Option<Document> {
        let d = s.as_document().filter(|d| d.len() == 1)?;
        d.get_document(name).ok().cloned()
    };
    let own = single(first, super::shape::WINDOW_SORT)?;
    single(window, "$_internalSetWindowFields")?;
    let after = single(next, "$sort").or_else(|| single(next, super::shape::WINDOW_SORT))?;
    if !super::order::plain_sort(&own) || !super::order::plain_sort(&after) {
        return None;
    }
    let (a, b) = (directions(&own), directions(&after));
    let n = a.len().min(b.len());
    if a[..n] != b[..n] {
        return None;
    }
    // The window's `$sort` goes ahead of an `$unwind` it reads nothing of
    // before it could take this one in.
    let unwind = before
        .iter()
        .rev()
        .find(|s| as_match(s).is_none())
        .and_then(|s| s.as_document()?.get("$unwind"));
    if let Some(unwind) = unwind {
        let paths = unwind_paths(unwind)?;
        if own
            .keys()
            .all(|k| !paths.iter().any(|p| paths_overlap(k, p)))
        {
            return None;
        }
    }
    let longer = if b.len() > a.len() { after } else { own };
    Some((
        Bson::Document(doc! { super::shape::WINDOW_SORT: longer }),
        skipped + 2,
    ))
}

/// Whether two stages are written alike. A NaN in one is no number that
/// equals itself, so those are compared as they are encoded.
fn same_stage(a: &Bson, b: &Bson) -> bool {
    let bytes = |s: &Bson| {
        s.as_document()
            .and_then(|d| secantus_core::bsondoc::to_vec(d).ok())
    };
    a == b || bytes(a).is_some_and(|a| bytes(b).is_some_and(|b| a == b))
}

fn same_stages(a: &[Bson], b: &[Bson]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_stage(a, b))
}

/// `pipeline` with each `$setWindowFields` whose `$sort` mongod's optimizer
/// changes as the stages it parses into, that `$sort` the one mongod runs:
/// one that took in a `$sort` behind the window has the longer key, which
/// orders what ties in the window, and one a densify or a window ahead has
/// made needless is not run again (measured 8.2.11, 2027-01-02: `[W{x},
/// $sort{x, v}]` adds up its window in the order of `{x, v}`). Any other
/// window stays as it is written.
fn with_settled_windows(pipeline: &[Bson]) -> Option<Vec<Bson>> {
    use super::shape::{desugared, WINDOW_SORT};
    let named = |s: &Bson, name: &str| {
        s.as_document()
            .is_some_and(|d| d.len() == 1 && d.contains_key(name))
    };
    if pipeline.len() < 2 || !pipeline.iter().any(|s| named(s, "$setWindowFields")) {
        return None;
    }
    let parsed = desugared(pipeline);
    let settled = windows_absorb_sorts(&drop_densified_sorts(parsed.clone()));
    let unwound = pipeline.iter().any(|s| named(s, "$unwind"));
    if same_stages(&settled, &parsed) && !unwound {
        return None;
    }
    let runs = |stage: &Bson| match stage
        .as_document()
        .and_then(|d| d.get_document(WINDOW_SORT).ok())
    {
        Some(by) => Bson::Document(doc! { "$sort": by.clone() }),
        None => stage.clone(),
    };
    // A window's `$sort` that goes ahead of an `$unwind` is the query's, in
    // the order of the index it plans.
    let past_unwind = |before: &[Bson], pieces: &[Bson]| {
        let sort = pieces
            .first()
            .and_then(|s| s.as_document()?.get_document(WINDOW_SORT).ok());
        let unwind = before
            .iter()
            .rev()
            .find(|s| as_match(s).is_none())
            .and_then(|s| s.as_document()?.get("$unwind"))
            .and_then(unwind_paths);
        sort.zip(unwind).is_some_and(|(sort, paths)| {
            sort.keys()
                .all(|k| !paths.iter().any(|p| paths_overlap(k, p)))
        })
    };
    let mut rest = settled.as_slice();
    let mut out = Vec::with_capacity(settled.len());
    for stage in pipeline {
        let pieces = desugared(std::slice::from_ref(stage));
        let as_written = rest
            .get(..pieces.len())
            .is_some_and(|ahead| same_stages(ahead, &pieces));
        if as_written && !past_unwind(&out, &pieces) {
            rest = &rest[pieces.len()..];
            out.push(stage.clone());
            continue;
        }
        for piece in &pieces {
            // What is not there is a `$sort` taken in or not needed, or a
            // `$skip` of 0.
            if let Some((first, after)) = rest.split_first() {
                if same_stage(first, piece)
                    || (named(first, WINDOW_SORT) && named(piece, WINDOW_SORT))
                {
                    out.push(runs(first));
                    rest = after;
                }
            }
        }
    }
    debug_assert!(rest.is_empty(), "every stage has a place");
    rest.is_empty().then_some(out)
}

/// [`drop_overridden_sorts`] on `pipeline` and on every `$facet`, `$lookup`
/// and `$unionWith` sub-pipeline in it, which mongod optimizes alike
/// (measured 8.2.11, RM-524).
pub(crate) fn drop_overridden_sorts_everywhere(pipeline: &mut Vec<Bson>) {
    if let Some(settled) = with_settled_windows(pipeline) {
        *pipeline = settled;
    }
    *pipeline = drop_overridden_sorts(pipeline);
    for stage in pipeline.iter_mut() {
        let Bson::Document(stage) = stage else {
            continue;
        };
        let Some((name, spec)) = stage.iter_mut().next() else {
            continue;
        };
        match (name.as_str(), spec) {
            ("$facet", Bson::Document(facets)) => {
                for (_, sub) in facets.iter_mut() {
                    if let Bson::Array(sub) = sub {
                        drop_overridden_sorts_everywhere(sub);
                    }
                }
            }
            ("$lookup" | "$unionWith", Bson::Document(d)) => {
                if let Some(Bson::Array(sub)) = d.get_mut("pipeline") {
                    drop_overridden_sorts_everywhere(sub);
                }
            }
            _ => {}
        }
    }
}

/// Whether a later stage of `after` -- the stages behind a `$sort` --
/// overrides that `$sort` ([`drop_overridden_sorts`]).
fn overridden(after: &[Bson]) -> bool {
    // The fields the `$unwind`s passed so far write.
    let mut unwound: Vec<String> = Vec::new();
    let reads_none = |keys: &Document, unwound: &[String]| {
        keys.keys()
            .all(|k| !unwound.iter().any(|w| paths_overlap(k, w)))
    };
    for stage in after {
        let Some((name, spec)) = stage
            .as_document()
            .filter(|d| d.len() == 1)
            .and_then(|d| d.iter().next())
        else {
            return false;
        };
        match name.as_str() {
            "$sort" | super::shape::WINDOW_SORT => {
                return spec
                    .as_document()
                    .is_some_and(|keys| reads_none(keys, &unwound));
            }
            "$setWindowFields" => {
                let Some(spec) = spec.as_document() else {
                    return false;
                };
                let first = super::shape::desugared_window(spec).into_iter().next();
                return first
                    .as_ref()
                    .and_then(|s| s.get_document(super::shape::WINDOW_SORT).ok())
                    .is_some_and(|keys| reads_none(keys, &unwound));
            }
            // A `$fill` with a `method` is the `$setWindowFields` mongod
            // parses it into, so it overrides as one; one of values only is
            // an `$addFields` and sorts nothing (measured 8.2.11, RM-767).
            "$fill" => {
                let Some(window) = spec
                    .as_document()
                    .and_then(|s| secantus_core::fill::fill_stages(s).0)
                else {
                    return false;
                };
                let first = super::shape::desugared_window(&window).into_iter().next();
                return first
                    .as_ref()
                    .and_then(|s| s.get_document(super::shape::WINDOW_SORT).ok())
                    .is_some_and(|keys| reads_none(keys, &unwound));
            }
            // Even one that reads the sort key goes ahead of the `$sort`,
            // and reads none there (measured 8.2.11).
            "$match" | PUSHED_MATCH => {
                if !unwound.is_empty() {
                    let mut read = Vec::new();
                    let free = spec
                        .as_document()
                        .and_then(|m| filter_paths(m, &mut read))
                        .is_some()
                        && read
                            .iter()
                            .all(|r| !unwound.iter().any(|w| paths_overlap(r, w)));
                    if !free {
                        return false;
                    }
                }
            }
            "$skip" if matches!(spec, Bson::Int32(0) | Bson::Int64(0)) => {}
            "$skip" if spec.as_f64() == Some(0.0) => {}
            "$unwind" => match unwind_paths(spec) {
                Some(paths) => unwound.extend(paths),
                None => return false,
            },
            _ => return false,
        }
    }
    false
}

/// A copy of the part of each `$match` behind a `$redact` that the
/// `$redact` cannot change the answer of, put ahead of the `$redact`, as
/// mongod's `DocumentSourceRedact::doOptimizeAt` does with
/// `DocumentSourceMatch::redactSafePortion` (measured 8.2.11, RM-580:
/// `[{$redact: "$$KEEP"}, {$match: {z: 0}}]` reads `{z: {$eq: 0}}`). The
/// `$match` behind stays where it is. This copy moves on ahead as any
/// `$match`, into the query; [`list_matches_ahead_of_redacts`] puts the
/// one mongod lists there.
fn copy_matches_ahead_of_redacts(stages: &mut Vec<Bson>) {
    copies_ahead_of_redacts(stages, "$match", true);
}

/// A [`REDACT_MATCH`] of the safe part of each `$match` behind a `$redact`,
/// ahead of the `$redact`: mongod copies the `$match` again when it
/// optimizes the stages left behind its cursor, so `explain` lists that
/// copy there as well as reading the first (measured 8.2.11, RM-580:
/// `[{$addFields: {q: 1}}, {$redact: "$$KEEP"}, {$match: {z: 0}}]` reads
/// `{z: {$eq: 0}}` and lists `$addFields`, `$match`, `$redact`, `$match`).
fn list_matches_ahead_of_redacts(stages: &mut Vec<Bson>) {
    copies_ahead_of_redacts(stages, REDACT_MATCH, false);
}

/// One pass of mongod's optimizer over each `$redact`: it copies the safe
/// part of the `$match` behind it ahead of it, steps on to that `$match`,
/// which takes in the `$match` after it and steps back to the `$redact`,
/// which copies the joined one again -- so a `$redact` with k `$match`es
/// behind it gets k copies, of each run of them from the first (measured
/// 8.2.11, RM-933: `[{$addFields}, {$redact}, {$match: a}, {$match: b}]`
/// lists `{$and: [a, a, b]}`, the first pass's copy `a` joined with the
/// second pass's `a`, then the second pass's `{$and: [a, b]}`). Copies of
/// nothing are not made. `unpushed` stops the run at a pushed `$match`.
fn copies_ahead_of_redacts(stages: &mut Vec<Bson>, key: &str, unpushed: bool) {
    let mut at = 0;
    while at + 1 < stages.len() {
        let mut copies = Vec::new();
        let mut run = 0;
        if redact_uncopied(stages, at) {
            let mut parts: Vec<Document> = Vec::new();
            for stage in &stages[at + 1..] {
                let Some(m) = as_match(stage).filter(|_| !(unpushed && is_pushed(stage))) else {
                    break;
                };
                if !m.is_empty() {
                    parts.push(m.clone());
                }
                let joined = match parts.len() {
                    0 => {
                        run += 1;
                        continue;
                    }
                    1 => parts[0].clone(),
                    _ => {
                        doc! { "$and": parts.iter().cloned().map(Bson::Document).collect::<Vec<_>>() }
                    }
                };
                let safe = redact_safe_portion(&joined);
                if !safe.is_empty() {
                    copies.push(Bson::Document(doc! { key: safe }));
                }
                run += 1;
            }
            // The first pass joins the run behind the `$redact` as it
            // copies it; a copy it puts ahead of a later `$redact` is not
            // taken in until the next pass, so that pass sees it apart.
            if unpushed && run > 1 {
                let joined = match parts.len() {
                    0 => Document::new(),
                    1 => parts[0].clone(),
                    _ => doc! { "$and": parts.into_iter().map(Bson::Document).collect::<Vec<_>>() },
                };
                stages.splice(
                    at + 1..at + 1 + run,
                    [Bson::Document(doc! { "$match": joined })],
                );
            }
        }
        let n = copies.len();
        stages.splice(at..at, copies);
        at += n + 1;
    }
}

/// Whether `stages[at]` is a `$redact` not yet copied ahead of: the
/// [`REDACT_MATCH`] listed there marks one copied, so hoisting the stages
/// again, as `explain` does until nothing moves, copies nothing more.
fn redact_uncopied(stages: &[Bson], at: usize) -> bool {
    let redact = stages[at]
        .as_document()
        .is_some_and(|d| d.len() == 1 && d.contains_key("$redact"));
    let copied = at > 0
        && stages[at - 1]
            .as_document()
            .is_some_and(|d| d.contains_key(REDACT_MATCH));
    redact && !copied
}

/// The `$match` [`list_matches_ahead_of_redacts`] puts ahead of a
/// `$redact`: listed and run as a `$match`, but never moved or taken into
/// the query.
pub(crate) const REDACT_MATCH: &str = "$_secantusRedactMatch";

/// mongod's `redactSafePortion`: the clauses of `filter` whose answer a
/// `$redact` cannot change -- a field compared with a value that is not an
/// array, a document, null or undefined (`$eq`, `$gt`, `$gte`, `$lt`,
/// `$lte`, `$in` of such values), `$type`, `$regex`, `$mod` and
/// `$elemMatch`, never `$exists` or `$size` (measured 8.2.11); an `$and` of what is safe in it, and an `$or` whose
/// every branch has a safe part.
fn redact_safe_portion(filter: &Document) -> Document {
    // Each safe clause, in the order written; `true` for a field's.
    let mut parts: Vec<(Document, bool)> = Vec::new();
    for (key, value) in filter {
        match key.as_str() {
            "$or" => {
                let Some(branches) = value.as_array() else {
                    continue;
                };
                let safe: Option<Vec<Bson>> = branches
                    .iter()
                    .map(|b| {
                        let part = redact_safe_portion(b.as_document()?);
                        (!part.is_empty()).then_some(Bson::Document(part))
                    })
                    .collect();
                if let Some(safe) = safe.filter(|s| !s.is_empty()) {
                    parts.push((doc! { "$or": safe }, false));
                }
            }
            "$and" => {
                for b in value.as_array().into_iter().flatten() {
                    if let Some(part) = b.as_document().map(redact_safe_portion) {
                        if !part.is_empty() {
                            parts.push((part, false));
                        }
                    }
                }
            }
            k if k.starts_with('$') => {}
            _ => match value {
                Bson::Document(ops) if is_operator(ops) => {
                    let safe: Document = ops
                        .iter()
                        .filter(|(op, v)| redact_safe_op(op, v))
                        .map(|(op, v)| (op.clone(), v.clone()))
                        .collect();
                    // `$options` means nothing without its `$regex`.
                    if !safe.is_empty() && !(safe.len() == 1 && safe.contains_key("$options")) {
                        parts.push((doc! { key.clone(): safe }, true));
                    }
                }
                v if redact_safe_value(v) => parts.push((doc! { key.clone(): v.clone() }, true)),
                _ => {}
            },
        }
    }
    if parts.iter().all(|(_, field)| *field) {
        return parts.into_iter().flat_map(|(d, _)| d).collect();
    }
    if parts.len() == 1 {
        return parts.pop().map(|(d, _)| d).unwrap_or_default();
    }
    doc! { "$and": parts.into_iter().map(|(d, _)| Bson::Document(d)).collect::<Vec<_>>() }
}

fn redact_safe_value(v: &Bson) -> bool {
    !matches!(
        v,
        Bson::Array(_) | Bson::Document(_) | Bson::Null | Bson::Undefined
    )
}

fn redact_safe_op(op: &str, v: &Bson) -> bool {
    match op {
        "$eq" | "$gt" | "$gte" | "$lt" | "$lte" => redact_safe_value(v),
        "$in" => v
            .as_array()
            .is_some_and(|items| items.iter().all(redact_safe_value)),
        "$type" | "$regex" | "$options" | "$mod" | "$elemMatch" => true,
        _ => false,
    }
}

/// Each run of `$match`es side by side, as one: those at the front, and
/// those left behind another stage (mongod's `DocumentSourceMatch` takes in
/// the `$match` after it; measured 8.2.11 2026-11-30: `[{$addFields},
/// {$match: a}, {$match: b}]` lists one `$match` of `{$and: [a, b]}`).
fn join_matches(stages: &mut Vec<Bson>) {
    let mut at = 0;
    while at < stages.len() {
        let run = stages[at..]
            .iter()
            .take_while(|s| as_match(s).is_some())
            .count();
        if run > 1 {
            let matches = &stages[at..at + run];
            let key = if matches.iter().any(is_pushed) {
                PUSHED_MATCH
            } else {
                "$match"
            };
            // mongod's joined `$and` takes in an `$and` it joins (measured
            // 8.2.11, RM-933: `$and: [a, a, b]`, not `[a, {$and: [a, b]}]`).
            let mut parts: Vec<Document> = Vec::new();
            for m in matches
                .iter()
                .filter_map(as_match)
                .filter(|m| !m.is_empty())
            {
                match m.get_array("$and") {
                    Ok(items)
                        if m.len() == 1 && items.iter().all(|i| i.as_document().is_some()) =>
                    {
                        parts.extend(items.iter().filter_map(|i| i.as_document().cloned()))
                    }
                    _ => parts.push(m.clone()),
                }
            }
            let joined = match parts.len() {
                0 => Document::new(),
                1 => parts.remove(0),
                _ => doc! { "$and": parts.into_iter().map(Bson::Document).collect::<Vec<_>>() },
            };
            stages.splice(at..at + run, [Bson::Document(doc! { key: joined })]);
        }
        at += 1;
    }
}

fn hoist(pipeline: &[Bson]) -> Vec<Bson> {
    let mut out: Vec<Bson> = drop_overridden_sorts(pipeline)
        .into_iter()
        .filter(|s| !replaces_with_itself(s))
        .map(
            |s| match s.as_document().and_then(|d| d.get_document("$match").ok()) {
                Some(m) if draws_random(m) => {
                    Bson::Document(doc! { "$match": sample_rates_parsed(m) })
                }
                _ => s,
            },
        )
        .collect();
    // A fusion a `$match` follows is the stages mongod runs it as,
    // which the `$match` moves through (RM-10009).
    let mut at = 0;
    while at + 1 < out.len() {
        let fuse = out[at]
            .as_document()
            .is_some_and(|d| d.contains_key("$_secantusFuse"));
        if fuse && out[at + 1..].iter().any(|s| as_match(s).is_some()) {
            let stages = crate::hybrid::expand(vec![out[at].clone()]);
            let n = stages.len();
            out.splice(at..=at, stages);
            at += n;
        } else {
            at += 1;
        }
    }
    unions_take_stages(&mut out);
    copy_matches_ahead_of_redacts(&mut out);
    // A `$skip` / `$limit` is a wall a `$match` never crosses, but mongod
    // still moves one behind it ahead of the stages after it (8.2.11:
    // `[{$limit: 3}, {$project: {x: 1}}, {$match: {x: 1}}]` lists `$match`
    // then `$project`; RM-308).
    let paging = |s: &Bson| {
        s.as_document()
            .filter(|d| d.len() == 1)
            .is_some_and(|d| d.contains_key("$skip") || d.contains_key("$limit"))
    };
    let leading = |s: &Bson| {
        paging(s)
            || as_match(s).is_some()
            || reshapes(s).is_some()
            || projects(s).is_some()
            || groups(s).is_some()
            || as_sort(s).is_some()
            || transforms_one_by_one(s)
    };
    // A `$skip` or `$limit` moves into the query through the stages ahead
    // of it when each of them hands on one document for each it reads: a
    // `$lookup` or a stage that transforms one by one, after `$match`es
    // (measured 8.2.11, RM-827: `[$lookup, {$limit: 1}]` and `[$lookup,
    // $addFields, {$limit: 1}]` limit the query, and `[$lookup, {$limit:
    // 2}, $unwind]` absorbs the `$unwind` into the `$lookup`; behind a
    // `$group` or an `$unwind` the `$limit` stays where it is).
    // A `$match` is part of that front only ahead of every `$skip` and
    // `$limit`: one behind them stays classic.
    sorts_move_ahead(&mut out);
    limits_pass_unwinds(&mut out);
    let front = |ahead: &[Bson]| {
        ahead.iter().enumerate().all(|(i, s)| {
            limit_passes(s)
                || paging(s)
                || (as_match(s).is_some() || as_sort(s).is_some()) && !ahead[..i].iter().any(paging)
        })
    };
    // Only a front that holds a `$lookup` moves: behind `$documents`'
    // `$replaceRoot` alone a `$limit` stays where it is (measured 8.2.11,
    // RM-414: `[$documents, {$limit: 2}]` lists the `$limit` last).
    let is_lookup = |s: &Bson| {
        s.as_document()
            .is_some_and(|d| d.len() == 1 && d.contains_key("$lookup"))
    };
    let mut at = 1;
    while at < out.len() {
        if paging(&out[at])
            && limit_passes(&out[at - 1])
            && front(&out[..at - 1])
            && out[..at].iter().any(is_lookup)
        {
            out.swap(at - 1, at);
            at = (at - 1).max(1);
        } else {
            at += 1;
        }
    }
    let written = |k: &str| {
        pipeline
            .iter()
            .filter_map(as_match)
            .any(|m| m.contains_key(k))
    };
    let writes_constant = written("$alwaysTrue") || written("$alwaysFalse");
    let written_constant = |k: &str| writes_constant && written(k);
    // Whether a stage moves is read off the stages up to it, so one that
    // moved from `at` to `at - 1` changes nothing ahead of `at - 1`: the
    // walk goes on from there. The first `led` stages are the leading run
    // as far as it has been read.
    let mut next = 1;
    let mut led = 0;
    'again: loop {
        let from = next;
        led = led.min(from - 1);
        for at in from..out.len() {
            next = (at - 1).max(1);
            // A `$match` moves ahead of what it can pass wherever that
            // stands, behind any stage (measured 8.2.11, RM-1073:
            // `[$sample, $unwind, $sort, $match]` lists `$sample`, `$match`,
            // `$sort`, `$unwind`); a `$skip` only within the leading run,
            // which is read for nothing else: a pipeline may have 1,000
            // stages.
            // A `$sort` right behind an `$unwind` once a `$match` between
            // them has moved ([`sorts_move_ahead`]).
            if sort_passes_unwind(&out, at) {
                out.swap(at - 1, at);
                continue 'again;
            }
            if is_skip(&out[at])
                && transforms_one_by_one(&out[at - 1])
                && leads(&out, &mut led, at, leading)
            {
                out.swap(at - 1, at);
                continue 'again;
            }
            let Some(m) = as_match(&out[at]) else {
                continue;
            };
            let pushed = is_pushed(&out[at]);
            if let Some(root) = new_root_path(&out[at - 1]) {
                let Some(moved) = through_replace_root(m, pushed, root) else {
                    continue;
                };
                out.swap(at - 1, at);
                out[at - 1] = Bson::Document(doc! { PUSHED_MATCH: moved });
                continue 'again;
            }
            // A `$match` of nothing goes (`{}`, or a `$sampleRate` of 1
            // parsed into nothing): measured 8.2.11 behind a `$group` and
            // a `$set`, RM-662;
            // one behind a `$replaceRoot` moves ahead of it (RM-414).
            if m.is_empty() {
                out.remove(at);
                continue 'again;
            }
            // A rewritten `$match` stays one as it moves on.
            let key = if pushed { PUSHED_MATCH } else { "$match" };
            // A `$match` behind a `$sort` goes ahead of it (measured 8.2.11:
            // `[{$project: {x: 1}}, {$sort: {x: 1}}, {$match: {x: 1}}]`
            // reads `{x: 1}`), all but what draws a random number.
            let sorted = as_sort(&out[at - 1]).is_some();
            if sorted && !draws_random(m) {
                out.swap(at - 1, at);
                continue 'again;
            }
            let Some(reshape) = (if sorted {
                Some(writes(Vec::new()))
            } else {
                None
            })
            .or_else(|| reshapes(&out[at - 1]))
            .or_else(|| projects(&out[at - 1]))
            .or_else(|| groups(&out[at - 1])) else {
                continue;
            };
            if let Reshape::Groups { id_fields, .. } = &reshape {
                if group_refuses(m, id_fields) {
                    continue;
                }
            }
            let movable = |k: &str, v: &Bson| match &reshape {
                Reshape::Writes { written, renamed } => through_writes(k, v, written, renamed),
                Reshape::Keeps {
                    kept: names,
                    renamed,
                } => through_projection(k, v, names, renamed),
                // A written `$alwaysTrue` / `$alwaysFalse` stays behind a
                // `$group`; the `$alwaysFalse` a `$sampleRate` of 0 parses
                // into moves (measured 8.2.11, RM-662).
                Reshape::Groups { renamed, .. } => {
                    if matches!(k, "$alwaysTrue" | "$alwaysFalse") && written_constant(k) {
                        None
                    } else {
                        through_projection(k, v, &[], renamed)
                    }
                }
            };
            let mut moved = Vec::new();
            let mut kept = Vec::new();
            for (k, v) in m {
                split_clause(k, v, &movable, &mut moved, &mut kept);
            }
            if moved.is_empty() {
                continue;
            }
            let joined = |mut parts: Vec<Document>| match parts.len() {
                1 => parts.remove(0),
                _ => doc! { "$and": parts.into_iter().map(Bson::Document).collect::<Vec<_>>() },
            };
            // Every clause moved: one filter, as the `$match` wrote it (a
            // rename that names a field twice stays a conjunction).
            let all = kept.is_empty();
            let moved = if all { conjoin(moved) } else { joined(moved) };
            out.swap(at - 1, at);
            out[at - 1] = Bson::Document(doc! { key: moved });
            if !all {
                out.insert(at + 1, Bson::Document(doc! { key: joined(kept) }));
            }
            continue 'again;
        }
        break;
    }
    sorts_move_ahead(&mut out);
    // A `$sort` that has moved ahead of a join now stands beside the one it
    // overrides, and the optimizer erases the first (`DocumentSourceSort::
    // doOptimizeAt`; measured 8.2.11, RM-827: `[$sort, $lookup, $sort]`).
    out = drop_overridden_sorts(&out);
    // Listed as the second pass copies, ahead of the `$match`es it joins.
    list_matches_ahead_of_redacts(&mut out);
    join_matches(&mut out);
    limits_pass_unwinds(&mut out);
    sorts_take_limits(&mut out);
    // A `$limit` a `$sort` took ahead of the stages that transform each
    // document leaves a `$skip` behind them in the leading run, which moves
    // ahead as well: the optimizer goes on until nothing moves (measured
    // 8.2.11, RM-1101: `[$sort, $project, {$limit: 4}, {$skip: 2}]` lists
    // what `[$sort, {$limit: 4}, $project, {$skip: 2}]` does).
    let mut led = 0;
    let mut at = 1;
    while at < out.len() {
        if is_skip(&out[at])
            && transforms_one_by_one(&out[at - 1])
            && leads(&out, &mut led, at, leading)
        {
            out.swap(at - 1, at);
            led = led.min(at - 1);
            at = (at - 1).max(1);
        } else {
            at += 1;
        }
    }
    // A `$limit` between exclusions the query takes moves into it, and they
    // merge (a `$skip` moved above). Only exclusions may stand behind what
    // the query takes: a `$match` left there keeps the `$limit` (measured
    // 8.2.11, RM-941: `[{$project: {b: 0}}, {$limit: 2}, {$project: {d:
    // 0}}, $lookup]` runs in SBE). Those behind the `$limit` merge with
    // each other before it moves, which the fields' order shows.
    merge_exclusions(&mut out);
    let mut at = 1;
    while at < out.len() {
        let first = || out[..at].iter().position(|s| plain_exclusion(s).is_some());
        let moves = paging(&out[at])
            && out[at..]
                .iter()
                .find(|s| !paging(s))
                .is_some_and(|s| plain_exclusion(s).is_some())
            && first().is_some_and(|first| {
                front(&out[..first])
                    && !out[..first].iter().any(limit_passes)
                    && out[first..at].iter().all(|s| plain_exclusion(s).is_some())
            });
        if moves {
            out.swap(at - 1, at);
            at = (at - 1).max(1);
        } else {
            at += 1;
        }
    }
    merge_exclusions(&mut out);
    out
}

/// Whether the first `at` stages are all of the leading run, the first `led`
/// being known to be; `led` grows by what is read.
fn leads(stages: &[Bson], led: &mut usize, at: usize, leading: impl Fn(&Bson) -> bool) -> bool {
    while *led < at && leading(&stages[*led]) {
        *led += 1;
    }
    *led >= at
}

/// Whether `stages[at]` is a `$sort` that goes ahead of the `$unwind` right
/// before it: one on fields the `$unwind` leaves alone, unless the
/// `$lookup` or `$graphLookup` before that has absorbed the `$unwind`.
fn sort_passes_unwind(stages: &[Bson], at: usize) -> bool {
    let Some(before) = at.checked_sub(1).and_then(|i| stages.get(i)) else {
        return false;
    };
    let unwound = before
        .as_document()
        .filter(|d| d.len() == 1)
        .and_then(|d| d.get("$unwind"))
        .and_then(unwind_paths);
    let (Some(unwound), Some(sort)) = (unwound, as_sort(&stages[at])) else {
        return false;
    };
    !unwind_absorbed(stages, at - 1)
        && sort
            .keys()
            .all(|k| !unwound.iter().any(|w| paths_overlap(k, w)))
}

/// Whether the `$lookup` or `$graphLookup` right before the `$unwind` at
/// `at` has absorbed it: it unwinds the join's `as`.
fn unwind_absorbed(stages: &[Bson], at: usize) -> bool {
    let path = stages[at]
        .as_document()
        .and_then(|d| d.get("$unwind"))
        .and_then(unwind_paths);
    at.checked_sub(1)
        .and_then(|i| join_as(&stages[i]))
        .zip(path.as_ref().and_then(|p| p.first()))
        .is_some_and(|(field, path)| field == path)
}

/// The `as` of a `$lookup` or `$graphLookup`, but not of a `$lookup` folded
/// with the `$unwind` it absorbed (`unwinding`).
fn join_as(stage: &Bson) -> Option<&str> {
    let d = stage.as_document().filter(|d| d.len() == 1)?;
    d.get_document("$lookup")
        .or_else(|_| d.get_document("$graphLookup"))
        .ok()
        .filter(|spec| !spec.contains_key("unwinding"))?
        .get_str("as")
        .ok()
}

/// The paths an `$unwind` writes: its array, and the index field it names.
pub(crate) fn unwind_paths(unwind: &Bson) -> Option<Vec<String>> {
    let (path, index) = match unwind {
        Bson::String(p) => (p.as_str(), None),
        Bson::Document(spec) => (
            spec.get_str("path").ok()?,
            spec.get_str("includeArrayIndex").ok(),
        ),
        _ => return None,
    };
    let mut out = vec![path.strip_prefix('$')?.to_string()];
    out.extend(index.map(str::to_string));
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::{
        drop_overridden_sorts, drop_overridden_sorts_everywhere, hoist_matches,
        optimized_sub_pipeline, runnable, unions_take_stages, PUSHED_MATCH,
    };
    use bson::{doc, Bson};

    fn stages(docs: Vec<bson::Document>) -> Vec<Bson> {
        docs.into_iter().map(Bson::Document).collect()
    }

    /// A `$sort` behind a `$lookup` moves ahead of it unless a key is the
    /// `as` or a path above or below it (measured 8.2.11, RM-827).
    #[test]
    fn exclusions_of_top_level_fields_merge() {
        let p = |spec: bson::Document| Bson::Document(doc! { "$project": spec });
        let unset = |v: Bson| Bson::Document(doc! { "$unset": v });
        let limit = Bson::Document(doc! { "$limit": 2 });
        let gone = |names: &[&str]| {
            p(names
                .iter()
                .map(|n| (n.to_string(), Bson::Boolean(false)))
                .collect())
        };
        assert_eq!(
            hoist_matches(&[
                p(doc! { "b": 0, "_id": 1 }),
                unset("d".into()),
                p(doc! { "_id": false, "b": 0.0 }),
            ]),
            vec![gone(&["b", "d", "_id"])],
        );
        // A path keeps an exclusion apart, as does a stage mongod refuses.
        for pair in [
            [p(doc! { "b": 0 }), unset("x.y".into())],
            [p(doc! { "x": { "y": 0 } }), p(doc! { "b": 0 })],
            [p(doc! { "b": 0 }), p(doc! { "a": 1 })],
            [p(doc! { "b": 0, "a": 1 }), p(doc! { "d": 0 })],
            [p(doc! { "b": 0 }), unset(Bson::Array(vec![]))],
        ] {
            assert_eq!(hoist_matches(&pair), pair);
            assert_eq!(optimized_sub_pipeline(&pair), pair);
        }
        // A `$limit` the query takes moves out from between them.
        let pair = [gone(&["b"]), limit.clone(), gone(&["d"])];
        assert_eq!(hoist_matches(&pair), vec![limit.clone(), gone(&["b", "d"])]);
        let mut behind = vec![Bson::Document(doc! { "$unwind": "$a" })];
        behind.extend(pair);
        assert_eq!(hoist_matches(&behind), behind);
    }

    #[test]
    fn a_sort_moves_ahead_of_a_lookup_not_on_its_as() {
        let join =
            doc! { "$lookup": { "from": "d", "localField": "a", "foreignField": "b", "as": "z" } };
        for (key, moves) in [("a", true), ("zz", true), ("z", false), ("z.b", false)] {
            let sort = doc! { "$sort": { key: 1 } };
            let out = hoist_matches(&stages(vec![join.clone(), sort.clone()]));
            let expect = if moves {
                stages(vec![sort, join.clone()])
            } else {
                stages(vec![join.clone(), sort])
            };
            assert_eq!(out, expect, "{key}");
        }
        let nested = doc! { "$lookup": { "from": "d", "localField": "a", "foreignField": "b", "as": "a.z" } };
        let sort = doc! { "$sort": { "a": 1 } };
        assert_eq!(
            hoist_matches(&stages(vec![nested.clone(), sort.clone()])),
            stages(vec![nested, sort])
        );
        let added = doc! { "$addFields": { "q": 1 } };
        let sort = doc! { "$sort": { "a": 1 } };
        assert_eq!(
            hoist_matches(&stages(vec![join.clone(), added.clone(), sort.clone()])),
            stages(vec![join, added, sort])
        );
    }

    /// A `$fill` with a `method` overrides a `$sort` in front, as the
    /// window it parses into does; one of values only does not (RM-767).
    #[test]
    fn a_sort_moves_ahead_of_an_unwind_behind_any_stage() {
        let unwind = doc! { "$unwind": "$a" };
        let sort = doc! { "$sort": { "n": 1 } };
        for ahead in [
            doc! { "$redact": "$$KEEP" },
            doc! { "$sample": { "size": 5 } },
            doc! { "$unionWith": "d" },
            doc! { "$facet": { "a": [] } },
        ] {
            assert_eq!(
                hoist_matches(&stages(vec![ahead.clone(), unwind.clone(), sort.clone()])),
                stages(vec![ahead.clone(), sort.clone(), unwind.clone()])
            );
            for kept in [
                vec![
                    ahead.clone(),
                    unwind.clone(),
                    doc! { "$sort": { "a.b": 1 } },
                ],
                vec![
                    ahead,
                    doc! { "$unwind": { "path": "$a", "includeArrayIndex": "n" } },
                    sort.clone(),
                ],
            ] {
                assert_eq!(hoist_matches(&stages(kept.clone())), stages(kept));
            }
        }
    }

    #[test]
    fn a_match_moves_ahead_of_a_sort_and_an_unwind_behind_any_stage() {
        // Measured 8.2.11 (RM-1073).
        let unwind = doc! { "$unwind": "$a" };
        let sort = doc! { "$sort": { "n": 1 } };
        let m = doc! { "$match": { "x": { "$gt": 1 } } };
        let ahead = doc! { "$sample": { "size": 50 } };
        assert_eq!(
            hoist_matches(&stages(vec![
                ahead.clone(),
                unwind.clone(),
                sort.clone(),
                m.clone()
            ])),
            stages(vec![ahead, m, sort, unwind])
        );
    }

    #[test]
    fn a_sort_stays_behind_an_unwind_a_join_absorbed() {
        let sort = doc! { "$sort": { "n": 1 } };
        let unwind = doc! { "$unwind": "$z" };
        let lookup = doc! { "$lookup": {
        "from": "d", "localField": "a", "foreignField": "b", "as": "z" } };
        let graph = doc! { "$graphLookup": {
        "from": "d", "startWith": "$a", "connectFromField": "a",
        "connectToField": "b", "as": "z" } };
        let folded = doc! { "$lookup": {
        "from": "d", "localField": "a", "foreignField": "b", "as": "z",
        "unwinding": { "preserveNullAndEmptyArrays": false } } };
        for kept in [
            vec![lookup, unwind.clone(), sort.clone()],
            vec![graph.clone(), unwind, sort.clone()],
            vec![folded.clone(), sort.clone()],
            vec![sort.clone(), folded, doc! { "$limit": 3_i64 }],
        ] {
            assert_eq!(hoist_matches(&stages(kept.clone())), stages(kept));
        }
        // Over a `$graphLookup`, with the `$limit` it takes.
        let limit = doc! { "$limit": 3_i64 };
        assert_eq!(
            hoist_matches(&stages(vec![graph.clone(), sort.clone(), limit.clone()])),
            stages(vec![sort, limit, graph])
        );
    }

    #[test]
    fn a_fill_with_a_method_overrides_a_sort() {
        let k = doc! { "$sort": { "k": 1 } };
        let locf =
            doc! { "$fill": { "sortBy": { "n": 1 }, "output": { "a": { "method": "locf" } } } };
        let value = doc! { "$fill": { "sortBy": { "n": 1 }, "output": { "a": { "value": 1 } } } };
        assert_eq!(
            drop_overridden_sorts(&stages(vec![k.clone(), locf.clone()])),
            stages(vec![locf])
        );
        let kept = stages(vec![k, value]);
        assert_eq!(drop_overridden_sorts(&kept), kept);
    }

    /// A `$sort` goes when a later one overrides it, over the stages mongod
    /// moves out from between them, and stays behind any other (RM-524).
    #[test]
    fn a_sort_a_later_sort_overrides_goes() {
        let k = doc! { "$sort": { "k": 1 } };
        let n = doc! { "$sort": { "n": 1 } };
        let unwind = doc! { "$unwind": { "path": "$a", "includeArrayIndex": "i" } };
        let dropped = |between: Vec<bson::Document>, last: bson::Document| {
            let mut p = vec![k.clone()];
            p.extend(between.clone());
            p.push(last.clone());
            let mut want = between;
            want.push(last);
            assert_eq!(drop_overridden_sorts(&stages(p)), stages(want));
        };
        dropped(vec![], n.clone());
        dropped(vec![doc! { "$match": { "x": 1 } }], n.clone());
        dropped(vec![doc! { "$skip": 0 }], n.clone());
        dropped(
            vec![unwind.clone(), doc! { "$match": { "n": 1 } }],
            n.clone(),
        );
        dropped(
            vec![],
            doc! { "$setWindowFields": { "partitionBy": "$p", "output": {} } },
        );
        dropped(
            vec![],
            doc! { "$setWindowFields": { "sortBy": { "n": 1 }, "output": {} } },
        );
        let kept = |between: Vec<bson::Document>, last: bson::Document| {
            let mut p = vec![k.clone()];
            p.extend(between);
            p.push(last);
            assert_eq!(drop_overridden_sorts(&stages(p.clone())), stages(p));
        };
        kept(vec![doc! { "$limit": 3 }], n.clone());
        kept(vec![doc! { "$skip": 1 }], n.clone());
        kept(vec![doc! { "$addFields": { "q": 1 } }], n.clone());
        kept(
            vec![unwind.clone(), doc! { "$match": { "a": 1 } }],
            n.clone(),
        );
        kept(vec![unwind.clone()], doc! { "$sort": { "i": 1 } });
        kept(vec![unwind], doc! { "$sort": { "a.b": 1 } });
        kept(
            vec![],
            doc! { "$setWindowFields": { "partitionBy": { "$mod": ["$n", 2] }, "sortBy": { "n": 1 }, "output": {} } },
        );
        kept(vec![], doc! { "$setWindowFields": { "output": {} } });
        kept(
            vec![],
            doc! { "$_internalSetWindowFields": { "sortBy": { "n": 1 }, "output": {} } },
        );
    }

    /// A `$sort` right behind a window goes into the `$sort` the window
    /// runs behind when either key is a prefix of the other (measured
    /// 8.2.11, RM-639).
    #[test]
    fn a_window_takes_in_the_sort_behind_it() {
        use crate::explain::shape::WINDOW_SORT;
        let set = doc! { "$set": { "w": 1 } };
        let ws = |by: bson::Document| doc! { WINDOW_SORT: by };
        let iw = doc! { "$_internalSetWindowFields": { "sortBy": { "n": 1 }, "output": {} } };
        let sort = |by: bson::Document| doc! { "$sort": by };
        let run = |p: Vec<bson::Document>| drop_overridden_sorts(&stages(p));
        let n = || doc! { "n": 1 };
        let nid = || doc! { "n": 1, "_id": 1 };
        assert_eq!(
            run(vec![set.clone(), ws(n()), iw.clone(), sort(n())]),
            stages(vec![set.clone(), ws(n()), iw.clone()])
        );
        assert_eq!(
            run(vec![set.clone(), ws(n()), iw.clone(), sort(nid())]),
            stages(vec![set.clone(), ws(nid()), iw.clone()])
        );
        assert_eq!(
            run(vec![set.clone(), ws(nid()), iw.clone(), sort(n())]),
            stages(vec![set.clone(), ws(nid()), iw.clone()])
        );
        assert_eq!(
            run(vec![
                set.clone(),
                ws(n()),
                iw.clone(),
                ws(n()),
                iw.clone(),
                sort(n())
            ]),
            stages(vec![
                set.clone(),
                ws(n()),
                iw.clone(),
                iw.clone(),
                sort(n())
            ])
        );
        assert_eq!(
            run(vec![
                set.clone(),
                ws(n()),
                iw.clone(),
                sort(n()),
                ws(n()),
                iw.clone(),
                sort(n())
            ]),
            stages(vec![
                set.clone(),
                ws(n()),
                iw.clone(),
                iw.clone(),
                sort(n())
            ])
        );
        assert_eq!(
            run(vec![
                set.clone(),
                ws(n()),
                iw.clone(),
                doc! { "$skip": 0 },
                sort(n())
            ]),
            stages(vec![set.clone(), ws(n()), iw.clone()])
        );
        let kept = |p: Vec<bson::Document>| assert_eq!(run(p.clone()), stages(p));
        kept(vec![
            set.clone(),
            ws(doc! { "n": -1 }),
            iw.clone(),
            sort(n()),
        ]);
        kept(vec![
            set.clone(),
            ws(n()),
            iw.clone(),
            sort(doc! { "_id": 1 }),
        ]);
        kept(vec![
            set.clone(),
            ws(doc! { "a": 1, "n": 1 }),
            iw.clone(),
            sort(n()),
        ]);
        kept(vec![
            doc! { "$unwind": "$t" },
            ws(n()),
            iw.clone(),
            sort(n()),
        ]);
        kept(vec![
            set,
            ws(n()),
            iw.clone(),
            doc! { "$match": { "n": 2 } },
            sort(n()),
        ]);
    }

    /// A `$set` and a `$match` behind a `$unionWith` move ahead of it and
    /// into its sub-pipeline; a `$limit` stays (RM-1007).
    #[test]
    fn stages_move_into_both_sides_of_a_union() {
        let mut p = stages(vec![
            doc! { "$unionWith": "c" },
            doc! { "$set": { "q": 1 } },
            doc! { "$match": { "a": 1 } },
            doc! { "$limit": 1 },
        ]);
        unions_take_stages(&mut p);
        let sub = stages(vec![
            doc! { "$set": { "q": 1 } },
            doc! { "$match": { "a": 1 } },
        ]);
        assert_eq!(
            p,
            stages(vec![
                doc! { "$set": { "q": 1 } },
                doc! { "$match": { "a": 1 } },
                doc! { "$unionWith": { "coll": "c", "pipeline": sub } },
                doc! { "$limit": 1 },
            ])
        );
    }

    /// Sub-pipelines are optimized alike (RM-524).
    #[test]
    fn a_sub_pipelines_overridden_sort_goes() {
        let sub = || {
            vec![
                Bson::Document(doc! { "$sort": { "k": 1 } }),
                Bson::Document(doc! { "$sort": { "n": 1 } }),
            ]
        };
        let mut p = stages(vec![
            doc! { "$facet": { "f": sub() } },
            doc! { "$lookup": { "from": "c", "pipeline": sub(), "as": "j" } },
            doc! { "$unionWith": { "coll": "c", "pipeline": sub() } },
        ]);
        drop_overridden_sorts_everywhere(&mut p);
        let one = vec![Bson::Document(doc! { "$sort": { "n": 1 } })];
        assert_eq!(
            p,
            stages(vec![
                doc! { "$facet": { "f": one.clone() } },
                doc! { "$lookup": { "from": "c", "pipeline": one.clone(), "as": "j" } },
                doc! { "$unionWith": { "coll": "c", "pipeline": one } },
            ])
        );
    }

    fn root() -> Bson {
        doc! { "$replaceRoot": { "newRoot": "$_tempDocumentsField" } }.into()
    }

    fn guarded(clauses: Vec<Bson>) -> Bson {
        doc! { PUSHED_MATCH: { "$or": clauses } }.into()
    }

    /// The order mongod 8.2.11 lists (RM-414): the renamed filter, the two
    /// tests, and equalities last.
    #[test]
    fn a_match_moves_ahead_of_a_replace_root_renamed() {
        let t4 = Bson::from(doc! { "_tempDocumentsField": { "$type": [4] } });
        let n3 = Bson::from(doc! { "_tempDocumentsField": { "$not": { "$type": [3] } } });
        let eq =
            |f: &str, v: i32| Bson::from(doc! { format!("_tempDocumentsField.{f}"): { "$eq": v } });
        assert_eq!(
            hoist_matches(&[root(), doc! { "$match": { "a": 1 } }.into()]),
            vec![guarded(vec![t4.clone(), n3.clone(), eq("a", 1)]), root()]
        );
        assert_eq!(
            hoist_matches(&[root(), doc! { "$match": { "a": { "$gte": 1 } } }.into()]),
            vec![
                guarded(vec![
                    doc! { "_tempDocumentsField.a": { "$gte": 1 } }.into(),
                    t4.clone(),
                    n3.clone(),
                ]),
                root()
            ]
        );
        // Two `$match`es each move, then join.
        assert_eq!(
            hoist_matches(&[
                root(),
                doc! { "$match": { "a": 1 } }.into(),
                doc! { "$match": { "b": 2 } }.into(),
            ]),
            vec![
                doc! { PUSHED_MATCH: { "$and": [
                    { "$or": [t4.clone(), n3.clone(), eq("a", 1)] },
                    { "$or": [t4, n3, eq("b", 2)] },
                ] } }
                .into(),
                root()
            ]
        );
    }

    #[test]
    fn what_stays_behind_a_replace_root() {
        for filter in [
            doc! { "$expr": { "$eq": ["$a", 1] } },
            doc! { "a": { "$elemMatch": { "$gt": 1 } } },
            doc! { "$alwaysFalse": 1 },
        ] {
            let pipeline = vec![root(), doc! { "$match": filter.clone() }.into()];
            assert_eq!(hoist_matches(&pipeline), pipeline, "{filter}");
        }
        // A new root that is not a field path takes no `$match`.
        let pipeline = vec![
            doc! { "$replaceRoot": { "newRoot": { "z": "$a" } } }.into(),
            doc! { "$match": { "z": 1 } }.into(),
        ];
        assert_eq!(hoist_matches(&pipeline), pipeline);
    }

    #[test]
    fn a_skip_moves_ahead_of_a_transform_but_not_a_match() {
        let skip = Bson::from(doc! { "$skip": 1 });
        let project = Bson::from(doc! { "$project": { "a": 1 } });
        assert_eq!(
            hoist_matches(&[root(), project.clone(), skip.clone()]),
            vec![skip.clone(), root(), project.clone()]
        );
        // Over a collection too (measured 8.2.11, RM-536).
        let over_x = Bson::from(doc! { "$replaceRoot": { "newRoot": "$x" } });
        assert_eq!(
            hoist_matches(&[over_x.clone(), skip.clone()]),
            vec![skip, over_x]
        );
    }

    /// A `$match` behind `{$replaceRoot: {newRoot: "$x"}}` over a collection
    /// moves ahead of it as it does after `$documents`, and runs as the
    /// `$match` it is (measured 8.2.11, RM-536).
    #[test]
    fn a_match_moves_ahead_of_a_replace_root_over_a_collection() {
        let over_x = Bson::from(doc! { "$replaceWith": "$x" });
        let moved = hoist_matches(&[over_x.clone(), doc! { "$match": { "a": 1 } }.into()]);
        let filter = doc! { "$or": [
            { "x": { "$type": [4] } },
            { "x": { "$not": { "$type": [3] } } },
            { "x.a": { "$eq": 1 } },
        ] };
        assert_eq!(
            moved,
            vec![doc! { PUSHED_MATCH: filter.clone() }.into(), over_x.clone()]
        );
        assert_eq!(
            runnable(moved),
            vec![doc! { "$match": filter }.into(), over_x]
        );
    }

    /// `$$ROOT.x` is the field `x`: a `$match` behind it moves as behind
    /// `"$x"` (measured 8.2.11, RM-662).
    #[test]
    fn a_match_moves_ahead_of_a_root_variable_new_root() {
        let m = Bson::from(doc! { "$match": { "a": 1 } });
        for root in ["$$ROOT.x", "$$CURRENT.x"] {
            let stage = Bson::from(doc! { "$replaceRoot": { "newRoot": root } });
            let moved = hoist_matches(&[stage.clone(), m.clone()]);
            assert_eq!(moved.len(), 2, "{root}");
            assert!(super::is_pushed(&moved[0]), "{root}");
            assert_eq!(moved[1], stage);
        }
    }

    /// Behind a `$group`, a `$match` of nothing goes and `$alwaysTrue`
    /// stays (measured 8.2.11, RM-662).
    #[test]
    fn a_match_behind_a_group_as_the_optimizer_leaves_it() {
        let group = Bson::from(doc! { "$group": { "_id": "$a" } });
        for empty in [doc! {}, doc! { "$sampleRate": 1 }] {
            let m = Bson::from(doc! { "$match": empty });
            assert_eq!(hoist_matches(&[group.clone(), m]), vec![group.clone()]);
        }
        let set = Bson::from(doc! { "$set": { "c": 1 } });
        assert_eq!(
            hoist_matches(&[group.clone(), set.clone(), doc! { "$match": {} }.into()]),
            vec![group.clone(), set]
        );
        let t = Bson::from(doc! { "$match": { "$alwaysTrue": 1 } });
        assert_eq!(hoist_matches(&[group.clone(), t.clone()]), vec![group, t]);
    }

    /// mongod 8.2.11 drops a `$replaceRoot` / `$replaceWith` of the document
    /// itself, so a `$match` behind it leads (RM-538).
    #[test]
    fn a_replace_root_of_the_document_itself_goes() {
        let m = Bson::from(doc! { "$match": { "a": 1 } });
        for identity in [
            doc! { "$replaceWith": "$$ROOT" },
            doc! { "$replaceWith": "$$CURRENT" },
            doc! { "$replaceRoot": { "newRoot": "$$ROOT" } },
        ] {
            assert_eq!(
                hoist_matches(&[identity.into(), m.clone()]),
                vec![m.clone()]
            );
        }
        let kept = Bson::from(doc! { "$replaceWith": "$$ROOT.x" });
        assert_eq!(hoist_matches(std::slice::from_ref(&kept)), vec![kept]);
    }

    /// A `$limit` goes to stand behind the `$sort` that takes it, over the
    /// stages that keep the count and over a `$skip`, whose amount it adds;
    /// the smallest limit stays (measured 8.2.11, RM-538).
    #[test]
    fn a_sort_takes_the_limit_behind_it() {
        let group = Bson::from(doc! { "$group": { "_id": "$a" } });
        let sort = Bson::from(doc! { "$sort": { "_id": 1 } });
        let project = Bson::from(doc! { "$project": { "z": "$_id" } });
        let limit = |n: i64| Bson::from(doc! { "$limit": n });
        let skip = Bson::from(doc! { "$skip": 1 });
        let unwind = Bson::from(doc! { "$unwind": "$t" });
        assert_eq!(
            hoist_matches(&[group.clone(), sort.clone(), project.clone(), limit(2)]),
            vec![group.clone(), sort.clone(), limit(2), project.clone()]
        );
        assert_eq!(
            hoist_matches(&[group.clone(), sort.clone(), skip.clone(), limit(2)]),
            vec![group.clone(), sort.clone(), limit(3), skip.clone()]
        );
        assert_eq!(
            hoist_matches(&[
                group.clone(),
                sort.clone(),
                limit(2),
                project.clone(),
                limit(1)
            ]),
            vec![group.clone(), sort.clone(), limit(1), project.clone()]
        );
        // An `$unwind` changes the count: the `$limit` stays behind it.
        let through_unwind = vec![group.clone(), sort.clone(), unwind, limit(2)];
        assert_eq!(hoist_matches(&through_unwind), through_unwind);
        // Unless it keeps every document: the `$limit` is copied ahead of
        // it, and hoisting again changes nothing (RM-903).
        let keeps = |path: &str| {
            Bson::from(doc! { "$unwind": { "path": path, "preserveNullAndEmptyArrays": true } })
        };
        let (a, b) = (keeps("$a"), keeps("$b"));
        let set = Bson::from(doc! { "$set": { "y": 1 } });
        let join = Bson::from(doc! { "$lookup": {
        "from": "o", "localField": "a", "foreignField": "b", "as": "z" } });
        for (written, want) in [
            (
                vec![group.clone(), sort.clone(), a.clone(), limit(50)],
                vec![group.clone(), sort.clone(), limit(50), a.clone(), limit(50)],
            ),
            (
                vec![group.clone(), a.clone(), limit(50), b.clone(), limit(20)],
                vec![
                    group.clone(),
                    limit(20),
                    a.clone(),
                    limit(20),
                    b.clone(),
                    limit(20),
                ],
            ),
            (
                vec![
                    group.clone(),
                    sort.clone(),
                    skip.clone(),
                    a.clone(),
                    limit(50),
                ],
                vec![
                    group.clone(),
                    sort.clone(),
                    limit(51),
                    skip.clone(),
                    a.clone(),
                    limit(50),
                ],
            ),
            (
                vec![group.clone(), a.clone(), skip.clone(), limit(50)],
                vec![group.clone(), a.clone(), skip.clone(), limit(50)],
            ),
            (
                vec![join.clone(), a.clone(), limit(50)],
                vec![limit(50), join.clone(), a.clone(), limit(50)],
            ),
            (
                vec![limit(20), set.clone(), a.clone(), limit(50)],
                vec![limit(20), set.clone(), limit(50), a.clone(), limit(50)],
            ),
            (
                vec![join.clone(), keeps("$z"), limit(50)],
                vec![join, keeps("$z"), limit(50)],
            ),
        ] {
            let once = hoist_matches(&written);
            assert_eq!(once, want);
            assert_eq!(hoist_matches(&once), once);
        }
        // In a `$facet`, which `explain` lists optimized.
        assert_eq!(
            optimized_sub_pipeline(&[
                doc! { "$replaceWith": "$$ROOT" }.into(),
                sort.clone(),
                project.clone(),
                limit(2)
            ]),
            vec![sort, limit(2), project]
        );
    }

    /// A `$match` on a field an `$addFields` / `$set` sets to a field path
    /// of one component moves ahead of it onto that field, in a logical
    /// clause and an `$expr` too; the rest stays (measured 8.2.11, RM-538).
    #[test]
    fn a_match_moves_through_a_rename() {
        let set = Bson::from(doc! { "$set": { "q": "$b", "w": 5 } });
        let moved = |filter: bson::Document| {
            hoist_matches(&[set.clone(), doc! { "$match": filter }.into()])
        };
        assert_eq!(
            moved(doc! { "q": 1, "w": 5 }),
            vec![
                doc! { "$match": { "b": 1 } }.into(),
                set.clone(),
                doc! { "$match": { "w": 5 } }.into()
            ]
        );
        assert_eq!(
            moved(doc! { "q.r": 1 }),
            vec![doc! { "$match": { "b.r": 1 } }.into(), set.clone()]
        );
        assert_eq!(
            moved(doc! { "$or": [{ "q": 1 }, { "a": 2 }] }),
            vec![
                doc! { "$match": { "$or": [{ "b": 1 }, { "a": 2 }] } }.into(),
                set.clone()
            ]
        );
        assert_eq!(
            moved(doc! { "$expr": { "$eq": ["$q", 1] } }),
            vec![
                doc! { "$match": { "$expr": { "$eq": ["$b", 1] } } }.into(),
                set.clone()
            ]
        );
        // A dotted path or a document is no rename.
        for spec in [doc! { "q": "$x.a" }, doc! { "q": { "r": "$b" } }] {
            let pipeline: Vec<Bson> = vec![
                doc! { "$set": spec }.into(),
                doc! { "$match": { "q": 1 } }.into(),
            ];
            assert_eq!(hoist_matches(&pipeline), pipeline);
        }
    }

    /// What draws a random number never moves: `$sampleRate` is the
    /// `$expr` of `$rand` mongod parses it into, which stays behind a
    /// `$set`, a `$sort` or a `$project` while the rest of its `$match`
    /// moves (measured 8.2.11, RM-538).
    #[test]
    fn a_random_predicate_stays_where_it_was_written() {
        let rand = doc! { "$expr": { "$lt": [{ "$rand": {} }, 0.5] } };
        let group = Bson::from(doc! { "$group": { "_id": "$a" } });
        for behind in [
            doc! { "$set": { "c": 1 } },
            doc! { "$sort": { "_id": 1 } },
            doc! { "$project": { "_id": 1 } },
        ] {
            let got = hoist_matches(&[
                group.clone(),
                behind.clone().into(),
                doc! { "$match": { "_id": 1, "$sampleRate": 0.5 } }.into(),
            ]);
            assert_eq!(
                got,
                vec![
                    doc! { "$match": { "a": 1 } }.into(),
                    group.clone(),
                    behind.into(),
                    doc! { "$match": rand.clone() }.into(),
                ]
            );
        }
        // A rate of 0 matches nothing, and moves; one of 1 is no clause.
        assert_eq!(
            hoist_matches(&[
                group.clone(),
                doc! { "$set": { "c": 1 } }.into(),
                doc! { "$match": { "$sampleRate": 0 } }.into(),
            ]),
            vec![
                doc! { "$match": { "$alwaysFalse": 1 } }.into(),
                group.clone(),
                doc! { "$set": { "c": 1 } }.into(),
            ]
        );
        assert_eq!(
            hoist_matches(&[doc! { "$match": { "a": 1, "$sampleRate": 1 } }.into()]),
            vec![doc! { "$match": { "a": 1 } }.into()]
        );
        // A rate the run refuses is left for it to refuse.
        let refused = vec![group, doc! { "$match": { "$sampleRate": 2 } }.into()];
        assert_eq!(hoist_matches(&refused), refused);
    }
}
