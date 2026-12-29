//! `contain_mutable_functions`: may an expression's answer change while the
//! row does not? An index key, an index predicate and a generated column
//! must be IMMUTABLE all through, or the value stored when the row was
//! written stops being the value the expression gives.
//!
//! What is STABLE or VOLATILE is `pg_proc`'s own answer, read from
//! PostgreSQL 16.16: `pg16_mutable_functions.tsv` holds each `(name, number
//! of arguments)` with no IMMUTABLE overload, and the names that have both
//! kinds are decided here by their argument types.

use crate::ruleutils::expr_type;
use crate::{column_ref_name, func_name, pg_casts, pgtypes, TableDef};
use pg_query::protobuf::node::Node as N;
use pg_query::protobuf::{a_const::Val, Node};

/// Is every built-in `name` over `nargs` arguments STABLE or VOLATILE?
fn mutable_builtin(name: &str, nargs: usize) -> bool {
    type Set = std::collections::HashSet<(&'static str, Option<usize>)>;
    static SET: std::sync::OnceLock<Set> = std::sync::OnceLock::new();
    let set = SET.get_or_init(|| {
        include_str!("pg16_mutable_functions.tsv")
            .lines()
            .filter_map(|l| {
                let (n, a) = l.split_once('\t')?;
                // -1: a VARIADIC one, which takes any number.
                Some((n, a.trim().parse().ok()))
            })
            .collect()
    });
    set.contains(&(name, Some(nargs))) || set.contains(&(name, None))
}

/// The type of `n`, or `None` where it is an untyped literal or not known.
fn known_type(n: &Node, def: &TableDef) -> Option<String> {
    match n.node.as_ref() {
        Some(N::AConst(c)) if c.isnull || matches!(c.val, Some(Val::Sval(_))) => None,
        Some(N::ColumnRef(c)) => {
            let name = column_ref_name(c)?;
            def.column(&name).map(|c| c.pg_type.clone())
        }
        _ => expr_type(n, def).filter(|t| t != "unknown"),
    }
}

/// `timestamptz`, by whichever of its names the type is spelled.
fn has_zone(ty: Option<&str>) -> bool {
    ty.map(bare).is_some_and(|t| t == "timestamptz")
}

/// A type name without its modifier, in `pg_type`'s spelling.
fn bare(ty: &str) -> String {
    let base = ty.split('(').next().unwrap_or(ty).trim();
    pgtypes::oid_of_name(base)
        .and_then(pgtypes::name_of_oid)
        .map_or_else(|| base.to_string(), str::to_string)
}

fn is_string(ty: &str) -> bool {
    matches!(ty, "text" | "varchar" | "bpchar" | "name")
}

/// Is `f`, a name with overloads of both kinds, one of the mutable ones?
fn mutable_overload(name: &str, types: &[Option<String>]) -> bool {
    let at = |i: usize| types.get(i).and_then(Option::as_deref);
    let is = |i: usize, want: &str| at(i).map(bare).is_some_and(|t| t == want);
    match (name, types.len()) {
        ("date" | "time" | "timestamp", 1) => has_zone(at(0)),
        ("date_part" | "date_trunc" | "extract", 2) => has_zone(at(1)),
        ("generate_series", 3) => has_zone(at(0)) || has_zone(at(1)),
        ("numeric", 1) => is(0, "money"),
        ("overlaps", 4) => {
            (has_zone(at(0)) || has_zone(at(2))) && (is(1, "interval") || is(3, "interval"))
        }
        // `quote_literal(anyelement)` reads its argument's output function.
        ("quote_literal" | "quote_nullable", 1) => at(0).is_some_and(|t| !is_string(&bare(t))),
        ("timestamptz", 2) => is(0, "date") && is(1, "time"),
        // A zone's NAME is looked up as of today for a time alone.
        ("timezone", 2) => is(1, "timetz") && !is(0, "interval"),
        ("ts_headline", 3) => !is(0, "regconfig"),
        ("ts_parse", 2) => !is(0, "oid"),
        ("ts_token_type", 1) => !is(0, "oid"),
        _ => false,
    }
}

/// Is the operator `op` over these operand types one whose function is
/// STABLE (`pg_operator.oprcode`)?
fn mutable_operator(op: &str, left: Option<&str>, right: Option<&str>) -> bool {
    let (Some(left), Some(right)) = (left.map(bare), right.map(bare)) else {
        return false;
    };
    let zoned = |a: &str, b: &str| a == "timestamptz" && matches!(b, "date" | "timestamp");
    match op {
        "=" | "<>" | "!=" | "<" | "<=" | ">" | ">=" => zoned(&left, &right) || zoned(&right, &left),
        // A day added to an instant is a day of the session's time zone.
        "+" => {
            (left == "timestamptz" && right == "interval")
                || (left == "interval" && right == "timestamptz")
        }
        "-" => left == "timestamptz" && right == "interval",
        // `textanycat` / `anytextcat` are STABLE but SQL functions, which
        // are inlined before the test is made: `$1 || $2::text`.
        "||" if is_string(&left) => mutable_cast(&right, "text"),
        "||" if is_string(&right) => mutable_cast(&left, "text"),
        "@@" => is_string(&left),
        _ => false,
    }
}

/// Is converting a value of `source` to `target` a STABLE function, or an
/// input or output function that is?
fn mutable_cast(source: &str, target: &str) -> bool {
    let (source, target) = (bare(source), bare(target));
    let (s, t) = (
        source.trim_end_matches("[]").to_string(),
        target.trim_end_matches("[]").to_string(),
    );
    if s == t {
        return false;
    }
    if matches!(
        (s.as_str(), t.as_str()),
        ("money", "numeric")
            | ("numeric" | "int4" | "int8", "money")
            | ("text" | "varchar", "regclass")
            | ("date" | "timestamp", "timestamptz")
            | ("time", "timetz")
            | ("timestamptz", "date" | "time" | "timestamp" | "timetz")
            | ("text" | "varchar" | "bpchar", "xml")
    ) {
        return true;
    }
    if let (Some(s), Some(t)) = (pgtypes::oid_of_name(&s), pgtypes::oid_of_name(&t)) {
        if pg_casts::exists(s, t) {
            return false;
        }
    }
    // The conversion goes through text. An enum's labels are read from the
    // catalog, so `enum_out` and `enum_in` are STABLE.
    let labels = |t: &str| crate::user_enum(t).is_some();
    if labels(&s) || labels(&t) {
        return is_string(&s) || is_string(&t);
    }
    (is_string(&s) || is_string(&t)) && !crate::plpgsql_io_folds(&s, &t)
}

/// An inlined function's body with each `$n` as the call's argument, or
/// `None` where it has a parameter the call leaves to its default.
fn with_arguments(mut body: Node, args: &[Node]) -> Option<Node> {
    let mut all = true;
    crate::walk_expr(&mut body, &mut |n| {
        if let Some(N::ParamRef(p)) = n.node.as_ref() {
            match usize::try_from(p.number - 1).ok().and_then(|i| args.get(i)) {
                Some(arg) => *n = arg.clone(),
                None => all = false,
            }
        }
        Ok(())
    })
    .ok()?;
    all.then_some(body)
}

/// Does `expr`, over the columns of `def`, call anything not IMMUTABLE?
pub(crate) fn contains_mutable(expr: &Node, def: &TableDef) -> bool {
    crate::expr_any(expr, &|n| match n.node.as_ref() {
        // `current_date`, `current_user`, ...
        Some(N::SqlvalueFunction(_)) => true,
        Some(N::FuncCall(f)) => {
            let Some(name) = func_name(f) else {
                return false;
            };
            if let Some(u) = crate::correlated::user_function_for(&name, &f.args) {
                // A SQL function that is inlined is its body, whatever it
                // was declared (`expression_planner` runs before the test).
                let body = u
                    .inline_body
                    .as_deref()
                    .and_then(crate::ruleutils::selected_expr)
                    .and_then(|body| with_arguments(body, &f.args));
                return match body {
                    Some(body) => contains_mutable(&body, def),
                    None => !u.immutable,
                };
            }
            let name = name.strip_prefix("pg_catalog.").unwrap_or(&name);
            let types: Vec<_> = f.args.iter().map(|a| known_type(a, def)).collect();
            mutable_builtin(name, f.args.len()) || mutable_overload(name, &types)
        }
        Some(N::AExpr(e)) => {
            let Some(N::String(op)) = e.name.last().and_then(|n| n.node.as_ref()) else {
                return false;
            };
            let side = |n: &Option<Box<Node>>| n.as_deref().and_then(|n| known_type(n, def));
            mutable_operator(
                &op.sval,
                side(&e.lexpr).as_deref(),
                side(&e.rexpr).as_deref(),
            )
        }
        // An untyped literal's cast is read once, while the statement is
        // analysed: a constant.
        Some(N::TypeCast(c)) => {
            let source = c.arg.as_deref().and_then(|a| known_type(a, def));
            let target = expr_type(n, def);
            match (source, target) {
                (Some(s), Some(t)) => mutable_cast(&s, &t),
                _ => false,
            }
        }
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn casts_and_operators_as_pg_proc_marks_them() {
        assert!(!mutable_cast("int4", "text"));
        assert!(!mutable_cast("int4", "int8"));
        assert!(!mutable_cast("text", "varchar(10)"));
        assert!(mutable_cast("text", "date"));
        assert!(mutable_cast("timestamptz", "date"));
        assert!(!mutable_cast("timestamp", "date"));
        assert!(mutable_cast("timestamp", "text"));
        assert!(mutable_operator("+", Some("timestamptz"), Some("interval")));
        assert!(!mutable_operator("+", Some("timestamp"), Some("interval")));
        assert!(!mutable_operator("||", Some("text"), Some("int4")));
        assert!(mutable_operator("||", Some("text"), Some("timestamp")));
        assert!(!mutable_operator("||", Some("text"), Some("varchar")));
        assert!(!mutable_operator("||", Some("text"), None));
        assert!(mutable_builtin("now", 0));
        assert!(mutable_builtin("concat", 3));
        assert!(!mutable_builtin("lower", 1));
        assert!(mutable_overload(
            "date_trunc",
            &[None, Some("timestamptz".into())]
        ));
        assert!(!mutable_overload(
            "date_trunc",
            &[None, Some("timestamp".into())]
        ));
    }
}
