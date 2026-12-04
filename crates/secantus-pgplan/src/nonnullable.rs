//! `find_nonnullable_rels`: the relations whose rows cannot be all-NULL in
//! a row a clause accepts, which is what `reduce_outer_joins` makes an
//! outer join an inner one by (RP-1243, RP-1414).
//!
//! PostgreSQL walks the analysed and constant-folded clause; this walks the
//! parse tree, reading each node as what `transformExpr` and
//! `eval_const_expressions` make of it: a BETWEEN is its comparisons, an IN
//! list an array comparison and an OR of its columns', a NOT is pushed down
//! (`negate_clause`), a comparison with TRUE or FALSE is its other operand.
//! Below the top level a clause must be NULL, not merely false, for a NULL
//! row, so an AND there is judged as an OR is and an `IS NOT NULL` proves
//! nothing. A subquery proves nothing: as a parameter or a SubPlan it
//! does not on PostgreSQL either, and the semijoin an `IN (SELECT ...)` is
//! pulled up to, whose quals do, is not modelled.
//!
//! A wrong proof loses rows, so what cannot be told proves nothing. A
//! function is strict as PostgreSQL 15's `proisstrict` says
//! (`pg15_function_defs.tsv`) or as its CREATE FUNCTION does. A call of a
//! `LANGUAGE sql` function `inline_function` inlines is its body, the
//! arguments in place of its parameters, as `eval_const_expressions` has
//! made it before `reduce_outer_joins` runs (RP-1430). Each rule was
//! measured on PostgreSQL 15.20.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashSet};
use std::sync::OnceLock;

use super::*;
use pg_query::protobuf::{AExpr, AExprKind, BoolExprType, BoolTestType, Node, NullTestType};

type Rels = BTreeSet<String>;

/// The aliases `clause`, one of a qual's top-level conjuncts, proves
/// non-NULL. `owner` names the relation an unqualified column belongs to,
/// `type_of` the type of an expression in the clause's FROM.
pub(crate) fn strict_aliases(
    clause: &Node,
    owner: &dyn Fn(&str) -> Option<String>,
    type_of: &dyn Fn(&Node) -> Option<String>,
) -> Vec<String> {
    let w = Walker {
        owner,
        type_of,
        inlining: RefCell::default(),
    };
    w.walk(clause, true, false).into_iter().collect()
}

/// Is `operand`, a join key's expression over joined-row keys, NULL
/// whenever a key it reads is (`find_nonnullable_vars` of the clause it is
/// an operand of)? A column or a strict operator, cast or call over one
/// is; a COALESCE, a CASE, a NULLIF or a GREATEST / LEAST is not (RP-1393).
pub(crate) fn strict_operand(operand: &Node) -> bool {
    let w = Walker {
        owner: &|name| Some(name.to_string()),
        type_of: &|_| None,
        inlining: RefCell::default(),
    };
    let proven = w.walk(operand, false, false);
    let mut reads = Vec::new();
    collect_keys(operand, &mut reads);
    !reads.is_empty() && reads.iter().all(|k| proven.contains(k))
}

/// The single-part column names under `n`.
fn collect_keys(n: &Node, out: &mut Vec<String>) {
    let mut copy = n.clone();
    let _ = walk_expr(&mut copy, &mut |x| {
        if let Some(N::ColumnRef(c)) = x.node.as_ref() {
            if let [f] = c.fields.as_slice() {
                if let Some(N::String(s)) = f.node.as_ref() {
                    out.push(s.sval.clone());
                }
            }
        }
        Ok(())
    });
}

struct Walker<'a> {
    owner: &'a dyn Fn(&str) -> Option<String>,
    type_of: &'a dyn Fn(&Node) -> Option<String>,
    /// The catalog keys of the functions whose bodies are being walked: a
    /// function is not inlined inside its own body (`active_fns_list`).
    inlining: RefCell<Vec<String>>,
}

/// An AND's (`all`) or OR's arms: either arm of an AND rejects the row at
/// the top level, so what any proves is proven; otherwise only what every
/// arm does.
fn combine(all: bool, top: bool, arms: Vec<Rels>) -> Rels {
    let mut arms = arms.into_iter();
    let first = arms.next().unwrap_or_default();
    arms.fold(first, |acc, arm| {
        if all && top {
            acc.union(&arm).cloned().collect()
        } else {
            acc.intersection(&arm).cloned().collect()
        }
    })
}

impl Walker<'_> {
    /// `find_nonnullable_rels_walker` over `n`, or over NOT `n`.
    fn walk(&self, n: &Node, top: bool, negated: bool) -> Rels {
        match n.node.as_ref() {
            Some(N::ColumnRef(c)) => self.column(c),
            // A domain's coercion (`CoerceToDomain`) is not looked through,
            // nor a user's cast, whose function need not be strict. Every
            // built-in cast's is.
            Some(N::TypeCast(t)) => {
                let coerced = t.type_name.as_ref().map(type_name_of).is_none_or(|ty| {
                    let element = ty.trim_end_matches("[]");
                    domains::domain_base(element).is_some() || user_casts::casts_to(&ty)
                });
                match t.arg.as_deref() {
                    Some(arg) if !coerced => self.walk(arg, false, false),
                    _ => Rels::new(),
                }
            }
            Some(N::CollateClause(c)) => c
                .arg
                .as_deref()
                .map(|a| self.walk(a, top && !negated, false))
                .unwrap_or_default(),
            Some(N::NamedArgExpr(a)) => self.operand(a.arg.as_deref()),
            Some(N::FuncCall(f)) => self.call(f, top, negated),
            Some(N::BoolExpr(b)) => self.boolean(b, top, negated),
            Some(N::NullTest(t)) => {
                let not_null = t.nulltesttype == NullTestType::IsNotNull as i32;
                self.null_test(t.arg.as_deref(), not_null, top, negated)
            }
            Some(N::BooleanTest(t)) => {
                let rejects_null = match BoolTestType::try_from(t.booltesttype) {
                    Ok(BoolTestType::IsTrue | BoolTestType::IsFalse) => !negated,
                    Ok(BoolTestType::IsNotTrue | BoolTestType::IsNotFalse) => negated,
                    Ok(BoolTestType::IsNotUnknown) => !negated,
                    Ok(BoolTestType::IsUnknown) => negated,
                    _ => false,
                };
                if top && rejects_null {
                    self.operand(t.arg.as_deref())
                } else {
                    Rels::new()
                }
            }
            Some(N::AExpr(e)) => self.operator(e, top, negated),
            _ => Rels::new(),
        }
    }

    /// An argument of a strict function: what it is NULL for.
    fn operand(&self, n: Option<&Node>) -> Rels {
        n.map(|n| self.walk(n, false, false)).unwrap_or_default()
    }

    /// The arguments of a strict function: any one's NULL makes it NULL.
    fn operands(&self, l: Option<&Node>, r: Option<&Node>) -> Rels {
        let mut out = self.operand(l);
        out.extend(self.operand(r));
        out
    }

    fn column(&self, c: &pg_query::protobuf::ColumnRef) -> Rels {
        let parts: Option<Vec<&str>> = c
            .fields
            .iter()
            .map(|f| match f.node.as_ref() {
                Some(N::String(s)) => Some(s.sval.as_str()),
                _ => None,
            })
            .collect();
        match parts.as_deref() {
            Some([q, _]) => Some(q.to_string()),
            Some([name]) => (self.owner)(name),
            _ => None,
        }
        .into_iter()
        .collect()
    }

    /// A strict function's arguments. Those a VARIADIC function packs are
    /// elements of an array (`ArrayExpr`), which is not NULL when they are;
    /// an array passed as `VARIADIC array` is an argument as any other.
    /// A call `inline_function` inlines is its body, walked where the call
    /// stands.
    fn call(&self, f: &pg_query::protobuf::FuncCall, top: bool, negated: bool) -> Rels {
        let plain = f.over.is_none()
            && f.agg_filter.is_none()
            && f.agg_order.is_empty()
            && !f.agg_star
            && !f.agg_distinct;
        let Some(name) = func_name(f).filter(|_| plain) else {
            return Rels::new();
        };
        if let Some((key, body)) = self.inlined(&name, f) {
            self.inlining.borrow_mut().push(key);
            let proven = self.walk(&body, top, negated);
            self.inlining.borrow_mut().pop();
            return proven;
        }
        let (strict, packed_from) = correlated::user_strictness(&name).unwrap_or_else(|| {
            (
                builtin_strict(&name, f.args.len()),
                funcsig::variadic_from(&name),
            )
        });
        if !strict {
            return Rels::new();
        }
        let own = match packed_from {
            Some(at) if !f.func_variadic => at,
            _ => f.args.len(),
        };
        f.args
            .iter()
            .take(own)
            .flat_map(|a| self.walk(a, false, false))
            .collect()
    }

    /// The function `name` a call reaches and the expression
    /// `inline_function` replaces the call by: its SQL body with each
    /// parameter the call's argument -- the trailing ones a VARIADIC
    /// function packs an array of them, a left-out one its DEFAULT. `None`
    /// when it is not inlined: not a `LANGUAGE sql` function whose body is
    /// one expression ([`UserFn::inline_body`]), one being inlined already,
    /// an IMMUTABLE or STABLE one whose body calls a VOLATILE function (one
    /// calling only STABLE ones from an IMMUTABLE body is not told apart),
    /// or one whose parameter used more than once is handed an argument
    /// dearer than ten operators, holding a subquery or a VOLATILE call. A
    /// call with named arguments is not served for a user function at all.
    fn inlined(&self, name: &str, f: &pg_query::protobuf::FuncCall) -> Option<(String, Node)> {
        if f.args
            .iter()
            .any(|a| matches!(a.node.as_ref(), Some(N::NamedArgExpr(_))))
        {
            return None;
        }
        let u = correlated::user_function_for(name, &f.args)?;
        let sql = u.inline_body.as_deref()?;
        if self.inlining.borrow().contains(&u.key) {
            return None;
        }
        let parsed = pg_query::parse(sql).ok()?;
        // A name the body's binding left is no parameter, and there is no
        // FROM for it to be a column of.
        if parsed
            .protobuf
            .nodes()
            .iter()
            .any(|(n, ..)| matches!(n, pg_query::NodeRef::ColumnRef(_)))
        {
            return None;
        }
        let body = select_target(&parsed.protobuf)?;
        if !u.volatile && correlated::has_volatile_call(&body) {
            return None;
        }
        let nparams = u.arg_types.len();
        let mut args: Vec<Node> = if u.variadic && !f.func_variadic {
            let fixed = nparams.checked_sub(1)?;
            let packed = f.args.get(fixed..)?.to_vec();
            let mut args = f.args[..fixed].to_vec();
            args.push(Node {
                node: Some(N::AArrayExpr(pg_query::protobuf::AArrayExpr {
                    elements: packed,
                    location: -1,
                })),
            });
            args
        } else {
            f.args.clone()
        };
        for i in args.len()..nparams {
            let default = u.defaults.get(i)?.as_deref()?;
            let parsed = pg_query::parse(&format!("select {default}")).ok()?;
            args.push(select_target(&parsed.protobuf)?);
        }
        if args.len() != nparams {
            return None;
        }
        let mut uses = vec![0usize; nparams];
        let mut copy = body.clone();
        let _ = walk_expr(&mut copy, &mut |n| {
            if let Some(N::ParamRef(p)) = n.node.as_ref() {
                if let Some(u) = usize::try_from(p.number - 1)
                    .ok()
                    .and_then(|i| uses.get_mut(i))
                {
                    *u += 1;
                }
            }
            Ok(())
        });
        if uses
            .iter()
            .zip(&args)
            .any(|(&n, arg)| n > 1 && dear_argument(arg))
        {
            return None;
        }
        Some((u.key.clone(), substitute(body, &args)))
    }

    fn boolean(&self, b: &pg_query::protobuf::BoolExpr, top: bool, negated: bool) -> Rels {
        let all = match BoolExprType::try_from(b.boolop) {
            Ok(BoolExprType::AndExpr) => !negated,
            Ok(BoolExprType::OrExpr) => negated,
            Ok(BoolExprType::NotExpr) => {
                return b
                    .args
                    .first()
                    .map(|a| self.walk(a, top, !negated))
                    .unwrap_or_default();
            }
            _ => return Rels::new(),
        };
        // A constant arm that decides nothing is folded away: TRUE in an
        // AND, FALSE in an OR, and NULL in a top-level OR, where it is as
        // good as FALSE (`find_duplicate_ors`).
        let folded = |a: &Node| {
            constant_bool(a).is_some_and(|v| (v != negated) == all)
                || (top && !all && strict_fold::is_null_constant(a))
        };
        let arms = b
            .args
            .iter()
            .filter(|a| !folded(a))
            .map(|a| self.walk(a, top, negated))
            .collect();
        combine(all, top, arms)
    }

    /// `IS [NOT] NULL`; one over `ROW(...)` is the AND of its fields' tests.
    fn null_test(&self, arg: Option<&Node>, not_null: bool, top: bool, negated: bool) -> Rels {
        if let Some(N::RowExpr(row)) = arg.and_then(|a| a.node.as_ref()) {
            let arms = row
                .args
                .iter()
                .map(|field| {
                    if top && not_null != negated {
                        self.walk(field, false, false)
                    } else {
                        Rels::new()
                    }
                })
                .collect();
            return combine(!negated, top, arms);
        }
        if top && not_null != negated {
            self.operand(arg)
        } else {
            Rels::new()
        }
    }

    fn operator(&self, e: &AExpr, top: bool, negated: bool) -> Rels {
        let (l, r) = (e.lexpr.as_deref(), e.rexpr.as_deref());
        let Ok(kind) = AExprKind::try_from(e.kind) else {
            return Rels::new();
        };
        match kind {
            AExprKind::AexprOp => self.comparison(e, l, r, top, negated),
            // `LIKE`, `ILIKE` and `SIMILAR TO` are the operators `~~`,
            // `~~*` and `~`, their pattern's ESCAPE a function call.
            AExprKind::AexprLike | AExprKind::AexprIlike | AExprKind::AexprSimilar => {
                self.operands(l, r)
            }
            // `ScalarArrayOpExpr` (`is_strict_saop`): an ANY over an empty
            // array is false whatever its operand, which rejects the row
            // only at the top level; an ALL over one is true.
            AExprKind::AexprOpAny | AExprKind::AexprOpAll => {
                let any = (kind == AExprKind::AexprOpAny) != negated;
                let rejects = (any && top) || r.is_some_and(|r| self.non_empty_array(r));
                if rejects && self.strict_operator(e, l, r) {
                    self.operands(l, r)
                } else {
                    Rels::new()
                }
            }
            AExprKind::AexprIn => self.in_list(e, top, negated),
            AExprKind::AexprBetween
            | AExprKind::AexprNotBetween
            | AExprKind::AexprBetweenSym
            | AExprKind::AexprNotBetweenSym => {
                let Some([lo, hi]) = r.and_then(list_items) else {
                    return Rels::new();
                };
                let inside = matches!(kind, AExprKind::AexprBetween | AExprKind::AexprBetweenSym);
                let arms = vec![self.operands(l, Some(lo)), self.operands(l, Some(hi))];
                combine(inside != negated, top, arms)
            }
            // `IS [NOT] DISTINCT FROM NULL` is a null test
            // (`make_nulltest_from_distinct`); any other is not strict.
            AExprKind::AexprDistinct | AExprKind::AexprNotDistinct => {
                let null = |n: Option<&Node>| n.is_some_and(strict_fold::is_null_constant);
                let distinct = kind == AExprKind::AexprDistinct;
                if null(r) {
                    self.null_test(l, distinct, top, negated)
                } else if null(l) {
                    self.null_test(r, distinct, top, negated)
                } else {
                    Rels::new()
                }
            }
            _ => Rels::new(),
        }
    }

    /// An operator's operands. `(a, b) = (c, d)` is the AND of its columns'
    /// comparisons and `<>` their OR (`make_row_comparison_op`), any other
    /// row comparison a `RowCompareExpr`, which proves nothing. One with
    /// TRUE or FALSE is its other operand, or that negated
    /// (`simplify_boolean_equality`).
    fn comparison(
        &self,
        e: &AExpr,
        l: Option<&Node>,
        r: Option<&Node>,
        top: bool,
        negated: bool,
    ) -> Rels {
        let equals = match operator_name(e) {
            Ok("=") => Some(true),
            Ok("<>" | "!=") => Some(false),
            _ => None,
        };
        match (row_fields(l), row_fields(r)) {
            (None, None) => {}
            (Some(ls), Some(rs)) if ls.len() == rs.len() => {
                let Some(equals) = equals else {
                    return Rels::new();
                };
                let arms = ls
                    .iter()
                    .zip(rs)
                    .map(|(l, r)| self.comparison(e, Some(l), Some(r), top, negated))
                    .collect();
                return combine(equals != negated, top, arms);
            }
            _ => return Rels::new(),
        }
        if let Some(equals) = equals {
            let constant = |n: Option<&Node>| n.and_then(constant_bool);
            for (value, other) in [(constant(r), l), (constant(l), r)] {
                if let (Some(value), Some(other)) = (value, other) {
                    return self.walk(other, top, negated != (value != equals));
                }
            }
        }
        if self.strict_operator(e, l, r) {
            self.operands(l, r)
        } else {
            Rels::new()
        }
    }

    /// `x IN (...)` (`transformAExprIn`): two or more members with no
    /// column are one array comparison, each other member a comparison of
    /// its own, the whole their OR -- for NOT IN, their AND. The array is
    /// never empty, so its comparison is strict at any level.
    fn in_list(&self, e: &AExpr, top: bool, negated: bool) -> Rels {
        let (Some(l), Some(items)) = (e.lexpr.as_deref(), e.rexpr.as_deref().and_then(list_items))
        else {
            return Rels::new();
        };
        let arms = items
            .iter()
            .map(|item| self.comparison(e, Some(l), Some(item), top, negated))
            .collect();
        combine(in_is_negated(e) != negated, top, arms)
    }

    /// Is the operator strict (`func_strict` of its function)? Every
    /// built-in one is but an array's `||` (`array_append`,
    /// `array_prepend`, `array_cat`), and a use of a user's is its function
    /// call by now (`user_ops::replacement`).
    fn strict_operator(&self, e: &AExpr, l: Option<&Node>, r: Option<&Node>) -> bool {
        let builtin = match e.name.as_slice() {
            [_] => true,
            [schema, _] => {
                matches!(schema.node.as_ref(), Some(N::String(s)) if s.sval == "pg_catalog")
            }
            _ => false,
        };
        let Ok(op) = operator_name(e) else {
            return false;
        };
        if !builtin || !user_ops::is_builtin(op) {
            return false;
        }
        if op != "||" {
            return true;
        }
        // An untyped literal takes its type from the other operand.
        let scalar = |n: Option<&Node>| {
            n.and_then(|n| (self.type_of)(n))
                .map(|t| funcsig::is_scalar_type(&t))
        };
        let literal = |n: Option<&Node>| n.is_some_and(is_string_literal);
        match (scalar(l), scalar(r)) {
            (Some(l), Some(r)) => l && r,
            (Some(l), None) => l && literal(r),
            (None, Some(r)) => r && literal(l),
            (None, None) => literal(l) && literal(r),
        }
    }

    /// Is an array operand provably not empty (`is_strict_saop`): a literal
    /// with an element, or an `ARRAY[...]` of elements, not of arrays, which
    /// may all be empty?
    fn non_empty_array(&self, n: &Node) -> bool {
        match n.node.as_ref() {
            Some(N::TypeCast(t)) => t.arg.as_deref().is_some_and(|a| self.non_empty_array(a)),
            Some(N::AConst(_)) => string_literal(n).is_some_and(|s| {
                s.split_once('{').is_some_and(|(_, body)| {
                    body.contains(|c: char| !matches!(c, '{' | '}') && !c.is_whitespace())
                })
            }),
            Some(N::AArrayExpr(a)) => {
                !a.elements.is_empty()
                    && (a.elements.iter().all(|e| match e.node.as_ref() {
                        Some(N::AConst(_)) => true,
                        Some(N::AArrayExpr(_)) => self.non_empty_array(e),
                        _ => false,
                    }) || a
                        .elements
                        .iter()
                        .any(|e| (self.type_of)(e).is_some_and(|t| funcsig::is_scalar_type(&t))))
            }
            _ => false,
        }
    }
}

/// The one target of a parsed `SELECT <expression>`.
fn select_target(parsed: &pg_query::protobuf::ParseResult) -> Option<Node> {
    let Some(N::SelectStmt(sel)) = parsed.stmts.first()?.stmt.as_ref()?.node.as_ref() else {
        return None;
    };
    match sel.target_list.as_slice() {
        [t] => match t.node.as_ref()? {
            N::ResTarget(r) => r.val.as_deref().cloned(),
            _ => None,
        },
        _ => None,
    }
}

/// Is `arg` too dear to evaluate once a use of its parameter
/// (`inline_function`: a subquery, a VOLATILE call, or a cost above ten
/// `cpu_operator_cost`s)? An operator or a built-in function costs one, a
/// user function its `COST`.
fn dear_argument(arg: &Node) -> bool {
    if correlated::has_volatile_call(arg) {
        return true;
    }
    let mut cost = 0.0;
    let mut copy = arg.clone();
    let _ = walk_expr(&mut copy, &mut |n| {
        match n.node.as_ref() {
            Some(N::SubLink(_)) => cost = f64::INFINITY,
            Some(N::AExpr(_)) => cost += 1.0,
            Some(N::FuncCall(f)) => {
                cost += func_name(f)
                    .and_then(|name| correlated::user_function_for(&name, &f.args))
                    .map_or(1.0, |u| u.cost);
            }
            _ => {}
        }
        Ok(())
    });
    cost > 10.0
}

/// `body` with each `$n` the argument `args[n - 1]`. A parameter is first
/// marked by a name no column can have, so a `$n` of the statement's own
/// inside an argument is left alone.
fn substitute(mut body: Node, args: &[Node]) -> Node {
    const MARK: &str = "\0param";
    let _ = walk_expr(&mut body, &mut |n| {
        if let Some(N::ParamRef(p)) = n.node.as_ref() {
            let field = Node {
                node: Some(N::String(pg_query::protobuf::String {
                    sval: format!("{MARK}{}", p.number),
                })),
            };
            *n = Node {
                node: Some(N::ColumnRef(pg_query::protobuf::ColumnRef {
                    fields: vec![field],
                    location: -1,
                })),
            };
        }
        Ok(())
    });
    let _ = walk_expr(&mut body, &mut |n| {
        let Some(N::ColumnRef(c)) = n.node.as_ref() else {
            return Ok(());
        };
        let number = match c.fields.as_slice() {
            [f] => match f.node.as_ref() {
                Some(N::String(s)) => s.sval.strip_prefix(MARK).and_then(|d| d.parse().ok()),
                _ => None,
            },
            _ => None,
        };
        if let Some(arg) = number.and_then(|k: usize| args.get(k.checked_sub(1)?)) {
            *n = arg.clone();
        }
        Ok(())
    });
    body
}

fn list_items(n: &Node) -> Option<&[Node]> {
    match n.node.as_ref() {
        Some(N::List(l)) => Some(&l.items),
        _ => None,
    }
}

fn row_fields(n: Option<&Node>) -> Option<&[Node]> {
    match n.and_then(|n| n.node.as_ref()) {
        Some(N::RowExpr(r)) => Some(&r.args),
        _ => None,
    }
}

fn constant_bool(n: &Node) -> Option<bool> {
    match n.node.as_ref() {
        Some(N::AConst(c)) => match c.val.as_ref() {
            Some(pg_query::protobuf::a_const::Val::Boolval(b)) if !c.isnull => Some(b.boolval),
            _ => None,
        },
        _ => None,
    }
}

fn string_literal(n: &Node) -> Option<&str> {
    match n.node.as_ref() {
        Some(N::AConst(c)) => match c.val.as_ref() {
            Some(pg_query::protobuf::a_const::Val::Sval(s)) => Some(s.sval.as_str()),
            _ => None,
        },
        _ => None,
    }
}

fn is_string_literal(n: &Node) -> bool {
    string_literal(n).is_some()
}

/// Whether the built-in a call of `name` reaches is STRICT. Its overloads
/// agree for every name but `array_to_string`, whose third argument says
/// what a NULL element reads as.
fn builtin_strict(name: &str, nargs: usize) -> bool {
    if name == "array_to_string" {
        return nargs == 2;
    }
    static STRICT: OnceLock<HashSet<&'static str>> = OnceLock::new();
    STRICT
        .get_or_init(|| {
            let (mut strict, mut loose) = (HashSet::new(), HashSet::new());
            for (name, is_strict) in builtin_strictness() {
                if is_strict { &mut strict } else { &mut loose }.insert(name);
            }
            strict.difference(&loose).copied().collect()
        })
        .contains(name)
}

/// Every built-in function's name and `proisstrict`, an overload a row
/// (aggregates, which a qual cannot call, left out).
fn builtin_strictness() -> impl Iterator<Item = (&'static str, bool)> {
    include_str!("pg15_function_defs.tsv")
        .lines()
        .filter_map(|line| {
            let (_, rest) = line.split_once("FUNCTION pg_catalog.")?;
            let (name, rest) = rest.split_once('(')?;
            // ` LANGUAGE internal\n IMMUTABLE PARALLEL SAFE STRICT\nAS ...`,
            // the attributes' line absent when every one is the default.
            let (_, rest) = rest.split_once("\\n LANGUAGE ")?;
            let attributes = rest.split("\\n").nth(1)?;
            let strict =
                attributes.starts_with(' ') && attributes.split(' ').any(|a| a == "STRICT");
            Some((name.trim_matches('"'), strict))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A join key's operand is strict in its column through operators,
    /// casts and strict calls, and not through COALESCE, CASE, NULLIF or
    /// GREATEST (RP-1393).
    #[test]
    fn strict_join_key_operands() {
        let operand = |sql: &str| -> Node {
            let parsed = pg_query::parse(&format!("select {sql}")).unwrap();
            let Some(N::SelectStmt(sel)) = parsed.protobuf.stmts[0]
                .stmt
                .as_ref()
                .and_then(|n| n.node.as_ref())
            else {
                panic!("{sql}");
            };
            match sel.target_list[0].node.as_ref() {
                Some(N::ResTarget(r)) => r.val.as_deref().unwrap().clone(),
                _ => panic!("{sql}"),
            }
        };
        for strict in ["a", "a + 1", "a::bigint", "length(b)", "abs(a) * 2"] {
            assert!(strict_operand(&operand(strict)), "{strict}");
        }
        for lax in [
            "coalesce(a, 0)",
            "nullif(a, 0)",
            "greatest(a, 1)",
            "case when a > 0 then a else 0 end",
            "coalesce(a, 0) + 1",
            "1",
        ] {
            assert!(!strict_operand(&operand(lax)), "{lax}");
        }
    }

    /// The aliases the WHERE `cond` proves non-NULL over `e` and `s`, where
    /// `s.b` and `e.b` are text and every column named `ar` a text array.
    fn proven(cond: &str) -> Vec<String> {
        let parsed = pg_query::parse(&format!("select 1 from e, s where {cond}")).unwrap();
        let Some(N::SelectStmt(sel)) = parsed.protobuf.stmts[0]
            .stmt
            .as_ref()
            .and_then(|n| n.node.as_ref())
        else {
            panic!("{cond}");
        };
        let type_of = |n: &Node| match n.node.as_ref() {
            Some(N::ColumnRef(c)) => match c.fields.last().and_then(|f| f.node.as_ref()) {
                Some(N::String(s)) if s.sval == "ar" => Some("text[]".to_string()),
                Some(N::String(s)) if s.sval == "b" => Some("text".to_string()),
                _ => None,
            },
            _ => None,
        };
        strict_aliases(sel.where_clause.as_deref().unwrap(), &|_| None, &type_of)
    }

    #[test]
    fn array_to_string_is_the_one_name_whose_overloads_disagree() {
        // `select proname from pg_proc group by 1 having bool_or(proisstrict)
        // and not bool_and(proisstrict)` on PostgreSQL 15.20.
        let rows: Vec<(&str, bool)> = builtin_strictness().collect();
        assert!(rows.len() > 2900, "{}", rows.len());
        let strict: HashSet<&str> = rows.iter().filter(|r| r.1).map(|r| r.0).collect();
        let mixed: HashSet<&str> = rows
            .iter()
            .filter(|r| !r.1 && strict.contains(r.0))
            .map(|r| r.0)
            .collect();
        assert_eq!(mixed, HashSet::from(["array_to_string"]));
        for name in ["length", "lpad", "btrim", "make_interval", "like_escape"] {
            assert!(builtin_strict(name, 1), "{name}");
        }
        for name in ["concat", "array_append", "overlaps", "pg_typeof", "nosuch"] {
            assert!(!builtin_strict(name, 1), "{name}");
        }
    }

    #[test]
    fn an_or_proves_what_every_arm_does() {
        assert_eq!(proven("s.b = 'x' or s.a = 1"), ["s"]);
        assert_eq!(proven("(s.b = 'x' and e.a = 1) or s.a = 1"), ["s"]);
        assert_eq!(proven("s.b = 'x' or false"), ["s"]);
        assert!(proven("s.b = 'x' or e.b = 'x'").is_empty());
        assert!(proven("s.b = 'x' or s.b is null").is_empty());
        // NOT turns an AND into an OR, and an OR into an AND.
        assert!(proven("not (s.b = 'x' and e.b = 'x')").is_empty());
        assert_eq!(proven("not (s.b = 'x' or e.b = 'x')"), ["e", "s"]);
    }

    #[test]
    fn below_the_top_level_false_is_not_null() {
        assert_eq!(proven("s.b is not null"), ["s"]);
        assert!(proven("(s.b is not null) = (e.b is not null)").is_empty());
        assert_eq!(proven("s.b = any(e.ar)"), ["e", "s"]);
        assert!(proven("(s.b = any(e.ar)) = (1 > 2)").is_empty());
        assert!(proven("not (s.b = any(e.ar))").is_empty());
        assert!(proven("(s.b = 'x' and e.b = 'x') is true").is_empty());
    }

    #[test]
    fn an_all_is_strict_over_an_array_with_an_element() {
        assert_eq!(proven("s.b <> all('{x}')"), ["s"]);
        assert_eq!(proven("s.b <> all(array['x', 'y'])"), ["s"]);
        assert_eq!(proven("s.b <> all(array[e.b])"), ["s"]);
        assert!(proven("s.b <> all('{}')").is_empty());
        assert!(proven("s.b <> all('[1:0]={}')").is_empty());
        // Arrays of arrays may all be empty.
        assert!(proven("s.b <> all(array[e.ar])").is_empty());
        assert!(proven("s.b <> all(array['{}', e.ar])").is_empty());
    }

    #[test]
    fn concatenation_is_strict_over_scalars() {
        assert_eq!(proven("s.b || 'x' = 'y'"), ["s"]);
        assert_eq!(proven("s.b || e.b = 'y'"), ["e", "s"]);
        assert!(proven("s.ar || 'x' = '{y}'").is_empty());
        assert!(proven("s.b || e.ar = '{y}'").is_empty());
        // A column of an unknown type may be an array.
        assert!(proven("s.c || 'x' = 'y'").is_empty());
        assert!(proven("s.b || e.c = 'y'").is_empty());
    }

    /// A `LANGUAGE sql` function's call is its body where PostgreSQL 15.20
    /// inlines it, and proves what its strictness does where it does not
    /// (RP-1430).
    #[test]
    fn an_inlined_sql_functions_body_is_walked() {
        let sql = |name: &str, args: usize, body: &str, volatile: bool| UserFn {
            name: name.into(),
            volatile,
            schema: "public".into(),
            arg_types: vec!["int4".into(); args],
            return_type: "int4".into(),
            returns_set: false,
            columns: Vec::new(),
            variadic: false,
            key: name.into(),
            strict: false,
            defaults: vec![None; args],
            cost: 100.0,
            inline_body: Some(body.into()),
        };
        correlated::set_user_functions(vec![
            sql("usql", 1, "select $1 * 2", false),
            sql("ubool", 1, "select $1 > 5", true),
            sql("uisnn", 1, "select $1 is not null", true),
            sql("ucoal", 1, "select coalesce($1, 0)", true),
            sql("uvolbody", 1, "select $1 + (random() * 0)::int", false),
            sql("utwice", 1, "select $1 + $1", true),
            sql("utwo", 2, "select $2 * 2", true),
            sql("uouter", 1, "select usql($1) + 1", true),
            sql(
                "urec",
                1,
                "select case when $1 > 0 then urec($1 - 1) else 0 end",
                true,
            ),
            UserFn {
                inline_body: None,
                ..sql("uplpgsql", 1, "", true)
            },
        ]);
        assert_eq!(proven("usql(s.a) > 5"), ["s"]);
        assert_eq!(proven("ubool(s.a)"), ["s"]);
        assert_eq!(proven("not ubool(s.a)"), ["s"]);
        assert!(proven("ubool(s.a) is not true").is_empty());
        assert_eq!(proven("uisnn(s.a)"), ["s"]);
        assert!(proven("ucoal(s.a) > 5").is_empty());
        assert!(proven("uvolbody(s.a) > 5").is_empty());
        assert_eq!(proven("utwice(s.a) > 5"), ["s"]);
        assert_eq!(proven("utwice(length(s.b)) > 1"), ["s"]);
        assert!(proven("utwice(uplpgsql(s.a)) > 1").is_empty());
        assert_eq!(proven("utwo(e.a, s.a) > 5"), ["s"]);
        assert_eq!(proven("utwo(s.a, e.a) > 5"), ["e"]);
        assert_eq!(proven("uouter(s.a) > 5"), ["s"]);
        assert!(proven("urec(s.a) >= 0").is_empty());
        assert!(proven("usql(s.a) is null").is_empty());
        // A `$n` of the statement's own inside an argument stays itself.
        assert_eq!(proven("usql($1 + s.a) > 5"), ["s"]);
        correlated::set_user_functions(Vec::new());
    }

    #[test]
    fn a_variadic_functions_packed_arguments_prove_nothing() {
        assert_eq!(proven("jsonb_extract_path_text(s.j, e.b) = 'x'"), ["s"]);
        assert_eq!(
            proven("jsonb_extract_path_text(s.j, variadic e.ar) = 'x'"),
            ["e", "s"]
        );
    }
}
