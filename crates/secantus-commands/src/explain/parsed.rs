//! The match expression as mongod parses it, where that goes beyond
//! `secantus_core::canonical_match`.

use super::bounds::{cmp, sort_key};
use bson::{doc, Bson, Document};
use secantus_core::query::is_reference_field;
use secantus_core::{on_path, path_and_pred};

/// Where mongod sorts an operator among its siblings (the comparison part
/// of `secantus_core`'s match-type ranks).
fn rank(op: &str) -> i32 {
    match op {
        "$and" => 0,
        "$or" => 1,
        "$nor" => 2,
        "$elemMatch" => 3,
        "$size" => 5,
        "$eq" => 6,
        "$lte" => 7,
        "$lt" => 8,
        "$gt" => 9,
        "$gte" => 10,
        "$regex" => 11,
        "$mod" => 12,
        "$exists" => 13,
        "$in" => 14,
        "$not" => 19,
        "$type" => 20,
        _ => 99,
    }
}

/// A branch's place among its siblings: its operator's rank, then its path.
fn branch_rank(branch: &Bson) -> (i32, String) {
    let Some((key, value)) = branch.as_document().and_then(path_and_pred) else {
        return (99, String::new());
    };
    if key.starts_with('$') && !is_reference_field(key) {
        return (rank(key), String::new());
    }
    let op = value
        .as_document()
        .and_then(|d| d.keys().next())
        .map_or(99, |op| rank(op));
    (op, key.clone())
}

/// How a parsed tree is printed.
#[derive(Clone, Copy)]
struct Style {
    /// Whether an `$in` lists its values sorted and once each, as
    /// `parsedQuery` and a pipeline `$match` do; mongod's query-tree text
    /// (`debug_string`) keeps them as written.
    sorted_in: bool,
    /// Whether siblings are sorted (`MatchExpression::sortTree`), as in
    /// `parsedQuery`; a pipeline `$match` keeps them as written.
    sorted: bool,
    /// Whether an `$in` of one value that an `$or` of equalities made
    /// stays an `$in` (as the Boolean simplifier reads it, where it is a
    /// predicate of its own); the `$in` of a `$nin` is its equality either
    /// way.
    keep_one_in: bool,
}

/// The clause a regex given as a value is.
fn regex_clause(pattern: &str, options: &str) -> Document {
    let mut clause = doc! { "$regex": pattern };
    if !options.is_empty() {
        clause.insert("$options", options);
    }
    clause
}

/// One operator document, rewritten as mongod prints it.
fn operator(mut d: Document, style: Style) -> Document {
    // `{$exists: false}` is `{$not: {$exists: true}}`.
    if d.len() == 1 && d.get("$exists") == Some(&Bson::Boolean(false)) {
        return doc! { "$not": { "$exists": true } };
    }
    // `$in` lists its values once each, in sort order: `[1, 1.0]` is one
    // value, and so an equality (measured 8.2.11, 2026-11-08).
    if let (true, Some(Bson::Array(items))) = (style.sorted_in, d.get_mut("$in")) {
        sort_in_list(items);
    }
    // `{$in: [x]}` is `{$eq: x}`, under a `$not` as at the top.
    if let (1, Some(Bson::Array(items)), false) = (d.len(), d.get("$in"), style.keep_one_in) {
        if let [one] = items.as_slice() {
            return match one {
                Bson::RegularExpression(re) => regex_clause(&re.pattern, &re.options),
                one => doc! { "$eq": one.clone() },
            };
        }
    }
    // A `$regex` given a regex takes its pattern and options apart, and one
    // with no options lists none (measured 8.2.11, 2026-11-30).
    if let Some(Bson::RegularExpression(re)) = d.get("$regex").cloned() {
        d.insert("$regex", re.pattern);
        if !re.options.is_empty() {
            d.insert("$options", re.options);
        }
    }
    if d.contains_key("$regex") && d.get_str("$options") == Ok("") {
        d.remove("$options");
    }
    let mut out = Document::new();
    for (k, v) in d {
        let v = match (k.as_str(), v) {
            // `$not` of a regex is the regex's own clause.
            ("$not", Bson::RegularExpression(re)) => {
                Bson::Document(regex_clause(&re.pattern, &re.options))
            }
            // A BinData bit mask is the positions of its set bits, byte by
            // byte from the first, as a number's is.
            (
                "$bitsAllSet" | "$bitsAllClear" | "$bitsAnySet" | "$bitsAnyClear",
                Bson::Binary(mask),
            ) => Bson::Array(
                mask.bytes
                    .iter()
                    .enumerate()
                    .flat_map(|(i, byte)| {
                        (0..8)
                            .filter(move |bit| byte >> bit & 1 == 1)
                            .map(move |bit| Bson::Int32((i * 8 + bit) as i32))
                    })
                    .collect(),
            ),
            // What a comparison is given is a value, whatever it looks like.
            ("$eq" | "$ne" | "$gt" | "$gte" | "$lt" | "$lte", value) => value,
            // `$type`'s codes, under a `$not` as at the top.
            ("$type", spec) => secantus_core::type_codes(&spec),
            // `$size` is an int32, however it was written.
            ("$size", Bson::Double(d))
                if d.fract() == 0.0 && (0.0..=f64::from(i32::MAX)).contains(&d) =>
            {
                Bson::Int32(d as i32)
            }
            ("$size", Bson::Int64(n)) => i32::try_from(n).map_or(Bson::Int64(n), Bson::Int32),
            ("$in", Bson::Array(items)) => Bson::Array(items),
            // `$mod`'s divisor and remainder are 64-bit, truncated exactly as
            // the matcher truncates them (a decimal not through a double).
            ("$mod", Bson::Array(items)) => Bson::Array(
                items
                    .into_iter()
                    .map(|n| match secantus_core::query::mod_int(&n) {
                        Ok(Some(i)) => Bson::Int64(i),
                        _ => n,
                    })
                    .collect(),
            ),
            // The query an `$elemMatch` holds sorts as any other does.
            ("$elemMatch", Bson::Document(inner))
                if style.sorted
                    && inner.len() == 1
                    && matches!(inner.get("$and"), Some(Bson::Array(_))) =>
            {
                let mut children: Vec<Document> = match tidy(inner["$and"].clone(), style) {
                    Bson::Array(items) => items
                        .iter()
                        .filter_map(Bson::as_document)
                        .cloned()
                        .collect(),
                    _ => Vec::new(),
                };
                children.sort_by_key(secantus_core::clause_rank);
                Bson::Document(doc! { "$and": children })
            }
            // The value form of `$elemMatch` sorts its operators.
            ("$elemMatch", Bson::Document(inner)) if inner.keys().all(|x| x.starts_with('$')) => {
                let plain = Style {
                    keep_one_in: false,
                    ..style
                };
                let mut pairs: Vec<(String, Bson)> = operator(inner, style).into_iter().collect();
                // `$exists: false`, `$ne` and `$nin` beside other operators
                // are each a `$not` too (`{$ne: 3}` prints `{$not: {$eq:
                // 3}}`, `{$nin: []}` the `$not` of an `$alwaysFalse`;
                // measured 8.2.11, 2026-12-05), where no other `$not` holds
                // the one key a document has for it.
                let mut has_not = pairs.iter().any(|(op, _)| op == "$not");
                // An `$in` of one value is its equality here too, or its
                // pattern (measured 8.2.11, 2027-01-01).
                let held = |wanted: &str| pairs.iter().any(|(op, _)| op == wanted);
                let free = !held("$eq") && !held("$regex");
                let at = pairs.iter().position(|(op, arg)| {
                    op == "$in" && matches!(arg, Bson::Array(items) if items.len() == 1)
                });
                if let Some(at) = at.filter(|_| free) {
                    let (op, arg) = pairs.remove(at);
                    let one = operator(Document::from_iter([(op, arg)]), plain);
                    pairs.splice(at..at, one);
                }
                for (op, arg) in &mut pairs {
                    if has_not {
                        break;
                    }
                    let negated = match (op.as_str(), &*arg) {
                        ("$exists", Bson::Boolean(false)) => doc! { "$exists": true },
                        ("$ne", value) => doc! { "$eq": value.clone() },
                        ("$nin", Bson::Array(items)) if items.is_empty() => {
                            doc! { "$alwaysFalse": 1 }
                        }
                        ("$nin", value) => operator(doc! { "$in": value.clone() }, style),
                        _ => continue,
                    };
                    *op = "$not".to_string();
                    *arg = Bson::Document(negated);
                    has_not = true;
                }
                if style.sorted {
                    pairs.sort_by_key(|(op, _)| rank(op));
                }
                Bson::Document(pairs.into_iter().collect())
            }
            // The branches of `$or` and `$nor` sort like `$and`'s children.
            ("$or" | "$nor", Bson::Array(items)) => {
                let mut branches: Vec<Bson> = items.into_iter().map(|b| tidy(b, style)).collect();
                if style.sorted {
                    branches.sort_by_key(branch_rank);
                }
                Bson::Array(branches)
            }
            // A `$nin` of one value is a `$not` of its equality.
            ("$not", Bson::Document(inner))
                if style.keep_one_in
                    && inner.len() == 1
                    && matches!(inner.get("$in"), Some(Bson::Array(a)) if a.len() == 1) =>
            {
                tidy(
                    Bson::Document(inner),
                    Style {
                        keep_one_in: false,
                        ..style
                    },
                )
            }
            (_, other) => tidy(other, style),
        };
        out.insert(k, v);
    }
    out
}

fn tidy(value: Bson, style: Style) -> Bson {
    match value {
        Bson::Document(d)
            if d.keys().next().is_some_and(|k| k.starts_with('$'))
                && !d.keys().any(|k| is_reference_field(k)) =>
        {
            Bson::Document(operator(d, style))
        }
        Bson::Document(d) => {
            Bson::Document(d.into_iter().map(|(k, v)| (k, tidy(v, style))).collect())
        }
        Bson::Array(a) => Bson::Array(a.into_iter().map(|v| tidy(v, style)).collect()),
        other => other,
    }
}

/// `$alwaysTrue` matches everything: mongod drops it from an `$and`, and an
/// `$and` left with one child is that child. A query that is nothing but
/// `$alwaysTrue` (or an `$or` of it alone) keeps it (measured 8.2.11,
/// 2026-10-20); `lone` says the query was no `$and`.
fn drop_always_true(filter: Document, lone: bool) -> Document {
    let Some(Bson::Array(children)) = filter.get("$and").filter(|_| filter.len() == 1) else {
        return if filter.len() == 1 && filter.contains_key("$alwaysTrue") && !lone {
            Document::new()
        } else {
            filter
        };
    };
    let kept: Vec<Bson> = children
        .iter()
        .filter(|c| {
            !c.as_document()
                .is_some_and(|d| d.len() == 1 && d.contains_key("$alwaysTrue"))
        })
        .cloned()
        .collect();
    match kept.len() {
        0 => Document::new(),
        1 => kept[0].as_document().cloned().unwrap_or_default(),
        n if n == children.len() => filter,
        _ => doc! { "$and": kept },
    }
}

/// An `$in` list sorted and with each value once: by BSON order, and under
/// a collation by the collator, which keeps the first of the members it
/// calls equal (`InListData::sortAndDedupElementsImpl`, r8.2.11: `["x",
/// "X"]` at strength 2 is `["x"]`; RM-10070). The sort is stable, as
/// `std::sort` is on the short lists a query holds. The regexes follow, as
/// they were written and each as often (measured 8.2.11, 2027-01-01).
fn sort_in_list(items: &mut Vec<Bson>) {
    let (patterns, values): (Vec<Bson>, Vec<Bson>) = std::mem::take(items)
        .into_iter()
        .partition(|v| matches!(v, Bson::RegularExpression(_)));
    *items = values;
    if secantus_core::collation::is_active() {
        items.sort_by(secantus_core::order::cmp);
        items.dedup_by(|a, b| secantus_core::order::cmp(a, b).is_eq());
    } else {
        items.sort_by(cmp);
        items.dedup_by(|a, b| sort_key(a) == sort_key(b));
    }
    items.extend(patterns);
}

/// `filter` with each `$in` and `$nin` whose values are all equal holding
/// one of them: mongod's parser reads the list once each, so it is that
/// value's equality to all that follows (measured 8.2.11, 2027-01-01).
fn with_equal_values_once(filter: &Document) -> Document {
    let predicate = |pred: &Document| -> Document {
        let one = |(op, arg): (&String, &Bson)| {
            let arg = match (op.as_str(), arg) {
                ("$in" | "$nin", Bson::Array(items)) if all_equal(items) => {
                    Bson::Array(vec![items[0].clone()])
                }
                ("$not" | "$elemMatch", Bson::Document(inner)) => {
                    with_equal_values_once(inner).into()
                }
                _ => arg.clone(),
            };
            (op.clone(), arg)
        };
        pred.iter().map(one).collect()
    };
    if filter.keys().next().is_some_and(|k| {
        k.starts_with('$') && !matches!(k.as_str(), "$and" | "$or" | "$nor" | "$expr" | "$comment")
    }) {
        return predicate(filter);
    }
    let clause = |(key, value): (&String, &Bson)| {
        let value = match value {
            Bson::Array(parts) if matches!(key.as_str(), "$and" | "$or" | "$nor") => parts
                .iter()
                .map(|part| match part {
                    Bson::Document(part) => with_equal_values_once(part).into(),
                    part => part.clone(),
                })
                .collect::<Vec<Bson>>()
                .into(),
            Bson::Document(pred)
                if !key.starts_with('$') && pred.keys().all(|k| k.starts_with('$')) =>
            {
                predicate(pred).into()
            }
            value => value.clone(),
        };
        (key.clone(), value)
    };
    filter.iter().map(clause).collect()
}

/// Whether `items` are several values, no regex among them, that mongod
/// compares as one.
fn all_equal(items: &[Bson]) -> bool {
    let Some((first, rest)) = items.split_first().filter(|(_, rest)| !rest.is_empty()) else {
        return false;
    };
    !matches!(first, Bson::RegularExpression(_))
        && rest.iter().all(|other| {
            if secantus_core::collation::is_active() {
                secantus_core::order::cmp(first, other).is_eq()
            } else {
                sort_key(first) == sort_key(other)
            }
        })
}

/// [`parsed_query`] under the query's collation, which orders and
/// de-duplicates the lists of an `$in` (RM-10070).
pub(crate) fn parsed_query_under(
    filter: &Document,
    collation: Option<&secantus_core::collation::Collation>,
) -> Document {
    let _active = secantus_core::collation::activate(collation);
    parsed(filter, true)
}

/// The match expression as mongod parses and normalises it.
pub(crate) fn parsed_query(filter: &Document) -> Document {
    parsed(filter, true)
}

/// The match expression as mongod's query-tree text prints it: as
/// `parsedQuery`, but with each `$in`'s values as they were written.
pub(crate) fn parsed_query_as_written(filter: &Document) -> Document {
    parsed(filter, false)
}

/// A pipeline `$match` as explain lists it, where the query does not take
/// it: parsed and optimised as `parsedQuery` is, but not sorted
/// (`secantus_core::match_as_written`), so its clauses keep the order they
/// were written in (measured 8.2.11, 2026-11-14).
pub(crate) fn parsed_match_stage(filter: &Document) -> Document {
    let written = secantus_core::match_as_written(&Bson::Document(with_schemas_parsed(filter)));
    let style = Style {
        sorted_in: true,
        sorted: false,
        keep_one_in: false,
    };
    match tidy(Bson::Document(written), style) {
        Bson::Document(d) => d,
        _ => Document::new(),
    }
}

/// The filter optimised and sorted but not simplified: two partial filters are
/// one where these are equal. `{$and: [x, x]}` is not `x` (measured 8.2.11,
/// 2026-12-28).
pub(crate) fn normalized(filter: &Document) -> Document {
    sort_tree(parsed_match_stage(filter))
}

/// The query's tree as mongod's Boolean simplifier leaves it
/// (`simplify`), where the simplifier changes it. It reads the tree the
/// optimiser built and has not sorted (`match_as_written`), so the order
/// it numbers the predicates in is the order they were written in; the
/// find path only (a pipeline `$match` is not simplified, measured
/// 8.2.11, 2026-11-24).
fn simplified(filter: &Document, sorted_in: bool) -> Option<Document> {
    // `{$nin: []}` excludes nothing, and mongod says so its own way (below).
    fn empty_nin(value: &Bson) -> bool {
        match value {
            Bson::Document(d) => d.iter().any(|(k, v)| {
                (k == "$nin" && matches!(v, Bson::Array(a) if a.is_empty())) || empty_nin(v)
            }),
            Bson::Array(a) => a.iter().any(empty_nin),
            _ => false,
        }
    }
    if empty_nin(&Bson::Document(filter.clone())) {
        return None;
    }
    let written = secantus_core::match_as_written(&Bson::Document(with_schemas_parsed(filter)));
    let style = Style {
        sorted_in,
        sorted: false,
        keep_one_in: true,
    };
    let Bson::Document(tree) = tidy(Bson::Document(written), style) else {
        return None;
    };
    // A single predicate is no Boolean expression: the rewrites of the
    // path below it (`$nin: []`, an `$in` of equal values) are its own.
    if !matches!(
        tree.keys().next().map(String::as_str),
        Some("$and" | "$or" | "$nor")
    ) {
        return None;
    }
    Some(sort_tree(super::simplify::simplify(&tree).unwrap_or(tree)))
}

fn parsed(filter: &Document, sorted_in: bool) -> Document {
    let once = sorted_in.then(|| with_equal_values_once(filter));
    let filter = once.as_ref().unwrap_or(filter);
    if let Some(simpler) = simplified(filter, sorted_in) {
        return simpler;
    }
    let lone = filter.len() == 1 && !filter.contains_key("$and");
    let canonical = drop_always_true(
        secantus_core::canonical_match(&Bson::Document(with_schemas_parsed(filter))),
        lone,
    );
    if out_of_time() {
        return canonical;
    }
    // `{a: {$nin: []}}` excludes nothing, and mongod says so its own way.
    if let [(_, Bson::Document(pred))] = canonical.iter().collect::<Vec<_>>()[..] {
        let empty_nin = pred
            .get_document("$not")
            .ok()
            .and_then(|n| n.get_array("$in").ok())
            .is_some_and(Vec::is_empty);
        if pred.len() == 1 && empty_nin {
            return doc! { "$nor": [{ "$alwaysFalse": 1 }] };
        }
    }
    let style = Style {
        sorted_in,
        sorted: true,
        keep_one_in: false,
    };
    match tidy(Bson::Document(canonical), style) {
        Bson::Document(d) if out_of_time() => d,
        Bson::Document(d) => optimize(d, sorted_in),
        _ => Document::new(),
    }
}

/// Whether the operation is killed or past its `maxTimeMS`, asked between
/// the steps of parsing and planning a query: a wide one (an `$or` of
/// 400,000 branches) takes seconds over them. The command fails once this
/// has said yes, whatever the step that asked goes on to give.
pub(super) fn out_of_time() -> bool {
    secantus_core::deadline::poll_now().is_err()
}

/// `MatchExpression::sortTree` over a tree built unsorted: every `$and`,
/// `$or` and `$nor` lists its children in mongod's order.
pub(super) fn sort_tree(node: Document) -> Document {
    if node.len() != 1 {
        return node;
    }
    let mut out = Document::new();
    for (key, value) in node {
        let value = match value {
            Bson::Array(children) if matches!(key.as_str(), "$and" | "$or" | "$nor") => {
                let kept: Vec<Document> = children
                    .into_iter()
                    .filter_map(into_document)
                    .map(sort_tree)
                    .collect();
                // An `$alwaysTrue` child prints `{}` and sorts as the empty
                // `$and` it is.
                sort_clauses(kept, &doc! { "$and": [] })
            }
            // A predicate that holds a tree of its own sorts it too.
            Bson::Document(pred) if !key.starts_with('$') && pred.len() == 1 => pred
                .into_iter()
                .map(|(op, inner)| match inner {
                    Bson::Document(inner)
                        if matches!(op.as_str(), "$elemMatch" | "$_internalSchemaObjectMatch") =>
                    {
                        (op, Bson::Document(sort_tree(inner)))
                    }
                    inner => (op, inner),
                })
                .collect::<Document>()
                .into(),
            value => value,
        };
        out.insert(key, value);
    }
    out
}

fn into_document(value: Bson) -> Option<Document> {
    match value {
        Bson::Document(d) => Some(d),
        _ => None,
    }
}

/// `clauses` in mongod's order ([`compare_clauses`]), one of no fields
/// placed as `empty` is. Each clause's rank is worked out once.
fn sort_clauses(clauses: Vec<Document>, empty: &Document) -> Bson {
    let read = |d: &Document| clause_order(if d.is_empty() { empty } else { d });
    let mut ranked: Vec<_> = clauses.into_iter().map(|d| (read(&d), d)).collect();
    ranked.sort_by(|(x, a), (y, b)| {
        x.cmp(y).then_with(|| {
            let of = |d| if Document::is_empty(d) { empty } else { d };
            compare_children(of(a), of(b))
        })
    });
    Bson::Array(ranked.into_iter().map(|(_, d)| d.into()).collect())
}

/// mongod's optimisation of the parsed tree (8.2.11, measured 2026-10-20):
/// an `$and` or `$or` takes in the children of a nested one of its kind and
/// keeps one of each repeated child (`1` and `1.0` are one); the equalities
/// of an `$or` on one path become that path's `$in` (a regex value joins it
/// as a pattern); and a node left with one child is that child, a lone
/// `$in` of one value being its equality.
fn optimize(node: Document, sorted_in: bool) -> Document {
    if node.len() != 1
        || !matches!(node.iter().next(), Some((k, Bson::Array(_))) if k == "$and" || k == "$or")
    {
        return node;
    }
    let Some((kind, Bson::Array(children))) = node.into_iter().next() else {
        return Document::new();
    };
    let mut flat: Vec<Document> = Vec::new();
    for child in children.into_iter().filter_map(into_document) {
        let mut child = optimize(child, sorted_in);
        if child.len() == 1 && matches!(child.get(&kind), Some(Bson::Array(_))) {
            if let Some(Bson::Array(inner)) = child.remove(&kind) {
                flat.extend(inner.into_iter().filter_map(into_document));
            }
        } else {
            flat.push(child);
        }
    }
    if kind == "$or" {
        flat = group_equalities(flat, sorted_in);
    }
    let mut seen = std::collections::HashSet::new();
    let mut kept = flat;
    kept.retain(|child| seen.insert(clause_key(child)));
    if kept.len() == 1 {
        let only = kept.pop().expect("one");
        return if kind == "$or" { single_in(only) } else { only };
    }
    doc! { kind: sort_clauses(kept, &Document::new()) }
}

/// `filter` with each `$jsonSchema` replaced by what mongod parses it into
/// (`json_schema`), where the transcription covers the schema.
fn with_schemas_parsed(filter: &Document) -> Document {
    let mut kept = Document::new();
    let mut parsed = Vec::new();
    for (key, value) in filter {
        match (key.as_str(), value) {
            ("$jsonSchema", Bson::Document(schema)) => {
                match super::json_schema::translate(schema) {
                    Some(t) => parsed.push(Bson::Document(t)),
                    None => {
                        kept.insert(key.clone(), value.clone());
                    }
                }
            }
            ("$and" | "$or" | "$nor", Bson::Array(items)) => {
                let items: Vec<Bson> = items
                    .iter()
                    .map(|i| match i {
                        Bson::Document(d) => Bson::Document(with_schemas_parsed(d)),
                        other => other.clone(),
                    })
                    .collect();
                kept.insert(key.clone(), items);
            }
            _ => {
                kept.insert(key.clone(), value.clone());
            }
        }
    }
    if parsed.is_empty() {
        return kept;
    }
    if !kept.is_empty() {
        parsed.insert(0, Bson::Document(kept));
    }
    doc! { "$and": parsed }
}

/// mongod's order for the children of an `$and` / `$or`: by match type and
/// path (`clause_rank`), and between two of one type on one path by their
/// own children, recursively (`MatchExpression::sortTree`): `$not` of an
/// `$exists` comes before `$not` of a type test, and of two `$or`s the one
/// whose first differing child sorts first.
fn compare_clauses(a: &Document, b: &Document) -> std::cmp::Ordering {
    clause_order(a)
        .cmp(&clause_order(b))
        .then_with(|| compare_children(a, b))
}

/// What [`compare_clauses`] compares first. A `$not` is a node with no path
/// of its own: it sorts by what it negates (`{a: {$not: {$in: ..}}}` after
/// `{d: {$not: {$gt: ..}}}`, measured 8.2.11, 2026-11-24).
fn clause_order(d: &Document) -> (i32, String, u8) {
    let (kind, path, extra) = secantus_core::clause_rank(d);
    let negated = d
        .values()
        .next()
        .and_then(Bson::as_document)
        .is_some_and(|p| d.len() == 1 && p.len() == 1 && p.contains_key("$not"));
    (kind, if negated { String::new() } else { path }, extra)
}

/// Two clauses of one rank, by their children.
fn compare_children(a: &Document, b: &Document) -> std::cmp::Ordering {
    use std::borrow::Cow;
    fn children(d: &Document) -> Option<Vec<Cow<'_, Document>>> {
        let (key, value) = d.iter().next().filter(|_| d.len() == 1)?;
        match value {
            Bson::Array(items) if key.starts_with('$') => Some(
                items
                    .iter()
                    .filter_map(Bson::as_document)
                    .map(Cow::Borrowed)
                    .collect(),
            ),
            Bson::Document(pred) if !key.starts_with('$') => {
                match (pred.get("$not"), pred.get("$_internalSchemaObjectMatch")) {
                    (Some(Bson::Document(inner)), _) => {
                        let mut one = Document::new();
                        one.insert(key.clone(), inner.clone());
                        Some(vec![Cow::Owned(one)])
                    }
                    (_, Some(Bson::Document(inner))) => Some(vec![Cow::Borrowed(inner)]),
                    _ => None,
                }
            }
            _ => None,
        }
    }
    match (children(a), children(b)) {
        (Some(x), Some(y)) => x
            .iter()
            .zip(&y)
            .map(|(p, q)| compare_clauses(p, q))
            .find(|o| *o != std::cmp::Ordering::Equal)
            .unwrap_or_else(|| x.len().cmp(&y.len())),
        _ => std::cmp::Ordering::Equal,
    }
}

/// The value an `$or` branch tests its path for equality with, if it is
/// one: `{p: {$eq: v}}`, or `{p: {$regex: ...}}` as a regex value.
fn equality(branch: &Document) -> Option<(String, Bson)> {
    let (path, Bson::Document(pred)) = path_and_pred(branch).filter(|_| branch.len() == 1)? else {
        return None;
    };
    if path.starts_with('$') && !is_reference_field(path) {
        return None;
    }
    if let (1, Some(v)) = (pred.len(), pred.get("$eq")) {
        return (!matches!(v, Bson::RegularExpression(_))).then(|| (path.clone(), v.clone()));
    }
    let pattern = pred.get_str("$regex").ok()?;
    let options = pred.get_str("$options").unwrap_or_default();
    (pred.len() == 1 + usize::from(pred.contains_key("$options"))).then(|| {
        (
            path.clone(),
            Bson::RegularExpression(bson::Regex {
                pattern: pattern.to_string(),
                options: options.to_string(),
            }),
        )
    })
}

/// Whether an `$or` branch is one mongod's `$or` optimisation would gather
/// into an `$in`: an equality, or a regex.
pub(crate) fn is_or_equality(branch: &Document) -> bool {
    equality(branch).is_some()
}

/// The `$or` branches with each path's equalities, where it has two or
/// more, folded into one `$in` in the place of the first.
fn group_equalities(branches: Vec<Document>, sorted_in: bool) -> Vec<Document> {
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for b in &branches {
        if let Some((path, _)) = equality(b) {
            *counts.entry(path).or_default() += 1;
        }
    }
    let mut out: Vec<Document> = Vec::new();
    // Each `$in`'s place in `out`, its path and its values.
    let mut ins: Vec<(usize, String, Vec<Bson>)> = Vec::new();
    let mut slot: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for b in branches {
        let Some((path, value)) = equality(&b).filter(|(p, _)| counts[p] > 1) else {
            out.push(b);
            continue;
        };
        match slot.get(&path) {
            Some(&i) => {
                ins[i].2.push(value);
            }
            None => {
                slot.insert(path.clone(), ins.len());
                ins.push((out.len(), path, vec![value]));
                out.push(Document::new());
            }
        }
    }
    for (at, path, mut items) in ins {
        if sorted_in {
            sort_in_list(&mut items);
        }
        out[at] = on_path(&path, Bson::Document(doc! { "$in": items }));
    }
    out
}

/// A clause standing alone that is an `$in` of one value: that equality.
fn single_in(clause: Document) -> Document {
    let Some((path, Bson::Document(pred))) = path_and_pred(&clause).filter(|_| clause.len() == 1)
    else {
        return clause;
    };
    match pred.get_array("$in").map(Vec::as_slice) {
        Ok([one]) if pred.len() == 1 => match one {
            Bson::RegularExpression(re) => {
                let mut r = doc! { "$regex": re.pattern.clone() };
                if !re.options.is_empty() {
                    r.insert("$options", re.options.clone());
                }
                on_path(path, Bson::Document(r))
            }
            v => on_path(path, Bson::Document(doc! { "$eq": v.clone() })),
        },
        _ => clause,
    }
}

/// A clause as bytes that two clauses share when they are one predicate: the
/// same shape, values equal as mongod compares them.
pub(super) fn clause_key(clause: &Document) -> Vec<u8> {
    fn sized(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend((bytes.len() as u64).to_le_bytes());
        out.extend(bytes);
    }
    fn document(out: &mut Vec<u8>, d: &Document) {
        out.push(b'{');
        out.extend((d.len() as u64).to_le_bytes());
        for (k, v) in d {
            sized(out, k.as_bytes());
            value(out, v);
        }
    }
    fn value(out: &mut Vec<u8>, v: &Bson) {
        match v {
            Bson::Document(d) => document(out, d),
            Bson::Array(items) => {
                out.push(b'[');
                out.extend((items.len() as u64).to_le_bytes());
                items.iter().for_each(|v| value(out, v));
            }
            scalar => {
                out.push(b'=');
                sized(out, &sort_key(scalar));
            }
        }
    }
    let mut out = Vec::new();
    document(&mut out, clause);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::bson;

    #[test]
    fn always_true_stays_only_alone() {
        // Measured 8.2.11, 2026-10-20.
        let cases = [
            (doc! {"$alwaysTrue": 1}, doc! {"$alwaysTrue": 1}),
            (doc! {"$or": [{"$alwaysTrue": 1}]}, doc! {"$alwaysTrue": 1}),
            (doc! {"$and": [{"$alwaysTrue": 1}]}, doc! {}),
            (doc! {"a": 1, "$alwaysTrue": 1}, doc! {"a": {"$eq": 1}}),
        ];
        for (filter, want) in cases {
            assert_eq!(parsed_query(&filter), want, "{filter}");
        }
    }

    /// `$exists` reads any argument as mongod reads a boolean, wherever it
    /// is an operator, and nowhere else (RM-845; measured 8.2.11,
    /// 2026-12-01).
    #[test]
    fn an_exists_argument_is_a_boolean() {
        let exists = doc! {"$exists": true};
        for yes in [
            bson!(1),
            bson!(0.5),
            bson!("x"),
            bson!(""),
            bson!([]),
            bson!({}),
        ] {
            assert_eq!(
                parsed_query(&doc! {"a": {"$exists": yes.clone()}}),
                doc! {"a": exists.clone()},
                "{yes}"
            );
        }
        for no in [bson!(0), bson!(0.0), Bson::Null, bson!(false)] {
            assert_eq!(
                parsed_query(&doc! {"a": {"$exists": no.clone()}}),
                doc! {"a": {"$not": exists.clone()}},
                "{no}"
            );
        }
        assert_eq!(
            parsed_query(&doc! {"a": {"$elemMatch": {"$exists": 0, "$gt": 0}}}),
            doc! {"a": {"$elemMatch": {"$gt": 0, "$not": exists.clone()}}}
        );
        assert_eq!(
            parsed_query(&doc! {"a": {"$not": {"$exists": 1}}}),
            doc! {"a": {"$not": exists}}
        );
        let value = doc! {"a": {"$eq": {"$exists": 1}}};
        assert_eq!(parsed_query(&value), value);
    }

    /// A value `$elemMatch` prints `$ne` and `$nin` as the `$not` of their
    /// `$eq` / `$in` (RM-1023; measured 8.2.11, 2026-12-05).
    #[test]
    fn a_value_elem_match_prints_its_negations_as_not() {
        for (written, printed) in [
            (doc! {"$ne": 3}, doc! {"$not": {"$eq": 3}}),
            (doc! {"$nin": [3, 4]}, doc! {"$not": {"$in": [3, 4]}}),
            (doc! {"$nin": [3]}, doc! {"$not": {"$eq": 3}}),
            (doc! {"$nin": []}, doc! {"$not": {"$alwaysFalse": 1}}),
            (
                doc! {"$ne": 3, "$gt": 0},
                doc! {"$gt": 0, "$not": {"$eq": 3}},
            ),
            (
                doc! {"$ne": 3, "$type": "int"},
                doc! {"$not": {"$eq": 3}, "$type": [16]},
            ),
        ] {
            assert_eq!(
                parsed_query(&doc! {"c": {"$elemMatch": written.clone()}}),
                doc! {"c": {"$elemMatch": printed}},
                "{written}"
            );
        }
    }

    #[test]
    fn rewrites_follow_mongod() {
        assert_eq!(
            parsed_query(&doc! {"a": {"$in": [3, 1, 3]}}),
            doc! {"a": {"$in": [1, 3]}}
        );
        assert_eq!(
            parsed_query(&doc! {"a": {"$exists": false}}),
            doc! {"a": {"$not": {"$exists": true}}}
        );
        assert_eq!(
            parsed_query(&doc! {"$or": [{"a": 1}, {"a": 3}]}),
            doc! {"a": {"$in": [1, 3]}}
        );
        assert_eq!(
            parsed_query(&doc! {"a": {"$nin": []}}),
            doc! {"$nor": [{"$alwaysFalse": 1}]}
        );
        assert_eq!(
            parsed_query(&doc! {"t": {"$elemMatch": {"$gt": 3, "$lt": 9}}}),
            doc! {"t": {"$elemMatch": {"$lt": 9, "$gt": 3}}}
        );
    }

    /// Values that compare equal are one: an `$in` of `1` and `1.0` is an
    /// equality, and of `2, 1.0, 1` keeps the first of the tie in sort order
    /// (measured 8.2.11, 2026-11-08).
    #[test]
    fn in_values_equal_as_mongod_compares_them_are_one() {
        assert_eq!(
            parsed_query(&doc! {"_id": {"$in": [1, 1.0]}}),
            doc! {"_id": {"$eq": 1}}
        );
        assert_eq!(
            parsed_query(&doc! {"x": {"$in": [2, 1.0, 1]}}),
            doc! {"x": {"$in": [1.0, 2]}}
        );
    }
}
