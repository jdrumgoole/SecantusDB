//! `CREATE OPERATOR`: a symbol bound to a function. A use of one is
//! rewritten, as the statement is parsed, into what it stands for -- the
//! function called on the operands, or, when the function is one of the
//! built-ins behind an ordinary operator (`int4pl`, `textcat`, `int4eq`),
//! that operator -- so the planner never sees a symbol it does not know.

use super::*;

/// One operator, as `CREATE OPERATOR` declared it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct UserOperator {
    pub name: String,
    /// `None` for a prefix operator.
    pub left: Option<String>,
    pub right: String,
    pub function: String,
    pub result: String,
}

thread_local! {
    static USER_OPERATORS: std::cell::RefCell<Vec<UserOperator>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Install the database's user operators for the statements that follow.
pub fn set_user_operators(ops: Vec<UserOperator>) {
    USER_OPERATORS.with(|o| *o.borrow_mut() = ops);
}

/// Has the user defined an operator of this name?
pub(crate) fn defines(name: &str) -> bool {
    USER_OPERATORS.with(|o| o.borrow().iter().any(|u| u.name == name))
}

/// The operator names PostgreSQL 15 defines in `pg_catalog`.
const BUILTIN: &[&str] = &[
    "!!", "!~", "!~*", "!~~", "!~~*", "##", "#", "#-", "#>", "#>>", "%", "&&", "&", "&<", "&<|",
    "&>", "*", "*<", "*<=", "*<>", "*=", "*>", "*>=", "+", "-", "->", "->>", "-|-", "/", "<",
    "<->", "<<", "<<=", "<<|", "<=", "<>", "<@", "<^", "=", ">", ">=", ">>", ">>=", ">^", "?#",
    "?&", "?", "?-", "?-|", "?|", "?||", "@", "@-@", "@>", "@?", "@@", "@@@", "^", "^@", "|&>",
    "|", "|/", "|>>", "||", "||/", "~", "~*", "~<=~", "~<~", "~=", "~>=~", "~>~", "~~", "~~*",
    "!=",
];

/// Does PostgreSQL itself have an operator of this name? (`!=` is `<>`.)
pub fn is_builtin(op: &str) -> bool {
    BUILTIN.contains(&op)
        || (matches!(
            op,
            "<%" | "%>" | "<<%" | "%>>" | "<<->" | "<->>" | "<<<->" | "<->>>"
        ) && crate::extension_visible("pg_trgm"))
}

/// The ordinary operator a built-in operator FUNCTION implements.
fn builtin_symbol(function: &str) -> Option<&'static str> {
    let ends = |s: &str| function.ends_with(s);
    Some(if function == "textcat" {
        "||"
    } else if ends("pl") || function == "numeric_add" {
        "+"
    } else if ends("mi") || function == "numeric_sub" {
        "-"
    } else if ends("mul") || function == "numeric_mul" {
        "*"
    } else if ends("div") || function == "numeric_div" {
        "/"
    } else if ends("eq") {
        "="
    } else if ends("ne") {
        "<>"
    } else if ends("lt") {
        "<"
    } else if ends("le") {
        "<="
    } else if ends("gt") {
        ">"
    } else if ends("ge") {
        ">="
    } else {
        return None;
    })
}

/// The operand types a built-in binary operator function is declared over,
/// read from its `pg_proc` name as PostgreSQL spells them: `int4eq` is
/// `(int4, int4)`, `int48eq` `(int4, int8)`, `float84lt` `(float8, float4)`,
/// `textcat` `(text, text)`. `None` when the name says nothing this table
/// knows; the caller then keeps the function.
fn builtin_operand_types(function: &str) -> Option<(&'static str, &'static str)> {
    if function == "textcat" {
        return Some(("text", "text"));
    }
    if let Some(rest) = function.strip_prefix("numeric_") {
        return ["add", "sub", "mul", "div"]
            .contains(&rest)
            .then_some(("numeric", "numeric"));
    }
    let stem = ["mul", "div", "pl", "mi", "eq", "ne", "lt", "le", "gt", "ge"]
        .iter()
        .find_map(|s| function.strip_suffix(s))?;
    let one = |t: &str| -> Option<&'static str> {
        Some(match t {
            "int2" | "2" => "int2",
            "int4" | "4" => "int4",
            "int8" | "8" => "int8",
            "float4" => "float4",
            "float8" => "float8",
            "numeric" => "numeric",
            "text" => "text",
            "bool" => "bool",
            "char" => "char",
            "name" => "name",
            "oid" => "oid",
            "date" => "date",
            "bpchar" => "bpchar",
            "bytea" => "bytea",
            "interval" => "interval",
            "timestamp" => "timestamp",
            "timestamptz" => "timestamptz",
            "uuid" => "uuid",
            _ => return None,
        })
    };
    if let Some(t) = one(stem) {
        return Some((t, t));
    }
    // A cross-type pair: `int48`, `int24`, `float84`, `float48`.
    for prefix in ["int", "float"] {
        if let Some(digits) = stem.strip_prefix(prefix) {
            if digits.len() == 2 {
                let (a, b) = digits.split_at(1);
                let full = |d: &str| format!("{prefix}{d}");
                let a = one(&full(a))?;
                let b = one(&full(b))?;
                return Some((a, b));
            }
        }
    }
    None
}

/// Whether a built-in operator function takes `args` (`LookupFuncName`
/// finds it by name and argument types, RP-1928).
fn builtin_operands_match(
    function: &str,
    args: &[String],
    same: impl Fn(&str, &str) -> bool,
) -> bool {
    match (builtin_operand_types(function), args) {
        (Some((l, r)), [a, b]) => same(l, a) && same(r, b),
        (Some(_), _) => false,
        (None, _) => true,
    }
}

/// The scalar function a built-in unary operator function is.
fn builtin_unary(function: &str) -> Option<&'static str> {
    match function {
        "int2abs" | "int4abs" | "int8abs" | "float4abs" | "float8abs" | "numeric_abs" => {
            Some("abs")
        }
        "dsqrt" | "numeric_sqrt" => Some("sqrt"),
        "dcbrt" => Some("cbrt"),
        _ => None,
    }
}

/// What operator `function` over `(left, right)` returns, or 42883 when it
/// names no function taking those types.
pub(crate) fn resolve_function(function: &str, left: Option<&str>, right: &str) -> Result<String> {
    let args: Vec<String> = left
        .into_iter()
        .chain([right])
        .map(str::to_string)
        .collect();
    let same = |a: &str, b: &str| {
        let oid = |t: &str| pgtypes::oid_of_name(t);
        match (oid(a), oid(b)) {
            (Some(x), Some(y)) => x == y,
            _ => a.eq_ignore_ascii_case(b),
        }
    };
    if let Some(u) = correlated::user_functions().into_iter().find(|u| {
        u.name == function
            && u.arg_types.len() == args.len()
            && u.arg_types.iter().zip(&args).all(|(p, a)| same(p, a))
    }) {
        return Ok(u.return_type);
    }
    if let Some(sym) = builtin_symbol(function)
        .filter(|_| left.is_some())
        .filter(|_| builtin_operands_match(function, &args, same))
    {
        return Ok(match sym {
            "=" | "<>" | "<" | "<=" | ">" | ">=" => "bool".into(),
            "||" => "text".into(),
            _ => left.unwrap_or(right).to_string(),
        });
    }
    if builtin_unary(function).is_some() && left.is_none() {
        return Ok(right.to_string());
    }
    if scalar::is_scalar(function) {
        return Ok(if scalar::has_static_result_type(function) {
            scalar::static_result_type(function).to_string()
        } else {
            right.to_string()
        });
    }
    Err(Error::UndefinedFunction(format!(
        "function {function}({}) does not exist",
        args.iter()
            .map(|a| display_type(a))
            .collect::<Vec<_>>()
            .join(", ")
    )))
}

fn op_name(names: &[pg_query::protobuf::Node]) -> Option<&str> {
    match names {
        [n] | [_, n] => match n.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.as_str()),
            _ => None,
        },
        _ => None,
    }
}

/// The user operator an `AExpr` uses, when it uses one.
fn operator_for(e: &pg_query::protobuf::AExpr) -> Option<UserOperator> {
    if pg_query::protobuf::AExprKind::try_from(e.kind) != Ok(pg_query::protobuf::AExprKind::AexprOp)
    {
        return None;
    }
    let name = op_name(&e.name)?;
    let prefix = e.lexpr.is_none();
    let candidates: Vec<UserOperator> = USER_OPERATORS.with(|o| {
        o.borrow()
            .iter()
            .filter(|u| u.name == name && u.left.is_none() == prefix)
            .cloned()
            .collect()
    });
    // Several overloads: prefer the one whose types a literal operand
    // names; otherwise the first.
    fn literal(n: Option<&pg_query::protobuf::Node>) -> Option<&'static str> {
        match n.and_then(|n| n.node.as_ref()) {
            Some(N::AConst(c)) => match c.val.as_ref()? {
                pg_query::protobuf::a_const::Val::Ival(_) => Some("int4"),
                pg_query::protobuf::a_const::Val::Fval(_) => Some("numeric"),
                pg_query::protobuf::a_const::Val::Boolval(_) => Some("bool"),
                _ => None,
            },
            // `-5` is a unary minus over a literal.
            Some(N::AExpr(m)) if m.lexpr.is_none() && op_name(&m.name) == Some("-") => {
                literal(m.rexpr.as_deref())
            }
            _ => None,
        }
    }
    let want = literal(e.rexpr.as_deref()).or_else(|| literal(e.lexpr.as_deref()));
    let exact = candidates
        .iter()
        .find(|u| want.is_some_and(|w| u.right == w || u.left.as_deref() == Some(w)));
    // A symbol PostgreSQL also has (`!!` is tsquery's) is the user's only
    // when the operand's type says so.
    if is_builtin(name) {
        return exact.cloned();
    }
    exact.or_else(|| candidates.first()).cloned()
}

/// Does any `AExpr` in the statement use a user operator?
pub(crate) fn wanted(node: &N) -> bool {
    if USER_OPERATORS.with(|o| o.borrow().is_empty()) {
        return false;
    }
    node.nodes().iter().any(|(n, _, _, _)| match n {
        pg_query::NodeRef::AExpr(e) => operator_for(e).is_some(),
        _ => false,
    })
}

/// The expression a user-operator `AExpr` stands for.
pub(crate) fn replacement(n: &pg_query::protobuf::Node) -> Option<pg_query::protobuf::Node> {
    let Some(N::AExpr(e)) = n.node.as_ref() else {
        return None;
    };
    let op = operator_for(e)?;
    let string = |s: &str| pg_query::protobuf::Node {
        node: Some(N::String(pg_query::protobuf::String { sval: s.into() })),
    };
    let args: Vec<pg_query::protobuf::Node> = e
        .lexpr
        .iter()
        .chain(e.rexpr.iter())
        .map(|b| (**b).clone())
        .collect();
    if op.left.is_some() {
        if let Some(sym) = builtin_symbol(&op.function) {
            let mut out = (**e).clone();
            out.name = vec![string(sym)];
            return Some(pg_query::protobuf::Node {
                node: Some(N::AExpr(Box::new(out))),
            });
        }
    }
    let function = builtin_unary(&op.function).unwrap_or(&op.function);
    // An untyped literal takes the operator's declared type, as parse
    // analysis gives it one (`'x' === 'y'` over integers is 22P02).
    let declared: Vec<&str> = op
        .left
        .iter()
        .map(String::as_str)
        .chain([op.right.as_str()])
        .collect();
    let args: Vec<pg_query::protobuf::Node> = args
        .into_iter()
        .zip(declared)
        .map(|(a, t)| match a.node.as_ref() {
            Some(N::AConst(c))
                if matches!(c.val, Some(pg_query::protobuf::a_const::Val::Sval(_))) =>
            {
                pg_query::protobuf::Node {
                    node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                        arg: Some(Box::new(a)),
                        type_name: Some(pg_query::protobuf::TypeName {
                            names: vec![string(t)],
                            typemod: -1,
                            location: -1,
                            ..Default::default()
                        }),
                        location: -1,
                    }))),
                }
            }
            _ => a,
        })
        .collect();
    Some(pg_query::protobuf::Node {
        node: Some(N::FuncCall(Box::new(pg_query::protobuf::FuncCall {
            funcname: vec![string(function)],
            args,
            funcformat: pg_query::protobuf::CoercionForm::CoerceExplicitCall as i32,
            location: e.location,
            ..Default::default()
        }))),
    })
}

/// PostgreSQL 15's `LANGUAGE internal` functions: `prosrc proname nargs`,
/// measured from `pg_proc` (`prolang = 12`, ordinary functions).
const INTERNAL_FUNCTIONS: &str = include_str!("internal_functions.txt");

/// Is `prosrc` a built-in C function PostgreSQL knows?
pub fn is_internal_function(prosrc: &str) -> bool {
    INTERNAL_FUNCTIONS
        .lines()
        .any(|l| l.split(' ').next() == Some(prosrc))
}

/// The SQL a `LANGUAGE internal` wrapper over `prosrc` with `nargs`
/// arguments runs: the built-in operator behind it (`int4pl` is `$1 + $2`),
/// or a SQL-callable built-in over the same C function (`textlen` is
/// `length($1)`). `None` when this server has neither.
pub fn internal_call_sql(prosrc: &str, nargs: usize) -> Option<String> {
    let args: Vec<String> = (1..=nargs).map(|i| format!("${i}")).collect();
    if nargs == 2 {
        if let Some(sym) = builtin_symbol(prosrc) {
            return Some(format!("SELECT $1 {sym} $2"));
        }
    }
    if nargs == 1 {
        if let Some(name) = builtin_unary(prosrc) {
            return Some(format!("SELECT {name}($1)"));
        }
    }
    let n = nargs.to_string();
    let mut names: Vec<&str> = INTERNAL_FUNCTIONS
        .lines()
        .filter_map(|l| {
            let mut it = l.split(' ');
            let (src, name, k) = (it.next()?, it.next()?, it.next()?);
            (src == prosrc && k == n).then_some(name)
        })
        .collect();
    // The function of the C name's own name first, then the others.
    names.sort_by_key(|name| *name != prosrc);
    let name = names.into_iter().find(|name| scalar::is_scalar(name))?;
    Some(format!("SELECT {}({})", name, args.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_operator_function_is_found_by_its_argument_types() {
        assert_eq!(
            resolve_function("int4eq", Some("int4"), "int4").unwrap(),
            "bool"
        );
        assert_eq!(
            resolve_function("int48lt", Some("int4"), "int8").unwrap(),
            "bool"
        );
        assert_eq!(
            resolve_function("textcat", Some("text"), "text").unwrap(),
            "text"
        );
        let e = resolve_function("int4eq", Some("text"), "text").unwrap_err();
        assert!(
            e.to_string()
                .contains("function int4eq(text, text) does not exist"),
            "{e}"
        );
        assert!(resolve_function("int48lt", Some("int8"), "int4").is_err());
    }
}
