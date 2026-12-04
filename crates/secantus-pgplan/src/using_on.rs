//! A USING (or NATURAL) join as parse analysis leaves it, for EXPLAIN's
//! printed join quals (RP-1167): `transformJoinUsingClause` makes the
//! join's quals `l.a = r.a` (ANDed over the USING columns, each side's
//! column as that side exposes it), and `buildMergedJoinVar` makes each
//! merged column the left side's column (the right's under a RIGHT join,
//! the uncoerced one under an INNER join whose left side is coerced) or,
//! under a FULL join, `COALESCE(l.a, r.a)`. EXPLAIN prints the planned
//! clauses, so a USING join's `Hash Cond` is `(e.a = k.a)` and a WHERE on a
//! FULL join's merged column its `Filter: (COALESCE(e.a, k.a) > 0)`;
//! implicit coercions are not shown (`get_func_expr`), so a merged column
//! prints as the column it reads.
//!
//! Rewritten here: every USING or NATURAL join over plain tables and
//! unaliased joins, into an ON join, and every unqualified reference to a
//! merged column in an ON, the WHERE, HAVING, GROUP BY and ORDER BY into
//! its merged expression. A sublink's body is left alone. Anything else (a
//! join alias, a subquery or function in FROM, a CTE, a name not found
//! once on each side) leaves the statement as written.

use super::*;
use pg_query::protobuf::{JoinType, Node, SelectStmt};

/// A column a FROM item exposes by its bare name.
#[derive(Clone)]
struct Col {
    name: String,
    /// What the name stands for: the relation's column, or a merged one's
    /// expression.
    expr: Node,
    ty: String,
    typmod: i32,
    /// A USING join's merged column, whose bare name the flattened range
    /// table no longer resolves.
    merged: bool,
    /// A merged column that is one side's own column (`buildMergedJoinVar`
    /// outside a FULL join, both sides of one type): the Var of that side,
    /// which the planner reads as such (RP-1337).
    var: bool,
}

fn string(s: &str) -> Node {
    Node {
        node: Some(N::String(pg_query::protobuf::String { sval: s.into() })),
    }
}

fn column(rel: &str, col: &str) -> Node {
    Node {
        node: Some(N::ColumnRef(pg_query::protobuf::ColumnRef {
            fields: vec![string(rel), string(col)],
            location: -1,
        })),
    }
}

fn eq(l: Node, r: Node) -> Node {
    Node {
        node: Some(N::AExpr(Box::new(pg_query::protobuf::AExpr {
            kind: pg_query::protobuf::AExprKind::AexprOp as i32,
            name: vec![string("=")],
            lexpr: Some(Box::new(l)),
            rexpr: Some(Box::new(r)),
            location: -1,
        }))),
    }
}

/// A column reference's one bare name.
fn bare(c: &pg_query::protobuf::ColumnRef) -> Option<&str> {
    match c.fields.as_slice() {
        [f] => match f.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.as_str()),
            _ => None,
        },
        _ => None,
    }
}

/// Replace each bare reference to a merged column `scope` exposes once
/// (outside sublink bodies, which `walk_expr` does not enter).
fn rewrite(n: &mut Node, scope: &[Col]) -> Option<()> {
    rewrite_merged(n, scope, false)
}

/// [`rewrite`], of only the merged columns that are a side's own column
/// when `vars`.
fn rewrite_merged(n: &mut Node, scope: &[Col], vars: bool) -> Option<()> {
    walk_expr(n, &mut |x| {
        let Some(N::ColumnRef(c)) = x.node.as_ref() else {
            return Ok(());
        };
        let Some(name) = bare(c) else {
            return Ok(());
        };
        let mut hits = scope.iter().filter(|col| col.name == name);
        if let (Some(col), None) = (hits.next(), hits.next()) {
            if col.merged && (col.var || !vars) {
                *x = col.expr.clone();
            }
        }
        Ok(())
    })
    .ok()
}

/// The columns a FROM item exposes, its joins rewritten in place.
fn item(n: &mut Node, lookup: &dyn Fn(&str) -> Option<TableDef>) -> Option<Vec<Col>> {
    match n.node.as_mut()? {
        N::RangeVar(rv) => {
            if !rv.schemaname.is_empty() && rv.schemaname != "public" {
                return None;
            }
            let def = lookup(&rv.relname)?;
            let renames: Vec<String> = rv
                .alias
                .as_ref()
                .map(|a| {
                    a.colnames
                        .iter()
                        .filter_map(|c| match c.node.as_ref() {
                            Some(N::String(s)) => Some(s.sval.clone()),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            if renames.len() > def.columns.len() {
                return None;
            }
            let refname = rv
                .alias
                .as_ref()
                .map(|a| a.aliasname.clone())
                .unwrap_or_else(|| rv.relname.clone());
            Some(
                def.columns
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let name = renames.get(i).cloned().unwrap_or_else(|| c.name.clone());
                        Col {
                            expr: column(&refname, &name),
                            name,
                            ty: c.pg_type.clone(),
                            typmod: c.typmod,
                            merged: false,
                            var: false,
                        }
                    })
                    .collect(),
            )
        }
        // A FROM subquery, by the columns it shows under its alias.
        N::RangeSubselect(rs) => {
            if rs.lateral {
                return None;
            }
            let alias = rs.alias.clone()?;
            let renames: Vec<String> = alias
                .colnames
                .iter()
                .filter_map(|c| match c.node.as_ref() {
                    Some(N::String(s)) => Some(s.sval.clone()),
                    _ => None,
                })
                .collect();
            let mut bare_rs = rs.clone();
            bare_rs.alias.iter_mut().for_each(|a| a.colnames.clear());
            let leaf = Node {
                node: Some(N::RangeSubselect(bare_rs)),
            };
            let columns = optype::from_item_columns(&leaf, &[], lookup)?;
            if renames.len() > columns.len() || columns.iter().any(|c| c.pg_type.is_empty()) {
                return None;
            }
            let refname = alias.aliasname.clone();
            Some(
                columns
                    .into_iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let name = renames.get(i).cloned().unwrap_or(c.name);
                        Col {
                            expr: column(&refname, &name),
                            name,
                            ty: c.pg_type,
                            typmod: c.typmod,
                            merged: false,
                            var: false,
                        }
                    })
                    .collect(),
            )
        }
        N::JoinExpr(j) => {
            if j.alias.is_some() || j.join_using_alias.is_some() {
                return None;
            }
            let kind = JoinType::try_from(j.jointype).ok()?;
            if !matches!(
                kind,
                JoinType::JoinInner | JoinType::JoinLeft | JoinType::JoinRight | JoinType::JoinFull
            ) {
                return None;
            }
            let left = item(j.larg.as_deref_mut()?, lookup)?;
            let right = item(j.rarg.as_deref_mut()?, lookup)?;
            let once = |cols: &[Col], name: &str| -> Option<usize> {
                let mut hits = cols.iter().enumerate().filter(|(_, c)| c.name == name);
                match (hits.next(), hits.next()) {
                    (Some((i, _)), None) => Some(i),
                    _ => None,
                }
            };
            let using: Vec<String> = if j.is_natural {
                left.iter()
                    .map(|c| c.name.clone())
                    .filter(|n| right.iter().any(|c| c.name == *n))
                    .collect()
            } else if !j.using_clause.is_empty() {
                j.using_clause
                    .iter()
                    .map(|c| match c.node.as_ref() {
                        Some(N::String(s)) => Some(s.sval.clone()),
                        _ => None,
                    })
                    .collect::<Option<_>>()?
            } else {
                let mut both = left.clone();
                both.extend(right);
                if let Some(q) = j.quals.as_deref_mut() {
                    rewrite(q, &both)?;
                }
                return Some(both);
            };
            let mut quals = Vec::new();
            let mut cols = Vec::new();
            let (mut lused, mut rused) = (Vec::new(), Vec::new());
            for u in &using {
                let (li, ri) = (once(&left, u)?, once(&right, u)?);
                if lused.contains(&li) {
                    return None;
                }
                lused.push(li);
                rused.push(ri);
                let (l, r) = (&left[li], &right[ri]);
                quals.push(eq(l.expr.clone(), r.expr.clone()));
                // `select_common_type` and `select_common_typmod`.
                let ty = ruleutils::meet_types(&l.ty, &r.ty)?;
                let typmod = if l.ty == ty && r.ty == ty && l.typmod == r.typmod {
                    l.typmod
                } else {
                    -1
                };
                let plain = |c: &Col| c.ty == ty && c.typmod == typmod;
                let expr = match kind {
                    // Either side's column; the uncoerced one if only the
                    // right side's is.
                    JoinType::JoinInner if !plain(l) && plain(r) => r.expr.clone(),
                    JoinType::JoinRight => r.expr.clone(),
                    JoinType::JoinFull => Node {
                        node: Some(N::CoalesceExpr(Box::new(
                            pg_query::protobuf::CoalesceExpr {
                                args: vec![l.expr.clone(), r.expr.clone()],
                                ..Default::default()
                            },
                        ))),
                    },
                    _ => l.expr.clone(),
                };
                let var = kind != JoinType::JoinFull
                    && plain(l)
                    && plain(r)
                    && matches!(expr.node, Some(N::ColumnRef(_)));
                cols.push(Col {
                    name: u.clone(),
                    expr,
                    ty,
                    typmod,
                    merged: true,
                    var,
                });
            }
            if quals.is_empty() {
                // A NATURAL join of sides sharing no column is a cross
                // join; nothing to print.
                return None;
            }
            for (i, c) in left.into_iter().enumerate() {
                if !lused.contains(&i) {
                    cols.push(c);
                }
            }
            for (i, c) in right.into_iter().enumerate() {
                if !rused.contains(&i) {
                    cols.push(c);
                }
            }
            j.quals = Some(Box::new(match quals.len() {
                1 => quals.remove(0),
                _ => Node {
                    node: Some(N::BoolExpr(Box::new(pg_query::protobuf::BoolExpr {
                        boolop: pg_query::protobuf::BoolExprType::AndExpr as i32,
                        args: quals,
                        location: -1,
                        ..Default::default()
                    }))),
                },
            }));
            j.using_clause.clear();
            j.is_natural = false;
            Some(cols)
        }
        _ => None,
    }
}

/// `s` with its USING and NATURAL joins written as the ON joins parse
/// analysis makes them; `None` when it has none, or one this does not
/// rewrite.
pub(crate) fn using_as_on(
    s: &SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<SelectStmt> {
    as_on(s, lookup).map(|(copy, _)| copy)
}

/// Whether a FROM item holds a USING or NATURAL join.
fn has_using(n: &Node) -> bool {
    match n.node.as_ref() {
        Some(N::JoinExpr(j)) => {
            j.is_natural
                || !j.using_clause.is_empty()
                || j.larg.as_deref().is_some_and(has_using)
                || j.rarg.as_deref().is_some_and(has_using)
        }
        _ => false,
    }
}

/// The columns `s`'s FROM exposes, its joins rewritten on a copy; `None`
/// when it has no USING or NATURAL join, or one this does not rewrite.
fn from_scope(s: &SelectStmt, lookup: &dyn Fn(&str) -> Option<TableDef>) -> Option<Vec<Col>> {
    if !s.from_clause.iter().any(has_using)
        || s.op != pg_query::protobuf::SetOperation::SetopNone as i32
        || s.with_clause.is_some()
    {
        return None;
    }
    let mut scope = Vec::new();
    for f in &mut s.from_clause.clone() {
        scope.extend(item(f, lookup)?);
    }
    Some(scope)
}

/// `s` with each bare WHERE reference to a USING join's merged column that
/// is one side's own column written as that column, as parse analysis
/// binds it (`buildMergedJoinVar`): the planner then distributes a WHERE
/// on it as on the column -- `where a = 5` over `e join k using (a)` is
/// `e.a = 5`, whose class gives `k.a` the constant too (RP-1337). The
/// joins stay as written, so the merged columns still name the output.
/// `None` when nothing is rewritten.
pub(crate) fn where_on_sides(
    s: &SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<SelectStmt> {
    s.where_clause.as_ref()?;
    let scope = from_scope(s, lookup)?;
    if !scope.iter().any(|c| c.var) {
        return None;
    }
    let mut copy = s.clone();
    let w = copy.where_clause.as_deref_mut()?;
    rewrite_merged(w, &scope, true)?;
    (copy.where_clause != s.where_clause).then_some(copy)
}

/// `s` as parse analysis leaves it, whole: [`using_as_on`], and its select
/// list's `*` written out as the columns the FROM exposes (each merged
/// column's expression under its name) and each bare reference to a merged
/// column as its expression, so the statement reads the same columns with
/// no USING join left. For EXPLAIN's pull-up of a join's subquery side,
/// which reads a join as its ON form (RP-1337). `None` when a sublink
/// (whose bare names might be the merged columns), a window or DISTINCT ON
/// leaves it as written.
pub(crate) fn using_as_on_whole(
    s: &SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<SelectStmt> {
    let whole = N::SelectStmt(Box::new(s.clone()));
    if whole
        .nodes()
        .iter()
        .any(|(n, _, _, _)| matches!(n, pg_query::NodeRef::SubLink(_)))
        || !s.window_clause.is_empty()
        || s.distinct_clause.iter().any(|d| d.node.is_some())
    {
        return None;
    }
    let (mut copy, scope) = as_on(s, lookup)?;
    let mut targets = Vec::new();
    for t in std::mem::take(&mut copy.target_list) {
        let Some(N::ResTarget(mut rt)) = t.node else {
            return None;
        };
        let val = rt.val.as_deref_mut()?;
        let star = matches!(val.node.as_ref(), Some(N::ColumnRef(c))
            if c.fields.len() == 1 && matches!(c.fields[0].node, Some(N::AStar(_))));
        if star {
            for col in &scope {
                targets.push(Node {
                    node: Some(N::ResTarget(Box::new(pg_query::protobuf::ResTarget {
                        name: col.name.clone(),
                        val: Some(Box::new(col.expr.clone())),
                        location: -1,
                        ..Default::default()
                    }))),
                });
            }
            continue;
        }
        if rt.name.is_empty() {
            if let Some(N::ColumnRef(c)) = val.node.as_ref() {
                if let Some(name) = bare(c) {
                    if scope.iter().any(|col| col.merged && col.name == name) {
                        rt.name = name.to_string();
                    }
                }
            }
        }
        rewrite(val, &scope)?;
        targets.push(Node {
            node: Some(N::ResTarget(rt)),
        });
    }
    copy.target_list = targets;
    Some(copy)
}

/// [`using_as_on`], with the columns its FROM exposes.
fn as_on(
    s: &SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<(SelectStmt, Vec<Col>)> {
    from_scope(s, lookup)?;
    let mut copy = s.clone();
    let mut scope = Vec::new();
    for f in &mut copy.from_clause {
        scope.extend(item(f, lookup)?);
    }
    if let Some(w) = copy.where_clause.as_deref_mut() {
        rewrite(w, &scope)?;
    }
    if let Some(h) = copy.having_clause.as_deref_mut() {
        rewrite(h, &scope)?;
    }
    for g in &mut copy.group_clause {
        rewrite(g, &scope)?;
    }
    // A bare ORDER BY name is an output column's first
    // (`findTargetlistEntrySQL92`): the qualified column an output of that
    // name reads, or as written when the output is another expression.
    // Any other ORDER BY expression reads the input columns.
    let mut outputs: Vec<(String, Option<Node>)> = Vec::new();
    for t in &copy.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_ref() else {
            continue;
        };
        let val = rt.val.as_deref();
        let col = match val.and_then(|v| v.node.as_ref()) {
            Some(N::ColumnRef(c)) => Some(c),
            _ => None,
        };
        // A bare input column's output stands for that column.
        if col.is_some_and(|c| bare(c).is_some_and(|b| rt.name.is_empty() || rt.name == b)) {
            continue;
        }
        let name = if rt.name.is_empty() {
            match col
                .and_then(|c| c.fields.last())
                .and_then(|f| f.node.as_ref())
            {
                Some(N::String(s)) => s.sval.clone(),
                _ => continue,
            }
        } else {
            rt.name.clone()
        };
        outputs.push((name, col.and(val.cloned())));
    }
    for o in &mut copy.sort_clause {
        let Some(N::SortBy(sb)) = o.node.as_mut() else {
            return None;
        };
        let key = sb.node.as_deref_mut()?;
        let name = match key.node.as_ref() {
            Some(N::ColumnRef(c)) => bare(c).map(str::to_string),
            _ => None,
        };
        match name.and_then(|n| outputs.iter().find(|(o, _)| *o == n)) {
            Some((_, Some(col))) => *key = col.clone(),
            Some((_, None)) => {}
            None => rewrite(key, &scope)?,
        }
    }
    Some((copy, scope))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(name: &str) -> Option<TableDef> {
        let cols = |a: &str| {
            vec![
                secantus_pgcatalog::Column::new("a", a, false),
                secantus_pgcatalog::Column::new("b", "text", false),
            ]
        };
        match name {
            "e" | "k" | "m" => Some(TableDef::new(name, cols("int4"))),
            "w" => Some(TableDef::new(name, cols("int8"))),
            _ => None,
        }
    }

    /// The statement as `using_as_on` leaves it, or `None` when it is not
    /// rewritten.
    fn rewritten(sql: &str) -> Option<String> {
        let mut parsed = pg_query::parse(sql).expect("parses").protobuf;
        let stmt = parsed.stmts[0].stmt.as_mut().expect("a statement");
        let Some(N::SelectStmt(s)) = stmt.node.as_mut() else {
            panic!("a SELECT")
        };
        **s = using_as_on(s, &lookup)?;
        Some(pg_query::deparse(&parsed).expect("deparses"))
    }

    /// A USING join's quals are each side's column equal, and a merged
    /// column the left side's, the right's under a RIGHT join, a COALESCE
    /// of both under a FULL one, and under an INNER one the uncoerced side's
    /// (`transformJoinUsingClause`, `buildMergedJoinVar`; RP-1167).
    #[test]
    fn a_using_join_is_written_as_its_on_join() {
        for (sql, expected) in [
            (
                "select * from e join k using (a) where a > 0",
                "SELECT * FROM e JOIN k ON e.a = k.a WHERE e.a > 0",
            ),
            (
                "select * from e right join k using (a) where a > 0",
                "SELECT * FROM e RIGHT JOIN k ON e.a = k.a WHERE k.a > 0",
            ),
            (
                "select * from e full join k using (a, b) where a > 0",
                "SELECT * FROM e FULL JOIN k ON e.a = k.a AND e.b = k.b \
                 WHERE COALESCE(e.a, k.a) > 0",
            ),
            (
                "select * from e join w using (a) where a > 0",
                "SELECT * FROM e JOIN w ON e.a = w.a WHERE w.a > 0",
            ),
            (
                "select * from e natural join k",
                "SELECT * FROM e JOIN k ON e.a = k.a AND e.b = k.b",
            ),
            (
                "select * from e full join k using (a) join m using (a)",
                "SELECT * FROM e FULL JOIN k ON e.a = k.a JOIN m ON COALESCE(e.a, k.a) = m.a",
            ),
            // A bare ORDER BY name is the output column of that name.
            (
                "select k.a from e join k using (a) order by a, a + 1",
                "SELECT k.a FROM e JOIN k ON e.a = k.a ORDER BY k.a, e.a + 1",
            ),
            // A name two sides expose stays as written.
            (
                "select * from (e join k using (a)) join m on a = m.a",
                "SELECT * FROM e JOIN k ON e.a = k.a JOIN m ON a = m.a",
            ),
        ] {
            assert_eq!(rewritten(sql).as_deref(), Some(expected), "{sql}");
        }
    }

    /// A rewrite of a statement over a catalog.
    type Rewrite = fn(&SelectStmt, &dyn Fn(&str) -> Option<TableDef>) -> Option<SelectStmt>;

    /// The statement as `f` leaves it, or `None`.
    fn with(f: Rewrite, sql: &str) -> Option<String> {
        let mut parsed = pg_query::parse(sql).expect("parses").protobuf;
        let stmt = parsed.stmts[0].stmt.as_mut().expect("a statement");
        let Some(N::SelectStmt(s)) = stmt.node.as_mut() else {
            panic!("a SELECT")
        };
        **s = f(s, &lookup)?;
        Some(pg_query::deparse(&parsed).expect("deparses"))
    }

    /// A FROM subquery's side is joined by the columns it shows (RP-1337).
    #[test]
    fn a_subquery_side_is_joined_by_its_columns() {
        assert_eq!(
            rewritten("select * from e join (select a from k) s using (a) where a > 0").as_deref(),
            Some("SELECT * FROM e JOIN (SELECT a FROM k) s ON e.a = s.a WHERE e.a > 0")
        );
    }

    /// The planner reads a WHERE on a merged column that is a side's own
    /// column as on that column; a FULL join's COALESCE and a column whose
    /// sides differ in type stay as written (RP-1337).
    #[test]
    fn a_where_on_a_merged_column_is_on_its_side() {
        for (sql, expected) in [
            (
                "select * from e join k using (a) where a = 5",
                Some("SELECT * FROM e JOIN k USING (a) WHERE e.a = 5"),
            ),
            (
                "select * from e right join k using (a) where a = 5",
                Some("SELECT * FROM e RIGHT JOIN k USING (a) WHERE k.a = 5"),
            ),
            ("select * from e full join k using (a) where a = 5", None),
            ("select * from e join w using (a) where a = 5", None),
            ("select * from e join k using (a) where e.b = 'x'", None),
        ] {
            assert_eq!(with(where_on_sides, sql).as_deref(), expected, "{sql}");
        }
    }

    /// The whole statement as parse analysis leaves it: `*` written out
    /// and a bare merged column read by its expression under its name.
    #[test]
    fn a_whole_statement_reads_its_columns_with_no_using_left() {
        for (sql, expected) in [
            (
                "select * from e join k using (a)",
                Some("SELECT e.a AS a, e.b AS b, k.b AS b FROM e JOIN k ON e.a = k.a"),
            ),
            (
                "select a, e.b from e full join k using (a)",
                Some("SELECT COALESCE(e.a, k.a) AS a, e.b FROM e FULL JOIN k ON e.a = k.a"),
            ),
            (
                "select a from e join k using (a) where exists (select 1 from m where m.b = b)",
                None,
            ),
        ] {
            assert_eq!(with(using_as_on_whole, sql).as_deref(), expected, "{sql}");
        }
    }

    #[test]
    fn a_statement_this_does_not_rewrite_is_left_alone() {
        for sql in [
            "select * from e join k on e.a = k.a",
            "select * from e join k using (a) as j",
            "select * from (e join k using (a)) x",
            "select * from e join nope using (a)",
            "with c as (select 1) select * from e join k using (a)",
        ] {
            assert_eq!(rewritten(sql), None, "{sql}");
        }
    }
}
