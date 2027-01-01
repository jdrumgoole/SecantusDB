//! `subquery_push_qual` (`allpaths.c`) for a statement that is run: a
//! condition of the query on one FROM-subquery alone moves into the
//! subquery, where its scans can use it.
//!
//! It is for the subqueries `pull_up_subqueries` leaves whole -- a view, one
//! with GROUP BY, DISTINCT, a window function or a UNION, one with a
//! volatile output -- which are otherwise computed in full for a query that
//! wants one row of them. The conditions are the WHERE's, for an item no
//! outer join null-extends, and a join's own, for an item on a side that
//! join does not preserve (`distribute_qual_to_rels`).
//!
//! `subquery_is_pushdown_safe` and `check_output_expressions` say which:
//! none into a LIMIT, an EXCEPT or GROUPING SETS; none that reads an output
//! which is volatile, returns a set, is not in every window's PARTITION BY
//! or not in the DISTINCT ON; none that holds a subquery or a volatile call.
//! In a grouped subquery PostgreSQL puts the condition in HAVING, and one
//! that reads no aggregate goes on to WHERE (`subquery_planner`). Left out,
//! though PostgreSQL pushes them, are a condition on an aggregate, which
//! saves no scan, anything into a `security_barrier` view, and what the
//! names here cannot settle: a set operation's column that is not a table's
//! column of one type in every arm, a subquery with a WITH.

use super::prepjointree::{
    conjoined, is_movable, items_of, resolved_literal, star_of, Item, Scope,
};
use super::subquery_pullup::{and_args, and_of, string_fields, string_node};
use super::*;
use pg_query::protobuf::{ColumnRef, JoinType, Node, SelectStmt, SetOperation};

/// The relation name of a reference to an output by its position, in a
/// condition on its way into the subquery's arms. No SQL name holds it.
const OUTPUT: &str = "\u{0}output";

/// `s` with each condition that can be moved into a FROM-subquery there, or
/// `None` when there is none.
pub(super) fn push_down(
    s: &SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<SelectStmt> {
    if s.op != SetOperation::SetopNone as i32
        || s.with_clause.is_some()
        || !s.values_lists.is_empty()
        || rls::active()
    {
        return None;
    }
    let items = items_of(&s.from_clause, true)?;
    let mut push = Push {
        items: &items,
        bodies: items.iter().map(|_| None).collect(),
        lookup,
        params,
    };
    let mut out = s.clone();
    let strict = |q: &Node, item: &str| {
        let owner = |column: &str| {
            let mut of = items.iter().filter(|i| {
                i.columns(lookup, params)
                    .is_some_and(|c| c.iter().any(|n| n == column))
            });
            of.next().map(|i| i.name.clone())
        };
        let type_of = |n: &Node| optype::type_in_statement(s, n, lookup);
        nonnullable::strict_aliases(q, &owner, &type_of, lookup, None)
            .iter()
            .any(|a| a == item)
    };
    push.quals(&mut out.where_clause, &|i| !i.nullable, &strict);
    for (i, n) in out.from_clause.iter_mut().enumerate() {
        push.join(n, vec![i]);
    }
    let bodies = push.bodies;
    let mut any = false;
    for (item, body) in items.iter().zip(bodies) {
        let Some(body) = body else {
            continue;
        };
        // A volatile call runs as the subquery is planned, which must then
        // be sure to happen once (`prepjointree::plan`).
        if from_calls_volatile(s) && !prune_outputs::body_plans(&body, lookup, params) {
            return None;
        }
        let Some(N::RangeSubselect(rs)) =
            super::prepjointree::slot_at(&mut out.from_clause, &item.path)?
                .node
                .as_mut()
        else {
            return None;
        };
        rs.subquery = Some(Box::new(Node {
            node: Some(N::SelectStmt(Box::new(body))),
        }));
        any = true;
    }
    any.then_some(out)
}

struct Push<'a> {
    items: &'a [Item<'a>],
    /// Each item's subquery once something is in it.
    bodies: Vec<Option<SelectStmt>>,
    lookup: &'a dyn Fn(&str) -> Option<TableDef>,
    params: &'a [Bson],
}

impl Push<'_> {
    /// Move what can be moved of the conditions `quals` into the items
    /// `reaches` names. One that is `strict` in another item goes into it
    /// too, and stays where it is: of an outer join's nullable side, it
    /// turns away the NULL-extended row a row left out there makes, which
    /// is what makes the join an inner one (`reduce_outer_joins`).
    fn quals(
        &mut self,
        quals: &mut Option<Box<Node>>,
        reaches: &dyn Fn(&Item<'_>) -> bool,
        strict: &dyn Fn(&Node, &str) -> bool,
    ) {
        let Some(all) = quals.as_deref() else {
            return;
        };
        let mut args = Vec::new();
        and_args(all.clone(), &mut args);
        let before = args.len();
        args.retain(|q| self.qual(q, reaches, strict).is_none());
        if args.len() < before {
            *quals = (!args.is_empty()).then(|| Box::new(and_of(args)));
        }
    }

    /// The conditions of each join under `n`, the FROM node at `path`.
    fn join(&mut self, n: &mut Node, path: Vec<usize>) {
        let Some(N::JoinExpr(j)) = n.node.as_mut() else {
            return;
        };
        let sides = match JoinType::try_from(j.jointype) {
            Ok(JoinType::JoinInner) => [true, true],
            Ok(JoinType::JoinLeft) => [false, true],
            Ok(JoinType::JoinRight) => [true, false],
            _ => [false, false],
        };
        for (side, n) in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
            .into_iter()
            .enumerate()
        {
            let Some(n) = n else {
                continue;
            };
            let mut below = path.clone();
            below.push(side);
            if sides[side] {
                let kept = n.clone();
                let reaches = |i: &Item<'_>| {
                    i.path
                        .strip_prefix(below.as_slice())
                        .is_some_and(|rest| !null_extended(&kept, rest))
                };
                self.quals(&mut j.quals, &reaches, &|_, _| false);
            }
            self.join(n, below);
        }
    }

    /// Move the condition `q` into the one item it reads, or `None`.
    fn qual(
        &mut self,
        q: &Node,
        reaches: &dyn Fn(&Item<'_>) -> bool,
        strict: &dyn Fn(&Node, &str) -> bool,
    ) -> Option<()> {
        if !is_movable(q) || correlated::has_correlated_call(q) || has_aggregate_call(q) {
            return None;
        }
        let mut at: Option<usize> = None;
        let written = q;
        let mut q = q.clone();
        let mut ok = true;
        walk_expr(&mut q, &mut |x| {
            if let Some(N::ColumnRef(c)) = x.node.as_mut() {
                match self.output(c) {
                    Some((item, column)) if at.is_none_or(|a| a == item) => {
                        at = Some(item);
                        c.fields = vec![string_node(OUTPUT), string_node(&column.to_string())];
                    }
                    _ => ok = false,
                }
            }
            Ok(())
        })
        .ok()?;
        let at = at.filter(|_| ok)?;
        let item = self.items.get(at)?;
        let moves = reaches(item);
        if !moves && !strict(written, &item.name) {
            return None;
        }
        let Some(N::RangeSubselect(rs)) = item.node.node.as_ref() else {
            return None;
        };
        let alias = rs.alias.as_ref()?;
        if expanded_view_is_barrier(&alias.aliasname) {
            return None;
        }
        let Some(N::SelectStmt(body)) = rs.subquery.as_deref()?.node.as_ref() else {
            return None;
        };
        let body = self.bodies[at].as_ref().unwrap_or(body);
        let pushed = into(body, &q, &mut Vec::new(), self.lookup, self.params)?;
        self.bodies[at] = Some(pushed);
        moves.then_some(())
    }

    /// The item `c` reads and its column's position, when the item is a
    /// subquery.
    fn output(&self, c: &ColumnRef) -> Option<(usize, usize)> {
        let parts = string_fields(c)?;
        let in_item = |i: &Item<'_>, col: &str| -> Option<Option<usize>> {
            let columns = i.columns(self.lookup, self.params)?;
            let mut hits = columns.iter().enumerate().filter(|(_, n)| *n == col);
            let first = hits.next().map(|(at, _)| at);
            // An ambiguous name is the written query's to refuse.
            hits.next().is_none().then_some(first)
        };
        let (item, column) = match parts.as_slice() {
            [col] => {
                let mut found = None;
                for (at, i) in self.items.iter().enumerate() {
                    if let Some(column) = in_item(i, col)? {
                        if found.is_some() {
                            return None;
                        }
                        found = Some((at, column));
                    }
                }
                found?
            }
            [rel, col] => {
                let at = self.items.iter().position(|i| i.name == *rel)?;
                (at, in_item(&self.items[at], col)??)
            }
            _ => return None,
        };
        matches!(
            self.items[item].node.node.as_ref(),
            Some(N::RangeSubselect(_))
        )
        .then_some((item, column))
    }
}

/// Is the item at `path` under `n` on the nullable side of a join there?
fn null_extended(n: &Node, path: &[usize]) -> bool {
    let (Some(N::JoinExpr(j)), Some((side, rest))) = (n.node.as_ref(), path.split_first()) else {
        return false;
    };
    let by_this = match JoinType::try_from(j.jointype) {
        Ok(JoinType::JoinInner) => false,
        Ok(JoinType::JoinLeft) => *side == 1,
        Ok(JoinType::JoinRight) => *side == 0,
        _ => true,
    };
    let below = if *side == 0 { &j.larg } else { &j.rarg };
    by_this || below.as_deref().is_none_or(|n| null_extended(n, rest))
}

fn has_aggregate_call(n: &Node) -> bool {
    has_aggregate(&SelectStmt {
        target_list: vec![Node {
            node: Some(N::ResTarget(Box::new(pg_query::protobuf::ResTarget {
                val: Some(Box::new(n.clone())),
                ..Default::default()
            }))),
        }],
        ..Default::default()
    })
}

/// A table's column as an output: its type and collation, by the output's
/// position, which a set operation's arms must agree on
/// (`compare_tlist_datatypes`).
type ColumnTypes = Vec<(usize, (String, Option<Bson>))>;

/// `body` with the condition `q`, over [`OUTPUT`]s, in it.
fn into(
    body: &SelectStmt,
    q: &Node,
    types: &mut ColumnTypes,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<SelectStmt> {
    if body.limit_count.is_some()
        || body.limit_offset.is_some()
        || body.with_clause.is_some()
        || body.into_clause.is_some()
        || !body.values_lists.is_empty()
        || !body.locking_clause.is_empty()
        || materialized_cte(body).is_some()
    {
        return None;
    }
    let mut out = body.clone();
    match SetOperation::try_from(body.op).ok()? {
        SetOperation::SetopNone => {}
        SetOperation::SetopUnion | SetOperation::SetopIntersect => {
            for arm in [&mut out.larg, &mut out.rarg] {
                let arm = arm.as_deref_mut()?;
                // The first arm's columns settle the types.
                if arm.op == SetOperation::SetopNone as i32 {
                    agree(arm, q, types, lookup, params)?;
                }
                *arm = into(arm, q, types, lookup, params)?;
            }
            return Some(out);
        }
        _ => return None,
    }
    if body.from_clause.is_empty() {
        return None;
    }
    let grouped = !body.group_clause.is_empty();
    // One row whatever its WHERE keeps.
    if !grouped && (body.having_clause.is_some() || has_aggregate(body)) {
        return None;
    }
    if body
        .group_clause
        .iter()
        .any(|g| matches!(g.node.as_ref(), Some(N::GroupingSet(_))))
    {
        return None;
    }
    let outputs = outputs(body, lookup, params)?;
    let mut q = q.clone();
    let mut ok = true;
    walk_expr(&mut q, &mut |x| {
        if let Some(i) = output_position(x) {
            match outputs.get(i).cloned().flatten() {
                Some(e) => *x = e,
                None => ok = false,
            }
        }
        Ok(())
    })
    .ok()?;
    if !ok {
        return None;
    }
    let own = out.where_clause.take().map(|w| *w);
    out.where_clause = Some(Box::new(match own {
        Some(_) => conjoined(own, q),
        None => q,
    }));
    Some(out)
}

fn output_position(n: &Node) -> Option<usize> {
    let Some(N::ColumnRef(c)) = n.node.as_ref() else {
        return None;
    };
    match string_fields(c)?.as_slice() {
        [rel, at] if rel == OUTPUT => at.parse().ok(),
        _ => None,
    }
}

/// Note the type of each output of `arm` that `q` reads, or `None` when one
/// is not a table's column, or not of the type the other arms have.
fn agree(
    arm: &SelectStmt,
    q: &Node,
    types: &mut ColumnTypes,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<()> {
    let items = items_of(&arm.from_clause, true)?;
    let outputs = outputs(arm, lookup, params)?;
    let mut read = Vec::new();
    let mut copy = q.clone();
    walk_expr(&mut copy, &mut |n| {
        read.extend(output_position(n));
        Ok(())
    })
    .ok()?;
    for at in read {
        let Some(N::ColumnRef(c)) = outputs.get(at)?.as_ref()?.node.as_ref() else {
            return None;
        };
        let parts = string_fields(c)?;
        let [rel, col] = parts.as_slice() else {
            return None;
        };
        let item = items.iter().find(|i| i.name == *rel)?;
        let Some(N::RangeVar(table)) = item.node.node.as_ref() else {
            return None;
        };
        // The column by its place: an alias may have renamed it.
        let place = item
            .columns(lookup, params)?
            .iter()
            .position(|n| n == col)?;
        let def = lookup(&relation_name(table))?;
        let column = def.columns.get(place)?;
        let ty = match column.extra.get_str("domain_type") {
            Ok(domain) => domain.to_string(),
            Err(_) => column.pg_type.clone(),
        };
        let found = (ty, column.extra.get("collation").cloned());
        match types.iter().find(|(i, _)| *i == at) {
            Some((_, t)) if *t != found => return None,
            Some(_) => {}
            None => types.push((at, found)),
        }
    }
    Some(())
}

/// The expression of each output of `body` a condition may be moved past,
/// its columns qualified (`check_output_expressions`).
fn outputs(
    body: &SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<Vec<Option<Node>>> {
    let items = items_of(&body.from_clause, false)?;
    let scope = Scope {
        items: &items,
        named: &|n| n.to_string(),
        lookup,
        params,
    };
    let windows = partitions(body, &scope)?;
    let distinct_on: Option<Vec<Option<Node>>> = match body.distinct_clause.as_slice() {
        // A plain DISTINCT is a list of one empty node.
        [] => None,
        [n] if n.node.is_none() => None,
        on => Some(on.iter().map(|n| scope.qualified(n)).collect()),
    };
    let listed =
        |e: &Node, list: &[Option<Node>]| list.iter().flatten().any(|n| same_expression(n, e));
    let safe = |e: Node| -> Option<Node> {
        let keeps = windows.iter().all(|p| listed(&e, p))
            && distinct_on.as_ref().is_none_or(|on| listed(&e, on));
        keeps.then_some(e)
    };
    let mut out = Vec::new();
    for t in &body.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_ref() else {
            return None;
        };
        let val = rt.val.as_deref()?;
        if let Some(rel) = star_of(val) {
            // A merging join's star is not its items' columns in order.
            items_of(&body.from_clause, true)?;
            for i in items.iter().filter(|i| rel.is_none_or(|r| r == i.name)) {
                for c in i.columns(lookup, params)? {
                    out.push(safe(super::prepjointree::column_node(&i.name, c)));
                }
            }
            continue;
        }
        let movable = is_movable(val)
            && !correlated::has_correlated_call(val)
            && !node_has_window(Some(val))
            && !has_aggregate_call(val);
        out.push(
            movable
                .then(|| scope.qualified(val))
                .flatten()
                .and_then(resolved_literal)
                .and_then(safe),
        );
    }
    Some(out)
}

/// The PARTITION BY of each window of `body`, `None` for an item that
/// cannot be told; `None` in all when a window refers to another.
fn partitions(body: &SelectStmt, scope: &Scope<'_>) -> Option<Vec<Vec<Option<Node>>>> {
    let mut out = Vec::new();
    let mut ok = true;
    let mut add = |w: &pg_query::protobuf::WindowDef| {
        if !w.refname.is_empty() {
            return false;
        }
        out.push(
            w.partition_clause
                .iter()
                .map(|p| scope.qualified(p))
                .collect(),
        );
        true
    };
    for w in &body.window_clause {
        let Some(N::WindowDef(w)) = w.node.as_ref() else {
            return None;
        };
        ok &= add(w);
    }
    let sorts = body.sort_clause.iter().map(|n| match n.node.as_ref() {
        Some(N::SortBy(s)) => s.node.as_deref().unwrap_or(n),
        _ => n,
    });
    let targets = body.target_list.iter().map(|n| match n.node.as_ref() {
        Some(N::ResTarget(t)) => t.val.as_deref().unwrap_or(n),
        _ => n,
    });
    for n in targets.chain(sorts) {
        let mut copy = n.clone();
        walk_expr(&mut copy, &mut |n| {
            if let Some(N::FuncCall(f)) = n.node.as_ref() {
                if let Some(w) = f.over.as_deref() {
                    // `OVER w` is one of the window clause's.
                    ok &= !w.name.is_empty() || add(w);
                }
            }
            Ok(())
        })
        .ok()?;
    }
    ok.then_some(out)
}

/// Is the FROM subquery under `alias` a `security_barrier` view's?
fn expanded_view_is_barrier(alias: &str) -> bool {
    expanded_view_name(alias).is_some_and(|v| is_security_barrier_view(&v))
}
