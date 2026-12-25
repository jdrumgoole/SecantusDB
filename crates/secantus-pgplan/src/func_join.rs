//! The order a join of set-returning functions and VALUES lists runs in
//! (RP-1521).
//!
//! With no clause between them, such items are nested loops, and the rows
//! come out in the order PostgreSQL's join search nests them, which its
//! cost model decides from each item's estimated rows:
//!
//! - a function's (`set_function_size_estimates`) are its support
//!   function's where it has one that answers (`generate_series` of
//!   integers, `unnest` of an array), else its `prorows`; a `ROWS FROM` is
//!   as long as its longest function;
//! - a VALUES list's are its length (`set_values_size_estimates`);
//! - a VALUES list of one row and a constant scalar call are pulled up
//!   (`pull_up_simple_values`, `pull_up_constant_function`) and take no
//!   part in the search.
//!
//! Only the order of the items is taken from the plan. However the loops
//! are nested, the rows are in the order of the items read outermost
//! first, so the tree is built left-deep in that order, which the executor
//! streams without holding a join of inner items.
//!
//! Modelled: every item a built-in function or a VALUES list, joined INNER
//! or CROSS, with no clause and no WHERE. Any other FROM keeps its order.

use super::joins::{JoinKind, JoinNode};
use super::*;
use crate::joincost::CrossRel;
use std::cell::Cell;

/// `join_collapse_limit` and `from_collapse_limit`: more items than this
/// are not one search.
const COLLAPSE_LIMIT: usize = 8;

thread_local! {
    /// How many of the parameters of the statement being planned have
    /// values PostgreSQL's planner knows: the client's. One past them is a
    /// subquery's value, or the enclosing query's row's, which in
    /// PostgreSQL is an executor parameter (`PARAM_EXEC`).
    static KNOWN: Cell<usize> = const { Cell::new(usize::MAX) };
    /// What `KNOWN` is to be for the next statement planned.
    static NEXT: Cell<Option<usize>> = const { Cell::new(None) };
}

/// Restores `KNOWN` when dropped.
pub(crate) struct Planning(usize);

impl Drop for Planning {
    fn drop(&mut self) {
        KNOWN.with(|k| k.set(self.0));
    }
}

/// Plan a statement given `params` parameters, all of them known to the
/// planner unless [`with_known_params`] said how many are.
pub(crate) fn plan_for(params: usize) -> Planning {
    let known = NEXT.with(Cell::take).unwrap_or(params);
    Planning(KNOWN.with(|k| k.replace(known)))
}

/// Run `f`, which plans a query whose parameters past the first `known`
/// are another query's row's values.
pub fn with_known_params<R>(known: usize, f: impl FnOnce() -> R) -> R {
    let previous = NEXT.with(|n| n.replace(Some(known)));
    let out = f();
    NEXT.with(|n| n.set(previous));
    out
}

/// A FROM item as the join search sees it.
enum Item {
    /// Pulled up to a single row, which is no relation of the search.
    OneRow,
    /// A function scan: what its calls cost (`procost`s), and its rows.
    Function { cost: f64, rows: f64 },
    /// A VALUES list of this many rows.
    Values(f64),
}

/// An argument of a function, as `eval_const_expressions` leaves it.
enum Arg {
    Const(Bson),
    /// A parameter whose value the planner does not know.
    Param,
}

/// Does PostgreSQL's planner fold `n` to a constant? `false` where this
/// cannot say.
fn folds(n: &pg_query::protobuf::Node) -> bool {
    // A conversion to or from these may be stable.
    let stable = |t: &str| {
        ["date", "time", "interval", "reg", "money"]
            .iter()
            .any(|p| t.starts_with(p))
    };
    match n.node.as_ref() {
        Some(N::AConst(_)) => true,
        Some(N::ParamRef(p)) => usize::try_from(p.number).is_ok_and(|n| n <= KNOWN.with(Cell::get)),
        Some(N::TypeCast(tc)) => tc.arg.as_deref().is_some_and(|a| {
            // A literal is read as its type while parsing, a constant
            // whatever the type.
            matches!(a.node.as_ref(), Some(N::AConst(_)))
                || (folds(a)
                    && !stable(&static_type(n, &Bson::Null))
                    && !stable(&static_type(a, &Bson::Null)))
        }),
        Some(N::AArrayExpr(a)) => a.elements.iter().all(folds),
        Some(N::AExpr(e)) => {
            e.kind == AExprKind::AexprOp as i32
                && operator_name(e).is_ok_and(|op| {
                    matches!(op, "+" | "-" | "*" | "/" | "%") && !user_ops::defines(op)
                })
                && e.lexpr.as_deref().is_none_or(folds)
                && e.rexpr.as_deref().is_some_and(folds)
                && !stable(&static_type(n, &Bson::Null))
        }
        Some(N::FuncCall(f)) => plain_call(f).is_some_and(|name| {
            correlated::immutable_builtin(&name, f.args.len()) && f.args.iter().all(folds)
        }),
        _ => false,
    }
}

/// The built-in a plain call names; `None` for a user's function, an
/// aggregate's or a window's call, a VARIADIC one or one with named
/// arguments.
fn plain_call(f: &pg_query::protobuf::FuncCall) -> Option<String> {
    let name = func_name(f)?;
    (f.agg_order.is_empty()
        && f.agg_filter.is_none()
        && f.over.is_none()
        && !f.agg_star
        && !f.agg_distinct
        && !f.func_variadic
        && !f
            .args
            .iter()
            .any(|a| matches!(a.node.as_ref(), Some(N::NamedArgExpr(_))))
        && !correlated::user_function_named(&name))
    .then_some(name)
}

fn arg(n: &pg_query::protobuf::Node, params: &[Bson]) -> Option<Arg> {
    if folds(n) {
        return const_value(n, params).ok().map(Arg::Const);
    }
    match n.node.as_ref()? {
        N::ParamRef(_) => Some(Arg::Param),
        N::TypeCast(tc) => match tc.arg.as_deref()?.node.as_ref()? {
            N::ParamRef(_) => Some(Arg::Param),
            _ => None,
        },
        _ => None,
    }
}

/// What `pg_proc` says of a built-in, where its overloads agree.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Facts {
    cost: f64,
    /// `prorows`; `None` for a function that returns no set.
    rows: Option<f64>,
}

/// A built-in's `procost` and `prorows` (`pg15_function_defs.tsv`, which
/// leaves out a `COST` of 1 and a `ROWS` of 1000), `None` for a name that
/// is not one, one whose overloads differ, one not written in C (a SQL
/// function's scan may be inlined) and a single row of several columns.
fn facts(name: &str) -> Option<Facts> {
    type Table = std::collections::HashMap<&'static str, Option<Facts>>;
    static TABLE: std::sync::OnceLock<Table> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut out = Table::new();
        for line in include_str!("pg15_function_defs.tsv").lines() {
            let Some((name, rest)) = line
                .split_once("FUNCTION pg_catalog.")
                .and_then(|(_, r)| r.split_once('('))
            else {
                continue;
            };
            // The clauses between the argument list and the body.
            let clauses = rest.split("\\nAS ").next().unwrap_or(rest);
            let clause = |word: &str| {
                clauses
                    .split_once(word)
                    .and_then(|(_, r)| r.split([' ', '\\']).next())
            };
            let number = |word: &str, default: f64| {
                clause(word).map_or(Some(default), |n| n.parse::<f64>().ok())
            };
            let set =
                clauses.contains("\\n RETURNS SETOF ") || clauses.contains("\\n RETURNS TABLE(");
            let one = || {
                if !matches!(clause(" LANGUAGE "), Some("internal" | "c"))
                    || (!set && clauses.contains("\\n RETURNS record"))
                {
                    return None;
                }
                Some(Facts {
                    cost: number(" COST ", 1.0)?,
                    rows: if set {
                        Some(number(" ROWS ", 1000.0)?)
                    } else {
                        None
                    },
                })
            };
            let found = one();
            out.entry(name.trim_matches('"'))
                .and_modify(|f| {
                    if *f != found {
                        *f = None;
                    }
                })
                .or_insert(found);
        }
        out
    });
    table.get(name).copied().flatten()
}

/// `clamp_row_est`.
fn clamp(rows: f64) -> f64 {
    if rows <= 1.0 {
        1.0
    } else {
        rows.round_ties_even()
    }
}

/// A call's `procost` and, for one that returns a set, its rows
/// (`expression_returns_set_rows`).
fn call(f: &pg_query::protobuf::FuncCall, params: &[Bson]) -> Option<Facts> {
    let name = plain_call(f)?;
    let args: Vec<Arg> = f
        .args
        .iter()
        .map(|a| arg(a, params))
        .collect::<Option<_>>()?;
    let set = |cost: f64, rows: f64| {
        Some(Facts {
            cost,
            rows: Some(clamp(rows)),
        })
    };
    match (name.as_str(), args.as_slice()) {
        ("generate_series", [_, _] | [_, _, _]) => {
            if let Some(kind) = non_integer_series_kind(f) {
                // Each `date` is converted by a stable cast, not folded.
                let casts = f.args[..2]
                    .iter()
                    .filter(|a| kind == "timestamptz" && static_type(a, &Bson::Null) == "date")
                    .count();
                return set(1.0 + casts as f64, 1000.0);
            }
            // `generate_series_int4_support` / `_int8_support`.
            if args.iter().any(|a| matches!(a, Arg::Const(Bson::Null))) {
                return set(1.0, 0.0);
            }
            let mut ints = Vec::with_capacity(3);
            for a in &args {
                match a {
                    Arg::Const(Bson::Int32(v)) => ints.push(f64::from(*v)),
                    Arg::Const(Bson::Int64(v)) => ints.push(*v as f64),
                    Arg::Const(_) => return None,
                    Arg::Param => return set(1.0, 1000.0),
                }
            }
            let step = ints.get(2).copied().unwrap_or(1.0);
            if step == 0.0 {
                return set(1.0, 1000.0);
            }
            set(1.0, ((ints[1] - ints[0] + step) / step).floor())
        }
        ("unnest", [a]) => {
            let ty = static_type(&f.args[0], &Bson::Null);
            if ty == "tsvector" {
                return set(1.0, 10.0);
            }
            if ty.ends_with("multirange") {
                return set(1.0, 100.0);
            }
            // `array_unnest_support` (`estimate_array_length`).
            fn items(v: &Bson) -> f64 {
                match v {
                    Bson::Array(a) => a.iter().map(items).sum(),
                    _ => 1.0,
                }
            }
            match a {
                Arg::Const(v @ Bson::Array(_)) => set(1.0, items(v)),
                Arg::Const(Bson::Null) => set(1.0, 0.0),
                Arg::Const(_) => None,
                Arg::Param => set(1.0, 10.0),
            }
        }
        ("regexp_matches", [_, _]) => set(1.0, 1.0),
        ("regexp_matches", [_, _, _]) => set(1.0, 10.0),
        ("generate_series" | "unnest" | "regexp_matches", _) => None,
        _ => facts(&name),
    }
}

/// A FROM function as the search sees it.
fn function(rf: &pg_query::protobuf::RangeFunction, params: &[Bson]) -> Option<Item> {
    let (mut cost, mut rows) = (0.0, 0.0f64);
    let mut scalar = None;
    let mut add = |f: &pg_query::protobuf::FuncCall| {
        let c = call(f, params)?;
        cost += c.cost;
        rows = rows.max(c.rows.unwrap_or(1.0));
        if c.rows.is_none() {
            scalar = Some(f.clone());
        }
        Some(())
    };
    for item in &rf.functions {
        let N::List(l) = item.node.as_ref()? else {
            return None;
        };
        let N::FuncCall(f) = l.items.first()?.node.as_ref()? else {
            return None;
        };
        // `unnest(a, b)` in FROM is `ROWS FROM (unnest(a), unnest(b))`.
        if f.args.len() > 1 && plain_call(f).as_deref() == Some("unnest") {
            for a in &f.args {
                let mut one = f.clone();
                one.args = vec![a.clone()];
                add(&one)?;
            }
        } else {
            add(f)?;
        }
    }
    if let Some(f) = scalar {
        if rf.functions.len() > 1 || rf.ordinality || !rf.coldeflist.is_empty() {
            return None;
        }
        let folded = pg_query::protobuf::Node {
            node: Some(N::FuncCall(Box::new(f))),
        };
        if folds(&folded) {
            return Some(Item::OneRow);
        }
    }
    Some(Item::Function { cost, rows })
}

/// A FROM subquery that is a VALUES list alone.
fn values(rs: &pg_query::protobuf::RangeSubselect) -> Option<Item> {
    let N::SelectStmt(s) = rs.subquery.as_deref()?.node.as_ref()? else {
        return None;
    };
    if s.values_lists.is_empty()
        || s.op != pg_query::protobuf::SetOperation::SetopNone as i32
        || !s.sort_clause.is_empty()
        || s.limit_count.is_some()
        || s.limit_offset.is_some()
        || s.with_clause.is_some()
        || !s.locking_clause.is_empty()
    {
        return None;
    }
    match s.values_lists.as_slice() {
        // A volatile row is not pulled up (`is_simple_values`).
        [row] if !correlated::has_volatile_call(row) => Some(Item::OneRow),
        rows => Some(Item::Values(rows.len() as f64)),
    }
}

/// Whether `item` is a VALUES list, whose place in a join this decides.
pub(crate) fn is_values(item: &pg_query::protobuf::Node) -> bool {
    matches!(item.node.as_ref(), Some(N::RangeSubselect(rs)) if values(rs).is_some())
}

/// `item`'s relations, left to right; `None` if any is not modelled.
fn collect(
    item: &pg_query::protobuf::Node,
    params: &[Bson],
    out: &mut Vec<Item>,
    ordinality: &mut bool,
) -> Option<()> {
    match item.node.as_ref()? {
        N::JoinExpr(j) => {
            collect(j.larg.as_deref()?, params, out, ordinality)?;
            collect(j.rarg.as_deref()?, params, out, ordinality)
        }
        N::RangeFunction(rf) => {
            *ordinality |= rf.ordinality;
            out.push(function(rf, params)?);
            Some(())
        }
        N::RangeSubselect(rs) => {
            // `(SELECT * FROM f(...)) s` is pulled up to `f`'s scan, and
            // `rowsfrom` has made `f(...) WITH ORDINALITY` a subquery.
            let scan = match rs.subquery.as_deref()?.node.as_ref()? {
                N::SelectStmt(inner) => joins::lone_from_function(inner, true)
                    .or_else(|| joins::lone_from_function(inner, false)),
                _ => None,
            };
            out.push(match scan {
                Some((rf, ordinal)) => {
                    *ordinality |= ordinal;
                    let mut rf = rf.clone();
                    rf.ordinality = ordinal;
                    function(&rf, params)?
                }
                None => values(rs)?,
            });
            Some(())
        }
        _ => None,
    }
}

/// Is `node` a join of leaves with no clause of any kind?
fn clauseless(node: &JoinNode) -> bool {
    match node {
        JoinNode::Leaf { .. } => true,
        JoinNode::Lateral { .. } => false,
        JoinNode::Join {
            kind,
            left,
            right,
            on,
            equi,
            merged,
            expr_keys,
            ec,
            ..
        } => {
            *kind == JoinKind::Inner
                && on.is_none()
                && equi.is_empty()
                && merged.is_empty()
                && expr_keys.is_empty()
                && ec.is_none()
                && clauseless(left)
                && clauseless(right)
        }
    }
}

fn leaves(node: JoinNode, out: &mut Vec<JoinNode>) {
    match node {
        JoinNode::Join { left, right, .. } => {
            leaves(*left, out);
            leaves(*right, out);
        }
        leaf => out.push(leaf),
    }
}

/// A setting that changes the search, set to other than its default.
fn planner_set() -> bool {
    [
        ("join_collapse_limit", "8"),
        ("from_collapse_limit", "8"),
        ("enable_nestloop", "on"),
        ("enable_material", "on"),
        ("cpu_tuple_cost", "0.01"),
        ("cpu_operator_cost", "0.0025"),
        ("work_mem", "4MB"),
        ("geqo_threshold", "12"),
    ]
    .iter()
    .any(|(name, default)| session_setting(name).is_some_and(|v| v != *default))
}

/// `typlen`, -1 for a type of no fixed length.
fn typlen(ty: &str) -> i64 {
    match ty {
        "bool" | "\"char\"" => 1,
        "int2" => 2,
        "int4" | "oid" | "float4" | "date" | "xid" | "cid" => 4,
        "int8" | "float8" | "timestamp" | "timestamptz" | "time" | "money" | "xid8" | "pg_lsn" => 8,
        "timetz" => 12,
        "interval" | "uuid" | "point" => 16,
        "name" => 64,
        _ => -1,
    }
}

/// `tree`, the join of `s`'s FROM, with its items in the order PostgreSQL
/// reads them, outermost first; unchanged where that is not modelled (see
/// the module). `needed` are the columns read above the join, each a
/// joined-row key with its type and modifier.
pub(crate) fn reorder(
    tree: JoinNode,
    s: &pg_query::protobuf::SelectStmt,
    params: &[Bson],
    needed: &[(&str, &str, i32)],
) -> JoinNode {
    if s.where_clause.is_some() || !clauseless(&tree) {
        return tree;
    }
    let mut items = Vec::new();
    let mut ordinality = false;
    if s.from_clause
        .iter()
        .try_for_each(|f| collect(f, params, &mut items, &mut ordinality).ok_or(()))
        .is_err()
        || items.len() > COLLAPSE_LIMIT
        || planner_set()
    {
        return tree;
    }
    // A scan WITH ORDINALITY is in its ordinal's order, which a Sort, a
    // group or a window above may read (`set_function_pathlist`).
    if ordinality
        && !(s.sort_clause.is_empty()
            && s.group_clause.is_empty()
            && s.distinct_clause.is_empty()
            && s.window_clause.is_empty()
            && !s.target_list.iter().any(|t| {
                expr_any(
                    t,
                    &|n| matches!(n.node.as_ref(), Some(N::FuncCall(f)) if f.over.is_some()),
                )
            }))
    {
        return tree;
    }
    let mut nodes = Vec::new();
    leaves(tree.clone(), &mut nodes);
    if nodes.len() != items.len() {
        return tree;
    }
    let width = |node: &JoinNode| -> i64 {
        let JoinNode::Leaf { columns, .. } = node else {
            return 0;
        };
        needed
            .iter()
            .filter(|(key, ..)| columns.iter().any(|(k, _)| k == key))
            .map(|(_, ty, typmod)| hashagg::type_avg_width(ty, *typmod, typlen(ty)))
            .sum()
    };
    const CPU_OPERATOR_COST: f64 = 0.0025;
    // A single row is in no order: outermost, where it costs nothing.
    let mut order = Vec::new();
    let (mut at, mut rels) = (Vec::new(), Vec::new());
    for (i, item) in items.iter().enumerate() {
        let rel = match item {
            Item::OneRow => {
                order.push(i);
                continue;
            }
            Item::Function { cost, rows } => {
                CrossRel::function_scan(cost * CPU_OPERATOR_COST, *rows, width(&nodes[i]))
            }
            Item::Values(rows) => CrossRel::values_scan(*rows, width(&nodes[i])),
        };
        at.push(i);
        rels.push(rel);
    }
    order.extend(joincost::cross_join_order(&rels).into_iter().map(|r| at[r]));
    if order.iter().copied().eq(0..items.len()) {
        return tree;
    }
    let mut slots: Vec<Option<JoinNode>> = nodes.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|i| slots[i].take())
        .reduce(|left, right| JoinNode::Join {
            kind: JoinKind::Inner,
            left_keys: joins::node_keys(&left),
            right_keys: joins::node_keys(&right),
            left: Box::new(left),
            right: Box::new(right),
            on: None,
            on_aliases: Vec::new(),
            on_other: false,
            on_filters: Vec::new(),
            equi: Vec::new(),
            equi_reversed: Vec::new(),
            merged: Vec::new(),
            expr_keys: Vec::new(),
            ec: None,
        })
        .unwrap_or(tree)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_built_in_has_its_pg_proc_rows_and_cost() {
        // PostgreSQL 15.20's pg_proc.
        let of = |name: &str| facts(name).map(|f| (f.cost, f.rows));
        assert_eq!(of("regexp_split_to_table"), Some((1.0, Some(1000.0))));
        assert_eq!(of("jsonb_array_elements"), Some((1.0, Some(100.0))));
        assert_eq!(of("pg_get_keywords"), Some((10.0, Some(500.0))));
        assert_eq!(of("now"), Some((1.0, None)));
        // Overloads that differ, a SQL function, one row of columns, no
        // function.
        assert_eq!(of("regexp_matches"), None);
        assert_eq!(of("ts_debug"), None);
        assert_eq!(of("pg_control_system"), None);
        assert_eq!(of("no_such_function"), None);
    }
}

/// A built-in set-returning function's Function Scan as
/// `cost_functionscan` and `set_function_size_estimates` see it (RP-2137):
/// its `procost`, its rows (its support function's where it answers, else
/// its `prorows`), and its result columns, `pg_proc`'s OUT parameters or
/// its one SETOF type, a polymorphic one resolved from its argument.
#[derive(Debug, Clone, PartialEq)]
pub struct BuiltinScan {
    pub cost: f64,
    pub rows: f64,
    /// The OUT columns (name, type); empty for a SETOF scalar result.
    pub columns: Vec<(String, String)>,
    /// The result type: the SETOF scalar's, or `record`.
    pub return_type: String,
}

/// The name of a plain call to a built-in, as [`builtin_scan`] reads it.
pub(crate) fn func_name_of(f: &pg_query::protobuf::FuncCall) -> Option<String> {
    plain_call(f)
}

/// [`BuiltinScan`] of the FROM call `f`; `None` for one that is not a
/// built-in returning a set, or whose result type is not resolved here.
pub fn builtin_scan(f: &pg_query::protobuf::FuncCall, params: &[Bson]) -> Option<BuiltinScan> {
    let name = plain_call(f)?;
    let facts = call(f, params)?;
    let rows = facts.rows?;
    let types: Vec<String> = f.args.iter().map(|a| static_type(a, &Bson::Null)).collect();
    let (columns, return_type) = builtin_signature(&name, &types)?;
    Some(BuiltinScan {
        cost: facts.cost,
        rows,
        columns,
        return_type,
    })
}

/// One `pg_proc` row of a SETOF built-in: its input types, its OUT
/// columns, its SETOF type.
type Signature = (Vec<String>, Vec<(String, String)>, String);

/// The result columns and type of built-in `name` called with arguments of
/// `types`: the overload whose inputs are those types exactly, else the one
/// polymorphic overload of that many inputs (`func_select_candidate` among
/// the SETOF built-ins this models), its `anyelement` / `anyarray` result
/// resolved from its `anyarray` argument (`enforce_generic_type_consistency`).
fn builtin_signature(name: &str, types: &[String]) -> Option<(Vec<(String, String)>, String)> {
    type Table = std::collections::HashMap<String, Vec<Signature>>;
    static TABLE: std::sync::OnceLock<Table> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut out = Table::new();
        for line in include_str!("pg15_function_defs.tsv").lines() {
            let Some((name, rest)) = line
                .split_once("FUNCTION pg_catalog.")
                .and_then(|(_, r)| r.split_once('('))
            else {
                continue;
            };
            let Some((args, rest)) = rest.split_once(")\\n RETURNS SETOF ") else {
                continue;
            };
            let ret = rest.split(['\\', ' ']).next().unwrap_or("");
            let unquote = |t: &str| t.trim().trim_matches('"').to_string();
            let (mut inputs, mut outs) = (Vec::new(), Vec::new());
            for a in args.split(", ").filter(|a| !a.is_empty()) {
                let words: Vec<&str> = a.split(' ').collect();
                match words.as_slice() {
                    ["OUT", n, t @ ..] => outs.push((unquote(n), unquote(&t.join(" ")))),
                    ["VARIADIC", ..] | ["INOUT", ..] => {
                        inputs.clear();
                        outs.clear();
                        break;
                    }
                    [t] => inputs.push(unquote(t)),
                    [_, t @ ..] => inputs.push(unquote(&t.join(" "))),
                    [] => {}
                }
            }
            out.entry(name.trim_matches('"').to_string())
                .or_default()
                .push((inputs, outs, unquote(ret)));
        }
        out
    });
    let candidates: Vec<&Signature> = table
        .get(name)?
        .iter()
        .filter(|(inputs, ..)| inputs.len() == types.len())
        .collect();
    let normal = |t: &str| crate::pgtypes::oid_of_type_text(t);
    let exact = candidates.iter().find(|(inputs, ..)| {
        inputs
            .iter()
            .zip(types)
            .all(|(i, t)| normal(i).is_some() && normal(i) == normal(t))
    });
    let polymorphic = |t: &str| t.starts_with("any");
    let chosen = match exact {
        Some(c) => *c,
        None => {
            // Each polymorphic input takes an argument of its kind.
            let accepts = |i: &str, t: &str| match i {
                "anyarray" | "anycompatiblearray" => t.ends_with("[]"),
                "anymultirange" | "anycompatiblemultirange" => t.ends_with("multirange"),
                "anyrange" | "anycompatiblerange" => t.ends_with("range"),
                "anyelement" | "anycompatible" => true,
                i => normal(i).is_some() && normal(i) == normal(t),
            };
            let poly: Vec<&&Signature> = candidates
                .iter()
                .filter(|(inputs, ..)| {
                    inputs.iter().any(|i| polymorphic(i))
                        && inputs.iter().zip(types).all(|(i, t)| accepts(i, t))
                })
                .collect();
            match poly.as_slice() {
                [one] => **one,
                _ => return None,
            }
        }
    };
    let (inputs, outs, ret) = chosen;
    // `anyarray`'s argument fixes `anyelement` as its element type.
    let array = inputs
        .iter()
        .zip(types)
        .find(|(i, _)| i.as_str() == "anyarray")
        .map(|(_, t)| t.clone());
    let resolve = |t: &str| -> Option<String> {
        match t {
            "anyarray" => array.clone(),
            "anyelement" => array.as_deref()?.strip_suffix("[]").map(str::to_string),
            t if polymorphic(t) => None,
            t => Some(t.to_string()),
        }
    };
    let columns = outs
        .iter()
        .map(|(n, t)| Some((n.clone(), resolve(t)?)))
        .collect::<Option<Vec<_>>>()?;
    Some((columns, resolve(ret)?))
}

#[cfg(test)]
mod builtin_scan_tests {
    use super::builtin_signature;

    fn cols(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter()
            .map(|(n, t)| (n.to_string(), t.to_string()))
            .collect()
    }

    #[test]
    fn a_builtins_result_columns_are_its_out_parameters_or_its_setof_type() {
        assert_eq!(
            builtin_signature("jsonb_array_elements", &["jsonb".into()]),
            Some((cols(&[("value", "jsonb")]), "jsonb".into()))
        );
        assert_eq!(
            builtin_signature("json_each", &["json".into()]),
            Some((cols(&[("key", "text"), ("value", "json")]), "record".into()))
        );
        assert_eq!(
            builtin_signature("regexp_split_to_table", &["text".into(), "text".into()]),
            Some((Vec::new(), "text".into()))
        );
        // `unnest(anyarray)`'s element, and `unnest(tsvector)`'s own row.
        assert_eq!(
            builtin_signature("unnest", &["int4[]".into()]),
            Some((Vec::new(), "int4".into()))
        );
        assert_eq!(
            builtin_signature("unnest", &["tsvector".into()]),
            Some((
                cols(&[
                    ("lexeme", "text"),
                    ("positions", "smallint[]"),
                    ("weights", "text[]")
                ]),
                "record".into()
            ))
        );
        assert_eq!(builtin_signature("count", &["int4".into()]), None);
    }
}
