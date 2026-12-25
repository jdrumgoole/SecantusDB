//! `transformAExprIn`'s one-member list (RP-1242): parse analysis makes an
//! array comparison (`ScalarArrayOpExpr`) only of two or more members, so
//! `a IN (3)` is the operator expression `a = 3` (`make_op`) and `a NOT IN
//! (3)` is `a <> 3` before anything is planned. The planner then takes it
//! as any other equality: it joins an equivalence class, and its scan is
//! charged a whole operator a row, where an array comparison is charged
//! half of one a member (`cost_qual_eval_walker`).
//!
//! A row comparison is rewritten the same way (RP-1415):
//! `make_row_comparison_op` makes `(a, b) = (3, 'x')` the AND of the
//! columns' equalities and `(a, b) <> (3, 'x')` the OR of their
//! inequalities, and a comparison of one-column rows the one operator
//! expression. `transformAExprIn` makes a list of rows one such comparison
//! a member, ORed for IN and ANDed for NOT IN. Any other operator over rows
//! of two or more columns is a `RowCompareExpr`, and is left as written.
//!
//! Only the statement EXPLAIN plans is rewritten, in its quals (WHERE,
//! HAVING and ON, those of its subqueries too).

use super::*;
use pg_query::protobuf::{AExprKind, BoolExpr, BoolExprType, Node, RowExpr, SelectStmt};
use std::collections::HashSet;

/// Every one-member IN list in the quals of `query`, as its comparison.
pub(crate) fn compare_single_members(query: &mut N) -> Result<()> {
    match query {
        N::SelectStmt(s) => select(s),
        N::UpdateStmt(u) => {
            ctes(u.with_clause.as_mut())?;
            u.from_clause.iter_mut().try_for_each(from_item)?;
            qual(u.where_clause.as_deref_mut())
        }
        N::DeleteStmt(d) => {
            ctes(d.with_clause.as_mut())?;
            d.using_clause.iter_mut().try_for_each(from_item)?;
            qual(d.where_clause.as_deref_mut())
        }
        N::InsertStmt(i) => {
            ctes(i.with_clause.as_mut())?;
            subquery(i.select_stmt.as_deref_mut())
        }
        _ => Ok(()),
    }
}

fn select(s: &mut SelectStmt) -> Result<()> {
    ctes(s.with_clause.as_mut())?;
    for side in [s.larg.as_deref_mut(), s.rarg.as_deref_mut()]
        .into_iter()
        .flatten()
    {
        select(side)?;
    }
    s.from_clause.iter_mut().try_for_each(from_item)?;
    qual(s.where_clause.as_deref_mut())?;
    qual(s.having_clause.as_deref_mut())
}

fn ctes(with: Option<&mut pg_query::protobuf::WithClause>) -> Result<()> {
    for c in with.into_iter().flat_map(|w| &mut w.ctes) {
        if let Some(N::CommonTableExpr(c)) = c.node.as_mut() {
            subquery(c.ctequery.as_deref_mut())?;
        }
    }
    Ok(())
}

fn subquery(n: Option<&mut Node>) -> Result<()> {
    n.and_then(|n| n.node.as_mut())
        .map_or(Ok(()), compare_single_members)
}

fn from_item(n: &mut Node) -> Result<()> {
    match n.node.as_mut() {
        Some(N::JoinExpr(j)) => {
            for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
                .into_iter()
                .flatten()
            {
                from_item(side)?;
            }
            qual(j.quals.as_deref_mut())
        }
        Some(N::RangeSubselect(r)) => subquery(r.subquery.as_deref_mut()),
        _ => Ok(()),
    }
}

fn qual(n: Option<&mut Node>) -> Result<()> {
    let Some(n) = n else {
        return Ok(());
    };
    // The columns' comparisons a rewrite made, by address: one of rows
    // nested in the compared rows is a comparison of records, never
    // expanded again (`make_row_comparison_op` does not recurse).
    let mut made: HashSet<*const AExpr> = HashSet::new();
    walk_expr(n, &mut |x| {
        match x.node.as_mut() {
            Some(N::AExpr(e)) if made.contains(&(&**e as *const AExpr)) => {}
            Some(N::AExpr(e)) => match rows_compared(e) {
                // `walk_expr` goes on into what replaced it, so a
                // comparison inside a column is reached too.
                Some(by_column) => {
                    *x = by_column;
                    made.extend(column_comparisons(x));
                }
                None => single_member(e),
            },
            // `walk_expr` leaves a sublink's body, a query of its own.
            Some(N::SubLink(l)) => subquery(l.subselect.as_deref_mut())?,
            _ => {}
        }
        Ok(())
    })
}

/// `e` as the operator expression its one-member IN list is, its name
/// (`=`, or `<>` for NOT IN) and location kept; any other as it was.
fn single_member(e: &mut AExpr) {
    let row = |n: Option<&Node>| matches!(n.and_then(|n| n.node.as_ref()), Some(N::RowExpr(_)));
    if e.kind != AExprKind::AexprIn as i32 || row(e.lexpr.as_deref()) {
        return;
    }
    let Some(N::List(l)) = e.rexpr.as_deref().and_then(|r| r.node.as_ref()) else {
        return;
    };
    let [member] = l.items.as_slice() else {
        return;
    };
    if row(Some(member)) {
        return;
    }
    let member = member.clone();
    e.kind = AExprKind::AexprOp as i32;
    e.rexpr = Some(Box::new(member));
}

/// The address of every operator expression among the columns' comparisons
/// of `n`, a rewritten row comparison.
fn column_comparisons(n: &Node) -> Vec<*const AExpr> {
    match n.node.as_ref() {
        Some(N::AExpr(e)) => vec![&**e as *const AExpr],
        Some(N::BoolExpr(b)) => b.args.iter().flat_map(column_comparisons).collect(),
        _ => Vec::new(),
    }
}

/// The row of `n`, when it is one.
fn row_of(n: Option<&Node>) -> Option<&RowExpr> {
    match n.and_then(|n| n.node.as_ref()) {
        Some(N::RowExpr(r)) => Some(r),
        _ => None,
    }
}

/// The operator `e` names, when it is an unqualified one.
fn operator(e: &AExpr) -> Option<&str> {
    match e.name.as_slice() {
        [n] => match n.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.as_str()),
            _ => None,
        },
        _ => None,
    }
}

/// `e`, a comparison of rows or a row's IN list, as the boolean expression
/// over the columns' comparisons parse analysis makes of it; `None` for
/// anything else, and for rows whose lengths differ (left to the error
/// PostgreSQL gives).
fn rows_compared(e: &AExpr) -> Option<Node> {
    let left = row_of(e.lexpr.as_deref())?;
    if e.kind == AExprKind::AexprOp as i32 {
        return row_comparison(e, left, row_of(e.rexpr.as_deref())?);
    }
    if e.kind != AExprKind::AexprIn as i32 {
        return None;
    }
    let Some(N::List(l)) = e.rexpr.as_deref().and_then(|r| r.node.as_ref()) else {
        return None;
    };
    let mut members = l
        .items
        .iter()
        .map(|m| row_comparison(e, left, row_of(Some(m))?))
        .collect::<Option<Vec<_>>>()?;
    // `=` for IN, `<>` for NOT IN.
    let combine = match operator(e)? {
        "=" => BoolExprType::OrExpr,
        "<>" => BoolExprType::AndExpr,
        _ => return None,
    };
    Some(match members.len() {
        0 => return None,
        1 => members.pop()?,
        _ => bool_expr(combine, members, e.location),
    })
}

/// `make_row_comparison_op`: `left` compared with `right` by `e`'s
/// operator, column by column; `None` where it stays a row comparison.
fn row_comparison(e: &AExpr, left: &RowExpr, right: &RowExpr) -> Option<Node> {
    if left.args.len() != right.args.len() || left.args.is_empty() {
        return None;
    }
    // A pair of rows nested in the rows is one comparison of records
    // (`record_eq`), `make_row_comparison_op` not recursing: its right row
    // is marked by a cast to `record`, the type it has, so that it is not
    // expanded again (RP-1961).
    let record = |r: &Node| Node {
        node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
            arg: Some(Box::new(r.clone())),
            type_name: Some(pg_query::protobuf::TypeName {
                names: vec![Node {
                    node: Some(N::String(pg_query::protobuf::String {
                        sval: "record".into(),
                    })),
                }],
                typemod: -1,
                location: -1,
                ..Default::default()
            }),
            location: -1,
        }))),
    };
    let column = |l: &Node, r: &Node| Node {
        node: Some(N::AExpr(Box::new(AExpr {
            kind: AExprKind::AexprOp as i32,
            name: e.name.clone(),
            lexpr: Some(Box::new(l.clone())),
            rexpr: Some(Box::new(
                if row_of(Some(l)).is_some() && row_of(Some(r)).is_some() {
                    record(r)
                } else {
                    r.clone()
                },
            )),
            location: e.location,
        }))),
    };
    let mut columns: Vec<Node> = left
        .args
        .iter()
        .zip(&right.args)
        .map(|(l, r)| column(l, r))
        .collect();
    if columns.len() == 1 {
        return columns.pop();
    }
    let combine = match operator(e)? {
        "=" => BoolExprType::AndExpr,
        "<>" => BoolExprType::OrExpr,
        _ => return None,
    };
    Some(bool_expr(combine, columns, e.location))
}

fn bool_expr(op: BoolExprType, args: Vec<Node>, location: i32) -> Node {
    Node {
        node: Some(N::BoolExpr(Box::new(BoolExpr {
            boolop: op as i32,
            args,
            location,
            ..Default::default()
        }))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rewritten(sql: &str) -> String {
        let mut parsed = pg_query::parse(sql).unwrap().protobuf;
        let stmt = parsed.stmts[0].stmt.as_mut().unwrap();
        compare_single_members(stmt.node.as_mut().unwrap()).unwrap();
        parsed.deparse().unwrap()
    }

    #[test]
    fn a_one_member_list_is_its_comparison() {
        assert_eq!(
            rewritten("SELECT * FROM e WHERE a IN (3) AND b NOT IN ('x')"),
            "SELECT * FROM e WHERE a = 3 AND b <> 'x'"
        );
        assert_eq!(
            rewritten("SELECT * FROM e JOIN k ON e.a = k.a AND e.a IN (3)"),
            "SELECT * FROM e JOIN k ON e.a = k.a AND e.a = 3"
        );
        assert_eq!(
            rewritten("SELECT * FROM (SELECT * FROM e WHERE a IN (3)) s"),
            "SELECT * FROM (SELECT * FROM e WHERE a = 3) s"
        );
        assert_eq!(
            rewritten("DELETE FROM e WHERE a IN (3)"),
            "DELETE FROM e WHERE a = 3"
        );
    }

    #[test]
    fn a_longer_list_and_an_ordering_of_rows_are_left() {
        for sql in [
            "SELECT * FROM e WHERE a IN (3, 4)",
            "SELECT * FROM e WHERE (a, b) < (3, 'x')",
            "SELECT * FROM e WHERE (a, b) = (3, 'x', 4)",
            "SELECT * FROM e WHERE (a, b) IN ((3, 'x'), (4, 'y', 5))",
        ] {
            assert_eq!(rewritten(sql), sql);
        }
    }

    #[test]
    fn a_row_comparison_is_its_columns() {
        assert_eq!(
            rewritten("SELECT * FROM e WHERE (a, b) = (3, 'x')"),
            "SELECT * FROM e WHERE a = 3 AND b = 'x'"
        );
        assert_eq!(
            rewritten("SELECT * FROM e WHERE (a, b) <> (3, 'x')"),
            "SELECT * FROM e WHERE a <> 3 OR b <> 'x'"
        );
        assert_eq!(
            rewritten("SELECT * FROM e WHERE row(a) < row(3)"),
            "SELECT * FROM e WHERE a < 3"
        );
        assert_eq!(
            rewritten("SELECT * FROM e WHERE (a, b) IN ((3, 'x'))"),
            "SELECT * FROM e WHERE a = 3 AND b = 'x'"
        );
        assert_eq!(
            rewritten("SELECT * FROM e WHERE (a, b) IN ((3, 'x'), (4, 'y'))"),
            "SELECT * FROM e WHERE (a = 3 AND b = 'x') OR (a = 4 AND b = 'y')"
        );
        assert_eq!(
            rewritten("SELECT * FROM e WHERE (a, b) NOT IN ((3, 'x'), (4, 'y'))"),
            "SELECT * FROM e WHERE (a <> 3 OR b <> 'x') AND (a <> 4 OR b <> 'y')"
        );
        // A row in a row is compared as a record.
        assert_eq!(
            rewritten("SELECT * FROM e WHERE ((a, b), c) = ((1, 2), 3)"),
            "SELECT * FROM e WHERE (a, b) = (1, 2)::record AND c = 3"
        );
        // A row comparison as a column's value is a comparison of its own.
        assert_eq!(
            rewritten("SELECT * FROM e WHERE (a, (b, c) = (1, 2)) = (3, true)"),
            "SELECT * FROM e WHERE a = 3 AND (b = 1 AND c = 2) = true"
        );
    }
}
