//! Integer arithmetic over constants, as `eval_const_expressions` folds it
//! (RP-1391). The planner simplifies `e.a + 2 * 3` to `e.a + 6` before it
//! prices or prints a qual: `int4mul` is immutable and strict, so a call of
//! it over two constants is evaluated once, while planning, and replaced by
//! its result. EXPLAIN prints the folded constant, and `cost_qual_eval`
//! charges no operator for it.
//!
//! Modelled here: `+`, `-`, `*`, `/` and `%` (and a prefix `-` / `+`) over
//! integer literals and casts of them to `smallint` / `integer` / `bigint`,
//! with the operators PostgreSQL 15 resolves for those types (`int24pl`,
//! `int48mul`, ...): the result is the wider operand's type, and a value
//! out of that type's range (or a division by zero) is an error PostgreSQL
//! raises while planning. Such a tree is not folded here: it prints and
//! costs as written. Any other operand type (numeric, float, text) is not
//! modelled, and is left as written too.

use pg_query::protobuf::node::Node as N;
use pg_query::protobuf::{a_const::Val, AExprKind, Node};

/// The integer types, narrowest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum IntType {
    Int2,
    Int4,
    Int8,
}

impl IntType {
    /// The `pg_type` name.
    pub(crate) fn name(self) -> &'static str {
        match self {
            IntType::Int2 => "int2",
            IntType::Int4 => "int4",
            IntType::Int8 => "int8",
        }
    }

    fn of(name: &str) -> Option<IntType> {
        match name {
            "int2" => Some(IntType::Int2),
            "int4" => Some(IntType::Int4),
            "int8" => Some(IntType::Int8),
            _ => None,
        }
    }

    fn holds(self, v: i64) -> bool {
        match self {
            IntType::Int2 => i16::try_from(v).is_ok(),
            IntType::Int4 => i32::try_from(v).is_ok(),
            IntType::Int8 => true,
        }
    }
}

/// The value and type of `n` when it is an integer operator tree over
/// constants that the planner folds; `None` for a bare constant (nothing
/// to fold) or any other shape.
pub(crate) fn folded_int_op(n: &Node) -> Option<(i64, IntType)> {
    match n.node.as_ref()? {
        N::AExpr(_) => folded_int(n),
        _ => None,
    }
}

/// [`folded_int_op`], also taking a bare integer constant (a leaf).
fn folded_int(n: &Node) -> Option<(i64, IntType)> {
    match n.node.as_ref()? {
        N::AConst(c) => match c.val.as_ref()? {
            Val::Ival(i) => Some((i64::from(i.ival), IntType::Int4)),
            // An integer literal past int4 is an int8 one (`make_const`);
            // past int8 it is numeric, not modelled.
            Val::Fval(f) => {
                let v: i64 = f.fval.parse().ok()?;
                Some((v, IntType::Int8))
            }
            _ => None,
        },
        N::TypeCast(tc) => {
            let tn = tc.type_name.as_ref()?;
            if crate::declared_typmod_public(tn) >= 0 {
                return None;
            }
            let target = IntType::of(&crate::ruleutils::base_type(&crate::type_name_of(tn)))?;
            let (v, _) = folded_int(tc.arg.as_deref()?)?;
            target.holds(v).then_some((v, target))
        }
        N::AExpr(e) if e.kind == AExprKind::AexprOp as i32 => {
            let op = crate::operator_name(e).ok()?;
            let (r, rt) = folded_int(e.rexpr.as_deref()?)?;
            let Some(l) = e.lexpr.as_deref() else {
                // `int4um` / `int4up`, in the operand's own type.
                let v = match op {
                    "-" => r.checked_neg()?,
                    "+" => r,
                    _ => return None,
                };
                return rt.holds(v).then_some((v, rt));
            };
            let (l, lt) = folded_int(l)?;
            // `int24pl`, `int48mul`, ...: the wider operand's type. `%`
            // has no cross-type operator, so the narrower side is cast up
            // to `int4mod` / `int8mod`'s: the same type.
            let t = lt.max(rt);
            let v = match op {
                "+" => l.checked_add(r)?,
                "-" => l.checked_sub(r)?,
                "*" => l.checked_mul(r)?,
                // C's truncating division and remainder, as Rust's.
                "/" => l.checked_div(r)?,
                "%" => l.checked_rem(r)?,
                _ => return None,
            };
            t.holds(v).then_some((v, t))
        }
        _ => None,
    }
}

/// The types whose operators and casts over constants
/// `eval_const_expressions` folds here: each of their operators (`+`,
/// `numeric_mul`, `textcat`, `float8pl`, the comparisons, ...) and the
/// casts between them are immutable, so a call over constants is
/// evaluated while planning (RP-1937). Other types (dates, intervals,
/// arrays, ...) carry stable operators, or are not modelled.
const FOLDED_TYPES: &[&str] = &[
    "int2", "int4", "int8", "numeric", "float4", "float8", "text", "varchar", "bpchar", "bool",
];

/// The operators of [`FOLDED_TYPES`] folded over constants.
const FOLDED_OPERATORS: &[&str] = &[
    "+", "-", "*", "/", "%", "^", "||", "=", "<>", "!=", "<", "<=", ">", ">=",
];

/// The value an operator tree over constants evaluates to, which
/// `eval_const_expressions` folds it to (`1.5 * 2` is `3.0`, `'v' || '1'`
/// is `'v1'`, `1 || 'x'` is `'1x'`, RP-1937): its leaves literals or casts
/// of them to [`FOLDED_TYPES`], its operators [`FOLDED_OPERATORS`].
/// `None` for a bare constant, any other shape, a NULL (a strict operator
/// over one is a NULL constant, not modelled), or a tree whose evaluation
/// fails: an error PostgreSQL raises while planning (`1.5 / 0`).
pub(crate) fn folded_const_op(n: &Node) -> Option<bson::Bson> {
    fn shape(n: &Node, top: bool) -> bool {
        match n.node.as_ref() {
            Some(N::AConst(c)) => !top && !c.isnull && c.val.is_some(),
            Some(N::TypeCast(tc)) => {
                !top && tc.type_name.as_ref().is_some_and(|tn| {
                    FOLDED_TYPES
                        .contains(&crate::ruleutils::base_type(&crate::type_name_of(tn)).as_str())
                }) && tc.arg.as_deref().is_some_and(|a| shape(a, false))
            }
            Some(N::AExpr(e)) if e.kind == AExprKind::AexprOp as i32 => {
                crate::operator_name(e).is_ok_and(|op| FOLDED_OPERATORS.contains(&op))
                    && e.rexpr.as_deref().is_some_and(|r| shape(r, false))
                    && e.lexpr.as_deref().is_none_or(|l| shape(l, false))
            }
            _ => false,
        }
    }
    if !shape(n, true) {
        return None;
    }
    match crate::const_value(n, &[]).ok()? {
        bson::Bson::Null => None,
        v => Some(v),
    }
}

/// Replaces an operator tree [`folded_int_op`] or [`folded_const_op`]
/// folds with a constant, so a
/// walk counting operators charges none for it (`cost_qual_eval` of the
/// folded `Const`). The constant stands in for the result's place only:
/// its value is not the result's.
pub(crate) fn replace_folded(n: &mut Node) {
    if folded_int_op(n).is_some() || folded_const_op(n).is_some() {
        *n = Node {
            node: Some(N::AConst(pg_query::protobuf::AConst {
                isnull: false,
                location: -1,
                val: Some(Val::Ival(pg_query::protobuf::Integer { ival: 0 })),
            })),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expr(sql: &str) -> Node {
        let parsed = pg_query::parse(&format!("select {sql}")).unwrap();
        let stmt = parsed.protobuf.stmts[0].stmt.as_ref().unwrap();
        let Some(N::SelectStmt(s)) = stmt.node.as_ref() else {
            panic!()
        };
        let Some(N::ResTarget(t)) = s.target_list[0].node.as_ref() else {
            panic!()
        };
        *t.val.clone().unwrap()
    }

    fn fold(sql: &str) -> Option<(i64, &'static str)> {
        folded_int_op(&expr(sql)).map(|(v, t)| (v, t.name()))
    }

    #[test]
    fn integer_arithmetic_over_constants_folds() {
        // PostgreSQL 15.20: `explain ... where a + 2 * 3 = 10` prints
        // `((a + 6) = 10)`.
        assert_eq!(fold("2 * 3"), Some((6, "int4")));
        assert_eq!(fold("7 / 2"), Some((3, "int4")));
        assert_eq!(fold("-7 / 2"), Some((-3, "int4")));
        assert_eq!(fold("-7 % 2"), Some((-1, "int4")));
        assert_eq!(fold("- (2 * 3)"), Some((-6, "int4")));
        assert_eq!(fold("2::smallint * 3::smallint"), Some((6, "int2")));
        assert_eq!(fold("2::smallint * 3"), Some((6, "int4")));
        assert_eq!(fold("2 * 3::bigint"), Some((6, "int8")));
        assert_eq!(fold("3000000000 + 1"), Some((3_000_000_001, "int8")));
    }

    #[test]
    fn what_postgresql_refuses_or_does_not_model_is_left_as_written() {
        // An overflow or a division by zero is an error PostgreSQL raises
        // while planning.
        assert_eq!(fold("2147483647 + 1"), None);
        assert_eq!(fold("200::smallint * 200::smallint"), None);
        assert_eq!(fold("1 / 0"), None);
        // A bare constant, a column, a numeric, a non-arithmetic operator.
        assert_eq!(fold("6"), None);
        assert_eq!(fold("a + 1"), None);
        assert_eq!(fold("1.5 * 2"), None);
        assert_eq!(fold("2 ^ 3"), None);
        assert_eq!(fold("2::numeric * 3"), None);
    }
}
