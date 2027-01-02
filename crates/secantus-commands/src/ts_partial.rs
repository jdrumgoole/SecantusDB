//! A partial index's filter on a time-series collection, as mongod keeps it
//! on the buckets.
//!
//! mongod parses the filter, takes what reads only the meta field out of it
//! (renamed `meta`, otherwise as parsed), and translates the rest into
//! predicates on the buckets' `control.min` and `control.max` bounds; one it
//! cannot translate refuses the index, since the index would leave out
//! buckets that hold a matching measurement. Measured on mongod 8.2.11,
//! 2026-11-15, 2026-11-28 and 2027-01-01 (RM-548, RM-854).

use bson::{doc, Bson, Document};

use crate::CommandError;

/// A filter as parsed: every condition on its own.
#[derive(Clone, Debug)]
enum Node {
    And(Vec<Node>),
    Or(Vec<Node>),
    Nor(Vec<Node>),
    /// One operator of one field, in the form mongod writes it back.
    Leaf {
        path: String,
        op: String,
        arg: Bson,
        /// `{path: {$not: {op: arg}}}`.
        not: bool,
    },
    /// `$alwaysTrue`, `$alwaysFalse`.
    Constant(Document),
}

/// The buckets' fields.
pub(crate) struct Buckets<'a> {
    pub time: &'a str,
    pub meta: Option<&'a str>,
    pub span_ms: i64,
}

/// `filter` over the buckets, or why there is none. `Ok(None)` is a filter
/// that holds what this does not read (an `$expr`, a `$jsonSchema`), which no
/// partial index takes.
pub(crate) fn on_buckets(
    filter: &Document,
    buckets: &Buckets,
) -> Result<Option<Document>, CommandError> {
    let Some(parsed) = parse(filter) else {
        return Ok(None);
    };
    let (of_meta, rest) = buckets.split(parsed);
    let mut out = of_meta.map(|n| buckets.written(&n, true));
    if let Some(rest) = rest {
        let rest = buckets.written(&buckets.translated(&rest)?, false);
        out = Some(match out {
            Some(meta) => both(meta, rest),
            None => rest,
        });
    }
    Ok(Some(out.unwrap_or_default()))
}

/// Two written filters as one document. mongod writes a second `$and` beside
/// the first, which a [`Document`] cannot hold: here one holds both lists.
fn both(a: Document, b: Document) -> Document {
    if !b.keys().any(|k| a.contains_key(k)) {
        let mut out = a;
        out.extend(b);
        return out;
    }
    let clauses = |d: Document| match (d.len(), d.get("$and")) {
        (1, Some(Bson::Array(items))) => items.clone(),
        _ => vec![Bson::Document(d)],
    };
    let mut all = clauses(a);
    all.extend(clauses(b));
    doc! { "$and": all }
}

/// The conditions of `filter`; one stands for itself.
fn parse(filter: &Document) -> Option<Node> {
    let mut nodes = Vec::new();
    for (key, value) in filter {
        let listed = || -> Option<Vec<Node>> {
            (value.as_array()?.iter())
                .map(|item| parse(item.as_document()?))
                .collect()
        };
        match key.as_str() {
            "$and" => nodes.push(Node::And(listed()?)),
            "$or" => nodes.push(Node::Or(listed()?)),
            "$nor" => nodes.push(Node::Nor(listed()?)),
            "$comment" => {}
            "$alwaysTrue" | "$alwaysFalse" => nodes.push(Node::Constant(doc! { key: 1 })),
            k if k.starts_with('$') => return None,
            path => nodes.extend(conditions(path, value)?),
        }
    }
    Some(match nodes.len() {
        1 => nodes.remove(0),
        _ => Node::And(nodes),
    })
}

fn leaf(path: &str, op: &str, arg: Bson) -> Node {
    Node::Leaf {
        path: path.to_string(),
        op: op.to_string(),
        arg,
        not: false,
    }
}

/// `{$regex: …, $options: …}` of `path`; the options only when there are some.
fn regex(path: &str, pattern: &str, options: &str) -> Node {
    let mut shown = doc! { "$regex": pattern };
    if !options.is_empty() {
        shown.insert("$options", options);
    }
    leaf(path, "$regex", Bson::Document(shown))
}

fn equality(path: &str, value: &Bson) -> Node {
    match value {
        Bson::RegularExpression(re) => regex(path, &re.pattern, &re.options),
        other => leaf(path, "$eq", other.clone()),
    }
}

/// Sorted, each value once.
fn set(items: &[Bson]) -> Vec<Bson> {
    let mut items = items.to_vec();
    items.sort_by(secantus_core::order::cmp);
    items.dedup_by(|a, b| secantus_core::order::cmp(a, b).is_eq());
    items
}

fn is_operators(value: &Bson) -> Option<&Document> {
    (value.as_document()).filter(|d| secantus_core::query::is_operator_dict(d))
}

/// What `value` asks of `path`, one node for each operator.
fn conditions(path: &str, value: &Bson) -> Option<Vec<Node>> {
    let Some(ops) = is_operators(value) else {
        return Some(vec![equality(path, value)]);
    };
    let mut out = Vec::new();
    for (op, arg) in ops {
        out.push(match op.as_str() {
            "$options" => continue,
            "$eq" => equality(path, arg),
            "$gt" | "$gte" | "$lt" | "$lte" | "$size" | "$mod" | "$geoWithin"
            | "$geoIntersects" | "$_internalExprEq" | "$_internalExprGt" | "$_internalExprGte"
            | "$_internalExprLt" | "$_internalExprLte" => leaf(path, op, arg.clone()),
            "$within" => leaf(path, "$geoWithin", arg.clone()),
            "$ne" => negated(path, equality(path, arg)),
            "$in" => leaf(path, "$in", Bson::Array(set(arg.as_array()?))),
            "$nin" => negated(path, leaf(path, "$in", Bson::Array(set(arg.as_array()?)))),
            "$exists" if crate::util::truthy(arg) => leaf(path, "$exists", Bson::Boolean(true)),
            "$exists" => negated(path, leaf(path, "$exists", Bson::Boolean(true))),
            "$type" => leaf(path, "$type", secantus_core::type_codes(arg)),
            "$bitsAllSet" | "$bitsAllClear" | "$bitsAnySet" | "$bitsAnyClear" => {
                leaf(path, op, secantus_core::bit_positions(arg))
            }
            "$regex" => match arg {
                Bson::RegularExpression(re) => regex(
                    path,
                    &re.pattern,
                    ops.get_str("$options").unwrap_or(&re.options),
                ),
                other => regex(
                    path,
                    other.as_str()?,
                    ops.get_str("$options").unwrap_or_default(),
                ),
            },
            "$elemMatch" => leaf(path, op, Bson::Document(elem_match(arg.as_document()?)?)),
            "$all" => {
                let items = arg.as_array()?;
                if items.is_empty() {
                    Node::Constant(doc! { "$alwaysFalse": 1 })
                } else {
                    let mut all = Vec::new();
                    for item in items {
                        match is_operators(item) {
                            Some(_) => all.extend(conditions(path, item)?),
                            None => all.push(equality(path, item)),
                        }
                    }
                    Node::And(all)
                }
            }
            "$not" => match arg {
                Bson::RegularExpression(_) => negated(path, equality(path, arg)),
                other => {
                    let mut inner = conditions(path, other)?;
                    if inner.len() == 1 {
                        negated(path, inner.remove(0))
                    } else {
                        Node::Nor(vec![Node::And(inner)])
                    }
                }
            },
            _ => return None,
        });
    }
    Some(out)
}

fn negated(path: &str, node: Node) -> Node {
    match node {
        Node::Leaf {
            op,
            arg,
            not: false,
            ..
        } => Node::Leaf {
            path: path.to_string(),
            op,
            arg,
            not: true,
        },
        other => Node::Nor(vec![other]),
    }
}

/// `$elemMatch`'s argument: the operators of an element, or a filter of it.
fn elem_match(arg: &Document) -> Option<Document> {
    let plain = Buckets {
        time: "",
        meta: None,
        span_ms: 0,
    };
    let of_value = (arg.keys().next())
        .is_some_and(|k| k.starts_with('$') && !matches!(k.as_str(), "$and" | "$or" | "$nor"));
    if !of_value {
        return Some(plain.written(&parse(arg)?, false));
    }
    let mut out = Document::new();
    for node in conditions("", &Bson::Document(arg.clone()))? {
        if let Some(Bson::Document(pred)) = plain.written(&node, false).get("") {
            out.extend(pred.clone());
        }
    }
    Some(out)
}

fn refused(why: &str, shown: &Document) -> CommandError {
    CommandError::new(
        5916301,
        "Location5916301",
        format!(
            "Error translating non-metadata time-series predicate to operate on buckets: {why}: {}",
            secantus_core::query::bson_object_repr(shown)
        ),
    )
}

const PRED: &str = "can't handle this predicate";

impl Buckets<'_> {
    /// What follows the meta field in `path`.
    fn in_meta<'p>(&self, path: &'p str) -> Option<&'p str> {
        path.strip_prefix(self.meta?)
            .filter(|rest| rest.is_empty() || rest.starts_with('.'))
    }

    fn only_meta(&self, node: &Node) -> bool {
        match node {
            Node::And(nodes) | Node::Or(nodes) | Node::Nor(nodes) => {
                nodes.iter().all(|n| self.only_meta(n))
            }
            Node::Leaf { path, .. } => self.in_meta(path).is_some(),
            Node::Constant(_) => false,
        }
    }

    /// What of `node` reads only the meta field, and the rest: the sides of
    /// an `$and` and of a `$nor` part, those of an `$or` do not.
    fn split(&self, node: Node) -> (Option<Node>, Option<Node>) {
        if self.only_meta(&node) {
            return (Some(node), None);
        }
        let (nodes, nor) = match node {
            Node::And(nodes) => (nodes, false),
            Node::Nor(nodes) => (nodes, true),
            other => return (None, Some(other)),
        };
        let (mut of_meta, mut rest) = (Vec::new(), Vec::new());
        for child in nodes {
            if nor {
                if self.only_meta(&child) {
                    of_meta.push(child);
                } else {
                    rest.push(child);
                }
            } else {
                let (m, r) = self.split(child);
                of_meta.extend(m);
                rest.extend(r);
            }
        }
        let side = |mut nodes: Vec<Node>| match nodes.len() {
            0 => None,
            _ if nor => Some(Node::Nor(nodes)),
            1 => Some(nodes.remove(0)),
            _ => Some(Node::And(nodes)),
        };
        (side(of_meta), side(rest))
    }

    /// `node` over the buckets: its meta conditions as they are, renamed.
    fn translated(&self, node: &Node) -> Result<Node, CommandError> {
        let several = |nodes: &[Node], of: fn(Vec<Node>) -> Node| {
            let mut out = nodes
                .iter()
                .map(|n| self.translated(n))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(match out.len() {
                1 => out.remove(0),
                _ => of(out),
            })
        };
        match node {
            Node::And(nodes) => several(nodes, Node::And),
            Node::Or(nodes) => several(nodes, Node::Or),
            Node::Nor(_) | Node::Constant(_) => Err(refused(PRED, &self.written(node, false))),
            Node::Leaf { path, .. } if self.in_meta(path).is_some() => {
                Ok(self.renamed(node.clone()))
            }
            Node::Leaf { not: true, .. } => Err(refused(PRED, &self.written(node, false))),
            Node::Leaf { path, op, arg, .. } => self.measurement(path, op, arg, node),
        }
    }

    fn renamed(&self, node: Node) -> Node {
        match node {
            Node::Leaf { path, op, arg, not } => Node::Leaf {
                path: match self.in_meta(&path) {
                    Some(rest) => format!("meta{rest}"),
                    None => path,
                },
                op,
                arg,
                not,
            },
            other => other,
        }
    }

    /// A condition on a measurement's field or the time.
    fn measurement(
        &self,
        path: &str,
        op: &str,
        arg: &Bson,
        node: &Node,
    ) -> Result<Node, CommandError> {
        let min = format!("control.min.{path}");
        let max = format!("control.max.{path}");
        let written = || self.written(node, false);
        match op {
            "$exists" => Ok(Node::And(vec![
                leaf(&min, op, arg.clone()),
                leaf(&max, op, arg.clone()),
            ])),
            "$in" => {
                let items = arg.as_array().map(Vec::as_slice).unwrap_or_default();
                if items.is_empty() {
                    return Ok(Node::Constant(doc! { "$alwaysFalse": 1 }));
                }
                let mut any = Vec::new();
                for item in items {
                    let inside = match item {
                        Bson::Null => "{$eq: null}",
                        Bson::RegularExpression(_) => "$regex",
                        _ => {
                            let eq = leaf(path, "$eq", item.clone());
                            any.push(self.measurement(path, "$eq", item, &eq)?);
                            continue;
                        }
                    };
                    return Err(refused(
                        &format!("can't handle {inside} predicate (inside $in predicate)"),
                        &written(),
                    ));
                }
                Ok(Node::Or(any))
            }
            "$geoWithin" | "$geoIntersects" => Ok(leaf(
                "",
                GEO,
                Bson::Document(doc! { "withinRegion": arg.clone(), "field": path }),
            )),
            _ => {
                let bound = match op {
                    "$eq" | "$_internalExprEq" => "$eq",
                    "$gt" | "$_internalExprGt" => "$_internalExprGt",
                    "$gte" | "$_internalExprGte" => "$_internalExprGte",
                    "$lt" | "$_internalExprLt" => "$_internalExprLt",
                    "$lte" | "$_internalExprLte" => "$_internalExprLte",
                    _ => return Err(refused(PRED, &written())),
                };
                match arg {
                    Bson::Document(_) | Bson::Array(_) => {
                        return Err(refused("operand can't be an object or array", &written()))
                    }
                    Bson::Null => {
                        return Err(refused("can't handle comparison to null", &written()))
                    }
                    Bson::DateTime(at) if path == self.time => {
                        return self.time_bounds(bound, at.timestamp_millis(), &min, &max)
                    }
                    _ if path == self.time => {
                        return Err(refused(
                            "can't handle comparison of time field to a non-Date type",
                            &written(),
                        ))
                    }
                    _ => {}
                }
                Ok(match bound {
                    "$eq" => Node::And(vec![
                        leaf(&min, "$_internalExprLte", arg.clone()),
                        leaf(&max, "$_internalExprGte", arg.clone()),
                    ]),
                    "$_internalExprGt" | "$_internalExprGte" => leaf(&max, bound, arg.clone()),
                    _ => leaf(&min, bound, arg.clone()),
                })
            }
        }
    }

    /// The time's bounds: both lie within one span of a measurement's.
    fn time_bounds(&self, op: &str, at: i64, min: &str, max: &str) -> Result<Node, CommandError> {
        let moved = |by: i64| {
            at.checked_add(by).ok_or_else(|| {
                CommandError::new(
                    159,
                    "DurationOverflow",
                    format!("Overflow while adding {by}ms to {}ms", at.wrapping_add(by)),
                )
            })
        };
        let (low, high) = (moved(-self.span_ms)?, moved(self.span_ms)?);
        let bound = |path: &str, op: &str, ms: i64| {
            leaf(path, op, Bson::DateTime(bson::DateTime::from_millis(ms)))
        };
        Ok(Node::And(match op {
            "$eq" => vec![
                bound(min, "$_internalExprLte", at),
                bound(min, "$_internalExprGte", low),
                bound(max, "$_internalExprGte", at),
                bound(max, "$_internalExprLte", high),
            ],
            "$_internalExprGt" | "$_internalExprGte" => {
                vec![bound(max, op, at), bound(min, op, low)]
            }
            _ => vec![bound(min, op, at), bound(max, op, high)],
        }))
    }

    /// `node` as mongod writes a parsed filter back, its meta fields renamed
    /// where `rename` says so.
    fn written(&self, node: &Node, rename: bool) -> Document {
        let list = |nodes: &[Node]| -> Vec<Bson> {
            (nodes.iter())
                .map(|n| Bson::Document(self.written(n, rename)))
                .collect()
        };
        match node {
            Node::And(nodes) if nodes.is_empty() => Document::new(),
            Node::And(nodes) => doc! { "$and": list(nodes) },
            Node::Or(nodes) => doc! { "$or": list(nodes) },
            Node::Nor(nodes) => doc! { "$nor": list(nodes) },
            Node::Constant(d) => d.clone(),
            Node::Leaf { op, arg, .. } if op == GEO => doc! { GEO: arg.clone() },
            Node::Leaf { path, op, arg, not } => {
                let path = match self.in_meta(path).filter(|_| rename) {
                    Some(rest) => format!("meta{rest}"),
                    None => path.clone(),
                };
                let mut pred = match arg {
                    // With its `$options` beside it.
                    Bson::Document(both) if op == "$regex" => both.clone(),
                    _ => doc! { op: arg.clone() },
                };
                if *not {
                    pred = doc! { "$not": pred };
                }
                doc! { path: pred }
            }
        }
    }
}

/// The predicate of a bucket that may hold a shape of a region.
const GEO: &str = "$_internalBucketGeoWithin";

/// Whether this server can test `filter` on a bucket: it has no
/// `$_internalBucketGeoWithin`.
pub(crate) fn tests_on_buckets(filter: &Document) -> bool {
    filter.iter().all(|(k, v)| {
        k != GEO
            && (!k.starts_with('$')
                || v.as_array().is_none_or(|items| {
                    (items.iter().filter_map(Bson::as_document)).all(tests_on_buckets)
                }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUCKETS: Buckets = Buckets {
        time: "t",
        meta: Some("m"),
        span_ms: 3_600_000,
    };

    fn ok(filter: Document) -> Document {
        on_buckets(&filter, &BUCKETS).unwrap().unwrap()
    }

    fn why(filter: Document) -> String {
        let e = on_buckets(&filter, &BUCKETS).unwrap_err();
        assert_eq!(e.code, 5916301);
        e.errmsg
            .strip_prefix(
                "Error translating non-metadata time-series predicate to operate on buckets: ",
            )
            .unwrap()
            .to_string()
    }

    fn eq(field: &str, v: i32) -> Document {
        doc! {"$and": [
            {format!("control.min.{field}"): {"$_internalExprLte": v}},
            {format!("control.max.{field}"): {"$_internalExprGte": v}},
        ]}
    }

    /// As mongod 8.2.11 lists each on the buckets.
    #[test]
    fn what_is_kept_on_the_buckets() {
        for (filter, kept) in [
            (doc! {}, doc! {}),
            (doc! {"m": "a"}, doc! {"meta": {"$eq": "a"}}),
            (doc! {"mx": 1}, eq("mx", 1)),
            (doc! {"x": 3}, eq("x", 3)),
            (
                doc! {"x": 1, "y": 2},
                doc! {"$and": [eq("x", 1), eq("y", 2)]},
            ),
            (
                doc! {"$and": [{"x": 1}, {"m": 2}]},
                doc! {"meta": {"$eq": 2}, "$and": eq("x", 1).get_array("$and").unwrap().clone()},
            ),
            (
                doc! {"m": {"$gt": 1, "$lt": 5}},
                doc! {"$and": [{"meta": {"$gt": 1}}, {"meta": {"$lt": 5}}]},
            ),
            (
                doc! {"m": "a", "x": {"$gte": 2}},
                doc! {"meta": {"$eq": "a"}, "control.max.x": {"$_internalExprGte": 2}},
            ),
            (
                doc! {"m": {"$type": ["int", "number", "string"]}},
                doc! {"meta": {"$type": ["number", 2, 16]}},
            ),
            (
                doc! {"m": {"$in": [3, 1, 1]}},
                doc! {"meta": {"$in": [1, 3]}},
            ),
            (doc! {"x": {"$in": [1]}}, doc! {"$or": [eq("x", 1)]}),
            (doc! {"$or": [{"x": 1}]}, eq("x", 1)),
            (
                doc! {"$or": [{"m": 1}]},
                doc! {"$or": [{"meta": {"$eq": 1}}]},
            ),
            (
                doc! {"m": {"$all": [1]}},
                doc! {"$and": [{"meta": {"$eq": 1}}]},
            ),
            (doc! {"x": {"$all": [1]}}, eq("x", 1)),
            (
                doc! {"$or": [{"$and": [{"x": 1}, {"m": 1}]}, {"x": 5}]},
                doc! {"$or": [{"$and": [eq("x", 1), {"meta": {"$eq": 1}}]}, eq("x", 5)]},
            ),
            (
                doc! {"$and": [{"$and": [{"x": 1}, {"m": 1}]}, {"z": {"$lt": 2}}]},
                doc! {"meta": {"$eq": 1}, "$and": [
                    eq("x", 1), {"control.min.z": {"$_internalExprLt": 2}},
                ]},
            ),
            (
                doc! {"x": {"$exists": true}},
                doc! {"$and": [
                    {"control.min.x": {"$exists": true}}, {"control.max.x": {"$exists": true}},
                ]},
            ),
            (doc! {"m": {"$ne": 1}}, doc! {"meta": {"$not": {"$eq": 1}}}),
            // mongod writes two `$and`s here.
            (
                doc! {"m": {"$gt": 1, "$lt": 5}, "x": 1},
                doc! {"$and": [
                    {"meta": {"$gt": 1}}, {"meta": {"$lt": 5}},
                    {"control.min.x": {"$_internalExprLte": 1}},
                    {"control.max.x": {"$_internalExprGte": 1}},
                ]},
            ),
        ] {
            assert_eq!(ok(filter.clone()), kept, "{filter}");
        }
        let at = bson::DateTime::from_millis(1_767_225_600_000);
        let hour_before = bson::DateTime::from_millis(1_767_225_600_000 - 3_600_000);
        assert_eq!(
            ok(doc! {"t": {"$gt": at}}),
            doc! {"$and": [
                {"control.max.t": {"$_internalExprGt": at}},
                {"control.min.t": {"$_internalExprGt": hour_before}},
            ]}
        );
    }

    #[test]
    fn what_has_no_form_on_the_buckets() {
        for (filter, text) in [
            (
                doc! {"v": {"$ne": 3}},
                "can't handle this predicate: { v: { $not: { $eq: 3 } } }",
            ),
            (
                doc! {"v": {"$type": "number"}},
                "can't handle this predicate: { v: { $type: [ \"number\" ] } }",
            ),
            (
                doc! {"v": {"$type": "int"}},
                "can't handle this predicate: { v: { $type: [ 16 ] } }",
            ),
            (
                doc! {"v": null},
                "can't handle comparison to null: { v: { $eq: null } }",
            ),
            (
                doc! {"v": {"$exists": false}},
                "can't handle this predicate: { v: { $not: { $exists: true } } }",
            ),
            (
                doc! {"v": {"$gt": {"a": 1}}},
                "operand can't be an object or array: { v: { $gt: { a: 1 } } }",
            ),
            (
                doc! {"v": {"$in": [1, null]}},
                "can't handle {$eq: null} predicate (inside $in predicate): { v: { $in: [ null, 1 ] } }",
            ),
            (
                doc! {"t": 1},
                "can't handle comparison of time field to a non-Date type: { t: { $eq: 1 } }",
            ),
            (
                doc! {"$nor": [{"m": 1}, {"v": 1}]},
                "can't handle this predicate: { $nor: [ { v: { $eq: 1 } } ] }",
            ),
            (
                doc! {"v": {"$not": {"$gt": 1, "$lt": 3}}},
                "can't handle this predicate: { $nor: [ { $and: [ { v: { $gt: 1 } }, { v: { $lt: 3 } } ] } ] }",
            ),
            (
                doc! {"v": {"$elemMatch": {"a": 1}}},
                "can't handle this predicate: { v: { $elemMatch: { a: { $eq: 1 } } } }",
            ),
            (
                doc! {"v": {"$all": []}},
                "can't handle this predicate: { $alwaysFalse: 1 }",
            ),
        ] {
            assert_eq!(why(filter.clone()), text, "{filter}");
        }
        assert!(on_buckets(&doc! {"$expr": {"$eq": ["$m", 1]}}, &BUCKETS)
            .unwrap()
            .is_none());
    }
}
