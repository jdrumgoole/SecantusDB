//! `x IN (SELECT y ...)` and `x op ANY / ALL (SELECT y ...)` between two
//! different date/time types.
//!
//! `date`, `timestamp` and `timestamptz` compare across types by operators
//! of their own (`timestamptz_eq_timestamp`, `date_lt_timestamptz`), which
//! read the zone-less side as a wall clock of the session's zone. A
//! subquery's rows are compared as values, and a value does not say which of
//! the three it is, so the narrower side is cast to the wider one's type
//! here, where the types are known: what the operator does with it.

use super::*;
use pg_query::protobuf::{Node, SelectStmt, SubLink, SubLinkType};

/// The wider of two different date/time types.
fn meet(a: &str, b: &str) -> Option<&'static str> {
    const LADDER: [&str; 3] = ["date", "timestamp", "timestamptz"];
    let rank = |t: &str| LADDER.iter().position(|x| *x == t);
    let (a, b) = (rank(a)?, rank(b)?);
    (a != b).then(|| LADDER[a.max(b)])
}

fn cast(node: Node, ty: &str) -> Node {
    Node {
        node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
            arg: Some(Box::new(node)),
            type_name: Some(type_name_node(ty)),
            location: -1,
        }))),
    }
}

/// `sel`, its one output column cast to `ty`.
fn cast_output(sel: &SelectStmt, ty: &str) -> Option<SelectStmt> {
    let plain = sel.op == pg_query::protobuf::SetOperation::SetopNone as i32
        && sel.values_lists.is_empty()
        && sel.distinct_clause.is_empty()
        && sel.sort_clause.is_empty()
        && sel.group_clause.is_empty();
    let mut out = if plain {
        sel.clone()
    } else {
        // A DISTINCT, an ORDER BY and a set operation read the column as it
        // is: the cast goes around them.
        let parsed = pg_query::parse("select \"c\" from (select 1) \"\u{1f}dt\" (\"c\")").ok()?;
        let Some(N::SelectStmt(mut wrap)) = parsed
            .protobuf
            .stmts
            .into_iter()
            .next()
            .and_then(|s| s.stmt)
            .and_then(|s| s.node)
        else {
            return None;
        };
        let Some(N::RangeSubselect(rs)) = wrap.from_clause.first_mut()?.node.as_mut() else {
            return None;
        };
        rs.subquery = Some(Box::new(Node {
            node: Some(N::SelectStmt(Box::new(sel.clone()))),
        }));
        *wrap
    };
    let [target] = out.target_list.as_mut_slice() else {
        return None;
    };
    let Some(N::ResTarget(rt)) = target.node.as_mut() else {
        return None;
    };
    let val = rt.val.take()?;
    if matches!(val.node.as_ref(), Some(N::ColumnRef(c))
        if matches!(c.fields.last().and_then(|f| f.node.as_ref()), Some(N::AStar(_))))
    {
        return None;
    }
    rt.val = Some(Box::new(cast(*val, ty)));
    Some(out)
}

fn align(
    sl: &mut SubLink,
    over: &SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<()> {
    if !matches!(
        SubLinkType::try_from(sl.sub_link_type),
        Ok(SubLinkType::AnySublink | SubLinkType::AllSublink)
    ) {
        return None;
    }
    let test = sl.testexpr.as_deref()?;
    let left = optype::type_in_statement(over, test, lookup)?;
    if !matches!(left.as_str(), "date" | "timestamp" | "timestamptz") {
        return None;
    }
    let mut scalar = sl.clone();
    scalar.sub_link_type = SubLinkType::ExprSublink as i32;
    scalar.testexpr = None;
    let scalar = Node {
        node: Some(N::SubLink(Box::new(scalar))),
    };
    let right = optype::type_in_statement(over, &scalar, lookup)?;
    let ty = meet(&left, &right)?;
    if right != ty {
        let Some(N::SelectStmt(sel)) = sl.subselect.as_deref()?.node.as_ref() else {
            return None;
        };
        let sel = cast_output(sel, ty)?;
        sl.subselect = Some(Box::new(Node {
            node: Some(N::SelectStmt(Box::new(sel))),
        }));
    }
    if left != ty {
        let test = sl.testexpr.take()?;
        sl.testexpr = Some(Box::new(cast(*test, ty)));
    }
    Some(())
}

/// Every sublink of `node` at this query level.
fn walk(
    node: &mut Node,
    over: &SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    changed: &mut bool,
) {
    let mut each = |n: Option<&mut Node>| {
        if let Some(n) = n {
            walk(n, over, lookup, changed);
        }
    };
    match node.node.as_mut() {
        Some(N::SubLink(sl)) => {
            each(sl.testexpr.as_deref_mut());
            if align(sl, over, lookup).is_some() {
                *changed = true;
            }
        }
        Some(N::ResTarget(rt)) => each(rt.val.as_deref_mut()),
        Some(N::BoolExpr(b)) => b.args.iter_mut().for_each(|a| each(Some(a))),
        Some(N::AExpr(e)) => {
            each(e.lexpr.as_deref_mut());
            each(e.rexpr.as_deref_mut());
        }
        Some(N::NullTest(t)) => each(t.arg.as_deref_mut()),
        Some(N::BooleanTest(t)) => each(t.arg.as_deref_mut()),
        Some(N::TypeCast(t)) => each(t.arg.as_deref_mut()),
        Some(N::CoalesceExpr(c)) => c.args.iter_mut().for_each(|a| each(Some(a))),
        Some(N::FuncCall(f)) => f.args.iter_mut().for_each(|a| each(Some(a))),
        Some(N::SortBy(s)) => each(s.node.as_deref_mut()),
        Some(N::CaseExpr(c)) => {
            each(c.arg.as_deref_mut());
            c.args.iter_mut().for_each(|a| each(Some(a)));
            each(c.defresult.as_deref_mut());
        }
        Some(N::CaseWhen(w)) => {
            each(w.expr.as_deref_mut());
            each(w.result.as_deref_mut());
        }
        Some(N::JoinExpr(j)) => {
            each(j.larg.as_deref_mut());
            each(j.rarg.as_deref_mut());
            each(j.quals.as_deref_mut());
        }
        _ => {}
    }
}

fn candidate(nodes: &[&Node]) -> bool {
    nodes.iter().any(|n| {
        expr_any(n, &|n| {
            matches!(n.node.as_ref(), Some(N::SubLink(sl))
                if sl.testexpr.is_some())
        })
    })
}

/// `s` with each such sublink's sides brought to one type; `None` when it
/// has none.
pub(crate) fn rewrite(
    s: &SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<SelectStmt> {
    fn on_quals(n: &Node) -> bool {
        match n.node.as_ref() {
            Some(N::JoinExpr(j)) => {
                j.quals.as_deref().is_some_and(|q| candidate(&[q]))
                    || j.larg.as_deref().is_some_and(on_quals)
                    || j.rarg.as_deref().is_some_and(on_quals)
            }
            _ => false,
        }
    }
    let targets = s.target_list.iter().filter_map(|t| match t.node.as_ref() {
        Some(N::ResTarget(rt)) => rt.val.as_deref(),
        _ => None,
    });
    let quals: Vec<&Node> = targets
        .chain(s.where_clause.as_deref())
        .chain(s.having_clause.as_deref())
        .collect();
    if !candidate(&quals) && !s.from_clause.iter().any(on_quals) {
        return None;
    }
    let mut out = s.clone();
    let mut changed = false;
    for t in &mut out.target_list {
        walk(t, s, lookup, &mut changed);
    }
    for q in [
        out.where_clause.as_deref_mut(),
        out.having_clause.as_deref_mut(),
    ]
    .into_iter()
    .flatten()
    {
        walk(q, s, lookup, &mut changed);
    }
    for f in &mut out.from_clause {
        walk(f, s, lookup, &mut changed);
    }
    changed.then_some(out)
}

/// [`rewrite`] over the WHERE of an UPDATE or a DELETE, in place.
pub(crate) fn rewrite_dml(node: &mut Node, lookup: &dyn Fn(&str) -> Option<TableDef>) -> bool {
    let (relation, from, quals) = match node.node.as_mut() {
        Some(N::UpdateStmt(u)) => (&u.relation, &u.from_clause, u.where_clause.as_deref_mut()),
        Some(N::DeleteStmt(d)) => (&d.relation, &d.using_clause, d.where_clause.as_deref_mut()),
        _ => return false,
    };
    let Some(quals) = quals.filter(|q| candidate(&[q])) else {
        return false;
    };
    let over = SelectStmt {
        from_clause: relation
            .iter()
            .map(|rv| Node {
                node: Some(N::RangeVar(rv.clone())),
            })
            .chain(from.iter().cloned())
            .collect(),
        ..Default::default()
    };
    let mut changed = false;
    walk(quals, &over, lookup, &mut changed);
    changed
}
