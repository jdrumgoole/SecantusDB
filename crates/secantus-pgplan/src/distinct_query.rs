//! `query_is_distinct_for`: what a subquery that stays one proves about its
//! own rows (RP-1106). Each proof is a set of output columns no two rows
//! agree on; an empty one is a subquery of at most one row. A set of
//! columns is distinct when some proof lies within it.
//!
//! As PostgreSQL 15.20 reads the analysed subquery, before planning it:
//!
//! - DISTINCT proves all its columns, whatever set-returning call they
//!   hold; DISTINCT ON proves its own, unless the select list has one;
//! - past that, a set-returning call in the select list proves nothing;
//! - GROUP BY proves its keys when each is an output column. With grouping
//!   sets only `GROUP BY ()` proves anything (one row);
//! - an aggregate or HAVING with no GROUP BY is at most one row;
//! - UNION, INTERSECT and EXCEPT without ALL prove all their columns.

use super::from_columns::{self, Shown};
use super::*;
use pg_query::protobuf::{GroupingSetKind, Node, SelectStmt, SetOperation};

/// An output column: its name and its expression, when it is known.
struct Output {
    name: String,
    expr: Option<Node>,
}

/// The sets of `sub`'s output columns, by position, its rows are distinct
/// on. `width` is how many columns it shows; `inner` the columns its FROM
/// shows, when they can be listed.
pub(crate) fn proofs(sub: &SelectStmt, width: usize, inner: Option<&[Shown]>) -> Vec<Vec<usize>> {
    let all = || (0..width).collect::<Vec<usize>>();
    if sub.op != SetOperation::SetopNone as i32 {
        return if sub.all { Vec::new() } else { vec![all()] };
    }
    if !sub.values_lists.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let outputs = outputs(sub, width, inner);
    // Any set-returning call counts, in a sublink too: that only proves
    // less.
    let srf = sub
        .target_list
        .iter()
        .chain(&sub.sort_clause)
        .filter_map(|t| t.node.as_ref())
        .flat_map(|n| n.nodes())
        .any(|(n, _, _, _)| matches!(n, pg_query::NodeRef::FuncCall(f) if srf_place::is_srf(f)));
    match sub.distinct_clause.as_slice() {
        [] => {}
        [d] if d.node.is_none() => out.push(all()),
        on if !srf => out.extend(positions(on, &outputs, inner, false)),
        _ => {}
    }
    if srf {
        return out;
    }
    let mut keys = Vec::new();
    let mut sets = false;
    for g in &sub.group_clause {
        flatten_keys(g, &mut keys, &mut sets);
    }
    if sets {
        // `GROUP BY ()`, however many times: one empty grouping set.
        if keys.is_empty() {
            out.push(Vec::new());
        }
    } else if !keys.is_empty() {
        out.extend(positions(&keys, &outputs, inner, true));
    } else if sub.having_clause.is_some() || has_aggregate(sub) {
        out.push(Vec::new());
    }
    out
}

/// GROUP BY's items with implicit rows flattened and top-level `()`s
/// dropped (`flatten_grouping_sets`); `sets` when it held a grouping set.
fn flatten_keys(n: &Node, keys: &mut Vec<Node>, sets: &mut bool) {
    match n.node.as_ref() {
        Some(N::RowExpr(r))
            if r.row_format == pg_query::protobuf::CoercionForm::CoerceImplicitCast as i32 =>
        {
            for a in &r.args {
                flatten_keys(a, keys, sets);
            }
        }
        Some(N::GroupingSet(g)) => {
            *sets = true;
            if g.kind != GroupingSetKind::GroupingSetEmpty as i32 {
                keys.push(n.clone());
            }
        }
        _ => keys.push(n.clone()),
    }
}

/// The select list, its stars expanded; an output whose expression cannot
/// be told is `None`, and none at all when their positions cannot.
fn outputs(sub: &SelectStmt, width: usize, inner: Option<&[Shown]>) -> Vec<Output> {
    let mut out = Vec::new();
    for t in &sub.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_ref() else {
            return Vec::new();
        };
        let Some(val) = rt.val.as_deref() else {
            return Vec::new();
        };
        match (from_columns::star_of(val), inner) {
            (Some(rel), Some(inner)) => out.extend(
                inner
                    .iter()
                    .filter(|c| rel.is_none() || rel == c.source.as_ref().map(|(r, _)| r.as_str()))
                    .map(|c| Output {
                        name: c.name.clone(),
                        expr: c.reference(),
                    }),
            ),
            (Some(_), None) => return Vec::new(),
            (None, _) => out.push(Output {
                name: join_removal::output_name(&rt.name, val),
                expr: Some(from_columns::qualified(val, inner)),
            }),
        }
    }
    if out.len() == width {
        out
    } else {
        Vec::new()
    }
}

/// The output columns a DISTINCT ON or GROUP BY list names, or `None` when
/// one is not an output column (`findTargetlistEntrySQL92`): a position; a
/// bare name, which is an output's, though a FROM column's first in GROUP
/// BY; else an expression the select list holds.
fn positions(
    items: &[Node],
    outputs: &[Output],
    inner: Option<&[Shown]>,
    group_by: bool,
) -> Option<Vec<usize>> {
    let mut out = Vec::new();
    for item in items {
        let at = match item.node.as_ref()? {
            N::GroupingSet(_) => return None,
            N::AConst(c) => match c.val.as_ref()? {
                pg_query::protobuf::a_const::Val::Ival(i) => {
                    usize::try_from(i.ival).ok()?.checked_sub(1)?
                }
                _ => return None,
            },
            _ => {
                let bare = from_columns::bare_name(item).filter(|name| {
                    // Not known to be no FROM column, a GROUP BY name is
                    // read as one.
                    !group_by || inner.is_some_and(|i| i.iter().all(|c| c.name != *name))
                });
                match bare.and_then(|name| outputs.iter().position(|o| o.name == name)) {
                    Some(at) => at,
                    None => {
                        let key = from_columns::qualified(item, inner);
                        outputs.iter().position(|o| {
                            o.expr.as_ref().is_some_and(|e| same_expression(e, &key))
                        })?
                    }
                }
            }
        };
        if at >= outputs.len() {
            return None;
        }
        if !out.contains(&at) {
            out.push(at);
        }
    }
    Some(out)
}

/// Whether the query itself, not a sublink of it, calls an aggregate
/// (`hasAggs`): in its select list or its ORDER BY.
pub(crate) fn has_aggregate(s: &SelectStmt) -> bool {
    s.target_list.iter().chain(&s.sort_clause).any(|t| {
        let mut found = false;
        let walked = walk_expr(&mut t.clone(), &mut |x| {
            if let Some(N::FuncCall(f)) = x.node.as_ref() {
                found |= f.over.is_none() && is_aggregate_call(f);
            }
            Ok(())
        });
        walked.is_ok() && found
    })
}
