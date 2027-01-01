//! An untyped string literal given to a built-in function takes the type of
//! the parameter of the overload PostgreSQL resolves the call to
//! (`func_select_candidate`'s unknown-argument rules): `abs('-1')` is
//! `abs(float8)` and answers the double 1, `abs('x')` is 22P02 for type
//! double precision at the literal. Without this the planner saw a string
//! and refused the call by its Rust value (`abs of String("x")`).
//!
//! Applied only to a call whose every argument is a constant, so the types
//! are all known here, before the statement is planned: a call over a
//! column is typed by the planner, which knows the column's type.
//! Measured against PostgreSQL 15.19 (`pg_corpora/unknown_args.sql`).

use super::*;

/// The type of a constant argument as overload resolution sees it: an
/// untyped string or NULL is `unknown`; `None` for anything not constant.
fn const_arg_type(n: &pg_query::protobuf::Node) -> Option<String> {
    use pg_query::protobuf::a_const::Val;
    match n.node.as_ref()? {
        N::AConst(c) if c.isnull => Some("unknown".into()),
        N::AConst(c) => Some(
            match c.val.as_ref()? {
                Val::Sval(_) => "unknown",
                Val::Ival(_) => "int4",
                Val::Fval(_) => "numeric",
                Val::Boolval(_) => "bool",
                _ => return None,
            }
            .into(),
        ),
        N::TypeCast(tc)
            if matches!(
                tc.arg.as_deref().and_then(|a| a.node.as_ref()),
                Some(N::AConst(_))
            ) =>
        {
            let t = type_name_of(tc.type_name.as_ref()?);
            (!t.contains('(')).then_some(t)
        }
        _ => None,
    }
}

/// An untyped string literal or NULL, by its location.
fn untyped_string(n: &pg_query::protobuf::Node) -> Option<i32> {
    match n.node.as_ref()? {
        N::AConst(c)
            if c.isnull || matches!(c.val, Some(pg_query::protobuf::a_const::Val::Sval(_))) =>
        {
            Some(c.location)
        }
        _ => None,
    }
}

/// The name and argument types of a constant built-in call with an untyped
/// argument, when the rules here apply to it. An aggregate is resolved the
/// same way (`sum('1')` is 42725) but only `check_ambiguous` judges one.
fn unknown_call(
    f: &pg_query::protobuf::FuncCall,
    aggregates: bool,
) -> Option<(String, Vec<String>)> {
    if f.agg_star || f.func_variadic || f.over.is_some() || f.funcname.len() > 2 {
        return None;
    }
    if !f.agg_order.is_empty() || f.agg_within_group || f.agg_filter.is_some() || f.agg_distinct {
        return None;
    }
    let name = func_name(f)?;
    if correlated::user_function_named(&name)
        || crate::user_agg::is_user_aggregate(&name)
        || (!aggregates && is_aggregate_call(f))
    {
        return None;
    }
    if !f.args.iter().any(|a| untyped_string(a).is_some()) {
        return None;
    }
    let types: Vec<String> = f.args.iter().map(const_arg_type).collect::<Option<_>>()?;
    Some((name, types))
}

/// The parameter types for `f`'s untyped literals, when they are to be cast.
fn resolved(f: &pg_query::protobuf::FuncCall) -> Option<Vec<String>> {
    unknown_call(f, false)
        .and_then(|(name, types)| {
            funcsig::resolved_args(&name, &types)
                .or_else(|| funcsig::polymorphic_args(&name, &types))
        })
        .or_else(|| oid_parameters(f))
}

/// `oid` for each argument that goes to an `oid` parameter, whatever the
/// types of those that are not constants (`format_type('23', atttypmod)`),
/// and `any` for the rest, which are left alone (RP-1319).
fn oid_parameters(f: &pg_query::protobuf::FuncCall) -> Option<Vec<String>> {
    if !f.args.iter().any(is_string_literal) {
        return None;
    }
    let oids = oid_positions(f, |a| const_arg_type(a).unwrap_or_default())?;
    let wanted = f
        .args
        .iter()
        .zip(&oids)
        .any(|(a, oid)| *oid && is_string_literal(a));
    wanted.then(|| {
        oids.iter()
            .map(|oid| if *oid { "oid" } else { "any" }.to_string())
            .collect()
    })
}

/// For each argument of a built-in call, of the types `arg_type` gives,
/// whether it goes to an `oid` parameter ([`funcsig::oid_call`]).
fn oid_positions(
    f: &pg_query::protobuf::FuncCall,
    arg_type: impl Fn(&pg_query::protobuf::Node) -> String,
) -> Option<Vec<bool>> {
    let name = func_name(f)?;
    if f.agg_star
        || f.func_variadic
        || f.over.is_some()
        || f.funcname.len() > 2
        || correlated::user_function_named(&name)
        || crate::user_agg::is_user_aggregate(&name)
        || is_aggregate_call(f)
        || f.args
            .iter()
            .any(|a| matches!(a.node, Some(N::NamedArgExpr(_))))
    {
        return None;
    }
    let types: Vec<String> = f.args.iter().map(arg_type).collect();
    match funcsig::oid_call(&name, &types)? {
        funcsig::OidCall::Takes(oids) => Some(oids),
        funcsig::OidCall::Missing => None,
    }
}

/// The parameters (from 0) with no type yet in `types` that `f` gives to an
/// `oid` parameter: `variable_coerce_param_hook` types them so.
pub(crate) fn oid_param_refs(
    f: &pg_query::protobuf::FuncCall,
    types: &[Option<String>],
) -> Vec<usize> {
    let untyped = |n: &pg_query::protobuf::Node| match n.node.as_ref() {
        Some(N::ParamRef(p)) => usize::try_from(p.number)
            .ok()
            .and_then(|n| n.checked_sub(1))
            .filter(|i| matches!(types.get(*i), Some(None))),
        _ => None,
    };
    if !f.args.iter().any(|a| untyped(a).is_some()) {
        return Vec::new();
    }
    let arg_type = |a: &pg_query::protobuf::Node| match a.node.as_ref() {
        Some(N::ParamRef(_)) if untyped(a).is_some() => "unknown".to_string(),
        Some(N::ParamRef(p)) => usize::try_from(p.number)
            .ok()
            .and_then(|n| types.get(n.checked_sub(1)?).cloned().flatten())
            .unwrap_or_default(),
        _ => const_arg_type(a).unwrap_or_default(),
    };
    let Some(oids) = oid_positions(f, arg_type) else {
        return Vec::new();
    };
    f.args
        .iter()
        .zip(oids)
        .filter_map(|(a, oid)| untyped(a).filter(|_| oid))
        .collect()
}

/// The parameters (from 0) with no type yet in `types` that a call of
/// constants and parameters gives to a parameter of the overload it
/// resolves to, each with that type: an unknown `Param` is resolved as an
/// unknown `Const` is (`abs($1)` is `abs(float8)`), and
/// `variable_coerce_param_hook` gives it the parameter's type. The types a
/// literal keeps as written ([`coerce_arguments`]) are left alone.
pub(crate) fn resolved_param_refs(
    f: &pg_query::protobuf::FuncCall,
    types: &[Option<String>],
) -> Vec<(usize, String)> {
    let untyped = |n: &pg_query::protobuf::Node| match n.node.as_ref() {
        Some(N::ParamRef(p)) => usize::try_from(p.number)
            .ok()
            .and_then(|n| n.checked_sub(1))
            .filter(|i| matches!(types.get(*i), Some(None))),
        _ => None,
    };
    if !f.args.iter().any(|a| untyped(a).is_some()) {
        return Vec::new();
    }
    let Some(name) = func_name(f) else {
        return Vec::new();
    };
    if f.agg_star
        || f.func_variadic
        || f.over.is_some()
        || f.funcname.len() > 2
        || !f.agg_order.is_empty()
        || f.agg_within_group
        || f.agg_filter.is_some()
        || f.agg_distinct
        || correlated::user_function_named(&name)
        || crate::user_agg::is_user_aggregate(&name)
        || is_aggregate_call(f)
    {
        return Vec::new();
    }
    let arg_type = |a: &pg_query::protobuf::Node| match a.node.as_ref() {
        Some(N::ParamRef(_)) if untyped(a).is_some() => Some("unknown".to_string()),
        Some(N::ParamRef(p)) => usize::try_from(p.number)
            .ok()
            .and_then(|n| types.get(n.checked_sub(1)?).cloned().flatten()),
        _ => const_arg_type(a),
    };
    let Some(arg_types) = f.args.iter().map(arg_type).collect::<Option<Vec<_>>>() else {
        return Vec::new();
    };
    // `pg_terminate_backend(pid, timeout bigint DEFAULT 0)` is found with its
    // timeout left out too (`FuncnameGetCandidates` expands defaults).
    let mut named = arg_types.clone();
    if name == "pg_terminate_backend" && named.len() == 1 {
        named.push("int8".to_string());
    }
    let Some(params) = funcsig::resolved_args(&name, &named)
        .or_else(|| funcsig::polymorphic_args(&name, &arg_types))
    else {
        return Vec::new();
    };
    f.args
        .iter()
        .zip(params)
        .filter_map(|(a, ty)| {
            let i = untyped(a)?;
            let kept =
                ty == "text" || ty.contains('"') || ty.starts_with("any") || own_reading(&ty);
            (!kept).then_some((i, ty))
        })
        .collect()
}

fn is_string_literal(n: &pg_query::protobuf::Node) -> bool {
    matches!(n.node.as_ref(), Some(N::AConst(c))
        if matches!(c.val, Some(pg_query::protobuf::a_const::Val::Sval(_))))
}

/// The literal under a cast to `oid` that [`rewrite`] made. Such a cast has
/// its literal's own location, which none written in a statement has: that
/// one's is its `::` or `CAST`, and `oid '1'` has none.
pub(crate) fn coerced_oid(n: &pg_query::protobuf::Node) -> Option<&pg_query::protobuf::AConst> {
    let Some(N::TypeCast(tc)) = n.node.as_ref() else {
        return None;
    };
    match tc.arg.as_deref().and_then(|a| a.node.as_ref()) {
        Some(N::AConst(c))
            if tc.location >= 0
                && tc.location == c.location
                && matches!(c.val, Some(pg_query::protobuf::a_const::Val::Sval(_)))
                && tc
                    .type_name
                    .as_ref()
                    .is_some_and(|t| type_name_of(t) == "oid") =>
        {
            Some(c)
        }
        _ => None,
    }
}

/// PostgreSQL's 42725 for a constant call its unknown-argument rules leave
/// with several overloads (`trunc('2.7')`: numeric or float8), at the call.
pub(crate) fn check_ambiguous(node: &N) -> Result<()> {
    for (n, _, _, _) in node.nodes() {
        let pg_query::NodeRef::FuncCall(f) = n else {
            continue;
        };
        // An ordered-set aggregate over `anyelement` (`mode`,
        // `percentile_disc`) sorting by an untyped literal has no type to
        // resolve to.
        if f.agg_within_group
            && func_name(f).is_some_and(|n| n == "mode" || n == "percentile_disc")
            && f.agg_order.iter().any(|o| match o.node.as_ref() {
                Some(N::SortBy(sb)) => sb.node.as_deref().and_then(untyped_string).is_some(),
                _ => false,
            })
        {
            return Err(Error::Sqlstate(
                "42804",
                "could not determine polymorphic type because input has type unknown".into(),
            ));
        }
        let Some((name, types)) = unknown_call(f, true) else {
            continue;
        };
        // Only a call of untyped arguments alone: beside a typed one the
        // rules here do not yet follow every step of PostgreSQL's (a `date`
        // reaching `overlaps(timestamptz, ...)` through its implicit cast).
        if funcsig::unknown_polymorphic(&name, &types) {
            return Err(Error::Sqlstate(
                "42804",
                "could not determine polymorphic type because input has type unknown".into(),
            ));
        }
        if types.iter().all(|t| t == "unknown") && funcsig::unknown_ambiguous(&name, &types) {
            // Named as written, schema and all: the grammar's own calls are
            // `pg_catalog.extract`.
            let written: Vec<&str> = f
                .funcname
                .iter()
                .filter_map(|n| match n.node.as_ref() {
                    Some(N::String(s)) => Some(s.sval.as_str()),
                    _ => None,
                })
                .collect();
            let name = if written.len() == 2 {
                written.join(".")
            } else {
                name
            };
            set_error_location(f.location);
            return Err(Error::Sqlstate(
                "42725",
                format!(
                    "function {name}({}) is not unique\nHint: Could not choose a best candidate \
                     function. You might need to add explicit type casts.",
                    types
                        .iter()
                        .map(|t| display_type(t))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }
    }
    Ok(())
}

/// Parameter types whose functions read an untyped literal themselves, in the
/// session's context, which a cast made while parsing would get wrong: a
/// date or time (read in the session zone when the call runs -- a range
/// constructor given `'2020-01-01 00:00+00'` shifted by the offset), and an
/// object name (`nextval('public.s')` resolves it at the call).
fn own_reading(ty: &str) -> bool {
    let base = ty.trim_end_matches("[]");
    crate::datetime::is_datetime(base)
        || matches!(base, "interval" | "timetz" | "time" | "date")
        || base.starts_with("reg")
}

/// Cast each untyped string argument of a built-in call to the type of the
/// parameter it is resolved to.
///
/// pg_query's walk does not descend into a VALUES list's rows, a LIMIT or
/// OFFSET, a call's FILTER, ORDER BY or OVER, a named WINDOW, nor a write's
/// RETURNING or ON CONFLICT, so each of those expressions is walked as a root of its own (RP-1531).
pub(crate) fn rewrite(node: &mut N) {
    let mut roots: Vec<*mut N> = vec![node];
    while let Some(root) = roots.pop() {
        // SAFETY: every root, and every pointer `nodes_mut` hands out, points
        // into `node`, which outlives the loop. Only a literal argument is
        // ever replaced, and no pointer to one is kept.
        unsafe {
            for (n, _, _) in (*root).nodes_mut() {
                match n {
                    pg_query::NodeMut::FuncCall(f) => {
                        let f = &mut *f;
                        coerce_arguments(f);
                        push_root(&mut roots, f.agg_filter.as_deref_mut());
                        push_root(&mut roots, &mut f.agg_order);
                        if let Some(w) = f.over.as_deref_mut() {
                            push_window(&mut roots, w);
                        }
                    }
                    pg_query::NodeMut::SelectStmt(s) => {
                        let s = &mut *s;
                        push_root(&mut roots, s.limit_offset.as_deref_mut());
                        push_root(&mut roots, s.limit_count.as_deref_mut());
                        for w in &mut s.window_clause {
                            if let Some(N::WindowDef(w)) = w.node.as_mut() {
                                push_window(&mut roots, w);
                            }
                        }
                        for row in &mut s.values_lists {
                            if let Some(N::List(l)) = row.node.as_mut() {
                                push_root(&mut roots, &mut l.items);
                            }
                        }
                    }
                    pg_query::NodeMut::InsertStmt(i) => {
                        let i = &mut *i;
                        push_root(&mut roots, &mut i.returning_list);
                        if let Some(c) = i.on_conflict_clause.as_deref_mut() {
                            push_root(&mut roots, &mut c.target_list);
                            push_root(&mut roots, c.where_clause.as_deref_mut());
                        }
                    }
                    pg_query::NodeMut::UpdateStmt(u) => {
                        push_root(&mut roots, &mut (*u).returning_list);
                    }
                    pg_query::NodeMut::DeleteStmt(d) => {
                        push_root(&mut roots, &mut (*d).returning_list);
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Add the expressions that can hold a call: a VALUES list is mostly
/// constants.
fn push_root<'a>(
    roots: &mut Vec<*mut N>,
    nodes: impl IntoIterator<Item = &'a mut pg_query::protobuf::Node>,
) {
    for n in nodes.into_iter().filter_map(|n| n.node.as_mut()) {
        if !matches!(n, N::AConst(_) | N::ColumnRef(_) | N::ParamRef(_)) {
            roots.push(n);
        }
    }
}

fn push_window(roots: &mut Vec<*mut N>, w: &mut pg_query::protobuf::WindowDef) {
    push_root(roots, &mut w.partition_clause);
    push_root(roots, &mut w.order_clause);
}

fn coerce_arguments(f: &mut pg_query::protobuf::FuncCall) {
    let Some(params) = resolved(f) else {
        return;
    };
    for (arg, ty) in f.args.iter_mut().zip(params) {
        let Some(location) = untyped_string(arg) else {
            continue;
        };
        // A text parameter takes the literal as it is; a name the
        // catalog quotes (`"char"`) is not one to spell back.
        if ty == "text" || ty.contains('"') || ty.starts_with("any") || own_reading(&ty) {
            continue;
        }
        let literal = std::mem::take(arg);
        *arg = pg_query::protobuf::Node {
            node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                arg: Some(Box::new(literal)),
                type_name: Some(type_name_node(&ty)),
                location,
            }))),
        };
    }
}
