//! The constant part of a WHERE, simplified as PostgreSQL 15.19's planner
//! simplifies it before planning a scan (RP-409):
//!
//! - `eval_const_expressions` folds a strict comparison over a NULL constant
//!   to NULL (`strict_fold`), a NOT of a constant to its negation, and an
//!   AND / OR over constants (`simplify_and_arguments`,
//!   `simplify_or_arguments`): a FALSE argument makes an AND false, a TRUE
//!   one makes an OR true, TRUE (AND) or FALSE (OR) arguments are dropped,
//!   and NULL ones are kept as one NULL at the end;
//! - `canonicalize_qual` (`find_duplicate_ors` with `is_check` false) then
//!   reads a NULL inside the qual's AND / OR structure as FALSE, as a WHERE
//!   does: an AND with one is false, an OR drops it.
//!
//! A WHERE that ends constant FALSE or NULL is what
//! `relation_excluded_by_constraints` finds as the relation's one restriction:
//! the relation is dummy and the plan is a `Result` whose `One-Time Filter`
//! is `false`, no scan under it. One that ends TRUE is no qual at all.
//!
//! Only the boolean structure reached from the WHERE through AND, OR and NOT
//! is simplified. A NOT is pushed onto what it negates (`negate_clause`,
//! RP-412): De Morgan over an AND or an OR, a comparison, LIKE or IN by its
//! negator, a null test by its opposite; a NOT over anything else is left as
//! written.

use super::*;

/// What a qual folds to when it is a constant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConstQual {
    True,
    False,
    Null,
}

/// The outcome of simplifying a WHERE.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Simplified {
    /// Nothing constant in it: the WHERE is left as written.
    Unchanged,
    /// The whole WHERE is the constant (`False` and `Null` both exclude
    /// every row).
    Constant(ConstQual),
    /// The WHERE with its constants simplified away.
    Rewritten(Box<pg_query::protobuf::Node>),
}

fn bool_const(n: &pg_query::protobuf::Node) -> Option<ConstQual> {
    use pg_query::protobuf::a_const::Val;
    match n.node.as_ref()? {
        N::AConst(c) if c.isnull => Some(ConstQual::Null),
        N::AConst(c) => match c.val.as_ref()? {
            Val::Boolval(b) => Some(if b.boolval {
                ConstQual::True
            } else {
                ConstQual::False
            }),
            _ => None,
        },
        // `NULL::bool` (which a folded comparison is) or `NULL::boolean`. A
        // NULL of another type is not a boolean and is left to the type
        // checks.
        N::TypeCast(tc) => {
            let to_bool = tc.type_name.as_ref().is_some_and(|t| {
                matches!(
                    t.names.last().and_then(|n| n.node.as_ref()),
                    Some(N::String(s)) if s.sval == "bool"
                ) && t.array_bounds.is_empty()
            });
            (to_bool && strict_fold::is_null_constant(n)).then_some(ConstQual::Null)
        }
        _ => None,
    }
}

fn const_node(c: ConstQual) -> pg_query::protobuf::Node {
    match c {
        ConstQual::Null => strict_fold::null_bool(),
        ConstQual::True | ConstQual::False => pg_query::protobuf::Node {
            node: Some(N::AConst(pg_query::protobuf::AConst {
                val: Some(pg_query::protobuf::a_const::Val::Boolval(
                    pg_query::protobuf::Boolean {
                        boolval: c == ConstQual::True,
                    },
                )),
                location: -1,
                ..Default::default()
            })),
        },
    }
}

fn bool_expr(op: BoolExprType, args: Vec<pg_query::protobuf::Node>) -> pg_query::protobuf::Node {
    pg_query::protobuf::Node {
        node: Some(N::BoolExpr(Box::new(pg_query::protobuf::BoolExpr {
            boolop: op as i32,
            args,
            location: -1,
            ..Default::default()
        }))),
    }
}

/// `negate_clause`: the clause `NOT n` is, pushed one level down; `None`
/// where PostgreSQL keeps the NOT.
fn negate(n: &pg_query::protobuf::Node) -> Option<pg_query::protobuf::Node> {
    let not = |a: &pg_query::protobuf::Node| bool_expr(BoolExprType::NotExpr, vec![a.clone()]);
    match n.node.as_ref()? {
        N::BoolExpr(b) => match BoolExprType::try_from(b.boolop).ok()? {
            BoolExprType::AndExpr => Some(bool_expr(
                BoolExprType::OrExpr,
                b.args.iter().map(not).collect(),
            )),
            BoolExprType::OrExpr => Some(bool_expr(
                BoolExprType::AndExpr,
                b.args.iter().map(not).collect(),
            )),
            BoolExprType::NotExpr => b.args.first().cloned(),
            BoolExprType::Undefined => None,
        },
        N::BooleanTest(t) => {
            use pg_query::protobuf::BoolTestType as B;
            let mut t = t.clone();
            t.booltesttype = match B::try_from(t.booltesttype).ok()? {
                B::IsTrue => B::IsNotTrue,
                B::IsNotTrue => B::IsTrue,
                B::IsFalse => B::IsNotFalse,
                B::IsNotFalse => B::IsFalse,
                B::IsUnknown => B::IsNotUnknown,
                B::IsNotUnknown => B::IsUnknown,
                B::Undefined => return None,
            } as i32;
            Some(pg_query::protobuf::Node {
                node: Some(N::BooleanTest(t)),
            })
        }
        N::NullTest(t) => {
            let mut t = t.clone();
            t.nulltesttype = if t.nulltesttype == pg_query::protobuf::NullTestType::IsNull as i32 {
                pg_query::protobuf::NullTestType::IsNotNull as i32
            } else {
                pg_query::protobuf::NullTestType::IsNull as i32
            };
            Some(pg_query::protobuf::Node {
                node: Some(N::NullTest(t)),
            })
        }
        N::AExpr(e) => {
            let kind = AExprKind::try_from(e.kind).ok()?;
            // A [NOT] BETWEEN is the AND (OR) of its two comparisons by
            // now.
            if matches!(kind, AExprKind::AexprBetween | AExprKind::AexprNotBetween) {
                return negate(&expand_between(e)?);
            }
            // A RowCompareExpr has no negator: its NOT stays.
            if crate::ordered_rows(e).is_some() {
                return None;
            }
            let negator = match (kind, crate::operator_name(e).ok()?) {
                (AExprKind::AexprOp, "=") => "<>",
                (AExprKind::AexprOp, "<>" | "!=") => "=",
                (AExprKind::AexprOp, "<") => ">=",
                (AExprKind::AexprOp, ">=") => "<",
                (AExprKind::AexprOp, ">") => "<=",
                (AExprKind::AexprOp, "<=") => ">",
                (AExprKind::AexprOp, "~") => "!~",
                (AExprKind::AexprOp, "!~") => "~",
                (AExprKind::AexprOp, "~*") => "!~*",
                (AExprKind::AexprOp, "!~*") => "~*",
                (AExprKind::AexprLike, "~~") => "!~~",
                (AExprKind::AexprLike, "!~~") => "~~",
                (AExprKind::AexprIlike, "~~*") => "!~~*",
                (AExprKind::AexprIlike, "!~~*") => "~~*",
                (AExprKind::AexprIn, "=") => "<>",
                (AExprKind::AexprIn, "<>") => "=",
                _ => return None,
            };
            // A prefix operator has no negator here.
            e.lexpr.as_ref()?;
            let mut e = e.clone();
            e.name = vec![string_node(negator)];
            Some(pg_query::protobuf::Node {
                node: Some(N::AExpr(e)),
            })
        }
        _ => None,
    }
}

/// `simplify_boolean_equality`, which `eval_const_expressions` applies to
/// a boolean `=` or `<>` with one constant side: `x = true` and `x <>
/// false` are `x`, `x = false` and `x <> true` are `NOT x` (which [`negate`] then pushes into `x`). `None` for any other
/// node, and where the other side is not a boolean column or a boolean
/// expression (a comparison, a NOT, AND or OR, an `IS` test).
pub(crate) fn simplify_boolean_equality(
    n: &pg_query::protobuf::Node,
) -> Option<pg_query::protobuf::Node> {
    let Some(N::AExpr(e)) = n.node.as_ref() else {
        return None;
    };
    if e.kind != AExprKind::AexprOp as i32 {
        return None;
    }
    let equal = match crate::operator_name(e).ok()? {
        "=" => true,
        "<>" | "!=" => false,
        _ => return None,
    };
    let (l, r) = (e.lexpr.as_deref()?, e.rexpr.as_deref()?);
    let (value, other) = match (boolean_literal(l), boolean_literal(r)) {
        (Some(v), None) => (v, r),
        (None, Some(v)) => (v, l),
        _ => return None,
    };
    let boolean = match other.node.as_ref()? {
        N::ColumnRef(_) | N::BoolExpr(_) | N::NullTest(_) | N::BooleanTest(_) => true,
        N::AExpr(o) => {
            o.kind == AExprKind::AexprOp as i32
                && matches!(
                    crate::operator_name(o).ok(),
                    Some("=" | "<>" | "!=" | "<" | "<=" | ">" | ">=")
                )
        }
        _ => false,
    };
    if !boolean {
        return None;
    }
    Some(if value == equal {
        other.clone()
    } else {
        bool_expr(BoolExprType::NotExpr, vec![other.clone()])
    })
}

/// `make_row_distinct_op`: `ROW(a, b) IS DISTINCT FROM ROW(x, y)` is the
/// OR of each pair's DistinctExpr, built pair by pair (`(d1 OR d2) OR
/// d3`), and IS NOT DISTINCT FROM the NOT of that OR. `None` for any other
/// node, for rows of unequal length (the error is parse analysis's), and
/// for a row holding a row.
fn row_distinct(n: &pg_query::protobuf::Node) -> Option<pg_query::protobuf::Node> {
    let Some(N::AExpr(e)) = n.node.as_ref() else {
        return None;
    };
    let kind = AExprKind::try_from(e.kind).ok()?;
    if !matches!(kind, AExprKind::AexprDistinct | AExprKind::AexprNotDistinct) {
        return None;
    }
    let fields = |side: Option<&pg_query::protobuf::Node>| match side?.node.as_ref()? {
        N::RowExpr(r) if !r.args.iter().any(|a| matches!(a.node, Some(N::RowExpr(_)))) => {
            Some(r.args.clone())
        }
        _ => None,
    };
    let (left, right) = (fields(e.lexpr.as_deref())?, fields(e.rexpr.as_deref())?);
    if left.len() != right.len() || left.is_empty() {
        return None;
    }
    let mut result: Option<pg_query::protobuf::Node> = None;
    for (l, r) in left.into_iter().zip(right) {
        let cmp = pg_query::protobuf::Node {
            node: Some(N::AExpr(Box::new(pg_query::protobuf::AExpr {
                kind: AExprKind::AexprDistinct as i32,
                name: e.name.clone(),
                lexpr: Some(Box::new(l)),
                rexpr: Some(Box::new(r)),
                location: e.location,
            }))),
        };
        result = Some(match result {
            None => cmp,
            Some(prev) => bool_expr(BoolExprType::OrExpr, vec![prev, cmp]),
        });
    }
    let result = result?;
    Some(if kind == AExprKind::AexprNotDistinct {
        bool_expr(BoolExprType::NotExpr, vec![result])
    } else {
        result
    })
}

/// A non-NULL boolean constant as written: `true`, `false`, or a literal
/// cast to `boolean` that `boolin` reads.
fn boolean_literal(n: &pg_query::protobuf::Node) -> Option<bool> {
    use pg_query::protobuf::a_const::Val;
    match n.node.as_ref()? {
        N::AConst(c) => match c.val.as_ref()? {
            Val::Boolval(b) => Some(b.boolval),
            _ => None,
        },
        N::TypeCast(t) => {
            let ty = crate::type_name_to_string(t.type_name.as_ref()?);
            if !matches!(ty.trim_start_matches("pg_catalog."), "bool" | "boolean") {
                return None;
            }
            match t.arg.as_deref()?.node.as_ref()? {
                N::AConst(c) => match c.val.as_ref()? {
                    Val::Boolval(b) => Some(b.boolval),
                    Val::Sval(text) => crate::bool_clauses::bool_in(&text.sval),
                    _ => None,
                },
                _ => None,
            }
        }
        _ => None,
    }
}

/// Does a constant appear anywhere in the qual's boolean structure, or a
/// BETWEEN a NULL bound makes one, or a NOT that [`negate`] pushes down:
/// the cheap test before cloning.
fn has_constant(n: &pg_query::protobuf::Node) -> bool {
    if bool_const(n).is_some() {
        return true;
    }
    match n.node.as_ref() {
        Some(N::BoolExpr(b))
            if b.boolop == BoolExprType::NotExpr as i32
                && b.args.first().is_some_and(|a| negate(a).is_some()) =>
        {
            true
        }
        Some(N::BoolExpr(b)) => b.args.iter().any(has_constant),
        Some(N::NullTest(t)) => t.arg.as_deref().is_some_and(strict_fold::null_through),
        Some(N::AExpr(e)) => {
            simplify_boolean_equality(n).is_some()
                || row_distinct(n).is_some()
                || strict_fold::null_through(n)
                || expand_between(e)
                    .is_some_and(|x| strict_fold::fold_expr(&mut x.clone()).unwrap_or(false))
        }
        _ => false,
    }
}

/// `eval_const_expressions` over the boolean structure: returns the
/// simplified node.
fn simplify(n: pg_query::protobuf::Node) -> Result<pg_query::protobuf::Node> {
    let mut n = n;
    // A strict comparison over a NULL is NULL, however deep.
    if strict_fold::null_through(&n) {
        if let Some(N::AExpr(e)) = n.node.as_ref() {
            if AExprKind::try_from(e.kind) == Ok(AExprKind::AexprOp) {
                strict_fold::fold_expr(&mut n)?;
            }
        }
    }
    // `x IS [NOT] NULL` over an argument strictness makes NULL is a
    // constant.
    if let Some(N::NullTest(t)) = n.node.as_ref() {
        if t.arg.as_deref().is_some_and(strict_fold::null_through) {
            let is_null = t.nulltesttype == pg_query::protobuf::NullTestType::IsNull as i32;
            return Ok(const_node(if is_null {
                ConstQual::True
            } else {
                ConstQual::False
            }));
        }
        return Ok(n);
    }
    // A boolean `=` / `<>` with a constant side is the other side or its
    // NOT (`simplify_boolean_equality`).
    if let Some(simplified) = simplify_boolean_equality(&n) {
        return simplify(simplified);
    }
    if let Some(expanded) = row_distinct(&n) {
        return simplify(expanded);
    }
    // `transformAExprBetween` makes a BETWEEN its comparisons before the
    // planner folds them: one a NULL bound folds is taken apart.
    if let Some(N::AExpr(e)) = n.node.as_ref() {
        if let Some(mut expanded) = expand_between(e) {
            if strict_fold::fold_expr(&mut expanded)? {
                return simplify(expanded);
            }
        }
        return Ok(n);
    }
    let Some(N::BoolExpr(b)) = n.node.as_ref() else {
        return Ok(n);
    };
    let op = BoolExprType::try_from(b.boolop).map_err(|e| Error::Parse(e.to_string()))?;
    if op == BoolExprType::NotExpr {
        if let Some(pushed) = b.args.first().and_then(negate) {
            return simplify(pushed);
        }
    }
    let args = b
        .args
        .iter()
        .cloned()
        .map(simplify)
        .collect::<Result<Vec<_>>>()?;
    match op {
        BoolExprType::NotExpr => {
            let [arg] = args.as_slice() else {
                return Ok(n);
            };
            Ok(match bool_const(arg) {
                Some(ConstQual::True) => const_node(ConstQual::False),
                Some(ConstQual::False) => const_node(ConstQual::True),
                Some(ConstQual::Null) => const_node(ConstQual::Null),
                None => bool_expr(op, args),
            })
        }
        BoolExprType::Undefined => Ok(n),
        BoolExprType::AndExpr | BoolExprType::OrExpr => {
            let and = op == BoolExprType::AndExpr;
            // The constant that decides it, and the one each drops.
            let (decides, dropped) = if and {
                (ConstQual::False, ConstQual::True)
            } else {
                (ConstQual::True, ConstQual::False)
            };
            let mut kept = Vec::new();
            let mut have_null = false;
            let mut pending = args;
            while !pending.is_empty() {
                let arg = pending.remove(0);
                // A nested AND in an AND (OR in an OR) is flattened.
                if let Some(N::BoolExpr(inner)) = arg.node.as_ref() {
                    if inner.boolop == op as i32 {
                        let mut nested = inner.args.clone();
                        nested.append(&mut pending);
                        pending = nested;
                        continue;
                    }
                }
                match bool_const(&arg) {
                    Some(c) if c == decides => return Ok(const_node(decides)),
                    Some(c) if c == dropped => {}
                    Some(_) => have_null = true,
                    None => kept.push(arg),
                }
            }
            if kept.is_empty() {
                return Ok(const_node(if have_null {
                    ConstQual::Null
                } else {
                    dropped
                }));
            }
            if have_null {
                kept.push(const_node(ConstQual::Null));
            }
            Ok(if kept.len() == 1 {
                kept.remove(0)
            } else {
                bool_expr(op, kept)
            })
        }
    }
}

/// `find_duplicate_ors`' constant handling for a WHERE: inside the AND / OR
/// structure a NULL is FALSE.
fn canonicalize(n: pg_query::protobuf::Node) -> pg_query::protobuf::Node {
    let Some(N::BoolExpr(b)) = n.node.as_ref() else {
        return n;
    };
    let and = b.boolop == BoolExprType::AndExpr as i32;
    if !and && b.boolop != BoolExprType::OrExpr as i32 {
        return n;
    }
    let mut kept = Vec::new();
    for arg in b.args.iter().cloned().map(canonicalize) {
        match bool_const(&arg) {
            Some(ConstQual::True) if and => {}
            Some(ConstQual::True) => return const_node(ConstQual::True),
            Some(_) if and => return const_node(ConstQual::False),
            Some(_) => {}
            None => kept.push(arg),
        }
    }
    match kept.len() {
        0 => const_node(if and {
            ConstQual::True
        } else {
            ConstQual::False
        }),
        1 => kept.remove(0),
        _ => bool_expr(
            if and {
                BoolExprType::AndExpr
            } else {
                BoolExprType::OrExpr
            },
            kept,
        ),
    }
}

/// Simplify a WHERE's constants as the planner does before it plans the
/// relation's scan.
pub(crate) fn simplify_where(where_clause: &pg_query::protobuf::Node) -> Result<Simplified> {
    if !has_constant(where_clause) {
        return Ok(Simplified::Unchanged);
    }
    let out = canonicalize(simplify(where_clause.clone())?);
    Ok(match bool_const(&out) {
        Some(c) => Simplified::Constant(c),
        None if out == *where_clause => Simplified::Unchanged,
        None => Simplified::Rewritten(Box::new(out)),
    })
}

/// Does `quals` fold to a constant FALSE or NULL, as `eval_const_expressions`
/// folds a subquery's WHERE before `pull_up_subqueries` moves it: the
/// relation it filters is then dummy (`relation_excluded_by_constraints`).
pub(crate) fn folds_to_false(quals: &pg_query::protobuf::Node) -> bool {
    let mut q = quals.clone();
    if fold_calls(&mut q).is_err() {
        return false;
    }
    matches!(
        simplify_where(&q),
        Ok(Simplified::Constant(ConstQual::False | ConstQual::Null))
    ) || matches!(bool_const(&q), Some(ConstQual::False | ConstQual::Null))
}

/// The constant `false`, as a qual that makes its relation dummy prints
/// (`One-Time Filter: false`).
pub(crate) fn false_node() -> pg_query::protobuf::Node {
    const_node(ConstQual::False)
}

/// Is `n` the constant `false` [`false_node`] writes.
pub(crate) fn is_false(n: &pg_query::protobuf::Node) -> bool {
    bool_const(n) == Some(ConstQual::False)
}

/// `like_escape(pattern, escape)` of two constants, as `MB_do_like_escape`
/// rewrites the pattern for the default escape `\`; `None` for an escape
/// that is not one character (which raises at run time instead).
fn like_escape(pattern: &str, escape: &str) -> Option<String> {
    let mut out = String::with_capacity(pattern.len() + 2);
    let mut chars = escape.chars();
    let e = match (chars.next(), chars.next()) {
        // No escape character: every backslash is literal.
        (None, _) => {
            for c in pattern.chars() {
                if c == '\\' {
                    out.push('\\');
                }
                out.push(c);
            }
            return Some(out);
        }
        (Some('\\'), None) => return Some(pattern.to_string()),
        (Some(e), None) => e,
        _ => return None,
    };
    let mut after_escape = false;
    for c in pattern.chars() {
        if c == e && !after_escape {
            out.push('\\');
            after_escape = true;
        } else if c == '\\' {
            out.push('\\');
            if !after_escape {
                out.push('\\');
            }
            after_escape = false;
        } else {
            out.push(c);
            after_escape = false;
        }
    }
    Some(out)
}

fn string_const(n: &pg_query::protobuf::Node) -> Option<&str> {
    use pg_query::protobuf::a_const::Val;
    match n.node.as_ref()? {
        N::AConst(c) if !c.isnull => match c.val.as_ref()? {
            Val::Sval(s) => Some(&s.sval),
            _ => None,
        },
        _ => None,
    }
}

fn text_const(s: String) -> pg_query::protobuf::Node {
    pg_query::protobuf::Node {
        node: Some(N::AConst(pg_query::protobuf::AConst {
            val: Some(pg_query::protobuf::a_const::Val::Sval(
                pg_query::protobuf::String { sval: s },
            )),
            location: -1,
            ..Default::default()
        })),
    }
}

/// A plain call of an immutable built-in whose every argument is a
/// non-NULL constant: what `simplify_function` evaluates (RP-1021). A
/// NULL argument is the strict-function rule's, left to it.
fn immutable_call_of_constants(f: &pg_query::protobuf::FuncCall) -> bool {
    !f.args.is_empty()
        && f.agg_order.is_empty()
        && f.agg_filter.is_none()
        && f.over.is_none()
        && !f.agg_star
        && !f.agg_distinct
        && !f.func_variadic
        && f.args.iter().all(non_null_literal)
        && crate::func_name(f).is_some_and(|name| {
            crate::correlated::immutable_builtin(&name, f.args.len())
                && crate::correlated::user_function_for(&name, &f.args).is_none()
        })
}

/// The Const an operator tree over constants folds to
/// ([`crate::int_fold::folded_const_op`]), as a literal cast to its
/// result type (`'v1'::text`, `'3.0'::numeric`); a boolean as
/// [`const_node`]. `None` where the tree does not fold or its type is not
/// resolved.
fn folded_operator_const(n: &pg_query::protobuf::Node) -> Option<pg_query::protobuf::Node> {
    let v = crate::int_fold::folded_const_op(n)?;
    let t = crate::ruleutils::constant_expr_type(n)?;
    if let Bson::Boolean(b) = v {
        return Some(const_node(if b {
            ConstQual::True
        } else {
            ConstQual::False
        }));
    }
    let text = match &v {
        Bson::String(s) => s.clone(),
        v => crate::typeout::iso_output_text(v, &t),
    };
    Some(pg_query::protobuf::Node {
        node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
            arg: Some(Box::new(text_const(text))),
            type_name: Some(crate::type_name_node(&t)),
            location: -1,
        }))),
    })
}

fn int_const(v: i32) -> pg_query::protobuf::Node {
    pg_query::protobuf::Node {
        node: Some(N::AConst(pg_query::protobuf::AConst {
            val: Some(pg_query::protobuf::a_const::Val::Ival(
                pg_query::protobuf::Integer { ival: v },
            )),
            location: -1,
            ..Default::default()
        })),
    }
}

/// A non-NULL literal: `eval_const_expressions`' `Const`.
fn non_null_literal(n: &pg_query::protobuf::Node) -> bool {
    match n.node.as_ref() {
        Some(N::AConst(c)) => !c.isnull,
        Some(N::TypeCast(t)) => t.arg.as_deref().is_some_and(non_null_literal),
        _ => false,
    }
}

/// The calls `eval_const_expressions` folds inside a qual's expressions:
/// a COALESCE drops its NULL constant arguments and ends at its first
/// non-NULL constant, which is the whole COALESCE when it comes first
/// (RP-421); `like_escape` of two constants is the rewritten pattern
/// (RP-915). Then a comparison of two integer or two string literals is
/// its boolean. True when anything changed.
pub(crate) fn fold_calls(n: &mut pg_query::protobuf::Node) -> Result<bool> {
    use pg_query::protobuf::a_const::Val;
    let mut changed = inline_sql_calls(n, &mut Vec::new())?;
    walk_expr(n, &mut |x| {
        // `simplify_function` of an operator: an immutable operator of the
        // folded types over constants is run, and its result is the
        // constant (`1.5 * 2` is `3.0`, `'v' || '1'` is `'v1'::text`,
        // RP-1937). Integer arithmetic keeps its own fold (`int_fold`,
        // RP-1391).
        if matches!(x.node.as_ref(), Some(N::AExpr(_)))
            && crate::int_fold::folded_int_op(x).is_none()
        {
            if let Some(folded) = folded_operator_const(x) {
                *x = folded;
                changed = true;
                return Ok(());
            }
        }
        match x.node.as_mut() {
            Some(N::CoalesceExpr(c)) => {
                let mut kept = Vec::new();
                let mut first = None;
                for arg in &c.args {
                    if strict_fold::is_null_constant(arg) {
                        continue;
                    }
                    if non_null_literal(arg) {
                        if kept.is_empty() {
                            first = Some(arg.clone());
                        } else {
                            kept.push(arg.clone());
                        }
                        break;
                    }
                    kept.push(arg.clone());
                }
                if let Some(only) = first {
                    *x = only;
                    changed = true;
                } else if kept.len() != c.args.len() {
                    if kept.is_empty() {
                        // Every argument NULL: a NULL of the COALESCE's
                        // type, the first argument's.
                        *x = c.args[0].clone();
                    } else {
                        c.args = kept;
                    }
                    changed = true;
                }
            }
            Some(N::FuncCall(f))
                if crate::func_name(f).as_deref() == Some("like_escape")
                    && f.args.len() == 2
                    && crate::correlated::user_function_for("like_escape", &f.args).is_none() =>
            {
                if let (Some(p), Some(e)) = (string_const(&f.args[0]), string_const(&f.args[1])) {
                    // Folding runs the call, so its error is the plan's.
                    let Some(folded) = like_escape(p, e) else {
                        return Err(Error::Sqlstate(
                            "22025",
                            "invalid escape string\nHint: Escape string must be empty or one character."
                                .into(),
                        ));
                    };
                    *x = text_const(folded);
                    changed = true;
                }
            }
            Some(N::FuncCall(f)) if immutable_call_of_constants(f) => {
                // `simplify_function`: an immutable call over constants is
                // run, and its result is the constant. Folding runs the
                // call, so a data exception it raises is the plan's.
                match crate::const_value(x, &[]) {
                    Ok(Bson::Int32(v)) => {
                        *x = int_const(v);
                        changed = true;
                    }
                    Ok(Bson::Boolean(b)) => {
                        *x = const_node(if b { ConstQual::True } else { ConstQual::False });
                        changed = true;
                    }
                    // A result of another type is not yet printed as its
                    // constant; it is left as the call.
                    Ok(_) => {}
                    Err(e) if e.sqlstate().starts_with("22") => return Err(e),
                    Err(_) => {}
                }
            }
            _ => {}
        }
        Ok(())
    })?;
    walk_expr(n, &mut |x| {
        let Some(N::AExpr(e)) = x.node.as_ref() else {
            return Ok(());
        };
        if e.kind != AExprKind::AexprOp as i32 {
            return Ok(());
        }
        let Ok(op) = crate::operator_name(e) else {
            return Ok(());
        };
        let val = |n: Option<&pg_query::protobuf::Node>| match n.and_then(|n| n.node.as_ref()) {
            Some(N::AConst(c)) if !c.isnull => c.val.clone(),
            _ => None,
        };
        let ord = match (val(e.lexpr.as_deref()), val(e.rexpr.as_deref())) {
            (Some(Val::Ival(a)), Some(Val::Ival(b))) => a.ival.cmp(&b.ival),
            // Two untyped literals compare as text, in the C collation
            // only for equality; an ordering depends on the collation.
            (Some(Val::Sval(a)), Some(Val::Sval(b))) if matches!(op, "=" | "<>" | "!=") => {
                a.sval.cmp(&b.sval)
            }
            _ => return Ok(()),
        };
        use std::cmp::Ordering::*;
        let truth = match op {
            "=" => ord == Equal,
            "<>" | "!=" => ord != Equal,
            "<" => ord == Less,
            "<=" => ord != Greater,
            ">" => ord == Greater,
            ">=" => ord != Less,
            _ => return Ok(()),
        };
        *x = const_node(if truth {
            ConstQual::True
        } else {
            ConstQual::False
        });
        changed = true;
        Ok(())
    })?;
    Ok(changed)
}

/// `inline_function` throughout `n`: each call of a `LANGUAGE sql`
/// function whose body is one expression is that body over the call's
/// arguments (`nonnullable::inline_call`), its own calls inlined in turn
/// with the function among `active`, so a recursive one is inlined once.
/// The arguments are inlined first, as `simplify_function` simplifies them
/// before it inlines. True when anything was inlined.
fn inline_sql_calls(n: &mut pg_query::protobuf::Node, active: &mut Vec<String>) -> Result<bool> {
    // Each inlined call is first a placeholder, replaced once the walk is
    // done: the walk would otherwise descend into the body it put there
    // and inline a call `active` had kept.
    const MARK: &str = "\0inlined";
    let mut bodies: Vec<pg_query::protobuf::Node> = Vec::new();
    walk_expr(n, &mut |x| {
        let Some(N::FuncCall(f)) = x.node.as_ref() else {
            return Ok(());
        };
        let plain = f.over.is_none()
            && f.agg_filter.is_none()
            && f.agg_order.is_empty()
            && !f.agg_star
            && !f.agg_distinct;
        let Some(name) = crate::func_name(f).filter(|_| plain) else {
            return Ok(());
        };
        if crate::correlated::user_function_for(&name, &f.args)
            .is_none_or(|u| u.inline_body.is_none())
        {
            return Ok(());
        }
        let mut call = f.clone();
        for a in &mut call.args {
            inline_sql_calls(a, active)?;
        }
        // One not inlined has its arguments inlined as the walk reaches them.
        let Some((key, mut body)) = crate::nonnullable::inline_call(&name, &call, active) else {
            return Ok(());
        };
        active.push(key);
        let inner = inline_sql_calls(&mut body, active);
        active.pop();
        inner?;
        *x = pg_query::protobuf::Node {
            node: Some(N::ColumnRef(pg_query::protobuf::ColumnRef {
                fields: vec![pg_query::protobuf::Node {
                    node: Some(N::String(pg_query::protobuf::String {
                        sval: format!("{MARK}{}", bodies.len()),
                    })),
                }],
                location: -1,
            })),
        };
        bodies.push(body);
        Ok(())
    })?;
    if bodies.is_empty() {
        return Ok(false);
    }
    walk_expr(n, &mut |x| {
        let Some(N::ColumnRef(c)) = x.node.as_ref() else {
            return Ok(());
        };
        let index = match c.fields.as_slice() {
            [f] => match f.node.as_ref() {
                Some(N::String(s)) => s
                    .sval
                    .strip_prefix(MARK)
                    .and_then(|i| i.parse::<usize>().ok()),
                _ => None,
            },
            _ => None,
        };
        if let Some(body) = index.and_then(|i| bodies.get(i)) {
            *x = body.clone();
        }
        Ok(())
    })?;
    Ok(true)
}

/// Fold [`fold_calls`] into every JOIN's ON condition under `n`.
fn fold_join_quals(n: &mut pg_query::protobuf::Node) -> Result<()> {
    if let Some(N::JoinExpr(j)) = n.node.as_mut() {
        if let Some(q) = j.quals.as_deref_mut() {
            fold_calls(q)?;
        }
        for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
            .into_iter()
            .flatten()
        {
            fold_join_quals(side)?;
        }
    }
    Ok(())
}

/// Is every FROM item a plain table, or a join of plain tables: the
/// relations whose scans a constant-false WHERE makes dummy.
fn plain_relations(
    n: &pg_query::protobuf::Node,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> bool {
    match n.node.as_ref() {
        Some(N::RangeVar(rv)) => lookup(&rv.relname).is_some(),
        Some(N::JoinExpr(j)) => {
            j.larg
                .as_deref()
                .is_some_and(|l| plain_relations(l, lookup))
                && j.rarg
                    .as_deref()
                    .is_some_and(|r| plain_relations(r, lookup))
        }
        _ => false,
    }
}

/// Simplify the constants of an EXPLAINed statement's WHERE in place: a
/// SELECT over plain tables, or an UPDATE or DELETE of one table. True when
/// the WHERE is constant FALSE or NULL, which makes the relation dummy (the
/// WHERE is then left as it is: it matches no row either way).
pub(crate) fn simplify_statement(
    query: &mut N,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Result<bool> {
    let where_clause = match query {
        N::SelectStmt(s)
            if s.op == pg_query::protobuf::SetOperation::SetopNone as i32
                && s.with_clause.is_none()
                && !s.from_clause.is_empty()
                && s.from_clause.iter().all(|f| plain_relations(f, lookup)) =>
        {
            for f in &mut s.from_clause {
                fold_join_quals(f)?;
            }
            &mut s.where_clause
        }
        N::UpdateStmt(u)
            if u.from_clause.is_empty()
                && u.with_clause.is_none()
                && u.relation
                    .as_ref()
                    .is_some_and(|r| lookup(&r.relname).is_some()) =>
        {
            &mut u.where_clause
        }
        N::DeleteStmt(d)
            if d.using_clause.is_empty()
                && d.with_clause.is_none()
                && d.relation
                    .as_ref()
                    .is_some_and(|r| lookup(&r.relname).is_some()) =>
        {
            &mut d.where_clause
        }
        _ => return Ok(false),
    };
    let Some(w) = where_clause.as_deref_mut() else {
        return Ok(false);
    };
    fold_calls(w)?;
    let w: &pg_query::protobuf::Node = w;
    Ok(match simplify_where(w)? {
        Simplified::Unchanged => false,
        Simplified::Constant(ConstQual::True) => {
            *where_clause = None;
            false
        }
        Simplified::Constant(_) => true,
        Simplified::Rewritten(n) => {
            *where_clause = Some(n);
            false
        }
    })
}

/// The types whose `=` is strict and mergejoinable (in a btree opfamily),
/// the only ones `process_equivalence` turns `x = x` into `x IS NOT NULL`
/// for. `box`, `xid`, `json` and the other geometric types are not.
const MERGEJOINABLE_EQ_TYPES: &[&str] = &[
    "int2",
    "int4",
    "int8",
    "float4",
    "float8",
    "numeric",
    "text",
    "varchar",
    "bpchar",
    "name",
    "bool",
    "char",
    "date",
    "time",
    "timetz",
    "timestamp",
    "timestamptz",
    "interval",
    "uuid",
    "bytea",
    "oid",
    "inet",
    "cidr",
    "macaddr",
    "macaddr8",
    "money",
    "bit",
    "varbit",
    "jsonb",
    "tid",
    "pg_lsn",
];

/// A column reference's fields, location aside.
fn column_fields(n: &pg_query::protobuf::Node) -> Option<Vec<String>> {
    let Some(N::ColumnRef(c)) = n.node.as_ref() else {
        return None;
    };
    c.fields
        .iter()
        .map(|f| match f.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.clone()),
            _ => None,
        })
        .collect()
}

/// The type of a column a WHERE names, among the statement's tables: `None`
/// when no table, or more than one, answers it.
fn column_type(
    fields: &[String],
    rels: &[(String, String)],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<String> {
    let (qual, col) = match fields {
        [c] => (None, c),
        [t, c] => (Some(t), c),
        _ => return None,
    };
    let mut found = None;
    for (alias, rel) in rels {
        if qual.is_some_and(|q| q != alias) {
            continue;
        }
        if let Some(c) = lookup(rel).and_then(|t| t.column(col).map(|c| c.pg_type.clone())) {
            if found.is_some() {
                return None;
            }
            found = Some(c);
        }
    }
    found
}

fn range_vars(n: &pg_query::protobuf::Node, out: &mut Vec<(String, String)>) {
    match n.node.as_ref() {
        Some(N::RangeVar(rv)) => out.push((
            rv.alias
                .as_ref()
                .map_or_else(|| rv.relname.clone(), |a| a.aliasname.clone()),
            rv.relname.clone(),
        )),
        Some(N::JoinExpr(j)) => {
            j.larg
                .as_deref()
                .into_iter()
                .for_each(|l| range_vars(l, out));
            j.rarg
                .as_deref()
                .into_iter()
                .for_each(|r| range_vars(r, out));
        }
        _ => {}
    }
}

/// `x = x` as `x IS NOT NULL`, when it is one of the WHERE's top-level
/// conjuncts (RP-1632). PostgreSQL's `process_equivalence` finds a strict,
/// mergejoinable equality of one expression with itself and replaces it
/// with a null test, once for each time it is written.
fn self_equality_null_test(
    n: &pg_query::protobuf::Node,
    rels: &[(String, String)],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<pg_query::protobuf::Node> {
    let Some(N::AExpr(e)) = n.node.as_ref() else {
        return None;
    };
    if e.kind != AExprKind::AexprOp as i32 || e.name.len() != 1 {
        return None;
    }
    if !matches!(e.name[0].node.as_ref(), Some(N::String(s)) if s.sval == "=") {
        return None;
    }
    let l = e.lexpr.as_deref()?;
    let fields = column_fields(l)?;
    if column_fields(e.rexpr.as_deref()?)? != fields {
        return None;
    }
    let ty = column_type(&fields, rels, lookup)?;
    if !MERGEJOINABLE_EQ_TYPES.contains(&ty.as_str()) {
        return None;
    }
    Some(pg_query::protobuf::Node {
        node: Some(N::NullTest(Box::new(pg_query::protobuf::NullTest {
            xpr: None,
            arg: Some(Box::new(l.clone())),
            nulltesttype: pg_query::protobuf::NullTestType::IsNotNull as i32,
            argisrow: false,
            location: e.location,
        }))),
    })
}

/// Rewrite a SELECT's WHERE conjuncts `x = x` to `x IS NOT NULL`
/// ([`self_equality_null_test`]).
pub(crate) fn self_equalities(query: &mut N, lookup: &dyn Fn(&str) -> Option<TableDef>) {
    let N::SelectStmt(s) = query else {
        return;
    };
    if s.op != pg_query::protobuf::SetOperation::SetopNone as i32 {
        return;
    }
    let mut rels = Vec::new();
    for f in &s.from_clause {
        range_vars(f, &mut rels);
    }
    let Some(w) = s.where_clause.as_deref_mut() else {
        return;
    };
    let rewrite = |n: &mut pg_query::protobuf::Node| {
        if let Some(t) = self_equality_null_test(n, &rels, lookup) {
            *n = t;
        }
    };
    match w.node.as_mut() {
        Some(N::BoolExpr(b)) if b.boolop == pg_query::protobuf::BoolExprType::AndExpr as i32 => {
            b.args.iter_mut().for_each(rewrite);
        }
        _ => rewrite(w),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(sql: &str) -> pg_query::protobuf::SelectStmt {
        let parsed = pg_query::parse(sql).unwrap();
        let stmt = parsed.protobuf.stmts[0].stmt.as_ref().unwrap();
        let Some(N::SelectStmt(s)) = stmt.node.as_ref() else {
            panic!("not a select")
        };
        (**s).clone()
    }

    #[test]
    fn a_boolean_equality_with_a_constant_is_the_other_side_or_its_not() {
        // `simplify_boolean_equality`, then `negate_clause`; measured on
        // PostgreSQL 15.20.
        for (sql, want) in [
            ("select 1 from d where t = true", "t"),
            ("select 1 from d where true = t", "t"),
            ("select 1 from d where t <> false", "t"),
            ("select 1 from d where t = false", "NOT t"),
            ("select 1 from d where t != true", "NOT t"),
            ("select 1 from d where t = 'f'::boolean", "NOT t"),
            ("select 1 from d where (a > 5) = false", "a <= 5"),
            ("select 1 from d where not (t = true)", "NOT t"),
            ("select 1 from d where not (t is true)", "t IS NOT TRUE"),
            (
                "select 1 from d where not (t is unknown)",
                "t IS NOT UNKNOWN",
            ),
            ("select 1 from d where t = false or a < 2", "NOT t OR a < 2"),
        ] {
            assert_eq!(simplified(sql), want, "{sql}");
        }
        // `make_row_distinct_op`, pair by pair, and NOT pushed down.
        for (sql, want) in [
            (
                "select 1 from d where (a, b) is distinct from (3, 'x')",
                "a IS DISTINCT FROM 3 OR b IS DISTINCT FROM 'x'",
            ),
            (
                "select 1 from d where (a, b) is not distinct from (3, 'x')",
                "NOT a IS DISTINCT FROM 3 AND NOT b IS DISTINCT FROM 'x'",
            ),
            (
                "select 1 from d where (a, b, c) is distinct from (1, 2, 3)",
                "a IS DISTINCT FROM 1 OR b IS DISTINCT FROM 2 OR c IS DISTINCT FROM 3",
            ),
        ] {
            assert_eq!(simplified(sql), want, "{sql}");
        }
        // Rows of unequal length are parse analysis's error, left alone.
        assert_eq!(
            simplified("select 1 from d where (a, b) is distinct from (1, 2, 3)"),
            "unchanged"
        );
        // A RowCompareExpr has no negator: its NOT stays, as a scalar
        // ordering's does not.
        assert_eq!(
            simplified("select 1 from d where not ((a, b) < (3, 'x'))"),
            "unchanged"
        );
        assert_eq!(simplified("select 1 from d where not (a < 3)"), "a >= 3");
        // A NULL constant is no boolean equality: the comparison is NULL.
        assert_eq!(simplified("select 1 from d where t = null"), "Null");
        // Two constants, or a side that is not boolean, are left alone.
        assert_eq!(simplified("select 1 from d where f(a) = true"), "unchanged");
    }

    /// The simplified WHERE as SQL, or the outcome's name.
    fn simplified(sql: &str) -> String {
        let mut sel = parsed(sql);
        match simplify_where(sel.where_clause.as_deref().unwrap()).unwrap() {
            Simplified::Unchanged => "unchanged".into(),
            Simplified::Constant(c) => format!("{c:?}"),
            Simplified::Rewritten(n) => {
                sel.where_clause = Some(n);
                let text = pg_query::protobuf::Node {
                    node: Some(N::SelectStmt(Box::new(sel))),
                }
                .deparse()
                .unwrap();
                text.split_once(" WHERE ").unwrap().1.to_string()
            }
        }
    }

    /// Each shape PostgreSQL 15.19 plans as a dummy relation, measured on a
    /// private cluster.
    #[test]
    fn a_constant_false_or_null_where() {
        for sql in [
            "select * from e where a = null",
            "select * from e where null = a",
            "select * from e where a < null",
            "select * from e where a = null::int",
            "select * from e where false",
            "select * from e where a > 5 and false",
            "select * from e where not (a = null)",
            "select * from e where a between null and 15 and b <> 'v3'",
        ] {
            let got = simplified(sql);
            assert!(got == "False" || got == "Null", "{sql}: {got}");
        }
        assert_eq!(simplified("select * from e where null"), "Null");
    }

    #[test]
    fn an_or_drops_its_null_arm_and_true_wins() {
        assert_eq!(
            simplified("select * from e where a = null or b = 'v3'"),
            "b = 'v3'"
        );
        assert_eq!(
            simplified("select * from e where (a = null or b = 'v3') and a > 5"),
            "b = 'v3' AND a > 5"
        );
        assert_eq!(simplified("select * from e where a > 5 or true"), "True");
        assert_eq!(simplified("select * from e where a > 5 and true"), "a > 5");
    }

    /// `negate_clause`, measured on PostgreSQL 15.19 (RP-412).
    #[test]
    fn a_not_is_pushed_onto_its_arms() {
        assert_eq!(simplified("select * from e where not (a > 5)"), "a <= 5");
        assert_eq!(
            simplified("select * from e where not (a > 15 or b = 'v3')"),
            "a <= 15 AND b <> 'v3'"
        );
        assert_eq!(
            simplified("select * from e where not (a between 15 and 55)"),
            "a < 15 OR a > 55"
        );
        assert_eq!(
            simplified("select * from e where not (a is null or b like 'x%')"),
            "a IS NOT NULL AND b NOT LIKE 'x%'"
        );
        assert_eq!(simplified("select * from e where not not (a < 1)"), "a < 1");
        assert_eq!(
            simplified("select * from e where not (a > 1 or null)"),
            "False"
        );
    }

    #[test]
    fn nothing_constant_is_left_alone() {
        for sql in [
            "select * from e where a > 5",
            "select * from e where a is null",
            "select * from e where a between 1 and 15",
            "select * from e where not a",
            "select * from e where a is not null",
        ] {
            assert_eq!(simplified(sql), "unchanged", "{sql}");
        }
        assert_eq!(
            simplified("select * from e where (a = null) is null"),
            "True"
        );
        assert_eq!(
            simplified("select * from e where a > 1 and (a + null) is not null"),
            "False"
        );
    }
}
