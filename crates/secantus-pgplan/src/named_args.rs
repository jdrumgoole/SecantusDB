//! Named and defaulted arguments to a built-in function (RP-074):
//! `make_interval(days => 1)` is the positional call PostgreSQL resolves it
//! to, every argument it leaves out filled from the function's declared
//! default (`ParseFuncOrColumn` / `expand_function_arguments`).
//!
//! `pg_proc_argnames.tsv` is PostgreSQL 15.19's `pg_proc`: for each built-in
//! with every input argument named, its input types, their names and each
//! one's default (`pg_get_function_arg_default`, `-` for none). A user
//! function's call is placed the same way, by the names it was created
//! with (RP-1974).

use super::*;
use std::collections::HashMap;
use std::sync::OnceLock;

const ARGNAMES: &str = include_str!("pg_proc_argnames.tsv");

struct Signature {
    names: Vec<String>,
    defaults: Vec<Option<String>>,
}

fn signatures() -> &'static HashMap<String, Vec<Signature>> {
    static S: OnceLock<HashMap<String, Vec<Signature>>> = OnceLock::new();
    S.get_or_init(|| {
        let mut m: HashMap<String, Vec<Signature>> = HashMap::new();
        for line in ARGNAMES.lines() {
            let mut it = line.split('\t');
            let (Some(name), Some(_types), Some(names), Some(defaults)) =
                (it.next(), it.next(), it.next(), it.next())
            else {
                continue;
            };
            m.entry(name.to_string()).or_default().push(Signature {
                names: names.split(',').map(str::to_string).collect(),
                defaults: defaults
                    .split('|')
                    .map(|d| (d != "-").then(|| d.to_string()))
                    .collect(),
            });
        }
        m
    })
}

fn named(a: &pg_query::protobuf::Node) -> Option<&pg_query::protobuf::NamedArgExpr> {
    match a.node.as_ref() {
        Some(N::NamedArgExpr(na)) => Some(na),
        _ => None,
    }
}

/// Does some overload of this built-in name its arguments?
pub(crate) fn has_argument_names(name: &str) -> bool {
    signatures().contains_key(name)
}

/// Is this a call with a named argument, to a built-in or to a user
/// function?
pub(crate) fn wanted(f: &pg_query::protobuf::FuncCall) -> bool {
    f.args.iter().any(|a| named(a).is_some())
        && func_name(f)
            .is_some_and(|n| correlated::user_function_named(&n) || signatures().contains_key(&n))
}

/// A user function's signature, as `MatchNamedCall` reads `proargnames`
/// and `pronargdefaults`. A VARIADIC function takes no named argument for
/// its variadic parameter in a call that does not spell `VARIADIC`, so it
/// is left to the ordinary resolution.
fn user_signatures(name: &str) -> Vec<Signature> {
    let path = crate::schemas::routine_search_path();
    let fns = correlated::user_functions();
    let ranked: Vec<(usize, &correlated::UserFn)> = fns
        .iter()
        .filter_map(|u| u.answers_to(name, &path).map(|r| (r, u)))
        .collect();
    // Only the functions of the earliest schema on the path that has one
    // are candidates here; ties among them go to `choose`.
    let best = ranked.iter().map(|(r, _)| *r).min();
    ranked
        .into_iter()
        .filter(|(r, u)| Some(*r) == best && !u.variadic && u.arg_names.len() == u.arg_types.len())
        .map(|(_, u)| Signature {
            names: u.arg_names.clone(),
            defaults: (0..u.arg_types.len())
                .map(|i| u.defaults.get(i).cloned().flatten())
                .collect(),
        })
        .collect()
}

/// Whether a signature takes the call by its arguments' NAMES
/// (`MatchNamedCall`): every named argument one of its parameters past the
/// positional ones, each once, and every parameter not given one with a
/// default.
fn fits(s: &Signature, f: &pg_query::protobuf::FuncCall) -> bool {
    let positional = f.args.iter().take_while(|a| named(a).is_none()).count();
    if positional > s.names.len() {
        return false;
    }
    let mut filled = vec![false; s.names.len()];
    filled.iter_mut().take(positional).for_each(|f| *f = true);
    for g in f.args.iter().filter_map(named) {
        match s.names.iter().position(|n| *n == g.name) {
            Some(i) if !filled[i] => filled[i] = true,
            _ => return false,
        }
    }
    filled
        .iter()
        .zip(&s.defaults)
        .all(|(f, d)| *f || d.is_some())
}

/// The one overload that takes the call by name.
fn choose<'a>(sigs: &'a [Signature], f: &pg_query::protobuf::FuncCall) -> Option<&'a Signature> {
    let mut fitting = sigs.iter().filter(|s| fits(s, f));
    let first = fitting.next()?;
    // Two overloads that both fit by name are told apart by the types,
    // which is the ordinary resolution's to do: left alone then.
    fitting.next().is_none().then_some(first)
}

/// A call with a named argument that reaches user functions only, none of
/// which takes it by name: PostgreSQL finds no candidate (42883). A
/// VARIADIC one is left to the ordinary resolution.
pub(crate) fn user_call_unmatched(f: &pg_query::protobuf::FuncCall, name: &str) -> bool {
    if !f.args.iter().any(|a| named(a).is_some()) || !correlated::user_function_named(name) {
        return false;
    }
    let path = crate::schemas::routine_search_path();
    let any_variadic = correlated::user_functions()
        .iter()
        .any(|u| u.variadic && u.answers_to(name, &path).is_some());
    !any_variadic && !user_signatures(name).iter().any(|s| fits(s, f))
}

/// The call with its arguments in position, defaults filled in.
pub(crate) fn replacement(n: &pg_query::protobuf::Node) -> Option<pg_query::protobuf::Node> {
    let Some(N::FuncCall(f)) = n.node.as_ref() else {
        return None;
    };
    if !wanted(f) {
        return None;
    }
    let name = func_name(f)?;
    let user;
    let sig = if correlated::user_function_named(&name) {
        user = user_signatures(&name);
        choose(&user, f)?
    } else {
        choose(signatures().get(&name)?, f)?
    };
    let mut args: Vec<Option<pg_query::protobuf::Node>> = vec![None; sig.names.len()];
    for (i, a) in f.args.iter().enumerate() {
        match named(a) {
            Some(na) => {
                let slot = sig.names.iter().position(|n| *n == na.name)?;
                args[slot] = na.arg.as_deref().cloned();
            }
            None => args[i] = Some(a.clone()),
        }
    }
    // Every default written in, so the call is complete in position.
    let mut positional = Vec::with_capacity(args.len());
    for (i, a) in args.into_iter().enumerate() {
        positional.push(match a {
            Some(a) => a,
            None => default_node(sig.defaults[i].as_deref()?)?,
        });
    }
    let mut call = (**f).clone();
    call.args = positional;
    Some(pg_query::protobuf::Node {
        node: Some(N::FuncCall(Box::new(call))),
    })
}

fn default_node(sql: &str) -> Option<pg_query::protobuf::Node> {
    let Ok(N::SelectStmt(s)) = parse_one(&format!("SELECT {sql}")) else {
        return None;
    };
    match s.target_list.into_iter().next()?.node? {
        N::ResTarget(rt) => rt.val.map(|v| *v),
        _ => None,
    }
}
