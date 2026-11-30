//! `transformAExprIn`'s one-member list (RP-1242): parse analysis makes an
//! array comparison (`ScalarArrayOpExpr`) only of two or more members, so
//! `a IN (3)` is the operator expression `a = 3` (`make_op`) and `a NOT IN
//! (3)` is `a <> 3` before anything is planned. The planner then takes it
//! as any other equality: it joins an equivalence class, and its scan is
//! charged a whole operator a row, where an array comparison is charged
//! half of one a member (`cost_qual_eval_walker`).
//!
//! Only the statement EXPLAIN plans is rewritten, in its quals (WHERE,
//! HAVING and ON, those of its subqueries too). A row on either side
//! compares by `make_row_comparison_op`, and is left as written.

use super::*;
use pg_query::protobuf::{AExprKind, Node, SelectStmt};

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
    walk_expr(n, &mut |x| {
        match x.node.as_mut() {
            Some(N::AExpr(e)) => single_member(e),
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
    fn a_longer_list_and_a_row_are_left() {
        for sql in [
            "SELECT * FROM e WHERE a IN (3, 4)",
            "SELECT * FROM e WHERE (a, b) IN ((3, 'x'))",
        ] {
            assert_eq!(rewritten(sql), sql);
        }
    }
}
