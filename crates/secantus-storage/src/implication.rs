//! Whether a query's match expression implies a partial index's filter:
//! `mongo::expression::isSubsetOf(query, filter)` of mongod 8.2.11
//! (`src/mongo/db/matcher/expression_algo.cpp`), ported over a small match
//! tree built from the two filter documents.
//!
//! The tree has the node kinds `isSubsetOf` distinguishes: `AND`, `OR`, a
//! comparison (`$eq` `$lt` `$lte` `$gt` `$gte`), `$in`, `$exists`, `$not`,
//! and everything else as an opaque node that is only ever equivalent to an
//! identical one. The query is shaped as mongod's parser and `optimize()`
//! shape it before the planner asks: `$all` is an `AND` of equalities, a
//! one-child `AND` / `OR` and a one-value `$in` collapse, nested `AND`s
//! flatten, `$ne` is `NOT(EQ)`, `{$exists: false}` is `NOT(EXISTS)`.
//! SOUNDNESS is the rule: anything not proved implied answers `false`.

use std::collections::{BTreeMap, HashSet};

use bson::{Bson, Document};

use crate::{op_implies_bound, sortkey};

#[derive(Debug, Clone)]
enum Expr {
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
    /// `op` is `$eq` / `$lt` / `$lte` / `$gt` / `$gte`.
    Cmp {
        path: String,
        op: &'static str,
        val: Bson,
    },
    In {
        path: String,
        vals: Vec<Bson>,
        regexes: Vec<Bson>,
    },
    Exists {
        path: String,
    },
    /// `$elemMatch`, `$regex`, `$size`, `$type`, `$mod`, a geo operator, or a
    /// node this port does not model (`kind` says which; `path` is empty for
    /// a root-level one such as `$expr`).
    Opaque {
        kind: String,
        path: String,
        val: Bson,
    },
}

impl Expr {
    fn path(&self) -> &str {
        match self {
            Expr::Cmp { path, .. }
            | Expr::In { path, .. }
            | Expr::Exists { path }
            | Expr::Opaque { path, .. } => path,
            _ => "",
        }
    }

    /// `MatchExpression::equivalent`: the same tree, children of an `AND` /
    /// `OR` in any order.
    fn equivalent(&self, other: &Expr) -> bool {
        match (self, other) {
            // `ListOfMatchExpression::equivalent` compares the children in
            // order (its own TODO says order should not matter).
            (Expr::And(a), Expr::And(b)) | (Expr::Or(a), Expr::Or(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.equivalent(y))
            }
            (Expr::Not(a), Expr::Not(b)) => a.equivalent(b),
            (
                Expr::Cmp {
                    path: p1,
                    op: o1,
                    val: v1,
                },
                Expr::Cmp {
                    path: p2,
                    op: o2,
                    val: v2,
                },
            ) => p1 == p2 && o1 == o2 && same_value(v1, v2),
            (
                Expr::In {
                    path: p1,
                    vals: a,
                    regexes: r1,
                },
                Expr::In {
                    path: p2,
                    vals: b,
                    regexes: r2,
                },
            ) => p1 == p2 && r1 == r2 && Values::of(b).hold_all(a) && Values::of(a).hold_all(b),
            (Expr::Exists { path: p1 }, Expr::Exists { path: p2 }) => p1 == p2,
            (
                Expr::Opaque {
                    kind: k1,
                    path: p1,
                    val: v1,
                },
                Expr::Opaque {
                    kind: k2,
                    path: p2,
                    val: v2,
                },
            ) => k1 == k2 && p1 == p2 && v1 == v2,
            _ => false,
        }
    }
}

fn same_value(a: &Bson, b: &Bson) -> bool {
    match (
        sortkey::encode_value(a, None),
        sortkey::encode_value(b, None),
    ) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// Values, looked up as [`same_value`] compares them.
#[derive(Default)]
struct Values<'a> {
    keyed: HashSet<Vec<u8>>,
    /// Those with no sort key.
    others: Vec<&'a Bson>,
}

impl<'a> Values<'a> {
    fn of(values: &'a [Bson]) -> Self {
        let mut out = Self::default();
        for v in values {
            out.insert(v);
        }
        out
    }

    /// Whether `v` is new.
    fn insert(&mut self, v: &'a Bson) -> bool {
        match sortkey::encode_value(v, None) {
            Ok(key) => self.keyed.insert(key),
            Err(_) => {
                let new = !self.others.contains(&v);
                self.others.push(v);
                new
            }
        }
    }

    fn hold_all(&self, values: &[Bson]) -> bool {
        values.iter().all(|v| match sortkey::encode_value(v, None) {
            Ok(key) => self.keyed.contains(&key),
            Err(_) => self.others.contains(&v),
        })
    }
}

fn is_regex(v: &Bson) -> bool {
    matches!(v, Bson::RegularExpression(_))
}

fn always_false() -> Expr {
    Expr::Opaque {
        kind: "alwaysFalse".into(),
        path: String::new(),
        val: Bson::Null,
    }
}

fn is_always_false(e: &Expr) -> bool {
    matches!(e, Expr::Opaque { kind, .. } if kind == "alwaysFalse")
}

/// `ListOfMatchExpression::getOptimizer` for an `AND`: absorbed ANDs'
/// children go to the end, `$alwaysTrue` children go, an `$alwaysFalse`
/// child makes the whole `$alwaysFalse`, one child is the child.
fn and_of(children: Vec<Expr>) -> Expr {
    let mut kept = Vec::new();
    let mut absorbed = Vec::new();
    for c in children {
        match c {
            Expr::And(inner) => absorbed.extend(inner),
            other => kept.push(other),
        }
    }
    kept.extend(absorbed);
    if kept.iter().any(is_always_false) {
        return always_false();
    }
    if kept.len() == 1 {
        return kept.pop().unwrap();
    }
    Expr::And(kept)
}

/// The same for an `OR`, with its rewrite of two or more equalities (or
/// regexes) on one path into one `$in`.
fn or_of(children: Vec<Expr>) -> Expr {
    let mut kept = Vec::new();
    let mut absorbed = Vec::new();
    for c in children {
        match c {
            Expr::Or(inner) => absorbed.extend(inner),
            other => kept.push(other),
        }
    }
    kept.extend(absorbed);
    kept.retain(|c| !is_always_false(c));
    if kept
        .iter()
        .any(|c| matches!(c, Expr::And(k) if k.is_empty()))
    {
        return Expr::And(Vec::new());
    }
    if kept.is_empty() {
        return always_false();
    }
    if kept.len() == 1 {
        return kept.pop().unwrap();
    }
    let eligible = |e: &Expr| {
        matches!(e, Expr::Cmp { op: "$eq", .. })
            || matches!(e, Expr::Opaque { kind, .. } if kind == "regex")
    };
    // The branches on each path, in the paths' order.
    let mut on: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (at, c) in kept.iter().enumerate().filter(|(_, c)| eligible(c)) {
        on.entry(c.path()).or_default().push(at);
    }
    on.retain(|_, branches| branches.len() > 1);
    if on.is_empty() {
        return Expr::Or(kept);
    }
    let mut ins = Vec::new();
    let mut joined = HashSet::new();
    for (path, branches) in &on {
        let mut vals = Vec::new();
        let mut regexes = Vec::new();
        for at in branches {
            match &kept[*at] {
                Expr::Cmp { val, .. } => vals.push(val.clone()),
                Expr::Opaque { val, .. } => regexes.push(val.clone()),
                _ => {}
            }
        }
        ins.push(in_from(path, &vals, regexes));
        joined.extend(branches.iter().copied());
    }
    let rest: Vec<Expr> = kept
        .into_iter()
        .enumerate()
        .filter(|(at, _)| !joined.contains(at))
        .map(|(_, c)| c)
        .collect();
    if rest.is_empty() && ins.len() == 1 {
        return ins.pop().unwrap();
    }
    ins.extend(rest);
    Expr::Or(ins)
}

fn eq_of(path: &str, v: &Bson) -> Expr {
    if is_regex(v) {
        return Expr::Opaque {
            kind: "regex".into(),
            path: path.into(),
            val: v.clone(),
        };
    }
    Expr::Cmp {
        path: path.into(),
        op: "$eq",
        val: v.clone(),
    }
}

fn in_of(path: &str, vals: &[Bson]) -> Expr {
    let regexes = vals.iter().filter(|v| is_regex(v)).cloned().collect();
    let eqs: Vec<Bson> = vals.iter().filter(|v| !is_regex(v)).cloned().collect();
    in_from(path, &eqs, regexes)
}

/// An `$in` after `InMatchExpression`'s own `optimize()`: the equalities
/// deduplicated, a lone one an `$eq`, a lone regex a regex, none at all
/// `$alwaysFalse`.
fn in_from(path: &str, eqs: &[Bson], regexes: Vec<Bson>) -> Expr {
    let mut seen = Values::default();
    let vals: Vec<Bson> = eqs.iter().filter(|v| seen.insert(v)).cloned().collect();
    match (vals.len(), regexes.len()) {
        (0, 0) => always_false(),
        (1, 0) => eq_of(path, &vals[0]),
        (0, 1) => opaque("regex", path, &regexes[0]),
        _ => Expr::In {
            path: path.into(),
            vals,
            regexes,
        },
    }
}

fn opaque(kind: &str, path: &str, val: &Bson) -> Expr {
    Expr::Opaque {
        kind: kind.into(),
        path: path.into(),
        val: val.clone(),
    }
}

fn truthy(v: &Bson) -> bool {
    match v {
        Bson::Boolean(b) => *b,
        Bson::Int32(n) => *n != 0,
        Bson::Int64(n) => *n != 0,
        Bson::Double(n) => *n != 0.0,
        Bson::Null | Bson::Undefined => false,
        _ => true,
    }
}

/// The match tree of the operator document `ops` on `path`.
fn field_ops(path: &str, ops: &Document) -> Expr {
    let mut out = Vec::new();
    for (op, arg) in ops {
        match op.as_str() {
            "$eq" => out.push(eq_of(path, arg)),
            "$gt" => out.push(cmp(path, "$gt", arg)),
            "$gte" => out.push(cmp(path, "$gte", arg)),
            "$lt" => out.push(cmp(path, "$lt", arg)),
            "$lte" => out.push(cmp(path, "$lte", arg)),
            "$ne" => out.push(Expr::Not(Box::new(eq_of(path, arg)))),
            "$in" => match arg {
                Bson::Array(a) => out.push(in_of(path, a)),
                _ => out.push(opaque(op, path, arg)),
            },
            "$nin" => match arg {
                Bson::Array(a) => out.push(Expr::Not(Box::new(in_of(path, a)))),
                _ => out.push(opaque(op, path, arg)),
            },
            "$all" => match arg {
                Bson::Array(a) if a.is_empty() => out.push(always_false()),
                Bson::Array(a) => {
                    let kids = a
                        .iter()
                        .map(|v| match v {
                            Bson::Document(d) if d.len() == 1 && d.contains_key("$elemMatch") => {
                                opaque("$elemMatch", path, &d["$elemMatch"])
                            }
                            other => eq_of(path, other),
                        })
                        .collect();
                    out.push(and_of(kids));
                }
                _ => out.push(opaque(op, path, arg)),
            },
            "$exists" => {
                let e = Expr::Exists { path: path.into() };
                out.push(if truthy(arg) {
                    e
                } else {
                    Expr::Not(Box::new(e))
                });
            }
            "$not" => match arg {
                Bson::Document(d) if d.keys().all(|k| k.starts_with('$')) && !d.is_empty() => {
                    out.push(Expr::Not(Box::new(field_ops(path, d))))
                }
                other => out.push(Expr::Not(Box::new(opaque("regex", path, other)))),
            },
            "$options" => {}
            "$regex" => out.push(opaque("regex", path, &Bson::Document(ops.clone()))),
            "$elemMatch" | "$size" | "$type" | "$mod" | "$geoWithin" | "$geoIntersects"
            | "$near" | "$nearSphere" | "$bitsAllSet" | "$bitsAnySet" | "$bitsAllClear"
            | "$bitsAnyClear" => out.push(opaque(op, path, arg)),
            _ => out.push(opaque(op, path, arg)),
        }
    }
    and_of(out)
}

fn cmp(path: &str, op: &'static str, val: &Bson) -> Expr {
    Expr::Cmp {
        path: path.into(),
        op,
        val: val.clone(),
    }
}

fn build(filter: &Document) -> Expr {
    let mut out = Vec::new();
    for (key, value) in filter {
        match key.as_str() {
            "$and" | "$or" | "$nor" => {
                let kids: Vec<Expr> = match value {
                    Bson::Array(a) => a.iter().filter_map(Bson::as_document).map(build).collect(),
                    _ => Vec::new(),
                };
                out.push(match key.as_str() {
                    "$and" => and_of(kids),
                    "$or" => or_of(kids),
                    _ => Expr::Not(Box::new(or_of(kids))),
                });
            }
            k if k.starts_with('$') => out.push(opaque(k, "", value)),
            field => match value {
                Bson::Document(d) if !d.is_empty() && d.keys().all(|k| k.starts_with('$')) => {
                    out.push(field_ops(field, d))
                }
                other => out.push(eq_of(field, other)),
            },
        }
    }
    and_of(out)
}

// --- the `_isSubsetOf` leaf overloads -------------------------------------

fn is_comparison(e: &Expr) -> bool {
    matches!(e, Expr::Cmp { .. })
}

fn subset_of_cmp(lhs: &Expr, rhs: &Expr) -> bool {
    let Expr::Cmp {
        path: rpath,
        op: rop,
        val: rv,
    } = rhs
    else {
        return false;
    };
    if lhs.path() != rpath {
        return false;
    }
    match lhs {
        Expr::Cmp {
            op: lop, val: lv, ..
        } => op_implies_bound(lop, lv, rop, rv),
        Expr::In { vals, regexes, .. } => {
            if !regexes.is_empty() {
                return false;
            }
            vals.iter().all(|v| op_implies_bound("$eq", v, rop, rv))
        }
        _ => false,
    }
}

fn subset_of_in(lhs: &Expr, rhs: &Expr) -> bool {
    let Expr::In {
        path,
        vals,
        regexes,
    } = rhs
    else {
        return false;
    };
    if lhs.path() != path || !regexes.is_empty() {
        return false;
    }
    vals.iter().any(|v| subset_of_cmp(lhs, &eq_of(path, v)))
}

fn subset_of_exists(lhs: &Expr, rhs: &Expr) -> bool {
    let Expr::Exists { path } = rhs else {
        return false;
    };
    if !matches!(lhs, Expr::Not(_)) && lhs.path() != path {
        return false;
    }
    match lhs {
        Expr::Cmp { val, .. } => !matches!(val, Bson::Null),
        Expr::Exists { .. } => true,
        Expr::Opaque { kind, .. } => matches!(
            kind.as_str(),
            "$elemMatch"
                | "regex"
                | "$size"
                | "$type"
                | "$mod"
                | "$geoWithin"
                | "$geoIntersects"
                | "$near"
                | "$nearSphere"
        ),
        Expr::In { vals, .. } => !vals.iter().any(|v| matches!(v, Bson::Null)),
        Expr::Not(child) => {
            if child.path() != path {
                return false;
            }
            match &**child {
                Expr::Cmp { op: "$eq", val, .. } => matches!(val, Bson::Null),
                Expr::In { vals, .. } => vals.iter().any(|v| matches!(v, Bson::Null)),
                _ => false,
            }
        }
        _ => false,
    }
}

/// `expression::isSubsetOf(lhs, rhs)`: `lhs` is the query, `rhs` the index
/// filter.
fn is_subset_of(lhs: &Expr, rhs: &Expr) -> bool {
    if lhs.equivalent(rhs) {
        return true;
    }
    if let Expr::Or(kids) = rhs {
        if kids.iter().any(|k| is_subset_of(lhs, k)) {
            return true;
        }
        // Falls through: the query may be an `$or` that needs its own pass.
    }
    if let Expr::And(kids) = rhs {
        return kids.iter().all(|k| is_subset_of(lhs, k));
    }
    if let Expr::And(kids) = lhs {
        return kids.iter().any(|k| is_subset_of(k, rhs));
    }
    if let Expr::Or(kids) = lhs {
        return kids.iter().all(|k| is_subset_of(k, rhs));
    }
    if is_comparison(rhs) {
        return subset_of_cmp(lhs, rhs);
    }
    match rhs {
        Expr::Exists { .. } => subset_of_exists(lhs, rhs),
        Expr::In { .. } => subset_of_in(lhs, rhs),
        _ => false,
    }
}

/// True if every document `query` matches is in a partial index whose filter
/// is `partial`, as far as mongod's `isSubsetOf` proves it.
pub fn query_implies_partial(query: &Document, partial: &Document) -> bool {
    is_subset_of(&build(query), &build(partial))
}

#[cfg(test)]
mod tests {
    use super::query_implies_partial as implies;
    use bson::doc;

    #[test]
    fn in_implies_a_bound_when_every_value_does() {
        let p = doc! {"y": {"$gt": 0}};
        assert!(implies(&doc! {"y": {"$in": [1, 2]}, "z": 1}, &p));
        assert!(!implies(&doc! {"y": {"$in": [0, 1]}}, &p));
        assert!(!implies(&doc! {"y": {"$in": [1, bson::Bson::Null]}}, &p));
    }

    #[test]
    fn all_implies_a_bound_when_any_value_does() {
        let p = doc! {"y": {"$gt": 0}};
        assert!(implies(&doc! {"y": {"$all": [1, 2]}}, &p));
        assert!(implies(&doc! {"y": {"$all": [0, 2]}}, &p));
        assert!(!implies(&doc! {"y": {"$all": [0, -1]}}, &p));
    }

    #[test]
    fn or_needs_every_clause_and_a_partial_or_any_branch() {
        let p = doc! {"y": {"$gt": 0}};
        assert!(implies(&doc! {"$or": [{"y": 1}, {"y": 2}]}, &p));
        assert!(!implies(&doc! {"$or": [{"y": 1}, {"y": 0}]}, &p));
        let po = doc! {"$or": [{"y": 1}, {"y": 2}]};
        assert!(implies(&doc! {"y": 2}, &po));
        // mongod rewrites an `$or` of equalities to an `$in` first, so the two
        // are the same filter.
        assert!(implies(&doc! {"y": {"$in": [1, 2]}}, &po));
        assert!(!implies(&doc! {"y": {"$in": [1, 3]}}, &po));
    }

    #[test]
    fn in_partial_is_implied_by_an_equality_in_it() {
        let p = doc! {"y": {"$in": [1, 2]}};
        assert!(implies(&doc! {"y": 2}, &p));
        assert!(!implies(&doc! {"y": 3}, &p));
        assert!(implies(&doc! {"y": {"$in": [2, 1]}}, &p));
    }
}
