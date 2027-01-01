//! mongod's optimisation of a query's `$expr`, as `explain` reports it.
//!
//! mongod optimises the aggregation expression inside `$expr` before it plans
//! (`ExprMatchExpression::optimize`), and then `RewriteExpr` derives match
//! predicates from it that an index can serve. So `{$expr: {$eq: ["$a", 1]}}`
//! is parsed as `{$and: [{$expr: {$eq: ["$a", {$const: 1}]}}, {a:
//! {$_internalExprEq: 1}}]}`, and `{$expr: false}` as `{$alwaysFalse: 1}`.
//! Every rule below was measured against mongod 8.2.11 (2026-10-16); what was
//! not measured is left as written, which is how this server answered before.

use crate::vars::Vars;
use bson::{Bson, Document};

/// What `$expr`'s argument becomes.
pub(crate) enum ExprClauses {
    /// A constant: the whole clause is `$alwaysTrue` (dropped) or
    /// `$alwaysFalse`.
    Constant(bool),
    /// The optimised expression, and the predicates derived from it.
    Rewritten { expr: Bson, derived: Vec<Document> },
}

/// Optimise `$expr`'s argument and derive its index-usable twins.
pub(crate) fn expr_clauses(arg: &Bson) -> ExprClauses {
    match optimize(arg) {
        Opt::Const(v) => ExprClauses::Constant(truthy(&v)),
        Opt::Expr(expr) => {
            let derived = rewrite(&expr);
            ExprClauses::Rewritten { expr, derived }
        }
    }
}

/// An optimised sub-expression: a constant value, or an expression to print.
enum Opt {
    Const(Bson),
    Expr(Bson),
}

impl Opt {
    /// The form mongod prints: a constant as `{$const: v}`.
    fn shown(self) -> Bson {
        match self {
            Opt::Const(v) => one("$const", v),
            Opt::Expr(e) => e,
        }
    }
}

fn one(key: &str, value: Bson) -> Bson {
    let mut d = Document::new();
    d.insert(key, value);
    Bson::Document(d)
}

/// mongod's truthiness of a constant: false, null, undefined and zero are
/// false.
fn truthy(v: &Bson) -> bool {
    match v {
        Bson::Boolean(b) => *b,
        Bson::Null | Bson::Undefined => false,
        Bson::Int32(n) => *n != 0,
        Bson::Int64(n) => *n != 0,
        Bson::Double(d) => *d != 0.0,
        Bson::Decimal128(_) => crate::decimal::from_bson(v)
            .map(|d| !d.is_zero())
            .unwrap_or(true),
        _ => true,
    }
}

/// Operators whose argument is a document of named parameters rather than a
/// list. mongod prints those in a form of its own, which was not measured, so
/// an expression holding one is printed as written.
fn has_named_arguments(op: &str) -> bool {
    matches!(
        op,
        "$cond"
            | "$switch"
            | "$let"
            | "$map"
            | "$filter"
            | "$reduce"
            | "$sortArray"
            | "$zip"
            | "$regexMatch"
            | "$regexFind"
            | "$regexFindAll"
            | "$replaceOne"
            | "$replaceAll"
            | "$trim"
            | "$ltrim"
            | "$rtrim"
            | "$convert"
            | "$getField"
            | "$setField"
            | "$unsetField"
            | "$dateAdd"
            | "$dateSubtract"
            | "$dateDiff"
            | "$dateTrunc"
            | "$dateFromParts"
            | "$dateToParts"
            | "$dateFromString"
            | "$dateToString"
            | "$median"
            | "$percentile"
            | "$firstN"
            | "$lastN"
            | "$maxN"
            | "$minN"
            | "$function"
            | "$accumulator"
            | "$literal"
    )
}

/// Whether `e` reads nothing: no field path, no variable, no metadata.
fn is_constant(e: &Bson) -> bool {
    match e {
        Bson::String(s) => !s.starts_with('$'),
        Bson::Array(a) => a.iter().all(is_constant),
        Bson::Document(d) => match d.iter().next() {
            Some((k, _)) if d.len() == 1 && k == "$literal" => true,
            // The document's metadata (measured 8.2.11, 2026-12-29).
            Some((k, _)) if d.len() == 1 && k == "$meta" => false,
            Some((k, _)) if d.len() == 1 && k.starts_with('$') => d.values().all(is_constant),
            _ => d.values().all(is_constant),
        },
        _ => true,
    }
}

/// [`is_constant`] where the variables in `vars` are constants too: mongod
/// substitutes a command's `let`, `$$NOW` and a constant `$let` binding
/// before it folds, so `{$divide: [1, "$$z"]}` with `z` bound to 0 fails
/// while optimizing (measured 8.2.11, 2026-10-24).
fn is_constant_in(e: &Bson, vars: &Vars) -> bool {
    match e {
        Bson::String(s) => match s.strip_prefix("$$") {
            // `$$REMOVE` is a constant (missing) mongod folds as it does a
            // bound one (RM-722).
            Some(var) => {
                let name = var.split('.').next().unwrap_or(var);
                name == "REMOVE" || vars.contains_key(name)
            }
            None => !s.starts_with('$'),
        },
        Bson::Array(a) => a.iter().all(|e| is_constant_in(e, vars)),
        Bson::Document(d) => match d.iter().next() {
            Some((k, _)) if d.len() == 1 && k == "$literal" => true,
            // The document's metadata (measured 8.2.11, 2026-12-29).
            Some((k, _)) if d.len() == 1 && k == "$meta" => false,
            _ => d.values().all(|e| is_constant_in(e, vars)),
        },
        _ => true,
    }
}

/// Whether mongod folds `e` while optimizing, `vars` substituted.
fn folds(e: &Bson, vars: &Vars) -> bool {
    let mut bound: Vec<String> = vars.keys().cloned().collect();
    // mongod's optimizer turns `$$REMOVE` into a constant missing (RM-722).
    bound.push("REMOVE".to_string());
    is_constant_in(e, vars) && crate::aggregate::is_constant_expression(e, &bound)
}

/// `e` folded to its value as mongod's optimizer would, `None` when it reads
/// a field or a variable (or fails to fold).
pub fn folded_value(e: &Bson) -> Option<Bson> {
    let vars = Vars::new();
    if folds(e, &vars) {
        evaluate_constant(e)
    } else {
        None
    }
}

/// Whether mongod's optimizer folds `e` to a constant.
pub fn folds_to_constant(e: &Bson) -> bool {
    folds(e, &Vars::new())
}

fn evaluate_constant(e: &Bson) -> Option<Bson> {
    crate::expressions::evaluate(&Document::new(), e, &Vars::new()).ok()
}

/// The error mongod raises while it optimizes an expression: the first
/// constant sub-expression that fails to evaluate (measured 8.2.11,
/// 2026-10-16: `{$add: ["$a", {$divide: [1, 0]}]}` fails before any
/// document is read, on an empty collection too).
///
/// mongod optimizes BOTTOM-UP, every child before its parent and left to
/// right, and evaluates each constant one it folds. So a failing constant
/// fails the pipeline wherever it sits: in a `$cond` branch that is never
/// taken, after a short-circuiting `$and`, as the `in` of a `$map` over `[]`
/// or the `cond` of a `$filter` (measured 8.2.11, 2026-10-22). The children
/// of an operator mongod never folds itself (`$map`, `$filter`, `$reduce`,
/// `$rand`, ...) are still folded. Only `$literal`'s contents and the code
/// of `$function` / `$accumulator` are not expressions to visit, and
/// `$switch` folds its own way (`switch_fault`).
pub fn constant_expr_fault(arg: &Bson) -> Option<crate::fallback::Fallback> {
    fault_in(arg, &Vars::new())
}

/// [`constant_expr_fault`] under a command's `let`: mongod substitutes those
/// variables while it optimizes, so `{$divide: [1, "$$z"]}` with `let: {z:
/// 0}` fails before any document is read (measured 8.2.11, 2026-10-24).
pub fn constant_expr_fault_with(arg: &Bson, vars: &Vars) -> Option<crate::fallback::Fallback> {
    fault_in(arg, vars)
}

/// [`constant_expr_fault`] with `vars` the constant variables in scope: a
/// `$let` whose `vars` are all constant hands them to its `in`, where mongod
/// has substituted them by the time it checks a date operator's `timezone`
/// (`{$let: {vars: {z: "Mars"}, in: {$year: {date: "$t", timezone:
/// "$$z"}}}}` is 40485 on an empty collection, measured 8.2.11, 2026-10-23).
fn fault_in(arg: &Bson, vars: &Vars) -> Option<crate::fallback::Fallback> {
    let visit = |e: &Bson| fault_in(e, vars);
    let child = match arg {
        Bson::Array(items) => items.iter().find_map(visit),
        Bson::Document(d) => match d.iter().next() {
            Some((op, _))
                if d.len() == 1
                    && matches!(op.as_str(), "$literal" | "$function" | "$accumulator") =>
            {
                None
            }
            Some((op, spec)) if d.len() == 1 && op == "$switch" => switch_fault(spec, vars),
            Some((op, Bson::Document(spec))) if d.len() == 1 && op == "$let" => {
                let_fault(spec, vars)
            }
            // The variables these bind from their input hide a constant one
            // of the same name.
            Some((op, Bson::Document(spec)))
                if d.len() == 1 && matches!(op.as_str(), "$map" | "$filter" | "$reduce") =>
            {
                let mut inner = vars.clone();
                if op == "$reduce" {
                    inner.remove("this");
                    inner.remove("value");
                } else {
                    let name = spec.get("as").and_then(Bson::as_str).unwrap_or("this");
                    inner.remove(name);
                }
                spec.iter().find_map(|(k, e)| match k.as_str() {
                    "input" | "initialValue" => fault_in(e, vars),
                    _ => fault_in(e, &inner),
                })
            }
            _ => d.values().find_map(visit),
        },
        _ => None,
    };
    if child.is_some() {
        return child;
    }
    // A date operator that reads the document still has its constant
    // arguments checked (RM-290).
    if let Some(fault) = crate::expressions::optimize_date_fault(arg, vars) {
        return Some(fault);
    }
    // Constant AND one mongod folds: some operators it never evaluates while
    // optimizing, whatever their arguments (`aggregate::is_constant_expression`).
    if folds(arg, vars) {
        return crate::expressions::evaluate(&Document::new(), arg, vars)
            .err()
            // A PARSE error (a missing required argument) is reported bare,
            // and by the command's own checks, not as an optimizer failure.
            .filter(|f| f.as_mongo().is_some() && !f.is_bare());
    }
    None
}

/// How mongod optimizes a `$switch` (measured 8.2.11, 2026-10-22): `default`
/// first, then each branch in order -- its `case`, and then, when the case
/// folds to a constant, either its `then` and nothing after it (a truthy
/// case) or nothing of it at all (a falsy one); a case that reads the
/// document has its `then` optimized and the walk goes on. So
/// `{branches: [{case: true, then: 1}, {case: {$divide: [1, 0]}, then: 2}]}`
/// answers 1, while an erroring `default` beside it does not.
fn switch_fault(spec: &Bson, vars: &Vars) -> Option<crate::fallback::Fallback> {
    let constant_expr_fault = |e: &Bson| fault_in(e, vars);
    let Bson::Document(spec) = spec else {
        return constant_expr_fault(spec);
    };
    if let Some(fault) = spec.get("default").and_then(constant_expr_fault) {
        return Some(fault);
    }
    let Some(Bson::Array(branches)) = spec.get("branches") else {
        return None;
    };
    for branch in branches {
        let Bson::Document(branch) = branch else {
            continue;
        };
        let (case, then) = (branch.get("case"), branch.get("then"));
        if let Some(fault) = case.and_then(constant_expr_fault) {
            return Some(fault);
        }
        let constant_case = case
            .filter(|c| folds(c, vars))
            .and_then(|c| crate::expressions::evaluate(&Document::new(), c, vars).ok());
        match constant_case {
            Some(v) if crate::expressions::truthy(&v) => return then.and_then(constant_expr_fault),
            Some(_) => continue,
            None => {
                if let Some(fault) = then.and_then(constant_expr_fault) {
                    return Some(fault);
                }
            }
        }
    }
    None
}

/// A `$let`: its `vars` are visited in the outer scope, and its `in` with
/// each constant one added and each one that reads the document hiding any
/// outer variable of its name (measured 8.2.11, 2026-10-23: one constant
/// variable beside one read from a field is still substituted).
fn let_fault(spec: &Document, vars: &Vars) -> Option<crate::fallback::Fallback> {
    let (Some(Bson::Document(defs)), Some(body)) = (spec.get("vars"), spec.get("in")) else {
        return spec.values().find_map(|e| fault_in(e, vars));
    };
    if let Some(fault) = defs.values().find_map(|e| fault_in(e, vars)) {
        return Some(fault);
    }
    let bound: Vec<String> = vars.keys().cloned().collect();
    let mut inner = vars.clone();
    for (name, e) in defs {
        let value = crate::aggregate::is_constant_expression(e, &bound)
            .then(|| crate::expressions::evaluate(&Document::new(), e, vars).ok())
            .flatten();
        match value {
            Some(v) => inner.insert(name.clone(), v),
            None => {
                inner.remove(name);
            }
        };
    }
    fault_in(body, &inner)
}

/// [`constant_expr_fault`] over every `$expr` in a query filter, as mongod's
/// `(code, message)`.
pub fn constant_expr_error_in_filter(filter: &Document) -> Option<(i32, String)> {
    constant_expr_error_in_filter_with(filter, &Vars::new())
}

/// [`constant_expr_error_in_filter`] under a command's `let`
/// ([`constant_expr_fault_with`]).
pub fn constant_expr_error_in_filter_with(filter: &Document, vars: &Vars) -> Option<(i32, String)> {
    for (key, value) in filter {
        let found = match (key.as_str(), value) {
            ("$expr", arg) => fault_in(arg, vars).and_then(|f| {
                f.as_mongo().map(|(c, m)| {
                    (
                        c,
                        format!("Failed to optimize expression :: caused by :: {m}"),
                    )
                })
            }),
            ("$and" | "$or" | "$nor", Bson::Array(subs)) => subs
                .iter()
                .filter_map(Bson::as_document)
                .find_map(|d| constant_expr_error_in_filter_with(d, vars))
                .map(optimizing),
            _ => None,
        };
        if let Some(found) = found {
            // Several clauses are an `$and` of their own.
            return Some(if filter.len() > 1 {
                optimizing(found)
            } else {
                found
            });
        }
    }
    None
}

/// An error in a clause, as the `$and`, `$or` or `$nor` around it reports it:
/// mongod's optimizer adds its prefix at each (measured 8.2.11, 2027-01-01).
fn optimizing((code, msg): (i32, String)) -> (i32, String) {
    (
        code,
        format!("Failed to optimize expression :: caused by :: {msg}"),
    )
}

/// A field path as mongod prints it: `$$CURRENT.a` is `$a`.
fn field_path(s: &str) -> Option<String> {
    if let Some(rest) = s.strip_prefix("$$CURRENT.") {
        return Some(format!("${rest}"));
    }
    (s.starts_with('$') && !s.starts_with("$$")).then(|| s.to_string())
}

/// Whether `e` draws a random number (`$rand`) anywhere outside a
/// `$literal`: mongod folds no expression that does (`ExpressionRand` is
/// not constant), so `{$lt: [{$rand: {}}, 0.5]}` is printed as it is, with
/// `{$const: 0.5}` (measured 8.2.11, 2026-11-14).
pub fn draws_random(e: &Bson) -> bool {
    match e {
        Bson::Array(a) => a.iter().any(draws_random),
        Bson::Document(d) => d.iter().any(|(k, v)| match k.as_str() {
            "$rand" => true,
            "$literal" => false,
            _ => draws_random(v),
        }),
        _ => false,
    }
}

/// `{$sampleRate: p}` as mongod 8.2 parses it (`parseSampleRate`, measured
/// 8.2.11, 2026-11-14): a rate of 0 is `{$alwaysFalse: 1}`, a rate of 1
/// matches everything (the empty filter), and any other is `{$expr: {$lt:
/// [{$rand: {}}, p]}}` with `p` a double. `None`: not a number in [0, 1],
/// which the run refuses, left as written.
pub fn sample_rate_clause(rate: &Bson) -> Option<Document> {
    let p = match rate {
        Bson::Decimal128(d) => d.to_string().parse::<f64>().ok(),
        Bson::Double(_) | Bson::Int32(_) | Bson::Int64(_) => crate::numeric::as_float_like(rate),
        _ => None,
    }
    .filter(|p| (0.0..=1.0).contains(p))?;
    let mut out = Document::new();
    if p == 0.0 {
        out.insert("$alwaysFalse", 1);
    } else if p < 1.0 {
        let mut lt = Document::new();
        lt.insert(
            "$lt",
            Bson::Array(vec![
                one("$rand", Bson::Document(Document::new())),
                Bson::Double(p),
            ]),
        );
        out.insert("$expr", lt);
    }
    Some(out)
}

thread_local! {
    static CONSTANT_VARS: std::cell::RefCell<Vars> = std::cell::RefCell::new(Vars::new());
}

/// Restores the constant variables in scope before [`constant_vars`].
pub struct ConstantVarsGuard(Option<Vars>);

impl Drop for ConstantVarsGuard {
    fn drop(&mut self) {
        if let Some(v) = self.0.take() {
            CONSTANT_VARS.with(|c| *c.borrow_mut() = v);
        }
    }
}

/// Make `vars` -- a command's `let`, `$$NOW`, a `$lookup`'s bindings for
/// one run of its sub-pipeline -- the variables `$expr`'s optimisation
/// folds as constants until the guard drops. mongod substitutes them before
/// it derives the index-usable twins, so `{$expr: {$eq: ["$b", "$$x"]}}`
/// with `let: {x: 1}` is parsed as `{$and: [{$expr: {$eq: ["$b", {$const:
/// 1}]}}, {b: {$_internalExprEq: 1}}]}` and seeks an index on `b` (measured
/// 8.2.11, 2026-11-29; RM-813).
#[must_use]
pub fn constant_vars(vars: &Vars) -> ConstantVarsGuard {
    ConstantVarsGuard(Some(
        CONSTANT_VARS.with(|c| std::mem::replace(&mut *c.borrow_mut(), vars.clone())),
    ))
}

fn optimize(e: &Bson) -> Opt {
    // The expression it holds (measured 8.2.11, 2026-12-29).
    if let Some(held) = e
        .as_document()
        .filter(|d| d.len() == 1)
        .and_then(|d| d.get("$expr"))
    {
        return optimize(held);
    }
    if matches!(e, Bson::Document(d) if d.len() == 1
        && (d.contains_key("$rand") || d.contains_key("$meta")))
    {
        return Opt::Expr(e.clone());
    }
    let folded = CONSTANT_VARS.with(|c| {
        let vars = c.borrow();
        if vars.is_empty() || is_constant(e) {
            return None;
        }
        (folds(e, &vars) && !draws_random(e))
            .then(|| crate::expressions::evaluate(&Document::new(), e, &vars).ok())
    });
    if let Some(v) = folded {
        // A constant mongod cannot evaluate is an error at run time; keep it
        // as written rather than guess its fold.
        return match v {
            Some(v) => Opt::Const(v),
            None => Opt::Expr(e.clone()),
        };
    }
    if is_constant(e) && !draws_random(e) {
        // A constant mongod cannot evaluate is an error at run time; keep it
        // as written rather than guess its fold.
        return match evaluate_constant(e) {
            Some(v) => Opt::Const(v),
            None => Opt::Expr(e.clone()),
        };
    }
    match e {
        Bson::String(s) => Opt::Expr(Bson::String(field_path(s).unwrap_or_else(|| s.clone()))),
        Bson::Array(items) => Opt::Expr(Bson::Array(
            items.iter().map(|i| optimize(i).shown()).collect(),
        )),
        Bson::Document(d) => match d.iter().next() {
            Some((op, args)) if d.len() == 1 && op.starts_with('$') => {
                optimize_operator(op, args, e)
            }
            _ => Opt::Expr(Bson::Document(
                d.iter()
                    .map(|(k, v)| (k.clone(), optimize(v).shown()))
                    .collect(),
            )),
        },
        other => Opt::Expr(other.clone()),
    }
}

fn optimize_operator(op: &str, args: &Bson, whole: &Bson) -> Opt {
    if has_named_arguments(op) {
        return Opt::Expr(whole.clone());
    }
    let list: Vec<Bson> = match args {
        Bson::Array(a) => a.clone(),
        single => vec![single.clone()],
    };
    let mut parts: Vec<Opt> = list.iter().map(optimize).collect();
    match op {
        // A constant true argument leaves `$and`, a false one `$or`; the
        // opposite constant decides it.
        "$and" | "$or" => {
            let absorbing = op == "$or";
            let mut kept = Vec::new();
            for p in parts {
                match p {
                    Opt::Const(v) if truthy(&v) == absorbing => {
                        return Opt::Const(Bson::Boolean(absorbing));
                    }
                    Opt::Const(_) => {}
                    expr => kept.push(expr.shown()),
                }
            }
            if kept.is_empty() {
                return Opt::Const(Bson::Boolean(!absorbing));
            }
            Opt::Expr(one(op, Bson::Array(kept)))
        }
        // An `$in` of an empty list is false whatever it is asked about.
        "$in" if matches!(parts.get(1), Some(Opt::Const(Bson::Array(a))) if a.is_empty()) => {
            Opt::Const(Bson::Boolean(false))
        }
        _ => Opt::Expr(one(
            op,
            Bson::Array(parts.drain(..).map(Opt::shown).collect()),
        )),
    }
}

/// The match predicates mongod derives from an optimised expression.
fn rewrite(e: &Bson) -> Vec<Document> {
    let Bson::Document(d) = e else {
        return vec![];
    };
    let Some((op, Bson::Array(args))) = d.iter().next().filter(|_| d.len() == 1) else {
        return vec![];
    };
    match op.as_str() {
        "$and" => args.iter().flat_map(rewrite).collect(),
        "$or" => {
            let mut branches = Vec::new();
            for arg in args {
                let mut found = rewrite(arg);
                match found.len() {
                    0 => return vec![],
                    1 => branches.push(Bson::Document(found.remove(0))),
                    _ => branches.push(one(
                        "$and",
                        Bson::Array(found.into_iter().map(Bson::Document).collect()),
                    )),
                }
            }
            // An `$or` of one branch is that branch.
            if branches.len() == 1 {
                return match branches.remove(0) {
                    Bson::Document(d) => match d.get("$and") {
                        Some(Bson::Array(parts)) => parts
                            .iter()
                            .filter_map(|p| p.as_document().cloned())
                            .collect(),
                        _ => vec![d],
                    },
                    _ => vec![],
                };
            }
            match one("$or", Bson::Array(branches)) {
                Bson::Document(d) => vec![d],
                _ => vec![],
            }
        }
        "$eq" | "$lt" | "$lte" | "$gt" | "$gte" => comparison(op, args).into_iter().collect(),
        "$in" => in_list(args).into_iter().collect(),
        _ => vec![],
    }
}

fn constant_of(e: &Bson) -> Option<&Bson> {
    match e {
        Bson::Document(d) if d.len() == 1 => d.get("$const"),
        _ => None,
    }
}

fn path_of(e: &Bson) -> Option<&str> {
    match e {
        Bson::String(s) if s.starts_with('$') && !s.starts_with("$$") => Some(&s[1..]),
        _ => None,
    }
}

/// `{$op: ["$path", constant]}`, either way round, is `{path:
/// {$_internalExprOp: constant}}`; not for an array constant.
fn comparison(op: &str, args: &[Bson]) -> Option<Document> {
    let [left, right] = args else { return None };
    let (path, value, flipped) = match (path_of(left), constant_of(right)) {
        (Some(p), Some(v)) => (p, v, false),
        _ => (path_of(right)?, constant_of(left)?, true),
    };
    if matches!(value, Bson::Array(_)) {
        return None;
    }
    let name = match (op, flipped) {
        ("$eq", _) => "$_internalExprEq",
        ("$lt", false) | ("$gt", true) => "$_internalExprLt",
        ("$lte", false) | ("$gte", true) => "$_internalExprLte",
        ("$gt", false) | ("$lt", true) => "$_internalExprGt",
        _ => "$_internalExprGte",
    };
    let mut pred = Document::new();
    pred.insert(name, value.clone());
    let mut out = Document::new();
    out.insert(path, pred);
    Some(out)
}

/// `{$in: ["$path", [constants]]}` is `{path: {$in: [...]}}` while no member
/// is an array or null.
fn in_list(args: &[Bson]) -> Option<Document> {
    let [left, right] = args else { return None };
    let path = path_of(left)?;
    let Bson::Array(items) = constant_of(right)? else {
        return None;
    };
    if items.is_empty()
        || items
            .iter()
            .any(|i| matches!(i, Bson::Array(_) | Bson::Null | Bson::Undefined))
    {
        return None;
    }
    let mut pred = Document::new();
    pred.insert("$in", Bson::Array(items.clone()));
    let mut out = Document::new();
    out.insert(path, pred);
    Some(out)
}

#[cfg(test)]
mod tests {
    use crate::{canonical_match, residual_key};
    use bson::{bson, doc, Bson};

    /// A command's `let` variable folds as a constant before the twins are
    /// derived, so an `$expr` equality on one seeks an index (RM-813).
    #[test]
    fn a_let_variable_folds_into_an_index_twin() {
        let mut vars = crate::vars::Vars::new();
        vars.insert("x", 1i32);
        let filter = bson!({"$expr": {"$eq": ["$b", "$$x"]}});
        let unbound = canonical_match(&filter);
        let _scope = super::constant_vars(&vars);
        assert_eq!(
            Bson::Document(canonical_match(&filter)),
            bson!({"$and": [{"$expr": {"$eq": ["$b", {"$const": 1}]}}, {"b": {"$_internalExprEq": 1}}]})
        );
        drop(_scope);
        assert_eq!(canonical_match(&filter), unbound);
    }

    /// `$$REMOVE` folds as a constant missing, so a `$size` of it fails
    /// while mongod 8.2.11 optimizes the `$match` (RM-722).
    #[test]
    fn a_size_of_remove_fails_to_optimize() {
        let filter = doc! {"$expr": {"$gt": [{"$size": "$$REMOVE"}, 0]}};
        let (code, msg) = super::constant_expr_error_in_filter(&filter).expect("folds");
        assert_eq!(code, 17124);
        assert_eq!(
            msg,
            "Failed to optimize expression :: caused by :: The argument to $size \
             must be an array, but was of type: missing"
        );
    }

    fn parsed(filter: Bson) -> Bson {
        Bson::Document(canonical_match(&filter))
    }

    /// mongod 8.2.11's `parsedQuery` for each (probed 2026-10-16, RM-074).
    #[test]
    fn expr_is_optimised_as_mongod_parses_it() {
        assert_eq!(parsed(bson!({"$expr": false})), bson!({"$alwaysFalse": 1}));
        assert_eq!(parsed(bson!({"$expr": 1})), bson!({}));
        assert_eq!(
            parsed(bson!({"$expr": {"$in": ["$a", []]}})),
            bson!({"$alwaysFalse": 1})
        );
        assert_eq!(
            parsed(bson!({"$expr": {"$eq": ["$a", 1]}})),
            bson!({"$and": [{"$expr": {"$eq": ["$a", {"$const": 1}]}}, {"a": {"$_internalExprEq": 1}}]})
        );
        assert_eq!(
            parsed(bson!({"$expr": {"$gt": [1, "$$CURRENT.a"]}})),
            bson!({"$and": [{"$expr": {"$gt": [{"$const": 1}, "$a"]}}, {"a": {"$_internalExprLt": 1}}]})
        );
        assert_eq!(
            parsed(bson!({"$expr": {"$and": [true, {"$eq": ["$a", {"$add": [1, 1]}]}]}})),
            bson!({"$and": [{"$expr": {"$and": [{"$eq": ["$a", {"$const": 2}]}]}}, {"a": {"$_internalExprEq": 2}}]})
        );
        assert_eq!(
            parsed(bson!({"$expr": {"$in": ["$a", [1, 2]]}})),
            bson!({"$and": [{"a": {"$in": [1, 2]}}, {"$expr": {"$in": ["$a", {"$const": [1, 2]}]}}]})
        );
        // No twin: an array constant, a null in `$in`, two field paths.
        assert_eq!(
            parsed(bson!({"$expr": {"$eq": ["$a", [1]]}})),
            bson!({"$expr": {"$eq": ["$a", {"$const": [1]}]}})
        );
        assert_eq!(
            parsed(bson!({"$expr": {"$in": ["$a", [1, null]]}})),
            bson!({"$expr": {"$in": ["$a", {"$const": [1, null]}]}})
        );
        assert_eq!(
            parsed(bson!({"$expr": {"$abs": "$a"}})),
            bson!({"$expr": {"$abs": ["$a"]}})
        );
    }

    #[test]
    fn a_fetch_rechecks_by_path() {
        let mut clauses = vec![
            doc! {"b": {"$eq": 2}},
            doc! {"c": {"$not": {"$eq": 1}}},
            doc! {"a": {"$gt": 1}},
            doc! {"$expr": "$q"},
        ];
        clauses.sort_by_key(residual_key);
        assert_eq!(
            clauses,
            vec![
                doc! {"c": {"$not": {"$eq": 1}}},
                doc! {"$expr": "$q"},
                doc! {"a": {"$gt": 1}},
                doc! {"b": {"$eq": 2}},
            ]
        );
    }

    /// mongod 8.2.11 (2026-10-22): every constant sub-expression is folded,
    /// bottom-up, wherever it sits -- except a `$switch`'s branches after a
    /// constant truthy case, and a constant falsy case's `then`.
    #[test]
    fn constant_faults_are_found_bottom_up() {
        use super::constant_expr_fault;
        let d = bson!({"$divide": [1, 0]});
        let faults = |e: Bson| constant_expr_fault(&e).is_some();
        for e in [
            bson!({"$cond": [true, 1, d.clone()]}),
            bson!({"$cond": [{"$eq": ["$n", 2]}, 1, d.clone()]}),
            bson!({"$ifNull": [1, d.clone()]}),
            bson!({"$and": [false, d.clone()]}),
            bson!({"$map": {"input": [], "in": d.clone()}}),
            bson!({"$map": {"input": "$a", "in": d.clone()}}),
            bson!({"$let": {"vars": {"x": d.clone()}, "in": 1}}),
            bson!({"a": [1, d.clone()]}),
            bson!({"$switch": {"branches": [{"case": true, "then": 1}], "default": d.clone()}}),
            bson!({"$switch": {"branches": [{"case": false, "then": 1}, {"case": d.clone(), "then": 2}]}}),
            bson!({"$switch": {"branches": [{"case": "$n", "then": d.clone()}]}}),
        ] {
            assert!(faults(e.clone()), "{e}");
        }
        for e in [
            bson!({"$switch": {"branches": [{"case": true, "then": 1}, {"case": d.clone(), "then": 2}]}}),
            bson!({"$switch": {"branches": [{"case": false, "then": d.clone()}], "default": 1}}),
            bson!({"$literal": d.clone()}),
            bson!({"$add": ["$n", 1]}),
        ] {
            assert!(!faults(e.clone()), "{e}");
        }
    }

    /// mongod 8.2.11 folds no expression that draws a random number, and
    /// parses `$sampleRate` into one (`parseSampleRate`; RM-538).
    #[test]
    fn a_random_number_is_never_folded() {
        let rand_lt = bson!({"$expr": {"$lt": [{"$rand": {}}, {"$const": 0.5}]}});
        // Nor one that reads metadata, which prints as it was written.
        assert_eq!(
            parsed(bson!({"$expr": {"$gt": [{"$meta": "textScore"}, 0]}})),
            bson!({"$expr": {"$gt": [{"$meta": "textScore"}, {"$const": 0}]}})
        );
        assert_eq!(
            parsed(bson!({"$expr": {"$lt": [{"$rand": {}}, 0.5]}})),
            rand_lt
        );
        assert_eq!(parsed(bson!({"$sampleRate": 0.5})), rand_lt);
        assert_eq!(
            parsed(bson!({"a": 1, "$sampleRate": 0.5})),
            bson!({"$and": [{"a": {"$eq": 1}}, rand_lt.clone()]})
        );
        assert_eq!(
            parsed(bson!({"$sampleRate": 0})),
            bson!({"$alwaysFalse": 1})
        );
        assert_eq!(parsed(bson!({"$sampleRate": 1.0})), bson!({}));
        // A rate the run refuses is left as written.
        assert_eq!(parsed(bson!({"$sampleRate": 2})), bson!({"$sampleRate": 2}));
    }
}
