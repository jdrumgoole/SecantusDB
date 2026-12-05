//! A `security_barrier` view joined to a table in an EXPLAINed SELECT
//! (RP-1326). `is_simple_subquery` refuses to pull such a view up, so the
//! planner joins its subquery's path (`cost_subqueryscan`), reads none of
//! its columns' statistics (`examine_simple_variable` stops at an RTE
//! marked `security_barrier`) and has no index of its table to read in an
//! order, probe or prove unique. `set_plan_references` then removes the
//! Subquery Scan where it only passes the subquery's columns through
//! (`trivial_subqueryscan`).
//!
//! The query is planned with the view's table in the view's place, beside
//! the query as written: [`BarrierJoin`] says which relation stands for
//! the view and what the scan's node needs to be drawn. The server, which
//! has the statistics, takes that plan where it can price it.
//!
//! Recognised here: a plain SELECT of one join of a table and such a view,
//! inner (a comma join too), LEFT or RIGHT, on one equality of a column of
//! each, where the view reads one table's columns, each once, with no
//! WHERE on the one joined. The query's own WHERE may restrict only the
//! table, never by its join column: a restriction of either would reach
//! into the view's subquery (`subquery_push_qual`), where a leakproof one
//! is pushed and any other is not.

use super::*;
use pg_query::protobuf::{
    Alias, JoinExpr, JoinType, Node, RangeSubselect, RangeVar, SelectStmt, SetOperation,
};
use subquery_pullup::{and_args, and_of, pull_up_one_side, pulled_body, string_fields};

/// An EXPLAINed join to a `security_barrier` view, planned with the view's
/// table in its place (RP-1326).
#[derive(Debug, Clone, PartialEq)]
pub struct BarrierJoin {
    /// The EXPLAIN of that plan.
    pub joined: Box<Statement>,
    pub side: BarrierSide,
}

/// The relation of a [`BarrierJoin`]'s plan that stands for the view.
#[derive(Debug, Clone, PartialEq)]
pub struct BarrierSide {
    /// The name its table is read under, which its scan prints where the
    /// Subquery Scan is removed.
    pub alias: String,
    /// The name the view is read under, which its Subquery Scan prints.
    pub view: String,
    /// The name its table's scan prints under that Subquery Scan, whose
    /// own name then comes first (`set_rtable_names`).
    pub under: String,
    /// The join column as an expression above the scan prints it: the
    /// view's, and its table's.
    pub key: (String, String),
    /// The columns the join reads of the view are all it shows, in its
    /// order: its scan is trivial whatever target list it is given.
    pub all_in_order: bool,
    /// The type and typmod of each column the join does not read, which
    /// the subquery computes as a NULL (`remove_unused_subquery_outputs`).
    pub unread: Vec<(String, i32)>,
}

fn plain(s: &SelectStmt) -> bool {
    s.op == SetOperation::SetopNone as i32
        && s.with_clause.is_none()
        && s.group_clause.is_empty()
        && s.having_clause.is_none()
        && s.distinct_clause.is_empty()
        && s.limit_count.is_none()
        && s.limit_offset.is_none()
        && s.sort_clause.is_empty()
        && s.window_clause.is_empty()
        && s.locking_clause.is_empty()
        && s.into_clause.is_none()
        && s.values_lists.is_empty()
}

/// `rel.column`, both named.
fn qualified(n: &Node) -> Option<(String, String)> {
    let N::ColumnRef(c) = n.node.as_ref()? else {
        return None;
    };
    match string_fields(c)?.as_slice() {
        [rel, col] => Some((rel.clone(), col.clone())),
        _ => None,
    }
}

/// `n` as `a.x = b.y`.
pub(crate) fn equality(n: &Node) -> Option<[(String, String); 2]> {
    let N::AExpr(e) = n.node.as_ref()? else {
        return None;
    };
    let op = match e.name.as_slice() {
        [op] => op,
        _ => return None,
    };
    if e.kind != pg_query::protobuf::AExprKind::AexprOp as i32
        || !matches!(op.node.as_ref(), Some(N::String(s)) if s.sval == "=")
    {
        return None;
    }
    Some([
        qualified(e.lexpr.as_deref()?)?,
        qualified(e.rexpr.as_deref()?)?,
    ])
}

/// Whether `n` is `column < constant`, or `<=`, `>` or `>=`.
fn bounds(n: &Node) -> bool {
    let Some(N::AExpr(e)) = n.node.as_ref() else {
        return false;
    };
    let is = |side: Option<&Node>, column: bool| match side.and_then(|s| s.node.as_ref()) {
        Some(N::ColumnRef(_)) => column,
        Some(N::AConst(_)) => !column,
        _ => false,
    };
    e.kind == pg_query::protobuf::AExprKind::AexprOp as i32
        && matches!(e.name.as_slice(), [op] if matches!(op.node.as_ref(),
            Some(N::String(s)) if matches!(s.sval.as_str(), "<" | "<=" | ">" | ">=")))
        && is(e.lexpr.as_deref(), true)
        && is(e.rexpr.as_deref(), false)
}

/// The plain relation a join's side reads, with no column aliases.
pub(crate) fn relation(n: Option<&Node>) -> Option<&RangeVar> {
    match n?.node.as_ref()? {
        N::RangeVar(rv)
            if rv.schemaname.is_empty()
                && rv.alias.as_ref().is_none_or(|a| a.colnames.is_empty()) =>
        {
            Some(rv)
        }
        _ => None,
    }
}

/// `rel.col` as an expression prints it.
fn shown(rel: &str, col: &str) -> String {
    format!(
        "{}.{}",
        scalar::quote_identifier(rel),
        scalar::quote_identifier(col)
    )
}

/// The one clause of an inner join of two relations (RP-1707), in FROM
/// order: `build_join_rel` makes a join relation's clauses once, for the
/// first pair of sides it is built from, and `create_join_clause` writes
/// a class's equality as that pair's first side and then its second,
/// however the ON or the WHERE wrote it and whichever side is the plan's
/// outer one. (A hash or merge join writes its outer side first itself.)
/// Only a clause of two bare columns that prints as just that is changed.
pub(crate) fn in_from_order(query: &N, mut conds: Vec<String>) -> Vec<String> {
    let swapped = || -> Option<(String, String)> {
        let N::SelectStmt(s) = query else {
            return None;
        };
        let (left, right, clause) = match s.from_clause.as_slice() {
            [item] => match item.node.as_ref()? {
                N::JoinExpr(j)
                    if j.jointype == JoinType::JoinInner as i32
                        && !j.is_natural
                        && j.using_clause.is_empty() =>
                {
                    (
                        relation(j.larg.as_deref())?,
                        relation(j.rarg.as_deref())?,
                        j.quals.as_deref()?.clone(),
                    )
                }
                _ => return None,
            },
            [l, r] => {
                let mut quals = Vec::new();
                and_args(s.where_clause.as_deref()?.clone(), &mut quals);
                quals.retain(|q| equality(q).is_some());
                let [clause] = quals.as_slice() else {
                    return None;
                };
                (relation(Some(l))?, relation(Some(r))?, clause.clone())
            }
            _ => return None,
        };
        let [a, b] = equality(&clause)?;
        let names = [left, right].map(join_removal::shown_name);
        if a.0 != names[1] || b.0 != names[0] {
            return None;
        }
        let (a, b) = (shown(&a.0, &a.1), shown(&b.0, &b.1));
        Some((format!("({a} = {b})"), format!("({b} = {a})")))
    };
    if let [cond] = conds.as_mut_slice() {
        if let Some((written, ordered)) = swapped() {
            if *cond == written {
                *cond = ordered;
            }
        }
    }
    conds
}

/// `query` with the table of the `security_barrier` view it joins in the
/// view's place; `None` for any query this does not recognise.
pub(crate) fn barrier_join_of(
    query: &N,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<(N, BarrierSide)> {
    let N::SelectStmt(s) = query else {
        return None;
    };
    if !plain(s) {
        return None;
    }
    let mut s = (**s).clone();
    // A `*` is the columns it lists.
    s = from_columns::resolved(&s, &[], lookup);
    // A comma join is the inner join its WHERE makes it
    // (`deconstruct_jointree` makes one list of both).
    if let [l, r] = s.from_clause.as_slice() {
        relation(Some(l))?;
        relation(Some(r))?;
        let join = JoinExpr {
            jointype: JoinType::JoinInner as i32,
            larg: Some(Box::new(l.clone())),
            rarg: Some(Box::new(r.clone())),
            ..Default::default()
        };
        s.from_clause = vec![Node {
            node: Some(N::JoinExpr(Box::new(join))),
        }];
    }
    let [item] = s.from_clause.as_mut_slice() else {
        return None;
    };
    let Some(N::JoinExpr(join)) = item.node.as_mut() else {
        return None;
    };
    if join.is_natural
        || !join.using_clause.is_empty()
        || join.alias.is_some()
        || join.join_using_alias.is_some()
    {
        return None;
    }
    let kind = JoinType::try_from(join.jointype).ok()?;
    let (left, right) = (
        relation(join.larg.as_deref())?,
        relation(join.rarg.as_deref())?,
    );
    let barrier = |rv: &RangeVar| crate::is_security_barrier_view(&rv.relname);
    let (view_left, view, other) = match (barrier(left), barrier(right)) {
        (true, false) => (true, left.clone(), right.clone()),
        (false, true) => (false, right.clone(), left.clone()),
        _ => return None,
    };
    let view_name = join_removal::shown_name(&view);
    let other_name = join_removal::shown_name(&other);
    if crate::is_view(&other.relname)
        || view_name == other_name
        || (other.inh && !crate::inherit::descendants(&other.relname).is_empty())
    {
        return None;
    }
    let other_def = lookup(&other.relname)?;
    // The table's side may be restricted where no join null-extends it.
    let restrictable = match kind {
        JoinType::JoinInner => true,
        JoinType::JoinLeft => !view_left,
        JoinType::JoinRight => view_left,
        _ => return None,
    };

    // The one join clause: an inner join's ON and WHERE are one list.
    let (mut on, mut restrictions) = (Vec::new(), Vec::new());
    if let Some(q) = join.quals.take() {
        and_args(*q, &mut on);
    }
    if let Some(w) = s.where_clause.take() {
        and_args(*w, &mut restrictions);
    }
    if kind == JoinType::JoinInner {
        on.append(&mut restrictions);
        let (clauses, others) = on.into_iter().partition(|q| equality(q).is_some());
        (on, restrictions) = (clauses, others);
    }
    let [clause] = on.as_slice() else {
        return None;
    };
    let [a, b] = equality(clause)?;
    let (view_key, other_key) = if a.0 == view_name && b.0 == other_name {
        (a.1, b.1)
    } else if b.0 == view_name && a.0 == other_name {
        (b.1, a.1)
    } else {
        return None;
    };
    if !restrictions.is_empty() && !restrictable {
        return None;
    }

    // The view's body: one table, each column shown once.
    let N::SelectStmt(body) = parse_one(&crate::view_definition(&view.relname)?).ok()? else {
        return None;
    };
    let (base, columns, _) = pulled_body(&body, &[], true, lookup)?;
    let base = relation(Some(&base))?.clone();
    if crate::is_view(&base.relname)
        || (base.inh && !crate::inherit::descendants(&base.relname).is_empty())
    {
        return None;
    }
    let base_def = lookup(&base.relname)?;
    for (i, (_, (_, col))) in columns.iter().enumerate() {
        if columns[..i].iter().any(|(_, (_, c))| c == col) {
            return None;
        }
    }
    let base_of = |shown: &str| {
        columns
            .iter()
            .find(|(name, _)| name == shown)
            .map(|(_, (_, col))| col.clone())
    };
    let base_key = base_of(&view_key)?;

    // Compared by the types' own operator over bare columns, so no cast
    // prints (a varchar's `::text`), and with the statistics of neither a
    // boolean (two distinct values) nor a domain to look past.
    let (kt, ot) = (base_def.column(&base_key)?, other_def.column(&other_key)?);
    if kt.pg_type != ot.pg_type
        || !matches!(
            kt.pg_type.as_str(),
            "int2" | "int4" | "int8" | "text" | "date" | "timestamp" | "timestamptz" | "uuid"
        )
    {
        return None;
    }

    // A restriction of the key is the class's, so it reaches the view. The
    // view's own WHERE stays inside it, and no class may take it: a
    // conjunct that reads the key may only bound it, which leaves the join
    // clause as it is.
    let names_column = |n: &Node, name: &str| -> Option<bool> {
        let mut found = false;
        let mut copy = n.clone();
        walk_expr(&mut copy, &mut |x| {
            if let Some(N::ColumnRef(c)) = x.node.as_ref() {
                found |= string_fields(c).is_none_or(|p| p.last().is_some_and(|l| l == name));
            }
            Ok(())
        })
        .ok()?;
        Some(found)
    };
    let mut own_quals = Vec::new();
    if let Some(w) = body.where_clause.as_deref() {
        and_args(w.clone(), &mut own_quals);
    }
    for q in &own_quals {
        if names_column(q, &base_key)? && !bounds(q) {
            return None;
        }
    }
    for q in &restrictions {
        let mut own = true;
        let mut copy = q.clone();
        walk_expr(&mut copy, &mut |x| {
            match x.node.as_ref() {
                Some(N::ColumnRef(c)) => {
                    own &= match string_fields(c).as_deref() {
                        Some([rel, col]) => *rel == other_name && *col != other_key,
                        _ => false,
                    };
                }
                Some(N::SubLink(_)) => own = false,
                _ => {}
            }
            Ok(())
        })
        .ok()?;
        if !own {
            return None;
        }
    }

    // `build_base_rel_tlists`, then the join clause's: the order the view's
    // columns are in its relation's target list.
    let mut read: Vec<String> = Vec::new();
    for t in &s.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_ref() else {
            return None;
        };
        let val = rt.val.as_deref()?;
        if matches!(val.node.as_ref(), Some(N::AConst(_))) {
            continue;
        }
        let (rel, col) = qualified(val)?;
        if rel == view_name {
            base_of(&col)?;
            if !read.contains(&col) {
                read.push(col);
            }
        } else if rel != other_name {
            return None;
        }
    }
    if !read.contains(&view_key) {
        read.push(view_key.clone());
    }
    let all_in_order = read.iter().eq(columns.iter().map(|(name, _)| name));
    let unread = columns
        .iter()
        .filter(|(name, _)| !read.contains(name))
        .map(|(_, (_, col))| base_def.column(col).map(|c| (c.pg_type.clone(), c.typmod)))
        .collect::<Option<Vec<_>>>()?;

    // The view as the subquery it is, which pulls up as any other does.
    let subquery = Node {
        node: Some(N::RangeSubselect(Box::new(RangeSubselect {
            lateral: false,
            subquery: Some(Box::new(Node {
                node: Some(N::SelectStmt(body)),
            })),
            alias: Some(Alias {
                aliasname: view_name.clone(),
                colnames: Vec::new(),
            }),
        }))),
    };
    join.quals = Some(Box::new(and_of(on)));
    if view_left {
        join.larg = Some(Box::new(subquery));
    } else {
        join.rarg = Some(Box::new(subquery));
    }
    s.where_clause = (!restrictions.is_empty()).then(|| Box::new(and_of(restrictions)));
    let mut filtered = Vec::new();
    let pulled = pull_up_one_side(&s, &mut filtered, lookup)?;
    if !filtered.is_empty() {
        return None;
    }
    let [item] = pulled.from_clause.as_slice() else {
        return None;
    };
    let Some(N::JoinExpr(join)) = item.node.as_ref() else {
        return None;
    };
    let side = if view_left { &join.larg } else { &join.rarg };
    let alias = join_removal::shown_name(relation(side.as_deref())?);
    let base_name = join_removal::shown_name(&base);
    let under = std::iter::once(base_name.clone())
        .chain((1..).map(|i| format!("{base_name}_{i}")))
        .find(|n| *n != view_name && *n != other_name)?;
    let side = BarrierSide {
        under,
        key: (shown(&view_name, &view_key), shown(&alias, &base_key)),
        alias,
        view: view_name,
        all_in_order,
        unread,
    };
    Some((N::SelectStmt(Box::new(pulled)), side))
}

/// An EXPLAINed SELECT of a `security_barrier` view read alone, planned
/// as the subquery the view stays (RP-1704).
#[derive(Debug, Clone, PartialEq)]
pub struct BarrierRead {
    /// The EXPLAIN of the view's subquery, the query's WHERE pushed into
    /// it: the plan the Subquery Scan is drawn over.
    pub read: Box<Statement>,
    pub scan: BarrierScan,
}

/// The Subquery Scan of a [`BarrierRead`].
#[derive(Debug, Clone, PartialEq)]
pub struct BarrierScan {
    /// The name the view is read under, which the Subquery Scan prints.
    pub view: String,
    /// The name its table's scan prints under that Subquery Scan.
    pub under: String,
    /// The select list is the view's columns in order, so the Subquery
    /// Scan only passes them through and `set_plan_references` removes
    /// it (`trivial_subqueryscan`).
    pub trivial: bool,
    /// The type and typmod of each column of the view the select list
    /// does not read, which the subquery computes as a NULL
    /// (`remove_unused_subquery_outputs`).
    pub unread: Vec<(String, i32)>,
}

/// Whether `q`, a conjunct of a WHERE over the view `view`, is one
/// `subquery_push_qual` pushes into a `security_barrier` view's subquery:
/// one that calls no function not marked leakproof (`contain_leaked_vars`).
/// Recognised: a comparison of a column of an integer type with an integer
/// literal, or of a `text` one with a string literal (each operator of
/// those `proleakproof`, unlike `numeric`'s or `~~`), and IS [NOT] NULL.
fn pushed_into_barrier(q: &Node, view: &str, type_of: &dyn Fn(&str) -> Option<String>) -> bool {
    let column = |n: Option<&Node>| -> Option<String> {
        let Some(N::ColumnRef(c)) = n?.node.as_ref() else {
            return None;
        };
        match string_fields(c)?.as_slice() {
            [col] => Some(col.clone()),
            [rel, col] if rel == view => Some(col.clone()),
            _ => None,
        }
    };
    match q.node.as_ref() {
        Some(N::NullTest(t)) => !t.argisrow && column(t.arg.as_deref()).is_some(),
        Some(N::AExpr(e)) => {
            if e.kind != pg_query::protobuf::AExprKind::AexprOp as i32
                || !matches!(e.name.as_slice(), [op] if matches!(op.node.as_ref(),
                    Some(N::String(s)) if matches!(s.sval.as_str(),
                        "=" | "<>" | "!=" | "<" | "<=" | ">" | ">=")))
            {
                return false;
            }
            let (l, r) = (e.lexpr.as_deref(), e.rexpr.as_deref());
            let (col, constant) = match (column(l), column(r)) {
                (Some(c), None) => (c, r),
                (None, Some(c)) => (c, l),
                _ => return false,
            };
            // An integer literal cast to an integer type is folded to a
            // constant before the qual is pushed (`eval_const_expressions`).
            let (constant, int_cast) = match constant.and_then(|k| k.node.as_ref()) {
                Some(N::TypeCast(c)) => {
                    let to = c.type_name.as_ref().and_then(|t| match t.names.last() {
                        Some(Node {
                            node: Some(N::String(s)),
                        }) if t.typmods.is_empty() && t.array_bounds.is_empty() => {
                            Some(s.sval.as_str())
                        }
                        _ => None,
                    });
                    if !matches!(to, Some("int2" | "int4" | "int8")) {
                        return false;
                    }
                    (c.arg.as_deref(), true)
                }
                _ => (constant, false),
            };
            let Some(N::AConst(k)) = constant.and_then(|k| k.node.as_ref()) else {
                return false;
            };
            use pg_query::protobuf::a_const::Val;
            match (type_of(&col).as_deref(), &k.val) {
                (Some("int2" | "int4" | "int8"), Some(Val::Ival(_))) => !k.isnull,
                _ if int_cast => false,
                (Some("text"), Some(Val::Sval(_))) => !k.isnull,
                _ => false,
            }
        }
        _ => false,
    }
}

/// `query` as the subquery of the `security_barrier` view it reads alone,
/// its WHERE pushed into it and the subquery pulled up as any other is;
/// `None` for any query this does not recognise (RP-1704). PostgreSQL
/// plans the subquery on its own, then draws a Subquery Scan over it,
/// `cost_subqueryscan`'s, which `trivial_subqueryscan` removes where it
/// only passes the view's columns through.
///
/// Recognised: a plain SELECT of bare columns of the view, each once, or
/// its `*`, under a WHERE (if any) whose every conjunct is pushed
/// ([`pushed_into_barrier`]); the view reads one table's columns, each
/// once.
pub(crate) fn barrier_read_of(
    query: &N,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<(N, BarrierScan)> {
    let N::SelectStmt(s) = query else {
        return None;
    };
    if !plain(s) {
        return None;
    }
    let [item] = s.from_clause.as_slice() else {
        return None;
    };
    let view = relation(Some(item))?.clone();
    if !crate::is_security_barrier_view(&view.relname) {
        return None;
    }
    let view_name = join_removal::shown_name(&view);
    // A `*` is the columns it lists.
    let mut s = from_columns::resolved(s, &[], lookup);

    // The view's body: one table, each column shown once.
    let N::SelectStmt(body) = parse_one(&crate::view_definition(&view.relname)?).ok()? else {
        return None;
    };
    let (base, columns, _) = pulled_body(&body, &[], true, lookup)?;
    let base = relation(Some(&base))?.clone();
    if crate::is_view(&base.relname)
        || (base.inh && !crate::inherit::descendants(&base.relname).is_empty())
    {
        return None;
    }
    let base_def = lookup(&base.relname)?;
    for (i, (_, (_, col))) in columns.iter().enumerate() {
        if columns[..i].iter().any(|(_, (_, c))| c == col) {
            return None;
        }
    }
    let type_of = |shown: &str| -> Option<String> {
        let (_, (_, col)) = columns.iter().find(|(name, _)| name == shown)?;
        Some(base_def.column(col)?.pg_type.clone())
    };

    // Every conjunct of the WHERE is pushed into the subquery; one that
    // is not would stay on the Subquery Scan as its Filter.
    if let Some(w) = s.where_clause.as_deref() {
        let mut quals = Vec::new();
        and_args(w.clone(), &mut quals);
        if !quals
            .iter()
            .all(|q| pushed_into_barrier(q, &view_name, &type_of))
        {
            return None;
        }
    }

    // The columns the select list reads, in its order.
    let mut read: Vec<String> = Vec::new();
    for t in &s.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_ref() else {
            return None;
        };
        let Some(N::ColumnRef(c)) = rt.val.as_deref().and_then(|v| v.node.as_ref()) else {
            return None;
        };
        let col = match string_fields(c)?.as_slice() {
            [col] => col.clone(),
            [rel, col] if *rel == view_name => col.clone(),
            _ => return None,
        };
        type_of(&col)?;
        if read.contains(&col) {
            return None;
        }
        read.push(col);
    }
    let trivial = read.iter().eq(columns.iter().map(|(name, _)| name));
    let unread = columns
        .iter()
        .filter(|(name, _)| !read.contains(name))
        .map(|(_, (_, col))| base_def.column(col).map(|c| (c.pg_type.clone(), c.typmod)))
        .collect::<Option<Vec<_>>>()?;

    // The view as the subquery it is, pulled up as any other.
    s.from_clause = vec![Node {
        node: Some(N::RangeSubselect(Box::new(RangeSubselect {
            lateral: false,
            subquery: Some(Box::new(Node {
                node: Some(N::SelectStmt(body)),
            })),
            alias: Some(Alias {
                aliasname: view_name.clone(),
                colnames: Vec::new(),
            }),
        }))),
    }];
    let mut pulled = N::SelectStmt(Box::new(s));
    subquery_pullup::pull_up_simple_subquery(&mut pulled, lookup).ok()?;
    let N::SelectStmt(p) = &pulled else {
        return None;
    };
    match p.from_clause.as_slice() {
        [item] if relation(Some(item)).is_some() => {}
        _ => return None,
    }
    let base_name = join_removal::shown_name(&base);
    let under = std::iter::once(base_name.clone())
        .chain((1..).map(|i| format!("{base_name}_{i}")))
        .find(|n| *n != view_name)?;
    Some((
        pulled,
        BarrierScan {
            view: view_name,
            under,
            trivial,
            unread,
        },
    ))
}

#[cfg(test)]
mod rp1326_barrier_view {
    use super::*;

    /// `sql` with the barrier view's table in its place, as SQL, and what
    /// stands for the view; tables `e` and `k`, each `(a int, b text)`, and
    /// the barrier views `ks` over `k` and `kw`, which renames and filters.
    fn joined(sql: &str) -> Option<(String, BarrierSide)> {
        let lookup = |name: &str| -> Option<TableDef> {
            matches!(name, "e" | "k").then(|| {
                TableDef::new(
                    name,
                    vec![
                        secantus_pgcatalog::Column::new("a", "int4", false),
                        secantus_pgcatalog::Column::new("b", "text", false),
                    ],
                )
            })
        };
        crate::set_views(vec![
            ("ks".into(), "select * from k".into()),
            ("kw".into(), "select a as x, b from k where b = 'v1'".into()),
        ]);
        crate::set_security_barrier_views(vec!["ks".into(), "kw".into()]);
        let q = parse_one(sql).unwrap();
        let out = barrier_join_of(&q, &lookup)
            .map(|(n, side)| (Node { node: Some(n) }.deparse().unwrap(), side));
        crate::set_views(Vec::new());
        crate::set_security_barrier_views(Vec::new());
        out
    }

    #[test]
    fn its_table_stands_for_the_view() {
        let (sql, side) = joined("select e.b, ks.b from e left join ks on ks.a = e.a").unwrap();
        assert_eq!(
            sql,
            "SELECT e.b AS b, k.b AS b FROM e LEFT JOIN k ON k.a = e.a"
        );
        assert_eq!(side.alias, "k");
        assert_eq!(side.key, ("ks.a".to_string(), "k.a".to_string()));
        // `(b, a)`, not the view's `(a, b)`.
        assert!(!side.all_in_order);
        assert_eq!(side.unread, Vec::new());
    }

    #[test]
    fn its_columns_are_followed_to_its_table() {
        let (sql, side) = joined("select e.b from e, kw where kw.x = e.a and e.b = 'v'").unwrap();
        assert_eq!(
            sql,
            "SELECT e.b AS b FROM e JOIN k ON k.b = 'v1' AND k.a = e.a WHERE e.b = 'v'"
        );
        assert_eq!(side.key, ("kw.x".to_string(), "k.a".to_string()));
        assert_eq!(side.unread, vec![("text".to_string(), -1)]);
        let (_, side) = joined("select ks.a, ks.b from e join ks on ks.a = e.a").unwrap();
        assert!(side.all_in_order);
    }

    /// A restriction of the view or of the joined column reaches into its
    /// subquery, and a FULL join's is not modelled.
    #[test]
    fn what_reaches_into_the_view_is_left_as_written() {
        for sql in [
            "select e.b from e join ks on ks.a = e.a where ks.b = 'v'",
            "select e.b from e join ks on ks.a = e.a where e.a = 3",
            "select e.b from e left join ks on ks.a = e.a and ks.b = 'v'",
            "select e.b from e left join kw on kw.b = e.b",
            "select e.b from e full join ks on ks.a = e.a",
            "select e.b from e join ks on ks.a = e.a order by e.b",
            "select e.b from e join k on k.a = e.a",
        ] {
            assert_eq!(joined(sql), None, "{sql}");
        }
    }
}

#[cfg(test)]
mod rp1704_barrier_read {
    use super::*;

    /// `sql` as the subquery of the barrier view it reads alone, as SQL,
    /// and the Subquery Scan over it; table `k (a int, b text)`, the
    /// barrier views `ks` over it and `kw`, which renames and filters, and
    /// the plain view `kv`.
    fn read(sql: &str) -> Option<(String, BarrierScan)> {
        let lookup = |name: &str| -> Option<TableDef> {
            (name == "k").then(|| {
                TableDef::new(
                    name,
                    vec![
                        secantus_pgcatalog::Column::new("a", "int4", false),
                        secantus_pgcatalog::Column::new("b", "text", false),
                    ],
                )
            })
        };
        crate::set_views(vec![
            ("ks".into(), "select * from k".into()),
            ("kw".into(), "select a as x, b from k where b = 'v1'".into()),
            ("kv".into(), "select * from k".into()),
        ]);
        crate::set_security_barrier_views(vec!["ks".into(), "kw".into()]);
        let q = parse_one(sql).unwrap();
        let out = barrier_read_of(&q, &lookup)
            .map(|(n, scan)| (Node { node: Some(n) }.deparse().unwrap(), scan));
        crate::set_views(Vec::new());
        crate::set_security_barrier_views(Vec::new());
        out
    }

    #[test]
    fn its_columns_in_order_are_its_table() {
        let (sql, scan) = read("select * from ks").unwrap();
        assert_eq!(sql, "SELECT k.a AS a, k.b AS b FROM k");
        assert!(scan.trivial);
        assert_eq!(scan.unread, Vec::new());
        let (_, scan) = read("select b, a from ks").unwrap();
        assert!(!scan.trivial);
    }

    /// What the query does not read is a NULL of its type, a pushed
    /// qual's column too; the table is named apart from the view.
    #[test]
    fn what_it_does_not_read_is_a_null() {
        let (sql, scan) = read("select b from ks k where a = 3::bigint").unwrap();
        assert_eq!(sql, "SELECT k.b AS b FROM k WHERE k.a = 3::bigint");
        assert_eq!(scan.unread, vec![("int4".to_string(), -1)]);
        assert_eq!((scan.view.as_str(), scan.under.as_str()), ("k", "k_1"));
        let (sql, scan) = read("select x from kw where x < 10").unwrap();
        assert_eq!(sql, "SELECT k.a AS x FROM k WHERE b = 'v1' AND k.a < 10");
        assert_eq!(scan.unread, vec![("text".to_string(), -1)]);
    }

    /// A qual that is not pushed stays on the Subquery Scan, and a column
    /// read twice or an expression is not modelled.
    #[test]
    fn what_stays_above_the_view_is_left_as_written() {
        for sql in [
            "select * from ks where b like 'v%'",
            "select * from ks where a = 3.5",
            "select * from ks where b = 3",
            "select * from ks where a = '3'::text",
            "select a, a from ks",
            "select a + 1 from ks",
            "select * from ks order by a",
            "select count(*) from ks",
            "select * from kv",
            "select * from k",
        ] {
            assert_eq!(read(sql), None, "{sql}");
        }
    }
}
