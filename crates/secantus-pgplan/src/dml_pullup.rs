//! `pull_up_subqueries` of a one-row constant FROM subquery in an
//! EXPLAINed UPDATE ... FROM or DELETE ... USING (RP-435): `delete from k
//! using (select 50 as a) t where k.a = t.a` plans as `delete from k where
//! k.a = 50` -- the subquery becomes an RTE_RESULT and its columns its
//! constants, so the target's key is an Index Cond.
//!
//! Only a subquery whose targets are all named constants (no FROM, WHERE,
//! GROUP BY, set operation, LIMIT ...) is pulled up, and only when every
//! reference to it is qualified by its alias.

use super::*;
use pg_query::protobuf::Node;

/// A one-row constant subquery's columns, by its alias.
type ConstantColumns = (String, Vec<(String, Node)>);

/// A one-row constant subquery's `(alias, [(column, constant)])`, and its
/// WHERE when it has one. With `unnamed`, a target without a name is
/// allowed: it is `?column?` to the parent, which no reference here
/// rewrites, so its name is left empty. With `qualified`, a WHERE of
/// constants only is allowed (RP-1161): `pull_up_simple_subquery` takes a
/// subquery's quals into the parent's, where a constant one folds (`where
/// false` is the parent's `One-Time Filter: false`).
fn constant_subquery(
    n: &Node,
    unnamed: bool,
    qualified: bool,
) -> Option<(ConstantColumns, Option<Node>)> {
    let Some(N::RangeSubselect(r)) = n.node.as_ref() else {
        return None;
    };
    if r.lateral {
        return None;
    }
    let alias = r.alias.as_ref()?;
    if !alias.colnames.is_empty() {
        return None;
    }
    let Some(N::SelectStmt(s)) = r.subquery.as_deref()?.node.as_ref() else {
        return None;
    };
    if !s.from_clause.is_empty()
        || s.where_clause
            .as_deref()
            .is_some_and(|w| !qualified || !constant_qual(w))
        || s.having_clause.is_some()
        || !s.group_clause.is_empty()
        || !s.distinct_clause.is_empty()
        || !s.sort_clause.is_empty()
        || s.limit_count.is_some()
        || s.limit_offset.is_some()
        || s.with_clause.is_some()
        || !s.values_lists.is_empty()
        || s.op != pg_query::protobuf::SetOperation::SetopNone as i32
    {
        return None;
    }
    let mut cols = Vec::new();
    for t in &s.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_ref() else {
            return None;
        };
        let v = rt.val.as_deref()?;
        // A literal, or a literal cast: a Const after planning.
        let constant = match v.node.as_ref()? {
            N::AConst(c) => !c.isnull,
            N::TypeCast(tc) => matches!(
                tc.arg.as_deref().and_then(|a| a.node.as_ref()),
                Some(N::AConst(c)) if !c.isnull
            ),
            _ => false,
        };
        // An unnamed or untyped string literal keeps its own type rules.
        let untyped_string = matches!(
            v.node.as_ref(),
            Some(N::AConst(c)) if matches!(c.val, Some(pg_query::protobuf::a_const::Val::Sval(_)))
        );
        if !constant || untyped_string || (rt.name.is_empty() && !unnamed) {
            return None;
        }
        if !rt.name.is_empty() && cols.iter().any(|(c, _): &(String, Node)| *c == rt.name) {
            return None;
        }
        cols.push((rt.name.clone(), v.clone()));
    }
    Some((
        (alias.aliasname.clone(), cols),
        s.where_clause.as_deref().cloned(),
    ))
}

/// A qual of constants only: literals and casts of them under AND / OR /
/// NOT, a built-in comparison or arithmetic operator, `IS [NOT] NULL` or
/// `IS [NOT] TRUE` .... No column, function, sublink or user operator,
/// so nothing volatile and nothing that reads a row (a FROM-less
/// subquery's WHERE reads no column of its own).
fn constant_qual(n: &Node) -> bool {
    let operand = |o: &Option<Box<Node>>| o.as_deref().is_none_or(constant_qual);
    match n.node.as_ref() {
        Some(N::AConst(_)) => true,
        Some(N::TypeCast(tc)) => tc.arg.as_deref().is_some_and(constant_qual),
        Some(N::BoolExpr(b)) => b.args.iter().all(constant_qual),
        Some(N::NullTest(t)) => t.arg.as_deref().is_some_and(constant_qual),
        Some(N::BooleanTest(t)) => t.arg.as_deref().is_some_and(constant_qual),
        Some(N::AExpr(e)) => {
            let builtin = matches!(
                e.name.as_slice(),
                [Node { node: Some(N::String(op)) }]
                    if ["=", "<>", "!=", "<", ">", "<=", ">=", "+", "-", "*", "/"]
                        .contains(&op.sval.as_str())
            );
            e.kind == pg_query::protobuf::AExprKind::AexprOp as i32
                && builtin
                && operand(&e.lexpr)
                && operand(&e.rexpr)
        }
        _ => false,
    }
}

/// Substitute the subquery's columns in `nodes`; false when a reference
/// to it is not one of them (or a star, or inside a subquery). With
/// `bare`, the subquery is the query's only FROM item, so a bare name of
/// one of its columns is that column too (RP-2132).
fn substitute(
    nodes: &mut [&mut Node],
    alias: &str,
    cols: &[(String, Node)],
    bare: bool,
) -> Result<bool> {
    let mut ok = true;
    for n in nodes.iter_mut() {
        walk_expr(n, &mut |x| {
            match x.node.as_ref() {
                Some(N::SubLink(_)) => ok = false,
                Some(N::ColumnRef(c)) => {
                    let parts: Vec<Option<&str>> = c
                        .fields
                        .iter()
                        .map(|f| match f.node.as_ref() {
                            Some(N::String(s)) => Some(s.sval.as_str()),
                            _ => None,
                        })
                        .collect();
                    match parts.as_slice() {
                        [Some(rel), col] if *rel == alias => {
                            match col.and_then(|col| {
                                cols.iter().find(|(c, _)| !c.is_empty() && c == col)
                            }) {
                                Some((_, v)) => *x = v.clone(),
                                None => ok = false,
                            }
                        }
                        // A bare name one of its columns has.
                        [Some(col)] if cols.iter().any(|(c, _)| c == col) => {
                            match cols.iter().find(|(c, _)| bare && !c.is_empty() && c == col) {
                                Some((_, v)) => *x = v.clone(),
                                None => ok = false,
                            }
                        }
                        // `*`: the subquery's columns are in it.
                        [None] => ok = false,
                        _ => {}
                    }
                }
                _ => {}
            }
            Ok(())
        })?;
    }
    Ok(ok)
}

pub(crate) fn pull_up_constant_subqueries(query: &mut N) -> Result<()> {
    let (from, has_returning) = match query {
        N::UpdateStmt(u) if u.with_clause.is_none() => {
            (&u.from_clause, !u.returning_list.is_empty())
        }
        N::DeleteStmt(d) if d.with_clause.is_none() => {
            (&d.using_clause, !d.returning_list.is_empty())
        }
        _ => return Ok(()),
    };
    if from.len() != 1 || has_returning {
        return Ok(());
    }
    let Some(((alias, cols), None)) = constant_subquery(&from[0], false, false) else {
        return Ok(());
    };
    let mut copy = query.clone();
    let ok = match &mut copy {
        N::UpdateStmt(u) => {
            let mut nodes: Vec<&mut Node> = u.target_list.iter_mut().collect();
            if let Some(w) = u.where_clause.as_deref_mut() {
                nodes.push(w);
            }
            let ok = substitute(&mut nodes, &alias, &cols, false)?;
            u.from_clause.clear();
            ok
        }
        N::DeleteStmt(d) => {
            let mut nodes: Vec<&mut Node> = Vec::new();
            if let Some(w) = d.where_clause.as_deref_mut() {
                nodes.push(w);
            }
            let ok = substitute(&mut nodes, &alias, &cols, false)?;
            d.using_clause.clear();
            ok
        }
        _ => false,
    };
    if ok {
        *query = copy;
    }
    Ok(())
}

/// A FROM item with its one-row constant subqueries taken out: each one
/// in the FROM list, or an arm of an inner join reached through inner
/// joins only, is gone (`remove_useless_result_rtes`), and that join's ON
/// is a WHERE conjunct now. `None`: the item was one itself.
fn strip_constant_items(
    item: &Node,
    removed: &mut Vec<ConstantColumns>,
    quals: &mut Vec<Node>,
) -> Option<Node> {
    if let Some((c, qual)) = constant_subquery(item, true, true) {
        removed.push(c);
        // Its WHERE is the parent's now.
        quals.extend(qual);
        return None;
    }
    let Some(N::JoinExpr(j)) = item.node.as_ref() else {
        return Some(item.clone());
    };
    // A join alias, USING or NATURAL names the arms' columns itself.
    if j.jointype != pg_query::protobuf::JoinType::JoinInner as i32
        || j.is_natural
        || !j.using_clause.is_empty()
        || j.join_using_alias.is_some()
        || j.alias.is_some()
    {
        return Some(item.clone());
    }
    let (Some(l), Some(r)) = (j.larg.as_deref(), j.rarg.as_deref()) else {
        return Some(item.clone());
    };
    let (before, held) = (removed.len(), quals.len());
    let l = strip_constant_items(l, removed, quals);
    let r = strip_constant_items(r, removed, quals);
    match (l, r) {
        (Some(l), Some(r)) => {
            let mut j = j.clone();
            j.larg = Some(Box::new(l));
            j.rarg = Some(Box::new(r));
            Some(Node {
                node: Some(N::JoinExpr(j)),
            })
        }
        (Some(side), None) | (None, Some(side)) => {
            if let Some(q) = j.quals.as_deref() {
                quals.insert(held, q.clone());
            }
            Some(side)
        }
        (None, None) => {
            removed.truncate(before);
            quals.truncate(held);
            Some(item.clone())
        }
    }
}

/// `pull_up_subqueries` of the one-row constant subqueries in an
/// EXPLAINed SELECT's FROM (RP-1107): `select e.b, count(*) from e,
/// (select 1) x group by e.b` plans as `... from e group by e.b`. Each
/// becomes an RTE_RESULT, its columns its constants, and
/// `remove_useless_result_rtes` takes it out of the join tree; it stays in
/// the range table, which the caller says by planning the result with
/// [`crate::join_removal::with_joins_removed`] (the keys print qualified).
///
/// Only when every reference to one is a qualified name of one of its
/// columns outside GROUP BY, ORDER BY and DISTINCT ON (where a constant
/// would read as a column position), or a `*` written as its constants
/// beside the other items' stars, and at least one other FROM item is
/// left -- or it is the only one (RP-2132): `select * from (select 1 as
/// a, 2 as b) s` is `select 1 as a, 2 as b`, a `Result`, its bare column
/// names its constants too. A WHERE of constants in it is the parent's
/// (RP-1161). `None` leaves the statement as written.
pub(crate) fn pull_up_select_constant_subqueries(query: &N) -> Option<N> {
    let N::SelectStmt(s) = query else {
        return None;
    };
    if s.op != pg_query::protobuf::SetOperation::SetopNone as i32
        || s.with_clause.is_some()
        || s.into_clause.is_some()
        || !s.locking_clause.is_empty()
        || !s.window_clause.is_empty()
        || !s.values_lists.is_empty()
    {
        return None;
    }
    let (mut removed, mut quals) = (Vec::new(), Vec::new());
    let from: Vec<Node> = s
        .from_clause
        .iter()
        .filter_map(|item| strip_constant_items(item, &mut removed, &mut quals))
        .collect();
    // Alone in the FROM, it leaves no FROM item (RP-2132). A WHERE of its
    // own that folds to false makes the relation dummy (`rows=0`), where a
    // FROM-less query's is a one-time filter over its one row: as written.
    let alone = from.is_empty();
    if removed.is_empty() || (alone && (removed.len() != 1 || !quals.is_empty())) {
        return None;
    }
    let mut copy = s.clone();
    copy.from_clause = from;
    // A `*` over it is its columns' constants among the other items'
    // stars (RP-1161), as `expandRTE` wrote it before the pull-up.
    copy.target_list = expand_stars(&s.target_list, &s.from_clause, &removed)?;
    // A bare column reference in the output keeps its name.
    for t in &mut copy.target_list {
        if let Some(N::ResTarget(rt)) = t.node.as_mut() {
            if rt.name.is_empty() {
                if let Some(N::ColumnRef(c)) = rt.val.as_deref().and_then(|v| v.node.as_ref()) {
                    if let Some(Some(N::String(last))) = c.fields.last().map(|f| f.node.as_ref()) {
                        rt.name = last.sval.clone();
                    }
                }
            }
        }
    }
    if let Some(w) = copy.where_clause.take() {
        quals.push(*w);
    }
    copy.where_clause = match quals.len() {
        0 => None,
        1 => quals.pop().map(Box::new),
        _ => Some(Box::new(Node {
            node: Some(N::BoolExpr(Box::new(pg_query::protobuf::BoolExpr {
                xpr: None,
                boolop: pg_query::protobuf::BoolExprType::AndExpr as i32,
                args: quals,
                location: -1,
            }))),
        })),
    };
    for (alias, cols) in &removed {
        // Another item's ON, or a key clause, that reads it: as written.
        let mut keyed: Vec<Node> = copy
            .group_clause
            .iter()
            .chain(&copy.sort_clause)
            .chain(&copy.distinct_clause)
            .cloned()
            .collect();
        for item in &copy.from_clause {
            join_quals(item, &mut keyed);
        }
        let before = keyed.clone();
        let mut nodes: Vec<&mut Node> = keyed.iter_mut().collect();
        if !substitute(&mut nodes, alias, cols, alone).ok()? || keyed != before {
            return None;
        }
        // A grouped query that reads it outside an aggregate is refused
        // (42803), which its constant would hide: as written.
        if !copy.group_clause.is_empty()
            || copy.having_clause.is_some()
            || distinct_query::has_aggregate(&copy)
        {
            let mut outside: Vec<Node> = copy.target_list.clone();
            outside.extend(copy.having_clause.as_deref().cloned());
            for n in &mut outside {
                walk_expr(n, &mut |x| {
                    if matches!(x.node.as_ref(), Some(N::FuncCall(f))
                        if f.over.is_none() && is_aggregate_call(f))
                    {
                        x.node = None;
                    }
                    Ok(())
                })
                .ok()?;
            }
            let before = outside.clone();
            let mut nodes: Vec<&mut Node> = outside.iter_mut().collect();
            if !substitute(&mut nodes, alias, cols, alone).ok()? || outside != before {
                return None;
            }
        }
        let mut nodes: Vec<&mut Node> = copy.target_list.iter_mut().collect();
        if let Some(w) = copy.where_clause.as_deref_mut() {
            nodes.push(w);
        }
        if let Some(h) = copy.having_clause.as_deref_mut() {
            nodes.push(h);
        }
        if !substitute(&mut nodes, alias, cols, alone).ok()? {
            return None;
        }
        // With no FROM item left, a column reference still there names
        // nothing (a whole-row `s`, a name it has not): as written.
        if alone {
            let mut column = false;
            let mut rest: Vec<Node> = copy.target_list.clone();
            rest.extend(copy.where_clause.as_deref().cloned());
            rest.extend(copy.having_clause.as_deref().cloned());
            for n in &mut rest {
                walk_expr(n, &mut |x| {
                    column |= matches!(x.node.as_ref(), Some(N::ColumnRef(_)));
                    Ok(())
                })
                .ok()?;
            }
            if column {
                return None;
            }
        }
        // A reference in a node the walk does not descend into would be
        // left naming a relation no longer in the FROM: anything still
        // spelling the alias (a string constant of that text included)
        // leaves the statement as written.
        let spelled = format!("sval: {alias:?}");
        let rest = format!(
            "{:?}{:?}{:?}{:?}",
            copy.target_list, copy.where_clause, copy.having_clause, copy.from_clause
        );
        if rest.contains(&spelled) {
            return None;
        }
    }
    Some(N::SelectStmt(copy))
}

/// [`pull_up_select_constant_subqueries`] of a statement whose one CTE,
/// read once and inlined (`inline_cte`), is its only FROM item (RP-2132):
/// `with c as (select 1 as a) select * from c` is the subquery the CTE
/// becomes, pulled up, a `Result`. `None` for any other.
pub(crate) fn pull_up_lone_inlined_cte(query: &N) -> Option<N> {
    let N::SelectStmt(s) = query else {
        return None;
    };
    let with = s.with_clause.as_ref()?;
    let [Node {
        node: Some(N::RangeVar(rv)),
    }] = s.from_clause.as_slice()
    else {
        return None;
    };
    if with.ctes.len() != 1 || !rv.schemaname.is_empty() || rv.alias.is_some() {
        return None;
    }
    let ctes = join_removal::statement_ctes(s);
    let [(cte, 1)] = ctes.as_slice() else {
        return None;
    };
    if cte.ctename != rv.relname {
        return None;
    }
    join_removal::inlined_cte(cte, 1, with.recursive)?;
    let defs = cte_defs(with).ok()?;
    let mut bare = (**s).clone();
    bare.with_clause = None;
    let flat = N::SelectStmt(Box::new(substitute_ctes(&bare, &defs)));
    let pulled = pull_up_select_constant_subqueries(&flat)?;
    matches!(&pulled, N::SelectStmt(p) if p.from_clause.is_empty()).then_some(pulled)
}

/// A star's or a qualified star's column reference, `None` for any other.
fn star_fields(n: &Node) -> Option<Vec<Option<&str>>> {
    let Some(N::ResTarget(rt)) = n.node.as_ref() else {
        return None;
    };
    let Some(N::ColumnRef(c)) = rt.val.as_deref().and_then(|v| v.node.as_ref()) else {
        return None;
    };
    if !matches!(
        c.fields.last().and_then(|f| f.node.as_ref()),
        Some(N::AStar(_))
    ) {
        return None;
    }
    c.fields[..c.fields.len() - 1]
        .iter()
        .map(|f| match f.node.as_ref() {
            Some(N::String(s)) => Some(Some(s.sval.as_str())),
            _ => None,
        })
        .collect()
}

/// A target of `value` under `name` (unnamed: `?column?`).
fn res_target(name: &str, value: Node) -> Node {
    Node {
        node: Some(N::ResTarget(Box::new(pg_query::protobuf::ResTarget {
            name: name.to_string(),
            val: Some(Box::new(value)),
            location: -1,
            ..Default::default()
        }))),
    }
}

/// `rel.*` as a target.
fn qualified_star(rel: &[&str]) -> Node {
    let mut fields: Vec<Node> = rel
        .iter()
        .map(|r| Node {
            node: Some(N::String(pg_query::protobuf::String {
                sval: r.to_string(),
            })),
        })
        .collect();
    fields.push(Node {
        node: Some(N::AStar(pg_query::protobuf::AStar {})),
    });
    let star = Node {
        node: Some(N::ColumnRef(pg_query::protobuf::ColumnRef {
            fields,
            location: -1,
        })),
    };
    res_target("", star)
}

/// The columns a `*` gives of one FROM item, in order: a `removed`
/// subquery's constants, and every other item as its own qualified star.
/// `None` for an item whose star cannot be written so (a join with USING
/// or NATURAL and no alias, an unaliased function).
fn star_of_item(item: &Node, removed: &[ConstantColumns], out: &mut Vec<Node>) -> Option<()> {
    if let Some(((alias, _), _)) = constant_subquery(item, true, true) {
        if let Some((_, cols)) = removed.iter().find(|(a, _)| *a == alias) {
            out.extend(cols.iter().map(|(name, v)| res_target(name, v.clone())));
            return Some(());
        }
    }
    match item.node.as_ref()? {
        N::RangeVar(r) => {
            let mut rel = Vec::new();
            match &r.alias {
                Some(a) => rel.push(a.aliasname.as_str()),
                None => {
                    if !r.schemaname.is_empty() {
                        rel.push(r.schemaname.as_str());
                    }
                    rel.push(r.relname.as_str());
                }
            }
            out.push(qualified_star(&rel));
        }
        N::RangeSubselect(r) => out.push(qualified_star(&[r.alias.as_ref()?.aliasname.as_str()])),
        N::RangeFunction(r) => out.push(qualified_star(&[r.alias.as_ref()?.aliasname.as_str()])),
        N::JoinExpr(j) => {
            if j.is_natural || !j.using_clause.is_empty() {
                return None;
            }
            match &j.alias {
                Some(a) => out.push(qualified_star(&[a.aliasname.as_str()])),
                None => {
                    star_of_item(j.larg.as_deref()?, removed, out)?;
                    star_of_item(j.rarg.as_deref()?, removed, out)?;
                }
            }
        }
        _ => return None,
    }
    Some(())
}

/// `targets` with each `*` written as its FROM items' columns, and each
/// `x.*` of a `removed` subquery `x` as its constants; `None` where a star
/// cannot be.
fn expand_stars(targets: &[Node], from: &[Node], removed: &[ConstantColumns]) -> Option<Vec<Node>> {
    let mut out = Vec::new();
    for t in targets {
        match star_fields(t).as_deref() {
            Some([]) => {
                for item in from {
                    star_of_item(item, removed, &mut out)?;
                }
            }
            Some([Some(rel)]) => match removed.iter().find(|(a, _)| a == rel) {
                Some((_, cols)) => {
                    out.extend(cols.iter().map(|(name, v)| res_target(name, v.clone())))
                }
                None => out.push(t.clone()),
            },
            _ => out.push(t.clone()),
        }
    }
    Some(out)
}

/// The ON clauses of the joins in `item`.
fn join_quals(item: &Node, out: &mut Vec<Node>) {
    if let Some(N::JoinExpr(j)) = item.node.as_ref() {
        if let Some(q) = j.quals.as_deref() {
            out.push(q.clone());
        }
        for side in [&j.larg, &j.rarg].into_iter().flatten() {
            join_quals(side, out);
        }
    }
}

/// An `UPDATE ... FROM` or `DELETE ... USING` with a FROM item left, as the
/// join PostgreSQL plans it under its ModifyTable (RP-435): `SELECT <SET values> FROM
/// <target>, <from items> WHERE <where>`, the target first as it is the
/// range table's first entry. Returns the ModifyTable node's name (`Delete
/// on k`), or `None` (and leaves the statement) when there is no join.
/// Only EXPLAIN without ANALYZE uses it: the statement is not run.
pub(crate) fn dml_join_as_select(query: &mut N) -> Option<String> {
    let (verb, relation, from, where_clause) = match &*query {
        N::UpdateStmt(u) if u.with_clause.is_none() && !u.from_clause.is_empty() => (
            "Update",
            u.relation.as_ref()?,
            &u.from_clause,
            &u.where_clause,
        ),
        N::DeleteStmt(d) if d.with_clause.is_none() && !d.using_clause.is_empty() => (
            "Delete",
            d.relation.as_ref()?,
            &d.using_clause,
            &d.where_clause,
        ),
        _ => return None,
    };
    let name = match &relation.alias {
        Some(a) => format!("{verb} on {} {}", relation.relname, a.aliasname),
        None => format!("{verb} on {}", relation.relname),
    };
    // The join's target list is what the SET list reads; the row identity
    // (`ctid`) each relation adds is the plan's (`add_row_identity`).
    let target_list: Vec<Node> = match &*query {
        N::UpdateStmt(u) => u
            .target_list
            .iter()
            .filter_map(|t| match t.node.as_ref() {
                Some(N::ResTarget(r)) => Some(Node {
                    node: Some(N::ResTarget(Box::new(pg_query::protobuf::ResTarget {
                        val: r.val.clone(),
                        location: -1,
                        ..Default::default()
                    }))),
                }),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    let mut from_clause = vec![Node {
        node: Some(N::RangeVar(relation.clone())),
    }];
    from_clause.extend(from.iter().cloned());
    let select = pg_query::protobuf::SelectStmt {
        target_list,
        from_clause,
        where_clause: where_clause.clone(),
        limit_option: pg_query::protobuf::LimitOption::Default as i32,
        op: pg_query::protobuf::SetOperation::SetopNone as i32,
        ..Default::default()
    };
    *query = N::SelectStmt(Box::new(select));
    Some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pulled(sql: &str) -> Option<String> {
        let parsed = pg_query::parse(sql).unwrap();
        let q = parsed.protobuf.stmts[0]
            .stmt
            .as_ref()
            .unwrap()
            .node
            .clone()
            .unwrap();
        pull_up_select_constant_subqueries(&q).map(|n| Node { node: Some(n) }.deparse().unwrap())
    }

    /// A one-row constant subquery beside another FROM item leaves the
    /// join tree, its columns its constants; a bare output keeps its name
    /// (RP-1107).
    #[test]
    fn a_constant_subquery_beside_another_item_is_pulled_up() {
        assert_eq!(
            pulled("select e.b, count(*) from e, (select 1) x group by e.b").as_deref(),
            Some("SELECT e.b AS b, count(*) FROM e GROUP BY e.b")
        );
        assert_eq!(
            pulled("select e.b, x.c from e join (select 3 as c) x on e.a = x.c").as_deref(),
            Some("SELECT e.b AS b, 3 AS c FROM e WHERE e.a = 3")
        );
        assert_eq!(
            pulled("select e.b from (select 1 c) x join e on e.a = x.c join k on k.a = e.a")
                .as_deref(),
            Some("SELECT e.b AS b FROM e JOIN k ON k.a = e.a WHERE e.a = 1")
        );
    }

    /// A star over it is its constants beside the other items' stars, and
    /// a WHERE of constants in it is the parent's (RP-1161).
    #[test]
    fn a_star_and_a_constant_where_are_pulled_up() {
        assert_eq!(
            pulled("select * from e, (select 1 c) x").as_deref(),
            Some("SELECT e.*, 1 AS c FROM e")
        );
        assert_eq!(
            pulled("select * from (select 1 c) x, e join k on k.a = e.a").as_deref(),
            Some("SELECT 1 AS c, e.*, k.* FROM e JOIN k ON k.a = e.a")
        );
        assert_eq!(
            pulled("select x.*, e.b from e, (select 1 c, 2 d) x").as_deref(),
            Some("SELECT 1 AS c, 2 AS d, e.b AS b FROM e")
        );
        assert_eq!(
            pulled("select e.b, count(*) from e, (select 1 where false) x group by e.b").as_deref(),
            Some("SELECT e.b AS b, count(*) FROM e WHERE false GROUP BY e.b")
        );
        assert_eq!(
            pulled("select e.b from e, (select 1 c where 1 > 0) x where e.a = 3").as_deref(),
            Some("SELECT e.b AS b FROM e WHERE 1 > 0 AND e.a = 3")
        );
    }

    /// Alone in the FROM it leaves a FROM-less query, a bare name of one
    /// of its columns that column's constant too (RP-2132).
    #[test]
    fn a_constant_subquery_alone_is_pulled_up() {
        assert_eq!(
            pulled("select x.c from (select 1 c) x").as_deref(),
            Some("SELECT 1 AS c")
        );
        assert_eq!(
            pulled("select * from (select 1 as a, 2 as b) s").as_deref(),
            Some("SELECT 1 AS a, 2 AS b")
        );
        assert_eq!(
            pulled("select c + 1 from (select 1 c) x where c = 2").as_deref(),
            Some("SELECT 1 + 1 WHERE 1 = 2")
        );
    }

    /// Alone, one read as a whole row, with a WHERE of its own, or beside
    /// another such subquery, is not.
    #[test]
    fn a_constant_subquery_alone_read_otherwise_is_left_as_written() {
        for sql in [
            "select x from (select 1 c) x",
            "select * from (select 1 c where false) x",
            "select * from (select 1 a) s, (select 2 b) t",
            "select d from (select 1 c) x",
            "select c from (select 1 c) x order by c",
        ] {
            assert_eq!(pulled(sql), None, "{sql}");
        }
    }

    /// One read bare beside another item, in a key clause or a sublink,
    /// with a WHERE that is not of constants or a non-literal target, or
    /// under a star it cannot be written into, is not.
    #[test]
    fn a_constant_subquery_read_otherwise_is_left_as_written() {
        for sql in [
            "select e.b, c from e, (select 1 c) x",
            "select e.b from e, (select 1 c) x order by x.c",
            "select e.b from e, (select 1 c) x group by x.c, e.b",
            "select e.b from e, (select 1 c) x where e.a in (select a from k where k.a = x.c)",
            "select e.b from e, (select 1 where random() > 0.5) x",
            "select e.b from e, (select 1 where e.a > 0) x",
            "select e.b from e, (select random() r) x",
            "select * from e join k using (a), (select 1 c) x",
            "select e.b, x.* from e left join (select 1 c) x on true",
            "select e.b from e, (select 1 + 1 c) x",
            "select e.b from e left join (select 1 c) x on true",
            "select e.b from e, (select 1 c) x, lateral (select x.c) y",
            "select x.c, count(*) from e, (select 1 c) x group by e.b",
            "select x.c, max(e.a) from e, (select 1 c) x",
        ] {
            assert_eq!(pulled(sql), None, "{sql}");
        }
    }
}
