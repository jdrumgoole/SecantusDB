//! `pull_up_simple_subquery` for an EXPLAINed SELECT (RP-422): a simple
//! FROM-subquery is merged into its parent, so `select * from (select *
//! from e where a > 5) s` plans as `select * from e where a > 5` -- `Seq
//! Scan on e` with `Filter: (a > 5)`, no Subquery Scan.
//!
//! Rewritten here: a parent whose one FROM item is a non-LATERAL
//! subquery with no column alias list, over a subquery that reads one
//! plain table with at most a WHERE, and whose output is `*` or plain
//! column references. Every parent reference must name one of the
//! subquery's columns. Anything else (a star over a column list, a
//! sublink, a set operation, an aggregate, a LIMIT) is left as written.

use super::*;
use pg_query::protobuf::{BoolExpr, BoolExprType, ColumnRef, Node, SelectStmt};

pub(crate) fn string_fields(c: &ColumnRef) -> Option<Vec<String>> {
    c.fields
        .iter()
        .map(|f| match f.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.clone()),
            _ => None,
        })
        .collect()
}

fn string_node(s: &str) -> Node {
    Node {
        node: Some(N::String(pg_query::protobuf::String { sval: s.into() })),
    }
}

/// A subquery `pull_up_simple_subquery` would merge: (its table's name in
/// the FROM, output name -> the column it reads).
fn simple(
    sub: &SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<(String, Vec<(String, String)>)> {
    let plain = sub.op == pg_query::protobuf::SetOperation::SetopNone as i32
        && sub.with_clause.is_none()
        && sub.group_clause.is_empty()
        && sub.having_clause.is_none()
        && sub.distinct_clause.is_empty()
        && sub.limit_count.is_none()
        && sub.limit_offset.is_none()
        && sub.sort_clause.is_empty()
        && sub.window_clause.is_empty()
        && sub.locking_clause.is_empty()
        && sub.into_clause.is_none()
        && sub.values_lists.is_empty();
    if !plain {
        return None;
    }
    let [item] = sub.from_clause.as_slice() else {
        return None;
    };
    let Some(N::RangeVar(rv)) = item.node.as_ref() else {
        return None;
    };
    if !rv.inh || rv.alias.as_ref().is_some_and(|a| !a.colnames.is_empty()) {
        return None;
    }
    let def = lookup(&rv.relname)?;
    let name = rv
        .alias
        .as_ref()
        .map(|a| a.aliasname.clone())
        .unwrap_or_else(|| rv.relname.clone());
    if let Some(w) = sub.where_clause.as_deref() {
        let mut sublink = false;
        let mut w = w.clone();
        walk_expr(&mut w, &mut |x| {
            sublink |= matches!(x.node.as_ref(), Some(N::SubLink(_)));
            Ok(())
        })
        .ok()?;
        if sublink {
            return None;
        }
    }
    let mut cols = Vec::new();
    for t in &sub.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_ref() else {
            return None;
        };
        let Some(N::ColumnRef(c)) = rt.val.as_deref().and_then(|v| v.node.as_ref()) else {
            return None;
        };
        match string_fields(c) {
            Some(parts) => {
                let col = match parts.as_slice() {
                    [col] => col,
                    [rel, col] if *rel == name => col,
                    _ => return None,
                };
                def.column(col)?;
                let out = if rt.name.is_empty() {
                    col.clone()
                } else {
                    rt.name.clone()
                };
                cols.push((out, col.clone()));
            }
            // `*` alone: the table's own columns.
            None if c.fields.len() == 1 && sub.target_list.len() == 1 => {
                for c in &def.columns {
                    cols.push((c.name.clone(), c.name.clone()));
                }
            }
            None => return None,
        }
    }
    // Two outputs of one name are ambiguous to the parent.
    for (i, (a, _)) in cols.iter().enumerate() {
        if cols[..i].iter().any(|(b, _)| a == b) {
            return None;
        }
    }
    Some((name, cols))
}

pub(crate) fn and_args(n: Node, out: &mut Vec<Node>) {
    if let Some(N::BoolExpr(b)) = n.node.as_ref() {
        if BoolExprType::try_from(b.boolop) == Ok(BoolExprType::AndExpr) {
            out.extend(b.args.iter().cloned());
            return;
        }
    }
    out.push(n);
}

/// Merge `query`'s one simple FROM-subquery into it. Leaves the statement
/// untouched unless every reference rewrites.
pub(crate) fn pull_up_simple_subquery(
    query: &mut N,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Result<()> {
    let N::SelectStmt(s) = query else {
        return Ok(());
    };
    if s.op != pg_query::protobuf::SetOperation::SetopNone as i32 || s.with_clause.is_some() {
        return Ok(());
    }
    let [item] = s.from_clause.as_slice() else {
        return Ok(());
    };
    let Some(N::RangeSubselect(r)) = item.node.as_ref() else {
        return Ok(());
    };
    let Some(alias) = r.alias.as_ref() else {
        return Ok(());
    };
    if r.lateral || !alias.colnames.is_empty() {
        return Ok(());
    }
    let Some(N::SelectStmt(sub)) = r.subquery.as_deref().and_then(|q| q.node.as_ref()) else {
        return Ok(());
    };
    let Some((name, cols)) = simple(sub, lookup) else {
        return Ok(());
    };
    let alias = alias.aliasname.clone();
    let star_inner = matches!(
        sub.target_list.as_slice(),
        [t] if matches!(
            t.node.as_ref(),
            Some(N::ResTarget(rt)) if matches!(
                rt.val.as_deref().and_then(|v| v.node.as_ref()),
                Some(N::ColumnRef(c)) if string_fields(c).is_none()
            )
        )
    );
    let mut copy = s.clone();
    let mut ok = true;
    // A bare column reference in the output keeps its name.
    for t in &mut copy.target_list {
        if let Some(N::ResTarget(rt)) = t.node.as_mut() {
            if rt.name.is_empty() {
                if let Some(N::ColumnRef(c)) = rt.val.as_deref().and_then(|v| v.node.as_ref()) {
                    if let Some(last) = string_fields(c).and_then(|p| p.last().cloned()) {
                        rt.name = last;
                    }
                }
            }
        }
    }
    let mut rewrite = |x: &mut Node| -> Result<()> {
        match x.node.as_mut() {
            Some(N::SubLink(_)) => ok = false,
            Some(N::ColumnRef(c)) => {
                let col = match string_fields(c) {
                    Some(parts) => match parts.as_slice() {
                        [col] => col.clone(),
                        [rel, col] if *rel == alias => col.clone(),
                        _ => {
                            ok = false;
                            return Ok(());
                        }
                    },
                    // `*` or `s.*`: only over the table's own star.
                    None => {
                        if !star_inner {
                            ok = false;
                        } else if c.fields.len() == 2 {
                            c.fields[0] = string_node(&name);
                        }
                        return Ok(());
                    }
                };
                match cols.iter().find(|(out, _)| *out == col) {
                    Some((_, inner)) => {
                        c.fields = vec![string_node(&name), string_node(inner)];
                    }
                    None => ok = false,
                }
            }
            _ => {}
        }
        Ok(())
    };
    for t in &mut copy.target_list {
        walk_expr(t, &mut rewrite)?;
    }
    if let Some(w) = copy.where_clause.as_deref_mut() {
        walk_expr(w, &mut rewrite)?;
    }
    if let Some(h) = copy.having_clause.as_deref_mut() {
        walk_expr(h, &mut rewrite)?;
    }
    for n in copy
        .group_clause
        .iter_mut()
        .chain(copy.sort_clause.iter_mut())
        .chain(copy.distinct_clause.iter_mut())
    {
        walk_expr(n, &mut rewrite)?;
    }
    if !ok || !copy.window_clause.is_empty() || !copy.locking_clause.is_empty() {
        return Ok(());
    }
    // The subquery's quals go first: `deconstruct_jointree` distributes the
    // lower jointree's before the parent's.
    let mut quals = Vec::new();
    if let Some(w) = sub.where_clause.as_deref() {
        and_args(w.clone(), &mut quals);
    }
    if let Some(w) = copy.where_clause.take() {
        and_args(*w, &mut quals);
    }
    copy.where_clause = match quals.len() {
        0 => None,
        1 => quals.pop().map(Box::new),
        _ => Some(Box::new(Node {
            node: Some(N::BoolExpr(Box::new(BoolExpr {
                xpr: None,
                boolop: BoolExprType::AndExpr as i32,
                args: quals,
                location: -1,
            }))),
        })),
    };
    copy.from_clause = sub.from_clause.clone();
    *s = copy;
    Ok(())
}

/// The relation name a FROM-side placeholder carries while the pulled-up
/// side's references are rewritten: no SQL name can be it.
const PLACEHOLDER: &str = "\u{1f}pulled-up";

/// A JOIN side `pull_up_subqueries` replaces by its own FROM item
/// (RP-1157): the item, the CTE it inlines (to drop from the WITH), and
/// each column the side shows -> (the relation of the item that holds
/// it, that relation's column).
struct PulledSide {
    item: Node,
    cte: Option<String>,
    columns: Vec<(String, (String, String))>,
    /// Its WHERE, each column qualified, for the JOIN's ON.
    quals: Option<Node>,
}

/// The plain relations of a FROM item a side pulls up to: one relation,
/// or a JOIN tree of them with ON clauses, each `(refname, columns)`.
fn side_relations(
    n: &Node,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    out: &mut Vec<(String, Vec<String>)>,
) -> Option<()> {
    match n.node.as_ref()? {
        N::RangeVar(rv) => {
            if !rv.schemaname.is_empty()
                || rv.alias.as_ref().is_some_and(|a| !a.colnames.is_empty())
            {
                return None;
            }
            // A view that pulls up in turn shows its own columns, and is
            // pulled up once it is a JOIN's side.
            let columns = if crate::is_view(&rv.relname) {
                let (_, side) = pulled_side(n, &[], false, true, lookup)?;
                side.columns.into_iter().map(|(name, _)| name).collect()
            } else {
                let def = lookup(&rv.relname)?;
                def.columns.iter().map(|c| c.name.clone()).collect()
            };
            out.push((join_removal::shown_name(rv), columns));
            Some(())
        }
        // A USING or NATURAL join merges its columns, and an aliased one
        // hides its sides' names: neither is mapped here.
        N::JoinExpr(j)
            if !j.is_natural
                && j.using_clause.is_empty()
                && j.alias.is_none()
                && j.join_using_alias.is_none()
                && j.quals.is_some() =>
        {
            side_relations(j.larg.as_deref()?, lookup, out)?;
            side_relations(j.rarg.as_deref()?, lookup, out)
        }
        _ => None,
    }
}

/// What a JOIN side's body pulls up to: its FROM item, each column it
/// shows, and its WHERE.
pub(crate) type Body = (Node, Vec<(String, (String, String))>, Option<Node>);

/// The body of a JOIN side as `is_simple_subquery` takes it, and what it
/// pulls up to: a plain SELECT of one FROM item of plain relations, whose
/// outputs are bare column references, renamed by `names`. A WHERE only
/// where `allow_where`: its quals become the JOIN's own, which is the same
/// query for an inner join's side and an outer join's nullable one.
pub(crate) fn pulled_body(
    sub: &SelectStmt,
    names: &[String],
    allow_where: bool,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<Body> {
    let plain = sub.op == pg_query::protobuf::SetOperation::SetopNone as i32
        && sub.with_clause.is_none()
        && (allow_where || sub.where_clause.is_none())
        && sub.group_clause.is_empty()
        && sub.having_clause.is_none()
        && sub.distinct_clause.is_empty()
        && sub.limit_count.is_none()
        && sub.limit_offset.is_none()
        && sub.sort_clause.is_empty()
        && sub.window_clause.is_empty()
        && sub.locking_clause.is_empty()
        && sub.into_clause.is_none()
        && sub.values_lists.is_empty();
    if !plain {
        return None;
    }
    let [item] = sub.from_clause.as_slice() else {
        return None;
    };
    // A sublink in a join's ON is its own scope, left as written.
    let whole = N::SelectStmt(Box::new(sub.clone()));
    if whole
        .nodes()
        .iter()
        .any(|(n, _, _, _)| matches!(n, pg_query::NodeRef::SubLink(_)))
    {
        return None;
    }
    let mut rels = Vec::new();
    side_relations(item, lookup, &mut rels)?;
    for (i, (a, _)) in rels.iter().enumerate() {
        if rels[..i].iter().any(|(b, _)| a == b) {
            return None;
        }
    }
    let mut columns: Vec<(String, (String, String))> = Vec::new();
    for t in &sub.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_ref() else {
            return None;
        };
        let Some(N::ColumnRef(c)) = rt.val.as_deref().and_then(|v| v.node.as_ref()) else {
            return None;
        };
        let star = |rel: Option<&str>| {
            rels.iter()
                .filter(|(r, _)| rel.is_none_or(|q| q == r))
                .flat_map(|(r, cols)| {
                    cols.iter()
                        .map(move |c| (c.clone(), (r.clone(), c.clone())))
                })
                .collect::<Vec<_>>()
        };
        match string_fields(c) {
            Some(parts) => {
                let (rel, col) = match parts.as_slice() {
                    [col] => {
                        let mut owners = rels.iter().filter(|(_, cols)| cols.contains(col));
                        let (rel, _) = owners.next()?;
                        if owners.next().is_some() {
                            return None;
                        }
                        (rel.clone(), col.clone())
                    }
                    [rel, col] => {
                        let (_, cols) = rels.iter().find(|(r, _)| r == rel)?;
                        if !cols.contains(col) {
                            return None;
                        }
                        (rel.clone(), col.clone())
                    }
                    _ => return None,
                };
                let out = if rt.name.is_empty() {
                    col.clone()
                } else {
                    rt.name.clone()
                };
                columns.push((out, (rel, col)));
            }
            None => match c.fields.as_slice() {
                [_] => columns.extend(star(None)),
                [q, _] => {
                    let Some(N::String(q)) = q.node.as_ref() else {
                        return None;
                    };
                    let shown = star(Some(&q.sval));
                    if shown.is_empty() {
                        return None;
                    }
                    columns.extend(shown);
                }
                _ => return None,
            },
        }
    }
    if names.len() > columns.len() {
        return None;
    }
    for (col, name) in columns.iter_mut().zip(names) {
        col.0 = name.clone();
    }
    // Two outputs of one name are ambiguous to the parent.
    for (i, (a, _)) in columns.iter().enumerate() {
        if columns[..i].iter().any(|(b, _)| a == b) {
            return None;
        }
    }
    // In the JOIN's ON the other side's names are visible too, so each
    // column the WHERE reads names its relation.
    let quals = match sub.where_clause.as_deref() {
        None => None,
        Some(w) => {
            let mut w = w.clone();
            let mut ok = true;
            let mut qualify = |x: &mut Node| -> Result<()> {
                match x.node.as_mut() {
                    Some(N::ColumnRef(c)) => match string_fields(c).as_deref() {
                        Some([col]) => {
                            let mut owners = rels.iter().filter(|(_, cols)| cols.contains(col));
                            match (owners.next(), owners.next()) {
                                (Some((rel, _)), None) => {
                                    c.fields = vec![string_node(rel), string_node(col)];
                                }
                                _ => ok = false,
                            }
                        }
                        Some([rel, _]) if rels.iter().any(|(r, _)| r == rel) => {}
                        _ => ok = false,
                    },
                    Some(N::SubLink(_)) => ok = false,
                    _ => {}
                }
                Ok(())
            };
            walk_expr(&mut w, &mut qualify).ok()?;
            if !ok {
                return None;
            }
            Some(w)
        }
    };
    Some((item.clone(), columns, quals))
}

/// The JOIN side `n` as `pull_up_subqueries` leaves it, when that is
/// another FROM item: a view that is not a security barrier, a CTE
/// `inline_cte` inlines, or a non-LATERAL FROM subquery, each simple.
fn pulled_side(
    n: &Node,
    ctes: &[(&pg_query::protobuf::CommonTableExpr, usize)],
    recursive: bool,
    allow_where: bool,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<(String, PulledSide)> {
    match n.node.as_ref()? {
        N::RangeVar(rv) if rv.schemaname.is_empty() => {
            let mut names = rv
                .alias
                .as_ref()
                .map(|a| join_removal::string_names(&a.colnames))
                .unwrap_or_default();
            let (body, cte) = if let Some((cte, refs)) =
                ctes.iter().find(|(c, _)| c.ctename == rv.relname)
            {
                // Its own column list names its columns first; an alias
                // list renames those again.
                let own = join_removal::string_names(&cte.aliascolnames);
                if names.is_empty() {
                    names = own;
                } else if !own.is_empty() {
                    return None;
                }
                let body = join_removal::inlined_cte(cte, *refs, recursive)?;
                // Read once, so read nowhere once it is pulled up.
                if *refs != 1 {
                    return None;
                }
                (body.clone(), Some(cte.ctename.clone()))
            } else if crate::is_view(&rv.relname) {
                if crate::is_security_barrier_view(&rv.relname) {
                    return None;
                }
                let N::SelectStmt(body) = parse_one(&crate::view_definition(&rv.relname)?).ok()?
                else {
                    return None;
                };
                (*body, None)
            } else {
                return None;
            };
            let (item, columns, quals) = pulled_body(&body, &names, allow_where, lookup)?;
            Some((
                join_removal::shown_name(rv),
                PulledSide {
                    item,
                    cte,
                    columns,
                    quals,
                },
            ))
        }
        N::RangeSubselect(rs) if !rs.lateral => {
            let alias = rs.alias.as_ref()?;
            let Some(N::SelectStmt(body)) = rs.subquery.as_deref()?.node.as_ref() else {
                return None;
            };
            let names = join_removal::string_names(&alias.colnames);
            let (item, columns, quals) = pulled_body(body, &names, allow_where, lookup)?;
            Some((
                alias.aliasname.clone(),
                PulledSide {
                    item,
                    cte: None,
                    columns,
                    quals,
                },
            ))
        }
        _ => None,
    }
}

/// Every name a FROM item anywhere in `stmt` is read under.
fn refnames(stmt: &N) -> Vec<String> {
    stmt.nodes()
        .into_iter()
        .filter_map(|(n, _, _, _)| match n {
            pg_query::NodeRef::RangeVar(rv) => Some(join_removal::shown_name(rv)),
            pg_query::NodeRef::RangeSubselect(rs) => rs.alias.as_ref().map(|a| a.aliasname.clone()),
            pg_query::NodeRef::RangeFunction(rf) => rf.alias.as_ref().map(|a| a.aliasname.clone()),
            pg_query::NodeRef::JoinExpr(j) => j.alias.as_ref().map(|a| a.aliasname.clone()),
            _ => None,
        })
        .collect()
}

/// Replace the first JOIN side of `n` that `pick` takes by a placeholder,
/// returning the side it replaced.
/// Where a pulled-up side's own quals go so that the query stays the
/// same: the ON of an inner join it is a side of, or of the outer join it
/// is the nullable side of; the WHERE, for a side no join above ever
/// null-extends; else nowhere, and a side with quals stays as written.
#[derive(Clone, Copy, PartialEq)]
enum QualPlace {
    On,
    Where,
    Nowhere,
}

/// `preserved`: no join above `n` null-extends it.
fn take_side(
    n: &mut Node,
    preserved: bool,
    pick: &mut dyn FnMut(&Node, QualPlace) -> bool,
) -> Option<Node> {
    use pg_query::protobuf::JoinType;
    let Some(N::JoinExpr(j)) = n.node.as_mut() else {
        return None;
    };
    let outer = if preserved {
        QualPlace::Where
    } else {
        QualPlace::Nowhere
    };
    // Each side's place for its quals, and whether it stays preserved.
    let sides = match JoinType::try_from(j.jointype).ok() {
        Some(JoinType::JoinInner) => [(QualPlace::On, preserved), (QualPlace::On, preserved)],
        Some(JoinType::JoinLeft) => [(outer, preserved), (QualPlace::On, false)],
        Some(JoinType::JoinRight) => [(QualPlace::On, false), (outer, preserved)],
        _ => [(QualPlace::Nowhere, false), (QualPlace::Nowhere, false)],
    };
    for (side, (place, kept)) in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
        .into_iter()
        .zip(sides)
        .filter_map(|(s, w)| s.map(|s| (s, w)))
    {
        if pick(side, place) {
            let placeholder = Node {
                node: Some(N::RangeVar(pg_query::protobuf::RangeVar {
                    relname: PLACEHOLDER.into(),
                    inh: true,
                    relpersistence: "p".into(),
                    ..Default::default()
                })),
            };
            return Some(std::mem::replace(side, placeholder));
        }
        if let Some(found) = take_side(side, kept, pick) {
            return Some(found);
        }
    }
    None
}

/// Drop the body of each FROM subquery of `n`; `lateral` when one is
/// LATERAL or a function, which could read the other items.
fn blank_subqueries(n: &mut Node, lateral: &mut bool) {
    match n.node.as_mut() {
        Some(N::RangeSubselect(rs)) => {
            *lateral |= rs.lateral;
            rs.subquery = None;
        }
        Some(N::RangeFunction(_) | N::RangeTableFunc(_) | N::RangeTableSample(_)) => {
            *lateral = true;
        }
        Some(N::JoinExpr(j)) => {
            for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
                .into_iter()
                .flatten()
            {
                blank_subqueries(side, lateral);
            }
        }
        _ => {}
    }
}

/// The AND of `args`, or the one of them.
pub(crate) fn and_of(mut args: Vec<Node>) -> Node {
    if args.len() == 1 {
        return args.remove(0);
    }
    Node {
        node: Some(N::BoolExpr(Box::new(BoolExpr {
            xpr: None,
            boolop: BoolExprType::AndExpr as i32,
            args,
            location: -1,
        }))),
    }
}

/// The names a FROM tree reads its items under, not those inside its
/// subqueries.
fn from_names(n: &Node, out: &mut Vec<String>) {
    match n.node.as_ref() {
        Some(N::RangeVar(rv)) => out.push(join_removal::shown_name(rv)),
        Some(N::RangeSubselect(rs)) => out.extend(rs.alias.as_ref().map(|a| a.aliasname.clone())),
        Some(N::RangeFunction(rf)) => out.extend(rf.alias.as_ref().map(|a| a.aliasname.clone())),
        Some(N::JoinExpr(j)) => {
            out.extend(j.alias.as_ref().map(|a| a.aliasname.clone()));
            for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                from_names(side, out);
            }
        }
        _ => {}
    }
}

/// The relations of each FROM subquery in the JOIN tree `n` that pulls
/// up in turn wherever it is.
fn pulled_later_names(
    n: &Node,
    ctes: &[(&pg_query::protobuf::CommonTableExpr, usize)],
    recursive: bool,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    out: &mut Vec<String>,
) {
    let Some(N::JoinExpr(j)) = n.node.as_ref() else {
        return;
    };
    for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
        if matches!(side.node.as_ref(), Some(N::RangeSubselect(_))) {
            // One with a WHERE may stay a subquery where it is: not
            // counted, which leaves the query as written.
            if let Some((_, p)) = pulled_side(side, ctes, recursive, false, lookup) {
                let mut rels = Vec::new();
                if side_relations(&p.item, lookup, &mut rels).is_some() {
                    out.extend(rels.into_iter().map(|(r, _)| r));
                }
            }
        }
        pulled_later_names(side, ctes, recursive, lookup, out);
    }
}

/// Rename the side's relations `(old, new)`: each is read under its new
/// name, and so is every column of it the side shows, its quals and its
/// joins' ONs read.
fn rename_relations(
    pulled: &mut PulledSide,
    renames: &[(String, String)],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<()> {
    if renames.is_empty() {
        return Some(());
    }
    let new_name = |old: &str| {
        renames
            .iter()
            .find(|(o, _)| o == old)
            .map(|(_, n)| n.clone())
    };
    fn relabel(n: &mut Node, new_name: &dyn Fn(&str) -> Option<String>) {
        match n.node.as_mut() {
            Some(N::RangeVar(rv)) => {
                if let Some(new) = new_name(&join_removal::shown_name(rv)) {
                    rv.alias = Some(pg_query::protobuf::Alias {
                        aliasname: new,
                        colnames: Vec::new(),
                    });
                }
            }
            Some(N::JoinExpr(j)) => {
                for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
                    .into_iter()
                    .flatten()
                {
                    relabel(side, new_name);
                }
            }
            _ => {}
        }
    }
    relabel(&mut pulled.item, &new_name);
    let mut requalify = |x: &mut Node| -> Result<()> {
        if let Some(N::ColumnRef(c)) = x.node.as_mut() {
            if let Some([rel, col]) = string_fields(c).as_deref() {
                if let Some(new) = new_name(rel) {
                    c.fields = vec![string_node(&new), string_node(col)];
                }
            }
        }
        Ok(())
    };
    walk_join_quals(&mut pulled.item, &mut requalify).ok()?;
    if let Some(q) = pulled.quals.as_mut() {
        walk_expr(q, &mut requalify).ok()?;
    }
    for (_, (rel, _)) in &mut pulled.columns {
        if let Some(new) = new_name(rel) {
            *rel = new;
        }
    }
    // The renamed item still shows what it did.
    let mut check = Vec::new();
    side_relations(&pulled.item, lookup, &mut check)
}

fn is_placeholder(n: &Node) -> bool {
    matches!(n.node.as_ref(), Some(N::RangeVar(rv)) if rv.relname == PLACEHOLDER)
}

/// Put `item` where the placeholder is, and its `quals` first in the ON
/// of the JOIN it is a side of: `deconstruct_jointree` distributes the
/// lower jointree's quals before the join's own.
fn fill_placeholder(n: &mut Node, item: &mut Option<Node>, quals: &mut Option<Node>) {
    let Some(N::JoinExpr(j)) = n.node.as_mut() else {
        return;
    };
    for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
        .into_iter()
        .flatten()
    {
        if is_placeholder(side) {
            if let Some(item) = item.take() {
                *side = item;
            }
            if let Some(q) = quals.take() {
                let mut args = Vec::new();
                and_args(q, &mut args);
                if let Some(on) = j.quals.take() {
                    and_args(*on, &mut args);
                }
                j.quals = Some(Box::new(and_of(args)));
            }
            return;
        }
        fill_placeholder(side, item, quals);
    }
}

/// The expressions of a JOIN tree: each ON.
fn walk_join_quals(n: &mut Node, visit: &mut dyn FnMut(&mut Node) -> Result<()>) -> Result<()> {
    if let Some(N::JoinExpr(j)) = n.node.as_mut() {
        if let Some(q) = j.quals.as_deref_mut() {
            walk_expr(q, visit)?;
        }
        for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
            .into_iter()
            .flatten()
        {
            walk_join_quals(side, visit)?;
        }
    }
    Ok(())
}

/// One JOIN side of `s` pulled up, or `None` when none is.
pub(crate) fn pull_up_one_side(
    s: &SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<SelectStmt> {
    let ctes = join_removal::statement_ctes(s);
    let recursive = s.with_clause.as_ref().is_some_and(|w| w.recursive);
    let cte_names: Vec<String> = ctes.iter().map(|(c, _)| c.ctename.clone()).collect();
    // Each side that pulls up, in FROM order, until one is taken.
    let mut nth = 0;
    let (mut copy, alias, pulled, place) = loop {
        let mut copy = s.clone();
        let mut seen = 0;
        let mut found: Option<(String, PulledSide, QualPlace)> = None;
        for item in &mut copy.from_clause {
            let mut pick = |side: &Node, place: QualPlace| {
                let allow_where = place != QualPlace::Nowhere;
                let Some((alias, p)) = pulled_side(side, &ctes, recursive, allow_where, lookup)
                else {
                    return false;
                };
                seen += 1;
                if seen <= nth {
                    return false;
                }
                found = Some((alias, p, place));
                true
            };
            if take_side(item, true, &mut pick).is_some() {
                break;
            }
        }
        let (alias, mut pulled, place) = found?;
        nth += 1;
        // Each relation it brings up is named after the rest of the
        // query's FROM, whose relations come first in the range table: one
        // whose name that FROM reads is `k_1` in EXPLAIN
        // (`set_rtable_names`). One a CTE or a subquery left as written
        // reads under its name, which comes after, or a CTE's own name,
        // leaves it as written. So does a side whose name is read twice.
        // The CTE it inlines is read nowhere else, so its body is not
        // among them.
        let mut rest = copy.clone();
        if let (Some(name), Some(with)) = (&pulled.cte, rest.with_clause.as_mut()) {
            with.ctes.retain(
                |c| !matches!(c.node.as_ref(), Some(N::CommonTableExpr(c)) if c.ctename == *name),
            );
        }
        let others = refnames(&N::SelectStmt(Box::new(rest.clone())));
        let mut inner = Vec::new();
        side_relations(&pulled.item, lookup, &mut inner)?;
        // A subquery that pulls up later is named after this one too,
        // so its relations count as the FROM's.
        let mut flat = Vec::new();
        for item in &rest.from_clause {
            from_names(item, &mut flat);
            pulled_later_names(item, &ctes, recursive, lookup, &mut flat);
        }
        let mut used: Vec<String> = others
            .iter()
            .chain(inner.iter().map(|(r, _)| r))
            .cloned()
            .collect();
        let mut renames = Vec::new();
        let mut clash = others.contains(&alias);
        for (r, _) in &inner {
            let count = |names: &[String]| names.iter().filter(|n| *n == r).count();
            if cte_names.contains(r) || count(&others) != count(&flat) {
                clash = true;
            } else if count(&others) > 0 {
                let unique = (1..)
                    .map(|i| format!("{r}_{i}"))
                    .find(|c| !used.contains(c))
                    .unwrap_or_default();
                used.push(unique.clone());
                renames.push((r.clone(), unique));
            }
        }
        if !clash {
            rename_relations(&mut pulled, &renames, lookup)?;
            break (rest, alias, pulled, place);
        }
    };
    let columns = &pulled.columns;
    // Every reference the query makes to the side must name it: an
    // unqualified one of a name it shows, a star, a sublink (whose scope
    // is its own) or a USING join leave the query as written. A FROM
    // item that could read it laterally does too. The query's other
    // subqueries and CTEs are scopes of their own, read without them.
    let mut lateral = false;
    let mut own = copy.clone();
    own.with_clause = None;
    for item in &mut own.from_clause {
        blank_subqueries(item, &mut lateral);
    }
    if lateral {
        return None;
    }
    let placed = N::SelectStmt(Box::new(own));
    for (n, _, _, _) in placed.nodes() {
        match n {
            pg_query::NodeRef::SubLink(_) => return None,
            pg_query::NodeRef::JoinExpr(j) if j.is_natural || !j.using_clause.is_empty() => {
                return None
            }
            pg_query::NodeRef::ColumnRef(c) => match string_fields(c) {
                Some(parts) => {
                    if let [col] = parts.as_slice() {
                        if columns.iter().any(|(out, _)| out == col) {
                            return None;
                        }
                    }
                }
                None => {
                    if c.fields.len() == 1 {
                        return None;
                    }
                    if matches!(c.fields.first().and_then(|f| f.node.as_ref()),
                        Some(N::String(q)) if q.sval == alias)
                    {
                        return None;
                    }
                }
            },
            _ => {}
        }
    }
    if !copy.window_clause.is_empty() || !copy.locking_clause.is_empty() {
        return None;
    }
    let mut ok = true;
    let mut rewrite = |x: &mut Node| -> Result<()> {
        if let Some(N::ColumnRef(c)) = x.node.as_mut() {
            if let Some(parts) = string_fields(c) {
                if let [rel, col] = parts.as_slice() {
                    if *rel == alias {
                        match columns.iter().find(|(out, _)| out == col) {
                            Some((_, (r, base))) => {
                                c.fields = vec![string_node(r), string_node(base)];
                            }
                            None => ok = false,
                        }
                    }
                }
            }
        }
        Ok(())
    };
    // A bare column reference in the output keeps its name.
    for t in &mut copy.target_list {
        if let Some(N::ResTarget(rt)) = t.node.as_mut() {
            if rt.name.is_empty() {
                if let Some(N::ColumnRef(c)) = rt.val.as_deref().and_then(|v| v.node.as_ref()) {
                    if let Some(last) = string_fields(c).and_then(|p| p.last().cloned()) {
                        rt.name = last;
                    }
                }
            }
        }
    }
    let walked: Result<()> = (|| {
        for t in &mut copy.target_list {
            walk_expr(t, &mut rewrite)?;
        }
        if let Some(w) = copy.where_clause.as_deref_mut() {
            walk_expr(w, &mut rewrite)?;
        }
        if let Some(h) = copy.having_clause.as_deref_mut() {
            walk_expr(h, &mut rewrite)?;
        }
        for n in copy
            .group_clause
            .iter_mut()
            .chain(copy.sort_clause.iter_mut())
            .chain(copy.distinct_clause.iter_mut())
        {
            walk_expr(n, &mut rewrite)?;
        }
        for item in &mut copy.from_clause {
            walk_join_quals(item, &mut rewrite)?;
        }
        Ok(())
    })();
    if walked.is_err() || !ok {
        return None;
    }
    // A reference the walk did not reach is left as written.
    let rewritten = N::SelectStmt(Box::new(copy.clone()));
    let missed = rewritten.nodes().into_iter().any(|(n, _, _, _)| {
        matches!(n, pg_query::NodeRef::ColumnRef(c)
            if c.fields.len() > 1
                && matches!(c.fields[0].node.as_ref(), Some(N::String(q)) if q.sval == alias))
    });
    if missed {
        return None;
    }
    let mut item = Some(pulled.item);
    let (mut quals, mut top) = match place {
        QualPlace::On => (pulled.quals, None),
        QualPlace::Where => (None, pulled.quals),
        QualPlace::Nowhere if pulled.quals.is_some() => return None,
        QualPlace::Nowhere => (None, None),
    };
    for from in &mut copy.from_clause {
        fill_placeholder(from, &mut item, &mut quals);
    }
    if item.is_some() || quals.is_some() {
        return None;
    }
    // Its quals go first: `deconstruct_jointree` distributes the lower
    // jointree's before the parent's.
    if let Some(q) = top.take() {
        let mut args = Vec::new();
        and_args(q, &mut args);
        if let Some(w) = copy.where_clause.take() {
            and_args(*w, &mut args);
        }
        copy.where_clause = Some(Box::new(and_of(args)));
    }
    if copy.with_clause.as_ref().is_some_and(|w| w.ctes.is_empty()) {
        copy.with_clause = None;
    }
    Some(copy)
}

/// `pull_up_subqueries` for the sides of an EXPLAINed SELECT's JOINs
/// (RP-1157): a view, a CTE read once or a FROM subquery that is a JOIN's
/// side, and is a plain SELECT of plain relations, is replaced by its FROM
/// item, and each reference to its columns by the column it reads -- so
/// `e left join kv on kv.a = e.a`, `kv` the view `select * from k`, plans
/// as `e left join k on k.a = e.a`, and a subquery of a join as that join
/// nested in the outer one. Repeated, so a view over a view pulls up too.
/// Anything this cannot prove it rewrites whole is left as written.
pub(crate) fn pull_up_join_sides(query: &mut N, lookup: &dyn Fn(&str) -> Option<TableDef>) {
    let N::SelectStmt(s) = query else {
        return;
    };
    if s.op != pg_query::protobuf::SetOperation::SetopNone as i32 {
        return;
    }
    for _ in 0..16 {
        match pull_up_one_side(s, lookup) {
            Some(next) => **s = next,
            None => return,
        }
    }
}

#[cfg(test)]
mod rp1157_join_side_pullup {
    use super::*;

    /// `sql` with its JOIN sides pulled up, as SQL; tables `e`, `k` and
    /// `u`, each `(a int, b text)`.
    fn pulled(sql: &str) -> String {
        let lookup = |name: &str| -> Option<TableDef> {
            matches!(name, "e" | "k" | "u").then(|| {
                TableDef::new(
                    name,
                    vec![
                        secantus_pgcatalog::Column::new("a", "int4", false),
                        secantus_pgcatalog::Column::new("b", "text", false),
                    ],
                )
            })
        };
        let tree = pg_query::parse(sql).unwrap();
        let mut q = tree.protobuf.stmts[0]
            .stmt
            .as_ref()
            .unwrap()
            .node
            .clone()
            .unwrap();
        pull_up_join_sides(&mut q, &lookup);
        Node { node: Some(q) }.deparse().unwrap()
    }

    #[test]
    fn a_subquery_of_a_join_is_that_join() {
        assert_eq!(
            pulled(
                "select e.b from e left join (select k.a from k join u on u.a = k.a) s \
                 on s.a = e.a"
            ),
            "SELECT e.b AS b FROM e LEFT JOIN (k JOIN u ON u.a = k.a) ON k.a = e.a"
        );
    }

    #[test]
    fn its_columns_are_read_by_the_names_it_shows() {
        assert_eq!(
            pulled("select e.b, s.x from e join (select a as x, b from k) s on s.x = e.a"),
            "SELECT e.b AS b, k.a AS x FROM e JOIN k ON k.a = e.a"
        );
        assert_eq!(
            pulled("select s.b from e left join (select * from k) s(x) on s.x = e.a"),
            "SELECT k.b AS b FROM e LEFT JOIN k ON k.a = e.a"
        );
    }

    /// A once-read CTE is inlined, and leaves the WITH.
    #[test]
    fn a_cte_read_once_is_its_table() {
        assert_eq!(
            pulled("with c as (select * from k) select c.b from e left join c on c.a = e.a"),
            "SELECT k.b AS b FROM e LEFT JOIN k ON k.a = e.a"
        );
    }

    /// Its WHERE joins the ON of an inner join or an outer join's nullable
    /// side, first, and the WHERE for a side nothing null-extends; a FULL
    /// join's side keeps it.
    #[test]
    fn its_where_goes_where_the_query_stays_the_same() {
        assert_eq!(
            pulled(
                "select s.b from e left join (select * from k where b = 'v') s \
                 on s.a = e.a and s.b > 'a'"
            ),
            "SELECT k.b AS b FROM e LEFT JOIN k ON k.b = 'v' AND k.a = e.a AND k.b > 'a'"
        );
        assert_eq!(
            pulled(
                "select s.b from (select * from k where b = 'v') s left join e \
                 on s.a = e.a where e.b = 'w'"
            ),
            "SELECT k.b AS b FROM k LEFT JOIN e ON k.a = e.a WHERE k.b = 'v' AND e.b = 'w'"
        );
        let full = "select s.b from e full join (select * from k where b = 'v') s on s.a = e.a";
        assert_eq!(
            pulled(full),
            pg_query::parse(full).unwrap().deparse().unwrap()
        );
    }

    /// A relation the FROM already reads under its name is renamed
    /// `name_N`, as EXPLAIN names it.
    #[test]
    fn a_relation_of_a_name_read_already_is_renamed() {
        assert_eq!(
            pulled("select s.b from e left join (select * from e) s on s.a = e.a"),
            "SELECT e_1.b AS b FROM e LEFT JOIN e e_1 ON e_1.a = e.a"
        );
        assert_eq!(
            pulled(
                "select s.b, t.b from e left join (select * from e) s on s.a = e.a \
                 left join (select * from e) t on t.a = e.a"
            ),
            "SELECT e_1.b AS b, e_2.b AS b FROM e LEFT JOIN e e_1 ON e_1.a = e.a \
             LEFT JOIN e e_2 ON e_2.a = e.a"
        );
    }

    /// What it cannot rewrite whole is left as written: an unqualified
    /// reference, a star, a sublink, a USING join, a subquery that is not
    /// simple, a LATERAL item that could read the side.
    #[test]
    fn what_it_cannot_prove_is_left_as_written() {
        for sql in [
            "select b from e left join (select a as x, b from k) s on s.x = e.a",
            "select * from e left join (select * from k) s on s.a = e.a",
            "select s.b from e left join (select * from k) s on s.a = e.a \
             where exists (select 1 from u)",
            "select s.b from e left join (select * from k) s using (a)",
            "select s.b from e left join (select distinct a, b from k) s on s.a = e.a",
            "select s.b from e left join (select a, b from k limit 1) s on s.a = e.a",
            "select s.b from e left join (select a + 1 as a, b from k) s on s.a = e.a",
            "select l.x from e left join (select * from k) s on s.a = e.a, \
             lateral (select s.a as x) l",
            "select g from e left join (select * from k) s on s.a = e.a, \
             generate_series(s.a, 3) g",
        ] {
            assert_eq!(
                pulled(sql),
                pg_query::parse(sql).unwrap().deparse().unwrap(),
                "{sql}"
            );
        }
    }
}
