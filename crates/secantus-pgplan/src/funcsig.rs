//! Built-in function resolution by argument TYPE, as `func_select_candidate`
//! narrows it: a call to a `pg_catalog` function whose known argument types
//! no overload can take (exactly, through an implicit cast, or through a
//! polymorphic parameter) is PostgreSQL's 42883 `function f(types) does not
//! exist` -- where lowering it anyway answered a runtime error, or a value.
//!
//! The overloads (`pg_proc_sigs.tsv`: name, argument types, variadic, number
//! of defaults) and the implicit casts (`pg_implicit_casts.tsv`) were read
//! from PostgreSQL 15.19's catalogs.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

const SIGS: &str = include_str!("pg_proc_sigs.tsv");
const CASTS: &str = include_str!("pg_implicit_casts.tsv");
/// `(type, typcategory, typispreferred)` of every `pg_catalog` type, arrays
/// spelled `elem[]`, read from PostgreSQL 15.19.
const CATEGORIES: &str = include_str!("pg_type_category.tsv");
/// PostgreSQL 15.19's binary operators (`pg_operator`, `oprkind = 'b'`,
/// oids below 16384): name, left type, right type, result type, arrays
/// spelled `elem[]`, and the restriction estimator (`oprrest`, `-` for
/// none; read from 15.20).
const OPERATORS: &str = include_str!("pg_binary_operators.tsv");

struct Sig {
    args: Vec<String>,
    variadic: bool,
    defaults: usize,
    ret: String,
    retset: bool,
}

/// The catalog's name for a type as the planner spells it: `pg_proc` calls
/// the one-byte type `char` (the SQL `character` is `bpchar` there), which
/// is `"char"` everywhere else in this crate.
fn planner_type(t: &str) -> String {
    match t {
        "char" => crate::QUOTED_CHAR.to_string(),
        "char[]" => format!("{}[]", crate::QUOTED_CHAR),
        other => other.to_string(),
    }
}

fn sigs() -> &'static HashMap<String, Vec<Sig>> {
    static S: OnceLock<HashMap<String, Vec<Sig>>> = OnceLock::new();
    S.get_or_init(|| {
        let mut m: HashMap<String, Vec<Sig>> = HashMap::new();
        for l in SIGS.lines() {
            let mut it = l.split('\t');
            let (Some(name), Some(args), Some(v), Some(d), Some(ret), Some(set)) = (
                it.next(),
                it.next(),
                it.next(),
                it.next(),
                it.next(),
                it.next(),
            ) else {
                continue;
            };
            m.entry(name.to_string()).or_default().push(Sig {
                args: if args.is_empty() {
                    Vec::new()
                } else {
                    args.split(',').map(planner_type).collect()
                },
                variadic: v == "1",
                defaults: d.parse().unwrap_or(0),
                ret: planner_type(ret),
                retset: set == "1",
            });
        }
        m
    })
}

fn casts() -> &'static HashSet<(String, String)> {
    static C: OnceLock<HashSet<(String, String)>> = OnceLock::new();
    C.get_or_init(|| {
        CASTS
            .lines()
            .filter_map(|l| {
                let (a, b) = l.split_once('\t')?;
                Some((planner_type(a), planner_type(b)))
            })
            .collect()
    })
}

/// `get_element_type`: the element of a true array type -- one whose
/// `typsubscript` is `array_subscript_handler`, which `int2vector` and
/// `oidvector` are as well as every `elem[]` -- so the polymorphic
/// resolution takes a vector for `anyarray`, its element `int2` / `oid`
/// for `anyelement` (RP-601).
fn array_elem(t: &str) -> Option<&str> {
    t.strip_suffix("[]").or(match t {
        "int2vector" => Some("int2"),
        "oidvector" => Some("oid"),
        _ => None,
    })
}

/// Is `t` a true array type ([`array_elem`])?
fn is_array(t: &str) -> bool {
    array_elem(t).is_some()
}

/// Can an argument of type `arg` (`unknown` for an untyped literal) go
/// where `param` is declared, by an implicit cast?
pub(crate) fn implicitly_accepts(param: &str, arg: &str) -> bool {
    accepts(param, arg)
}

/// Can an argument of type `arg` go where `param` is declared?
fn accepts(param: &str, arg: &str) -> bool {
    if arg.is_empty() || arg == "unknown" || param == arg {
        return true;
    }
    if param == "pg_node_tree" && arg == "text" {
        return true;
    }
    match param {
        "any" | "anyelement" | "anycompatible" => return true,
        "anyarray" | "anycompatiblearray" => return is_array(arg),
        "anynonarray" | "anycompatiblenonarray" => return !is_array(arg),
        // An enum or a range is a user type here; anything not built in
        // is given the benefit of the doubt.
        "anyenum" => return crate::pgtypes::oid_of_name(arg).is_none(),
        "anyrange" | "anymultirange" | "anycompatiblerange" | "anycompatiblemultirange" => {
            return (crate::pgtypes::oid_of_name(arg).is_none() || arg.contains("range"))
                && crate::enum_order::enum_labels(arg).is_none()
        }
        "record" => return crate::pgtypes::oid_of_name(arg).is_none(),
        _ => {}
    }
    // `find_coercion_pathway` looks through a domain to its base type: an
    // argument goes where a domain is declared when it would go where the
    // domain's (innermost) base is (RP-1472: `call p(4)` for `p(x d)`, `d`
    // over `int`).
    if let Some((base, _, _)) = crate::domains::base_type_and_typmod(param) {
        return accepts(&base, arg);
    }
    // An enum has no implicit cast to anything.
    if crate::enum_order::enum_labels(arg).is_some() {
        return false;
    }
    // A type this server does not know built in (a domain, a composite) is
    // not judged.
    let known = |t: &str| crate::pgtypes::oid_of_name(t.trim_end_matches("[]")).is_some();
    if !known(arg) {
        return true;
    }
    if let (Some(pe), Some(ae)) = (param.strip_suffix("[]"), arg.strip_suffix("[]")) {
        return accepts(pe, ae);
    }
    // The string types coerce among themselves.
    let stringish = |t: &str| matches!(t, "text" | "varchar" | "bpchar" | "name");
    if stringish(param) && stringish(arg) {
        return true;
    }
    casts().contains(&(arg.to_string(), param.to_string()))
}

/// How parse analysis resolves a call of a built-in that has an overload
/// with an `oid` parameter ([`oid_call`]).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OidCall {
    /// No overload takes the arguments: 42883.
    Missing,
    /// For each argument, whether it goes to an `oid` parameter.
    Takes(Vec<bool>),
}

/// The overloads of `name` that take `args` (`unknown` for an untyped
/// literal, `""` for an argument whose type is not known here), narrowed by
/// `func_select_candidate` when every type is known; an argument goes to an
/// `oid` parameter when it does in each overload left (RP-1319). `None` for
/// a function with no `oid` parameter. Unlike [`resolves`] this judges the
/// catalog functions too.
pub(crate) fn oid_call(name: &str, args: &[String]) -> Option<OidCall> {
    let overloads = sigs().get(name)?;
    if !overloads.iter().any(|s| s.args.iter().any(|a| a == "oid")) {
        return None;
    }
    let mut cands: Vec<&Sig> = overloads.iter().filter(|s| sig_accepts(s, args)).collect();
    if cands.is_empty() {
        return Some(OidCall::Missing);
    }
    if cands.len() > 1 && args.iter().all(|a| !a.is_empty()) && cands.iter().all(|s| !s.variadic) {
        let lists: Vec<&[String]> = cands.iter().map(|s| &s.args[..args.len()]).collect();
        if let Some(keep) = narrow_candidates(&lists, args) {
            cands = keep.into_iter().map(|i| cands[i]).collect();
        }
    }
    Some(OidCall::Takes(
        (0..args.len())
            .map(|i| cands.iter().all(|s| param_at(s, i) == Some("oid")))
            .collect(),
    ))
}

/// `Some(false)` when `name` is a built-in and no overload takes `args`
/// (their types as the planner knows them, `""` for unknown); `None` when
/// `name` is not a built-in this table has.
pub(crate) fn resolves(name: &str, args: &[String]) -> Option<bool> {
    // The catalog readers take this server's catalog columns, whose types
    // approximate PostgreSQL's (a `pg_node_tree` is text here): not judged.
    if crate::scalar::is_catalog_reader(name) || name.starts_with("pg_") {
        return None;
    }
    let overloads = sigs().get(name)?;
    Some(overloads.iter().any(|s| sig_accepts(s, args)))
}

/// The type a call returns: the overload `func_select_candidate` picks, or
/// else the one concrete (non-polymorphic, non-set) type every overload
/// that takes `args` returns.
pub(crate) fn result_type(name: &str, args: &[String]) -> Option<String> {
    if let Some(t) = selected_result_type(name, args) {
        return Some(t);
    }
    let overloads = sigs().get(name)?;
    let mut out: Option<&str> = None;
    for s in overloads.iter().filter(|s| sig_accepts(s, args)) {
        if s.retset
            || s.ret.starts_with("any")
            || matches!(
                s.ret.as_str(),
                "record" | "void" | "internal" | "trigger" | "unknown"
            )
        {
            return None;
        }
        match out {
            None => out = Some(&s.ret),
            Some(o) if o == s.ret => {}
            Some(_) => return None,
        }
    }
    out.map(str::to_string)
}

fn categories() -> &'static HashMap<String, (char, bool)> {
    static C: OnceLock<HashMap<String, (char, bool)>> = OnceLock::new();
    C.get_or_init(|| {
        CATEGORIES
            .lines()
            .filter_map(|l| {
                let mut it = l.split('\t');
                let name = it.next()?;
                let cat = it.next()?.chars().next()?;
                let preferred = it.next()? == "1";
                Some((planner_type(name), (cat, preferred)))
            })
            .collect()
    })
}

fn binary_operators() -> &'static HashMap<String, Vec<(String, String)>> {
    static O: OnceLock<HashMap<String, Vec<(String, String)>>> = OnceLock::new();
    O.get_or_init(|| {
        let mut m: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for l in OPERATORS.lines() {
            let mut it = l.split('\t');
            let (Some(name), Some(left), Some(right)) = (it.next(), it.next(), it.next()) else {
                continue;
            };
            m.entry(name.to_string())
                .or_default()
                .push((planner_type(left), planner_type(right)));
        }
        m
    })
}

/// One `pg_operator` row of a binary operator: its left, right and result
/// types, by the catalogue's names.
pub(crate) type OperatorRow = (String, String, String);

/// Every built-in binary operator named `op`, as PostgreSQL 15's
/// `pg_operator` has it (`bool`, `tsvector`, `anynonarray`).
pub(crate) fn binary_operator_rows(op: &str) -> &'static [OperatorRow] {
    static O: OnceLock<HashMap<String, Vec<OperatorRow>>> = OnceLock::new();
    O.get_or_init(|| {
        let mut m: HashMap<String, Vec<OperatorRow>> = HashMap::new();
        for l in OPERATORS.lines() {
            let mut it = l.split('\t');
            let (Some(name), Some(left), Some(right), Some(result)) =
                (it.next(), it.next(), it.next(), it.next())
            else {
                continue;
            };
            m.entry(name.to_string()).or_default().push((
                left.to_string(),
                right.to_string(),
                result.to_string(),
            ));
        }
        m
    })
    .get(op)
    .map_or(&[], Vec::as_slice)
}

/// `Some(false)` when no built-in binary operator `op` takes a left operand
/// of type `l` and a right one of type `r` -- exactly, through an implicit
/// cast or through a polymorphic parameter -- which is PostgreSQL's 42883
/// `operator does not exist`. `None` when either type is not a built-in
/// this table knows (a domain, an enum, an extension type, `unknown`) or
/// `op` is not a built-in operator: those are not judged.
pub(crate) fn operator_resolves(op: &str, l: &str, r: &str) -> Option<bool> {
    let cats = categories();
    if l == "unknown" || r == "unknown" || !cats.contains_key(l) || !cats.contains_key(r) {
        return None;
    }
    // pg_trgm's operators over strings that share a built-in's name.
    let string = |t: &str| cats.get(t).is_some_and(|(c, _)| *c == 'S');
    if matches!(op, "%" | "<->") && string(l) && string(r) && crate::extension_visible("pg_trgm") {
        return Some(true);
    }
    let cands = binary_operators().get(op)?;
    Some(cands.iter().any(|(a, b)| accepts(a, l) && accepts(b, r)))
}

/// Is `l op r` over two known built-in types AMBIGUOUS -- PostgreSQL's
/// 42725 `operator is not unique`? `oper_select_candidate` narrows the
/// operators that take the operands (exactly or by implicit cast) as
/// `func_select_candidate` narrows functions: most exact matches, then most
/// exact-or-preferred matches; more than one left is ambiguous (`macaddr =
/// macaddr8`, each castable to the other, measured on 15.19). Not judged
/// (false) for arrays, `unknown`, or a polymorphic candidate.
pub(crate) fn operator_ambiguous(op: &str, l: &str, r: &str) -> bool {
    let cats = categories();
    if l == "unknown"
        || r == "unknown"
        || l.ends_with("[]")
        || r.ends_with("[]")
        || !cats.contains_key(l)
        || !cats.contains_key(r)
    {
        return false;
    }
    let Some(all) = binary_operators().get(op) else {
        return false;
    };
    let mut cands: Vec<&(String, String)> = all
        .iter()
        .filter(|(a, b)| accepts(a, l) && accepts(b, r))
        .collect();
    let args = [l, r];
    let params = |c: &(String, String)| [c.0.clone(), c.1.clone()];
    if cands.len() < 2
        || cands.iter().any(|c| *c.0 == *l && *c.1 == *r)
        || cands.iter().flat_map(|c| params(c)).any(|p| {
            p.starts_with("any") || matches!(p.as_str(), "record" | "internal" | "cstring")
        })
    {
        return false;
    }
    let keep_best = |cands: &mut Vec<&(String, String)>, score: &dyn Fn(&str, &str) -> bool| {
        let count = |c: &&(String, String)| {
            params(c)
                .iter()
                .zip(args)
                .filter(|(p, a)| score(p, a))
                .count()
        };
        let best = cands.iter().map(count).max().unwrap_or(0);
        cands.retain(|c| count(c) == best);
    };
    keep_best(&mut cands, &|p, a| p == a);
    keep_best(&mut cands, &|p, a| {
        p == a
            || matches!(
                (cats.get(p), cats.get(a)),
                (Some((pc, true)), Some((ac, _))) if pc == ac
            )
    });
    cands.len() > 1
}

/// The type an UNKNOWN operand of the built-in binary operator `op` takes
/// beside an operand of type `known` (on the left when `known_left`), as
/// `oper` resolves it: `binary_oper_exact` first assumes the unknown input
/// is of the other's type, and only where `op(known, known)` exists; else
/// `oper_select_candidate` keeps the candidates the known operand fits,
/// the most exact then the most preferred on its side, and where several
/// remain the unknown position prefers the string category. `'int ' || 1`
/// is `anytextcat`'s text, `'{}'::json #>> $1` is text[]. `None` when the
/// type, the operator or the choice is not one this table can judge.
pub(crate) fn unknown_operand_type(op: &str, known: &str, known_left: bool) -> Option<String> {
    match unknown_operand(op, known, known_left) {
        UnknownOperand::Type(t) => Some(t),
        _ => None,
    }
}

/// What `oper` makes of an operator with one operand of type `unknown`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UnknownOperand {
    /// The type the unknown operand is coerced to.
    Type(String),
    /// No operator takes the known operand: 42883.
    Missing,
    /// Several do, and none is chosen: 42725.
    Ambiguous,
    /// Not one this table can judge.
    Unjudged,
}

/// [`unknown_operand_type`], and why there is none.
pub(crate) fn unknown_operand(op: &str, known: &str, known_left: bool) -> UnknownOperand {
    let cats = categories();
    let written = known;
    let known = crate::pgtypes::oid_of_name(known)
        .and_then(crate::pgtypes::type_name_of_oid)
        .map(|t| planner_type(&t))
        .unwrap_or_else(|| planner_type(known));
    if known == "unknown" || !cats.contains_key(&known) {
        return UnknownOperand::Unjudged;
    }
    let Some(all) = binary_operators().get(op) else {
        return UnknownOperand::Unjudged;
    };
    if all.iter().any(|(a, b)| *a == known && *b == known) {
        return UnknownOperand::Type(written.to_string());
    }
    let sides = |c: &(String, String)| -> (String, String) {
        if known_left {
            c.clone()
        } else {
            (c.1.clone(), c.0.clone())
        }
    };
    let mut cands: Vec<(String, String)> = all
        .iter()
        .map(sides)
        .filter(|(k, _)| accepts(k, &known))
        .collect();
    if cands.is_empty() {
        return UnknownOperand::Missing;
    }
    let polymorphic =
        |u: &str| u.starts_with("any") || matches!(u, "record" | "internal" | "cstring");
    // A polymorphic candidate this does not judge can be the one chosen.
    let judged = !cands.iter().any(|(k, u)| polymorphic(k) || polymorphic(u));
    let best = |cands: &mut Vec<(String, String)>, score: &dyn Fn(&str) -> bool| {
        if cands.iter().any(|(k, _)| score(k)) {
            cands.retain(|(k, _)| score(k));
        }
    };
    best(&mut cands, &|k| k == known);
    let known_cat = cats.get(&known).map(|c| c.0);
    best(&mut cands, &|k| {
        k == known || matches!(cats.get(k), Some((c, true)) if Some(*c) == known_cat)
    });
    if cands.len() > 1 {
        let string = |u: &str| matches!(cats.get(u), Some(('S', _)));
        if cands.iter().any(|(_, u)| string(u)) {
            cands.retain(|(_, u)| string(u));
            if cands.len() > 1 {
                cands.retain(|(_, u)| matches!(cats.get(u.as_str()), Some(('S', true))));
            }
        } else if let Some(category) = cats.get(&cands[0].1).map(|c| c.0) {
            // All of one category: the preferred type of it, where one takes it.
            let same = |u: &str| cats.get(u).is_some_and(|c| c.0 == category);
            let preferred = |u: &str| matches!(cats.get(u), Some((_, true)));
            if cands.iter().all(|(_, u)| same(u)) && cands.iter().any(|(_, u)| preferred(u)) {
                cands.retain(|(_, u)| preferred(u));
            }
        }
    }
    match cands.as_slice() {
        [(_, u)] if !polymorphic(u) => UnknownOperand::Type(u.clone()),
        // Last, the unknown is taken to be of the known operand's type.
        [_, _, ..] if judged => {
            let mut takes = cands.iter().filter(|(_, u)| accepts(u, &known));
            match (takes.next(), takes.next()) {
                (Some((_, u)), None) => UnknownOperand::Type(u.clone()),
                _ => UnknownOperand::Ambiguous,
            }
        }
        _ => UnknownOperand::Unjudged,
    }
}

/// The LEFT input type of the binary operator `op` that PostgreSQL resolves
/// for `l op r` ([`operator_inputs`]). NULLIF takes this type (RP-076):
/// `int4 = numeric` resolves to `numeric = numeric`, so `nullif(53,
/// 80::numeric)` is numeric, while `int2 = int8` is the cross-type
/// `int28eq` and keeps `int2`.
pub(crate) fn operator_left_input(op: &str, l: &str, r: &str) -> Option<String> {
    operator_inputs(op, l, r).map(|(l, _)| l)
}

/// The input types of the binary operator `op` that PostgreSQL resolves
/// for `l op r` (`oper_select_candidate`): `(l, r)` themselves when an
/// operator takes them exactly, otherwise the one candidate left after
/// keeping the most exact matches, then the most exact-or-preferred ones;
/// an operand of another type is coerced to its input. `None` when the
/// types are not both known built-ins or no single candidate remains.
pub(crate) fn operator_inputs(op: &str, l: &str, r: &str) -> Option<(String, String)> {
    let cats = categories();
    if l == "unknown"
        || r == "unknown"
        || l.ends_with("[]")
        || r.ends_with("[]")
        || !cats.contains_key(l)
        || !cats.contains_key(r)
    {
        return None;
    }
    let all = binary_operators().get(op)?;
    if all.iter().any(|(a, b)| a == l && b == r) {
        return Some((l.to_string(), r.to_string()));
    }
    let mut cands: Vec<&(String, String)> = all
        .iter()
        .filter(|(a, b)| accepts(a, l) && accepts(b, r))
        .collect();
    if cands.iter().any(|c| {
        [&c.0, &c.1].iter().any(|p| {
            p.starts_with("any") || matches!(p.as_str(), "record" | "internal" | "cstring")
        })
    }) {
        return None;
    }
    let args = [l, r];
    let keep_best = |cands: &mut Vec<&(String, String)>, score: &dyn Fn(&str, &str) -> bool| {
        let count = |c: &&(String, String)| {
            [c.0.as_str(), c.1.as_str()]
                .iter()
                .zip(args)
                .filter(|(p, a)| score(p, a))
                .count()
        };
        let best = cands.iter().map(count).max().unwrap_or(0);
        cands.retain(|c| count(c) == best);
    };
    keep_best(&mut cands, &|p, a| p == a);
    keep_best(&mut cands, &|p, a| {
        p == a
            || matches!(
                (cats.get(p), cats.get(a)),
                (Some((pc, true)), Some((ac, _))) if pc == ac
            )
    });
    match cands.as_slice() {
        [one] => Some((*one).clone()),
        _ => None,
    }
}

/// Has built-in type `t` (as the planner spells it) a `||` of its own,
/// `t || t` (`bytea`, `varbit`, `tsvector`, `tsquery`, `jsonb`)? An untyped
/// literal beside it is of its type (`binary_oper_exact`), so `t ||
/// 'x'` is that operator, not `anytextcat` (RP-1390).
pub(crate) fn has_own_concat(t: &str) -> bool {
    binary_operators()
        .get("||")
        .is_some_and(|all| all.iter().any(|(l, r)| l == t && r == t))
}

/// `pg_type.typcategory` and `typispreferred` of a built-in type, by oid.
pub fn category_preferred_of_oid(oid: i64) -> Option<(char, bool)> {
    let name = crate::pgtypes::type_name_of_oid(oid)?;
    categories().get(&planner_type(&name)).copied()
}

/// `pg_type.typcategory` of a built-in type, by oid.
pub(crate) fn category_of_oid(oid: i64) -> Option<char> {
    let name = crate::pgtypes::name_of_oid(oid)?;
    categories().get(&planner_type(name)).map(|c| c.0)
}

/// The declared type of argument `i` under overload `s` (a variadic's
/// element past its fixed arguments).
fn param_at(s: &Sig, i: usize) -> Option<&str> {
    let fixed = if s.variadic {
        s.args.len().saturating_sub(1)
    } else {
        s.args.len()
    };
    if i < fixed || !s.variadic {
        return s.args.get(i).map(String::as_str);
    }
    let v = s.args.last().map(String::as_str).unwrap_or("any");
    Some(if v == "any" {
        "any"
    } else {
        v.strip_suffix("[]").unwrap_or(v)
    })
}

/// PostgreSQL's `func_select_candidate` over the overloads that take `args`:
/// an exact match wins; otherwise keep those with the most EXACT matches,
/// then those with the most positions where the parameter is exact or the
/// PREFERRED type of the argument's category (`round(int4)` is the `float8`
/// one, not the `numeric` one). `Some(survivors)` -- one is the winner, more
/// is ambiguous (42725) -- and `None` where PostgreSQL's rules are not fully
/// modelled here: an argument that is not a known built-in type, or a
/// candidate with a polymorphic parameter.
fn select_candidates<'a>(name: &str, args: &[String]) -> Option<Vec<&'a Sig>> {
    if args.is_empty() {
        return None;
    }
    let cats = categories();
    if args
        .iter()
        .any(|a| !cats.contains_key(a.as_str()) || a == "unknown")
    {
        return None;
    }
    let overloads = sigs().get(name)?;
    let mut cands: Vec<&Sig> = overloads.iter().filter(|s| sig_accepts(s, args)).collect();
    if cands.is_empty() {
        return None;
    }
    let params = |s: &Sig| -> Vec<String> {
        (0..args.len())
            .map(|i| param_at(s, i).unwrap_or("any").to_string())
            .collect()
    };
    if cands
        .iter()
        .flat_map(|s| params(s))
        .any(|p| p.starts_with("any") || matches!(p.as_str(), "record" | "internal" | "cstring"))
    {
        return None;
    }
    if let Some(exact) = cands
        .iter()
        .find(|s| params(s).iter().zip(args).all(|(p, a)| p == a))
    {
        return Some(vec![*exact]);
    }
    let keep_best = |cands: &mut Vec<&Sig>, score: &dyn Fn(&str, &str) -> bool| {
        let count = |s: &&Sig| {
            params(s)
                .iter()
                .zip(args)
                .filter(|(p, a)| score(p, a))
                .count()
        };
        let best = cands.iter().map(count).max().unwrap_or(0);
        cands.retain(|s| count(s) == best);
    };
    keep_best(&mut cands, &|p, a| p == a);
    keep_best(&mut cands, &|p, a| {
        p == a
            || matches!(
                (cats.get(p), cats.get(a)),
                (Some((pc, true)), Some((ac, _))) if pc == ac
            )
    });
    Some(cands)
}

/// The declared argument types of the overload `func_select_candidate`
/// picks when some arguments are untyped literals (`unknown`), for printing
/// the analysed call (`to_char(d, 'YYYY')` over a date resolves to
/// `to_char(timestamptz, text)`). Typed positions are narrowed as
/// [`select_candidates`] does; then each unknown position takes the string
/// category if any candidate offers it there, else the one category every
/// candidate agrees on, keeping a preferred type where one is offered.
/// The declared types of an `n`-argument call of a function whose one
/// variadic overload ends in `"any"` (`concat`, `concat_ws`, `format`): the
/// fixed parameters' types, then `any` for each variadic argument. `None`
/// for any other function.
pub(crate) fn variadic_any_args(name: &str, n: usize) -> Option<Vec<String>> {
    let mut candidates = sigs()
        .get(name)?
        .iter()
        .filter(|s| s.variadic && s.args.last().is_some_and(|a| a == "any"));
    let s = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    let fixed = s.args.len() - 1;
    if n < fixed {
        return None;
    }
    Some(
        (0..n)
            .map(|i| {
                if i < fixed {
                    s.args[i].clone()
                } else {
                    "any".into()
                }
            })
            .collect(),
    )
}

/// `None` unless exactly one non-variadic, non-polymorphic overload is left.
/// The concrete parameter types of the one polymorphic overload a call of
/// constants reaches, the polymorphic ones fixed by its typed arguments
/// (`enforce_generic_type_consistency`): `array_append('{1}', 2)` reads its
/// literal as `int4[]`. With no typed argument, the `anycompatible` family
/// reads every literal as `text` (`array_cat('{1}', '{2}')` is `text[]`).
/// Only the element / array / non-array families; `None` when typed
/// arguments disagree, which needs PostgreSQL's common-type rules.
pub(crate) fn polymorphic_args(name: &str, args: &[String]) -> Option<Vec<String>> {
    if args.is_empty() {
        return None;
    }
    let cats = categories();
    if args
        .iter()
        .any(|a| a != "unknown" && !cats.contains_key(a.as_str()))
    {
        return None;
    }
    let overloads = sigs().get(name)?;
    let cands: Vec<&Sig> = overloads
        .iter()
        .filter(|s| !s.variadic && s.args.len() == args.len() && sig_accepts(s, args))
        .collect();
    let [only] = cands.as_slice() else {
        return None;
    };
    let scalar = |p: &str| {
        matches!(
            p,
            "anyelement" | "anynonarray" | "anycompatible" | "anycompatiblenonarray"
        )
    };
    let array = |p: &str| matches!(p, "anyarray" | "anycompatiblearray");
    if only
        .args
        .iter()
        .any(|p| p.starts_with("any") && p != "any" && !scalar(p) && !array(p))
    {
        return None;
    }
    let mut element: Option<String> = None;
    for (p, a) in only.args.iter().zip(args) {
        if a == "unknown" {
            continue;
        }
        let e = if array(p) {
            array_elem(a)?.to_string()
        } else if scalar(p) {
            a.clone()
        } else {
            continue;
        };
        match &element {
            Some(have) if *have != e => return None,
            _ => element = Some(e),
        }
    }
    let compatible = only.args.iter().any(|p| p.starts_with("anycompatible"));
    let element = match element {
        Some(e) => e,
        None if compatible => "text".to_string(),
        None => return None,
    };
    if !only.args.iter().any(|p| scalar(p) || array(p)) {
        return None;
    }
    Some(
        only.args
            .iter()
            .map(|p| {
                if array(p) {
                    format!("{element}[]")
                } else if scalar(p) {
                    element.clone()
                } else {
                    p.clone()
                }
            })
            .collect(),
    )
}

pub(crate) fn resolved_args(name: &str, args: &[String]) -> Option<Vec<String>> {
    resolved_sig(name, args).map(|s| s.args.clone())
}

/// The concrete, non-set result type of [`resolved_args`]'s overload.
pub(crate) fn resolved_result_type(name: &str, args: &[String]) -> Option<String> {
    let s = resolved_sig(name, args)?;
    if s.retset
        || s.ret.starts_with("any")
        || matches!(s.ret.as_str(), "record" | "internal" | "void" | "trigger")
    {
        return None;
    }
    Some(s.ret.clone())
}

fn resolved_sig(name: &str, args: &[String]) -> Option<&'static Sig> {
    unknown_resolution(name, args)?.ok()
}

/// A call with untyped arguments that `func_select_candidate` cannot
/// settle: several overloads remain, or the unknown positions' categories
/// conflict. PostgreSQL's 42725 `function f(unknown) is not unique`.
/// PostgreSQL's 42804 `could not determine polymorphic type because input
/// has type unknown`: the one overload a call of constants can reach takes a
/// polymorphic parameter (`anyarray`, `anyelement`, ..., not the
/// `anycompatible` family) and every argument
/// in such a position is an untyped literal, so nothing fixes the type
/// (`array_length('{1,2,3}', 1)`, measured on 15.19).
pub(crate) fn unknown_polymorphic(name: &str, args: &[String]) -> bool {
    if args.is_empty() {
        return false;
    }
    let cats = categories();
    if args
        .iter()
        .any(|a| a != "unknown" && !cats.contains_key(a.as_str()))
    {
        return false;
    }
    let Some(overloads) = sigs().get(name) else {
        return false;
    };
    let cands: Vec<&Sig> = overloads
        .iter()
        .filter(|s| !s.variadic && s.args.len() == args.len() && sig_accepts(s, args))
        .collect();
    let [only] = cands.as_slice() else {
        return false;
    };
    // The `anycompatible` family reads an untyped literal as `text`
    // instead (`array_cat('{1}', '{2}')` is `{1,2}`); `any` is no
    // polymorphic type at all.
    let polymorphic =
        |p: &str| p.starts_with("any") && p != "any" && !p.starts_with("anycompatible");
    let positions: Vec<usize> = only
        .args
        .iter()
        .enumerate()
        .filter(|(_, p)| polymorphic(p))
        .map(|(i, _)| i)
        .collect();
    !positions.is_empty() && positions.iter().all(|&i| args[i] == "unknown")
}

pub(crate) fn unknown_ambiguous(name: &str, args: &[String]) -> bool {
    matches!(unknown_resolution(name, args), Some(Err(())))
}

/// `resolved_sig`'s work: `Some(Ok)` one overload, `Some(Err)` ambiguous,
/// `None` when the rules here do not decide (no candidate, a polymorphic or
/// internal parameter, a type with no category).
fn unknown_resolution(
    name: &str,
    args: &[String],
) -> Option<std::result::Result<&'static Sig, ()>> {
    if args.is_empty() {
        return None;
    }
    let cats = categories();
    if args
        .iter()
        .any(|a| a != "unknown" && !cats.contains_key(a.as_str()))
    {
        return None;
    }
    let overloads = sigs().get(name)?;
    let cands: Vec<&Sig> = overloads
        .iter()
        .filter(|s| !s.variadic && s.args.len() == args.len() && sig_accepts(s, args))
        .collect();
    // A polymorphic candidate is judged only when every argument is
    // untyped: its parameters' category is the pseudo-types' `P`, so
    // `unnest('{1,2}')` (anyarray, anymultirange, tsvector) has candidates
    // of two categories and is 42725, and `upper('x')` (text, anyrange,
    // anymultirange) keeps the string category's `upper(text)` alone
    // (RP-1535). A polymorphic one left standing would need the
    // polymorphic rules, not modelled here.
    let polymorphic = cands
        .iter()
        .flat_map(|s| s.args.iter())
        .any(|p| p.starts_with("any") || matches!(p.as_str(), "record" | "internal" | "cstring"));
    if polymorphic && !args.iter().all(|a| a == "unknown") {
        return None;
    }
    let lists: Vec<&[String]> = cands.iter().map(|s| s.args.as_slice()).collect();
    let cands: Vec<&Sig> = narrow_candidates(&lists, args)?
        .into_iter()
        .map(|i| cands[i])
        .collect();
    match cands.as_slice() {
        [_, _, ..] => Some(Err(())),
        [s] if s.args.iter().any(|p| {
            p.starts_with("any") || matches!(p.as_str(), "record" | "internal" | "cstring")
        }) =>
        {
            None
        }
        [s] => Some(Ok(*s)),
        [] => None,
    }
}

/// `func_select_candidate`'s narrowing of the candidates that all take
/// `args` (each list as long as `args`, `unknown` for an untyped literal):
/// the indices into `lists` that survive -- one is the winner, more is
/// ambiguous. `None` where a parameter's type has no category here.
fn narrow_candidates(lists: &[&[String]], args: &[String]) -> Option<Vec<usize>> {
    // `func_select_candidate` reduces a domain argument to its base type,
    // and a domain parameter has its base type's category and is never
    // preferred (`DefineDomain`): `call p('4')` over `p(d)` and `p(int8)`,
    // `d` over `int`, is 42725 (RP-1472).
    let args: Vec<String> = args
        .iter()
        .map(|a| crate::domains::base_type_and_typmod(a).map_or_else(|| a.clone(), |b| b.0))
        .collect();
    let args = args.as_slice();
    let table = categories();
    let cat = |t: &str| -> Option<(char, bool)> {
        table.get(t).copied().or_else(|| {
            let (base, _, _) = crate::domains::base_type_and_typmod(t)?;
            table.get(&base).map(|&(c, _)| (c, false))
        })
    };
    let mut cands: Vec<usize> = (0..lists.len()).collect();
    let keep_best = |cands: &mut Vec<usize>, score: &dyn Fn(&str, &str) -> bool| {
        let count = |s: &usize| {
            lists[*s]
                .iter()
                .zip(args)
                .filter(|(p, a)| *a != "unknown" && score(p, a))
                .count()
        };
        let best = cands.iter().map(count).max().unwrap_or(0);
        cands.retain(|s| count(s) == best);
    };
    keep_best(&mut cands, &|p, a| p == a);
    keep_best(&mut cands, &|p, a| {
        p == a
            || matches!(
                (cat(p), cat(a)),
                (Some((pc, true)), Some((ac, _))) if pc == ac
            )
    });
    // The unknown positions, as `func_select_candidate` takes them: a
    // category for EACH position over all the remaining candidates (a
    // string category wins a conflict, any other conflict leaves the
    // unknowns unresolved), and only then the candidates that agree at
    // every position -- kept if any do. Deciding one position at a time
    // let `ts_headline('english', 'a b c', 'b')` settle on one overload
    // where PostgreSQL 15 finds none agreeing at all three (42725).
    if cands.len() > 1 {
        let mut slots: Vec<(usize, char, bool)> = Vec::new();
        let mut resolved = true;
        for (i, a) in args.iter().enumerate() {
            if a != "unknown" {
                continue;
            }
            let mut slot: Option<(char, bool)> = None;
            let mut conflict = false;
            for s in &cands {
                let (c, p) = cat(lists[*s][i].as_str())?;
                match slot {
                    None => slot = Some((c, p)),
                    Some((sc, sp)) if sc == c => slot = Some((sc, sp || p)),
                    Some(_) if c == 'S' => slot = Some((c, p)),
                    Some(_) => conflict = true,
                }
            }
            let (c, p) = slot?;
            if conflict && c != 'S' {
                resolved = false;
                break;
            }
            slots.push((i, c, p));
        }
        if resolved {
            let keep: Vec<usize> = cands
                .iter()
                .copied()
                .filter(|s| {
                    slots.iter().all(|&(i, c, p)| {
                        cat(lists[*s][i].as_str()).is_some_and(|(sc, sp)| sc == c && (!p || sp))
                    })
                })
                .collect();
            if !keep.is_empty() {
                cands = keep;
            }
        }
    }
    // Last gasp: the known arguments all of one type, with the unknowns
    // taken as that type, may leave exactly one candidate.
    if cands.len() > 1 {
        let mut known = args.iter().filter(|a| *a != "unknown");
        if let Some(first) = known.next() {
            if known.all(|k| k == first) {
                let as_known: Vec<String> = args.iter().map(|_| first.clone()).collect();
                let fits: Vec<usize> = cands
                    .iter()
                    .copied()
                    .filter(|s| lists[*s].iter().zip(&as_known).all(|(p, a)| accepts(p, a)))
                    .collect();
                if let [one] = fits.as_slice() {
                    cands = vec![*one];
                }
            }
        }
    }
    Some(cands)
}

/// What [`select_routine`] makes of a call's candidates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineChoice {
    /// The candidate at this index.
    One(usize),
    /// None takes the arguments: 42883.
    None,
    /// More than one is equally good: 42725.
    Ambiguous,
    /// A type with no category here (a user type) leaves the rules
    /// undecided.
    Undecided,
}

/// `func_get_detail`'s choice among a user routine's candidates, each the
/// parameter types in the order of the call's arguments (`args`, `unknown`
/// for an untyped literal): the one exact match; else the only one every
/// argument can be implicitly coerced to (`func_match_argtypes`); else
/// `func_select_candidate`'s narrowing.
pub fn select_routine(cands: &[Vec<String>], args: &[String]) -> RoutineChoice {
    let fits_with = |c: &[String], ok: &dyn Fn(&str, &str) -> bool| {
        c.len() == args.len() && c.iter().zip(args).all(|(p, a)| ok(p, a))
    };
    if let Some(i) = cands
        .iter()
        .position(|c| fits_with(c, &|p, a| a != "unknown" && p == a))
    {
        return RoutineChoice::One(i);
    }
    let fits: Vec<usize> = (0..cands.len())
        .filter(|&i| fits_with(&cands[i], &accepts))
        .collect();
    match fits.as_slice() {
        [] => return RoutineChoice::None,
        [one] => return RoutineChoice::One(*one),
        _ => {}
    }
    let lists: Vec<&[String]> = fits.iter().map(|&i| cands[i].as_slice()).collect();
    match narrow_candidates(&lists, args).as_deref() {
        Some([one]) => RoutineChoice::One(fits[*one]),
        Some(_) => RoutineChoice::Ambiguous,
        None => RoutineChoice::Undecided,
    }
}

/// Whether some overload of `name` declares exactly `args` (so a call
/// prints with no casts).
/// The argument types of each `pg_catalog` overload of `name`: the
/// candidates `LookupFuncWithArgs` finds among the built-ins.
pub fn builtin_overloads(name: &str) -> Vec<Vec<String>> {
    sigs()
        .get(name)
        .map(|o| o.iter().map(|s| s.args.clone()).collect())
        .unwrap_or_default()
}

/// Is `name` a built-in function (any overload)?
pub(crate) fn has_name(name: &str) -> bool {
    sigs().contains_key(name)
}

pub(crate) fn has_exact(name: &str, args: &[String]) -> bool {
    sigs().get(name).is_some_and(|o| {
        o.iter().any(|s| {
            !s.variadic
                && s.args.len() == args.len()
                && s.args.iter().zip(args).all(|(p, a)| p == a)
        })
    })
}

/// Does a built-in overload of `name` win a call of `args` over a user
/// function of that name with `user` parameters? PostgreSQL considers both
/// (`func_select_candidate`): the candidate with more exact matches among
/// the known arguments wins, then the one with more string parameters for
/// the unknown literals, and on a tie the earlier schema on the path
/// (`catalog_first`: `pg_catalog` unless the path puts the user
/// function's schema before it). A user function that cannot take the
/// arguments never wins; one the built-ins cannot take always does.
pub(crate) fn builtin_beats(
    name: &str,
    args: &[String],
    user: &[String],
    catalog_first: bool,
) -> bool {
    let Some(overloads) = sigs().get(name) else {
        return false;
    };
    let fitting: Vec<&Sig> = overloads.iter().filter(|s| sig_accepts(s, args)).collect();
    if fitting.is_empty() {
        return false;
    }
    if user.len() != args.len() || !user.iter().zip(args).all(|(p, a)| accepts(p, a)) {
        return true;
    }
    let unknown = |a: &str| a.is_empty() || a == "unknown";
    let exact = |params: &[String]| {
        params
            .iter()
            .zip(args)
            .filter(|(p, a)| !unknown(a) && p == a)
            .count()
    };
    let stringy = |params: &[String]| {
        params
            .iter()
            .zip(args)
            .filter(|(p, a)| {
                unknown(a) && matches!(p.as_str(), "text" | "varchar" | "bpchar" | "name")
            })
            .count()
    };
    let best =
        |f: &dyn Fn(&[String]) -> usize| fitting.iter().map(|s| f(&s.args)).max().unwrap_or(0);
    let (b, u) = (best(&exact), exact(user));
    if b != u {
        return b > u;
    }
    let (bs, us) = (best(&stringy), stringy(user));
    if bs != us {
        return bs > us;
    }
    catalog_first
}

/// The result type of a session or catalog reader (`current_setting`,
/// `current_database`, ...) whose arguments' types are not known, read
/// from PG 15's `pg_proc` when every overload of that arity returns the
/// same concrete type, so no choice between them can change it (RP-342:
/// `current_setting(...) <> ''` resolves `text <> text`). The other `pg_`
/// functions are read the same way (`pg_sequence_last_value` is `int8`,
/// RP-798).
pub(crate) fn session_reader_result_type(name: &str, arity: usize) -> Option<String> {
    if !crate::scalar::is_catalog_reader(name) && !name.starts_with("pg_") {
        return None;
    }
    let mut rets = sigs()
        .get(name)?
        .iter()
        .filter(|s| !s.variadic && s.args.len() == arity)
        .map(|s| (s.ret.as_str(), s.retset));
    let (ret, retset) = rets.next()?;
    if retset
        || ret.starts_with("any")
        || matches!(ret, "record" | "void" | "internal" | "trigger" | "unknown")
        || rets.any(|r| r != (ret, retset))
    {
        return None;
    }
    Some(ret.to_string())
}

/// Several overloads take `args` equally well: 42725 `is not unique`.
pub(crate) fn ambiguous(name: &str, args: &[String]) -> bool {
    select_candidates(name, args).is_some_and(|c| c.len() > 1)
}

/// The concrete, non-set return type of the one overload
/// `func_select_candidate` picks for `args`.
pub(crate) fn selected_result_type(name: &str, args: &[String]) -> Option<String> {
    match select_candidates(name, args)?.as_slice() {
        [s] if !s.retset
            && !s.ret.starts_with("any")
            && !matches!(
                s.ret.as_str(),
                "record" | "void" | "internal" | "trigger" | "unknown"
            ) =>
        {
            Some(s.ret.clone())
        }
        _ => None,
    }
}

/// The declared parameter types and the result type of the one overload
/// a call of `name` over `args` resolves to (`unknown` for an untyped
/// literal): [`select_candidates`]' pick when every argument is typed,
/// else `func_select_candidate`'s reading of the unknown positions. `None`
/// for a variadic, polymorphic or set-returning overload, or when the
/// choice is not settled here (RP-423: the overload whose `procost` a
/// scan's qual is charged).
pub(crate) fn call_overload(name: &str, args: &[String]) -> Option<(Vec<String>, String)> {
    let s: &Sig = if args.iter().any(|a| a == "unknown") {
        resolved_sig(name, args)?
    } else {
        match select_candidates(name, args)?.as_slice() {
            [s] => s,
            _ => return None,
        }
    };
    if s.variadic
        || s.retset
        || s.ret.starts_with("any")
        || s.args.iter().any(|p| {
            p.starts_with("any") || matches!(p.as_str(), "record" | "internal" | "cstring")
        })
        || matches!(
            s.ret.as_str(),
            "record" | "void" | "internal" | "trigger" | "unknown"
        )
    {
        return None;
    }
    Some((s.args.clone(), s.ret.clone()))
}

/// The result type of a call with no arguments, where exactly one
/// overload takes none and returns one concrete, non-set type
/// (`getdatabaseencoding()` is `name`).
pub(crate) fn zero_arg_result_type(name: &str) -> Option<String> {
    let mut none = sigs()
        .get(name)?
        .iter()
        .filter(|s| s.args.is_empty() && s.defaults == 0 && !s.variadic);
    match (none.next(), none.next()) {
        (Some(s), None)
            if !s.retset
                && !s.ret.starts_with("any")
                && !matches!(
                    s.ret.as_str(),
                    "record" | "void" | "internal" | "trigger" | "unknown"
                ) =>
        {
            Some(s.ret.clone())
        }
        _ => None,
    }
}

/// The element type a SET-RETURNING built-in yields, where the overload its
/// argument types select settles it: a concrete type (`json_array_elements`
/// is `json`), or `anyelement` resolved from an `anyarray` argument
/// (`unnest(int4[])` is `int4`, as `enforce_generic_type_consistency`
/// resolves it). `None` for a record, another polymorphic result, or a
/// choice that is not one overload. Where `func_select_candidate` is not
/// needed -- one overload accepts the arguments at all, a polymorphic one or
/// one taking an untyped literal (`""`) included -- that one is the call's.
pub(crate) fn set_result_type(name: &str, args: &[String]) -> Option<String> {
    let candidates = match select_candidates(name, args) {
        Some(c) => c,
        None => sigs()
            .get(name)?
            .iter()
            .filter(|s| sig_accepts(s, args))
            .collect(),
    };
    let [s] = candidates.as_slice() else {
        return None;
    };
    if !s.retset {
        return None;
    }
    if s.ret == "anyelement" {
        let mut elements = s
            .args
            .iter()
            .zip(args)
            .filter(|(p, _)| p.as_str() == "anyarray")
            .map(|(_, a)| array_elem(a).map(str::to_string));
        let first = elements.next()??;
        return elements
            .all(|e| e.as_deref() == Some(first.as_str()))
            .then_some(first);
    }
    (!s.ret.starts_with("any")
        && !matches!(
            s.ret.as_str(),
            "record" | "void" | "internal" | "trigger" | "unknown"
        ))
    .then(|| s.ret.clone())
}

fn sig_accepts(s: &Sig, args: &[String]) -> bool {
    {
        let n = args.len();
        let fixed = if s.variadic {
            s.args.len().saturating_sub(1)
        } else {
            s.args.len()
        };
        if !s.variadic && (n > s.args.len() || n + s.defaults < s.args.len()) {
            return false;
        }
        if s.variadic && n + s.defaults < fixed {
            return false;
        }
        args.iter().enumerate().all(|(i, a)| {
            let p = if i < fixed || !s.variadic {
                match s.args.get(i) {
                    Some(p) => p.as_str(),
                    None => return false,
                }
            } else {
                // Past the fixed arguments: the variadic array's element.
                let v = s.args.last().map(String::as_str).unwrap_or("any");
                if v == "any" {
                    "any"
                } else {
                    v.strip_suffix("[]").unwrap_or(v)
                }
            };
            accepts(p, a)
        })
    }
}

/// The declared argument types of the overload a call of `name` with
/// `args` resolves to: the one `func_select_candidate` picks, or else the
/// only overload that takes them. `None` when that is not determined here.
pub(crate) fn selected_args(name: &str, args: &[String]) -> Option<Vec<String>> {
    let params = |s: &Sig| -> Vec<String> {
        (0..args.len())
            .map(|i| param_at(s, i).unwrap_or("any").to_string())
            .collect()
    };
    if let Some(c) = select_candidates(name, args) {
        return match c.as_slice() {
            [s] if !s.variadic => Some(s.args.clone()),
            [s] => Some(params(s)),
            _ => None,
        };
    }
    let overloads = sigs().get(name)?;
    let mut takes = overloads.iter().filter(|s| sig_accepts(s, args));
    match (takes.next(), takes.next()) {
        (Some(s), None) if !s.variadic => Some(s.args.clone()),
        _ => None,
    }
}

/// Does every overload of the built-in `name` return a set
/// (`generate_series`, `unnest`, `json_each`)?
pub(crate) fn always_returns_set(name: &str) -> bool {
    sigs()
        .get(name)
        .is_some_and(|o| !o.is_empty() && o.iter().all(|s| s.retset))
}

/// Whether every overload of the built-in `name` returns a type `plain`
/// accepts; `false` for a name that is not a built-in.
pub(crate) fn builtin_returns_all(name: &str, plain: &dyn Fn(&str) -> bool) -> bool {
    sigs()
        .get(name)
        .is_some_and(|o| !o.is_empty() && o.iter().all(|s| plain(&s.ret)))
}

/// The first argument some VARIADIC overload of the built-in `name` packs
/// into its array; `None` when no overload is VARIADIC.
pub(crate) fn variadic_from(name: &str) -> Option<usize> {
    sigs()
        .get(name)?
        .iter()
        .filter(|s| s.variadic)
        .map(|s| s.args.len().saturating_sub(1))
        .min()
}

/// Is `t` a built-in type that is neither an array nor a pseudo-type?
pub(crate) fn is_scalar_type(t: &str) -> bool {
    !is_array(t)
        && crate::pgtypes::oid_of_name(t)
            .and_then(category_of_oid)
            .is_some_and(|c| !matches!(c, 'A' | 'P'))
}

/// Is `name` a PostgreSQL built-in function (any overload)?
pub fn is_builtin_function_name(name: &str) -> bool {
    sigs().contains_key(name)
}

/// The result type of the built-in binary operator `op` over exactly `l`
/// and `r`, each as `pg_type` names it.
pub fn binary_operator_result(op: &str, l: &str, r: &str) -> Option<String> {
    OPERATORS.lines().find_map(|line| {
        let mut it = line.split('\t');
        (it.next()? == op && it.next()? == l && it.next()? == r)
            .then(|| it.next().map(planner_type))
            .flatten()
    })
}

/// The restriction estimator (`oprrest`: `eqsel`, `scalarltsel`, ...) of
/// the built-in binary operator `op` over exactly `l` and `r`, as
/// `clause_selectivity` finds it (`restriction_selectivity`); `None` for
/// an operator with none or one not built in.
pub fn binary_operator_estimator(op: &str, l: &str, r: &str) -> Option<&'static str> {
    OPERATORS.lines().find_map(|line| {
        let mut it = line.split('\t');
        if it.next()? != op || it.next()? != l || it.next()? != r {
            return None;
        }
        it.nth(1).filter(|e| *e != "-")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(types: &[&str]) -> Vec<String> {
        types.iter().map(|t| t.to_string()).collect()
    }

    /// A catalog function's untyped arguments are resolved as any
    /// built-in's (RP-1534, measured on PostgreSQL 15.20): one overload
    /// gives each literal its parameter's type, several a 42725.
    #[test]
    fn catalog_functions_resolve_unknown_arguments() {
        assert_eq!(
            resolved_args("col_description", &v(&["unknown", "unknown"])),
            Some(v(&["oid", "int4"])),
        );
        assert_eq!(
            resolved_args("pg_get_indexdef", &v(&["unknown", "int4", "unknown"])),
            Some(v(&["oid", "int4", "bool"])),
        );
        assert!(unknown_ambiguous("pg_size_pretty", &v(&["unknown"])));
        assert!(unknown_ambiguous(
            "pg_get_viewdef",
            &v(&["unknown", "unknown"])
        ));
        assert!(!unknown_ambiguous("pg_get_viewdef", &v(&["unknown"])));
    }

    /// `oper_select_candidate`'s inputs, as PostgreSQL 15.19 resolves
    /// them (RP-354): an exact operator keeps both types, a cross-type one
    /// too (`int48ne`); otherwise the operand that no operator takes is
    /// coerced (`int4 <> numeric` is `numeric <> numeric`, `int4 <>
    /// float8` the preferred `float8ne`).
    /// The types whose `||` takes an untyped literal as their own
    /// (`binary_oper_exact`) rather than as `anytextcat`'s text (RP-1390).
    /// An untyped literal over a text overload and polymorphic ones:
    /// `func_select_candidate` keeps the string category's overload, as
    /// PostgreSQL 15.20 answers `pg_typeof(upper('x'))` text (RP-1535);
    /// all polymorphic is still not resolved here.
    #[test]
    fn unknown_prefers_text_over_polymorphic_overloads() {
        assert_eq!(
            resolved_result_type("upper", &v(&["unknown"])).as_deref(),
            Some("text")
        );
        assert_eq!(
            resolved_result_type("lower", &v(&["unknown"])).as_deref(),
            Some("text")
        );
        assert_eq!(resolved_result_type("cardinality", &v(&["unknown"])), None);
    }

    #[test]
    fn own_concatenations() {
        for t in ["bytea", "varbit", "tsvector", "tsquery", "jsonb", "text"] {
            assert!(has_own_concat(t), "{t}");
        }
        for t in ["int4", "date", "bool", "numeric"] {
            assert!(!has_own_concat(t), "{t}");
        }
    }

    #[test]
    fn operator_inputs_follow_oper_select_candidate() {
        let pair = |l: &str, r: &str| Some((l.to_string(), r.to_string()));
        assert_eq!(operator_inputs("<>", "int4", "int4"), pair("int4", "int4"));
        assert_eq!(operator_inputs("<>", "int4", "int8"), pair("int4", "int8"));
        assert_eq!(
            operator_inputs("<>", "int4", "numeric"),
            pair("numeric", "numeric")
        );
        assert_eq!(
            operator_inputs("<>", "float8", "int4"),
            pair("float8", "float8")
        );
        assert_eq!(
            operator_inputs("=", "int8", "numeric"),
            pair("numeric", "numeric")
        );
        assert_eq!(operator_inputs("<>", "int4", "text"), None);
    }

    /// `func_get_detail` over a user routine's candidates, as PostgreSQL
    /// 15.19 resolves `CALL p(...)` (RP-509).
    #[test]
    fn select_routine_follows_func_get_detail() {
        let int_text = [v(&["int4"]), v(&["text"])];
        // An exact match wins outright.
        assert_eq!(
            select_routine(&int_text, &v(&["int4"])),
            RoutineChoice::One(0)
        );
        // An untyped literal prefers the string category.
        assert_eq!(
            select_routine(&int_text, &v(&["unknown"])),
            RoutineChoice::One(1)
        );
        // Only the integer one takes a smallint, by implicit cast.
        assert_eq!(
            select_routine(&int_text, &v(&["int2"])),
            RoutineChoice::One(0)
        );
        // Nothing takes a numeric implicitly.
        assert_eq!(
            select_routine(&[v(&["int4"])], &v(&["numeric"])),
            RoutineChoice::None
        );
        // int8 and float8 both take an int4, neither exactly; float8 is
        // the numeric category's preferred type.
        assert_eq!(
            select_routine(&[v(&["int8"]), v(&["float8"])], &v(&["int4"])),
            RoutineChoice::One(1)
        );
        // int4 and int8 both take an int2 and neither is preferred.
        assert_eq!(
            select_routine(&[v(&["int4"]), v(&["int8"])], &v(&["int2"])),
            RoutineChoice::Ambiguous
        );
    }

    /// A domain parameter takes what its base type takes
    /// (`find_coercion_pathway`), has its base's category and is never
    /// preferred, as PostgreSQL 15.20 answers (RP-1472).
    #[test]
    fn a_domain_parameter_is_judged_by_its_base() {
        use crate::domains::{set_user_domains, Domain};
        let domain = |name: &str, base: &str| Domain {
            name: name.to_string(),
            oid: 90_000,
            base: base.to_string(),
            typmod: -1,
            not_null: false,
            checks: Vec::new(),
            not_valid: Vec::new(),
            default_sql: None,
            collation: None,
        };
        set_user_domains(vec![domain("d1472", "int4"), domain("dd1472", "d1472")]);
        // `call a(4)`, `call a(4::int2)`, `call a('4')` find `a(d)`; a
        // bigint does not (42883).
        for arg in ["int4", "int2", "unknown"] {
            assert_eq!(
                select_routine(&[v(&["d1472"])], &v(&[arg])),
                RoutineChoice::One(0)
            );
        }
        assert_eq!(
            select_routine(&[v(&["d1472"])], &v(&["int8"])),
            RoutineChoice::None
        );
        // Through a domain over the domain too.
        assert_eq!(
            select_routine(&[v(&["dd1472"])], &v(&["int4"])),
            RoutineChoice::One(0)
        );
        // `o(d)` and `o(int8)`: neither is exact for an int4, nor preferred
        // (42725); an untyped literal finds them both numeric (42725).
        let o = [v(&["d1472"]), v(&["int8"])];
        assert_eq!(select_routine(&o, &v(&["int4"])), RoutineChoice::Ambiguous);
        assert_eq!(
            select_routine(&o, &v(&["unknown"])),
            RoutineChoice::Ambiguous
        );
        assert_eq!(select_routine(&o, &v(&["int8"])), RoutineChoice::One(1));
        assert_eq!(select_routine(&o, &v(&["d1472"])), RoutineChoice::One(0));
        // `q(d)` and `q(int4)`: an int4 is exact for `q(int4)`.
        let q = [v(&["d1472"]), v(&["int4"])];
        assert_eq!(select_routine(&q, &v(&["int4"])), RoutineChoice::One(1));
        assert_eq!(
            select_routine(&q, &v(&["unknown"])),
            RoutineChoice::Ambiguous
        );
        set_user_domains(Vec::new());
    }
}
