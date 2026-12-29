//! Two things PostgreSQL's LEXER and parse analysis decide that the grammar
//! this server parses with (PostgreSQL 17's) decides differently:
//!
//! * `typename(expr)` -- a one-argument call named like a type, with no
//!   function of that name -- is a CAST (`jsonb('{}')`, `inet('1.2.3.4')`,
//!   `int8(3)`). PostgreSQL 15 reads `json(x)` that way too, where the 17
//!   grammar builds a `JSON()` constructor; both are rewritten here into the
//!   `TypeCast` the rest of the planner already handles.
//! * PostgreSQL 15's lexer refuses a numeric literal running straight into an
//!   identifier character -- `1_000`, `0x10`, `1.5e1_0` -- as "trailing junk
//!   after numeric literal"; the 16+ grammar reads those as numbers.

use super::*;

/// The numeric-literal "trailing junk" check, over the SQL text: strings,
/// quoted identifiers, dollar quotes, comments and `$n` parameters skipped.
pub(crate) fn check_numeric_junk(sql: &str) -> Result<()> {
    // A cancellation point every 65,536 characters copied, and as many
    // steps of the scan: over a statement of megabytes each was a stretch a
    // cancel waited out (RP-303).
    let mut b: Vec<char> = Vec::with_capacity(sql.len());
    for c in sql.chars() {
        if b.len() % (1 << 16) == (1 << 16) - 1 {
            crate::cancel::check()?;
        }
        b.push(c);
    }
    let ident = |c: char| c.is_alphanumeric() || c == '_' || c == '$' || (c as u32) > 127;
    let mut i = 0;
    let mut steps = 0u32;
    while i < b.len() {
        steps = steps.wrapping_add(1);
        if steps.is_multiple_of(1 << 16) {
            crate::cancel::check()?;
        }
        let c = b[i];
        match c {
            '\'' | '"' => {
                // `E'...'` takes backslash escapes, so `\'` does not end it.
                let escapes = c == '\''
                    && i > 0
                    && matches!(b[i - 1], 'e' | 'E')
                    && (i < 2 || !ident(b[i - 2]));
                i += 1;
                while i < b.len() {
                    if escapes && b[i] == '\\' {
                        i += 2;
                        continue;
                    }
                    if b[i] == c {
                        if i + 1 < b.len() && b[i + 1] == c {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            '-' if b.get(i + 1) == Some(&'-') => {
                while i < b.len() && b[i] != '\n' {
                    i += 1;
                }
            }
            '/' if b.get(i + 1) == Some(&'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == '*' && b[i + 1] == '/') {
                    i += 1;
                }
                i += 2;
            }
            '$' => {
                // `$n`, or a dollar quote `$tag$ ... $tag$`.
                let mut j = i + 1;
                while j < b.len() && (b[j].is_alphanumeric() || b[j] == '_') {
                    j += 1;
                }
                if j < b.len()
                    && b[j] == '$'
                    && !b[i + 1..j].first().is_some_and(char::is_ascii_digit)
                {
                    let tag: String = b[i..=j].iter().collect();
                    let rest: String = b[j + 1..].iter().collect();
                    let end = rest.find(&tag).map_or(b.len(), |p| {
                        j + 1 + rest[..p].chars().count() + tag.chars().count()
                    });
                    i = end;
                } else {
                    i = j;
                }
            }
            d if d.is_ascii_digit() && (i == 0 || !(ident(b[i - 1]) || b[i - 1] == '.')) => {
                let start = i;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
                if i < b.len() && b[i] == '.' && b.get(i + 1) != Some(&'.') {
                    i += 1;
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                if i < b.len() && (b[i] == 'e' || b[i] == 'E') {
                    let mut j = i + 1;
                    if j < b.len() && (b[j] == '+' || b[j] == '-') {
                        j += 1;
                    }
                    if j < b.len() && b[j].is_ascii_digit() {
                        i = j;
                        while i < b.len() && b[i].is_ascii_digit() {
                            i += 1;
                        }
                    }
                }
                if i < b.len() && (b[i].is_alphabetic() || b[i] == '_') {
                    let mut end = i;
                    while end < b.len() && ident(b[end]) {
                        end += 1;
                    }
                    let token: String = b[start..end].iter().collect();
                    return Err(Error::Parse(format!(
                        "trailing junk after numeric literal at or near \"{token}\""
                    )));
                }
            }
            _ => i += 1,
        }
    }
    Ok(())
}

/// `vector(x)` is the cast of a string, or of a vector; the extension's
/// function of that name takes three arguments.
fn vector_cast(name: &str, arg: &pg_query::protobuf::Node) -> bool {
    vector::is_vector_type(name)
        && !matches!(arg.node.as_ref(), Some(N::AArrayExpr(_)))
        && !matches!(arg.node.as_ref(), Some(N::TypeCast(tc))
            if tc.type_name.as_ref().is_some_and(|t| !t.array_bounds.is_empty()))
}

/// The type a `name(arg)` call casts to, when it is a function-style cast:
/// one plain argument, a name that is a type, and no function of that name.
fn cast_target(f: &pg_query::protobuf::FuncCall) -> Option<pg_query::protobuf::TypeName> {
    if f.args.len() != 1
        || f.agg_star
        || f.agg_distinct
        || f.func_variadic
        || f.over.is_some()
        || f.agg_filter.is_some()
        || !f.agg_order.is_empty()
        || matches!(f.args[0].node, Some(N::NamedArgExpr(_)))
    {
        return None;
    }
    let names: Vec<&str> = f
        .funcname
        .iter()
        .filter_map(|n| match n.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.as_str()),
            _ => None,
        })
        .collect();
    let name = match names.as_slice() {
        [n] | ["pg_catalog", n] => *n,
        _ => return None,
    };
    // `pg_lsn(numeric)` is a FUNCTION, and PostgreSQL picks it for a number
    // (an integer promotes to numeric); a string is still the cast.
    let string_arg = match f.args[0].node.as_ref() {
        Some(N::AConst(c)) => !matches!(
            c.val,
            Some(
                pg_query::protobuf::a_const::Val::Ival(_)
                    | pg_query::protobuf::a_const::Val::Fval(_)
            )
        ),
        Some(N::TypeCast(tc)) => tc
            .type_name
            .as_ref()
            .is_some_and(|t| is_string_type(&type_name_of(t))),
        _ => true,
    };
    if (name == "pg_lsn" && !string_arg)
        || (scalar::is_scalar(name) && !vector_cast(name, &f.args[0]))
        || correlated::user_function_named(name)
        || aggregate_func(name, false).is_some()
        || !column_type_exists(name)
    {
        return None;
    }
    Some(pg_query::protobuf::TypeName {
        names: f.funcname.clone(),
        typemod: -1,
        location: f.location,
        ..Default::default()
    })
}

/// The replacement for `n`, when it is a function-style cast or `JSON(x)`.
fn as_cast(n: &pg_query::protobuf::Node) -> Option<pg_query::protobuf::Node> {
    let (arg, type_name) = match n.node.as_ref()? {
        N::FuncCall(f) => (f.args[..].first()?.clone(), cast_target(f)?),
        N::JsonParseExpr(p) => {
            let arg = p.expr.as_ref()?.raw_expr.as_deref()?.clone();
            let json = |s: &str| pg_query::protobuf::Node {
                node: Some(N::String(pg_query::protobuf::String { sval: s.into() })),
            };
            (
                arg,
                pg_query::protobuf::TypeName {
                    names: vec![json("pg_catalog"), json("json")],
                    typemod: -1,
                    location: p.location,
                    ..Default::default()
                },
            )
        }
        _ => return None,
    };
    Some(pg_query::protobuf::Node {
        node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
            arg: Some(Box::new(arg)),
            type_name: Some(type_name),
            location: -1,
        }))),
    })
}

/// Replace one child slot, when it holds a cast in call form.
fn fix(slot: &mut pg_query::protobuf::Node) -> bool {
    match user_ops::replacement(slot)
        .or_else(|| as_cast(slot))
        .or_else(|| builtin_alias::replacement(slot))
        .or_else(|| typmod_cast::replacement(slot))
        .or_else(|| named_args::replacement(slot))
    {
        Some(cast) => {
            *slot = cast;
            true
        }
        None => false,
    }
}

fn fix_box(slot: &mut Option<Box<pg_query::protobuf::Node>>) -> bool {
    slot.as_deref_mut().is_some_and(fix)
}

fn fix_all(slots: &mut [pg_query::protobuf::Node]) -> bool {
    slots.iter_mut().any(fix)
}

/// Rewrite every function-style cast in `node` into a `TypeCast`.
///
/// One replacement per pass over a fresh node list: replacing a node frees
/// what the list's later pointers may point into, so the walk restarts
/// rather than touch them.
pub(crate) fn rewrite(node: &mut N) {
    let wanted = user_ops::wanted(node)
        || node.nodes().iter().any(|(n, _, _, _)| match n {
            pg_query::NodeRef::FuncCall(f) => {
                cast_target(f).is_some()
                    || builtin_alias::wanted(f)
                    || typmod_cast::wanted(f)
                    || named_args::wanted(f)
            }
            pg_query::NodeRef::JsonParseExpr(_) => true,
            _ => false,
        });
    if !wanted {
        rewrite_unwalked(node);
        return;
    }
    // The statement itself may be the call's container only through a
    // child slot, so the root never needs replacing.
    for _ in 0..10_000 {
        let mut replaced = false;
        // SAFETY: each pointer is used only until the first replacement,
        // after which the loop restarts with a fresh list.
        unsafe {
            for (n, _, _) in node.nodes_mut() {
                use pg_query::NodeMut as M;
                replaced = match n {
                    M::ResTarget(r) => {
                        let rt = &mut *r;
                        // A call-form cast keeps the FUNCTION's name as its
                        // output column (`text(a)` is `text`), where the cast
                        // it becomes would be named after its operand.
                        if rt.name.is_empty() {
                            if let Some(N::FuncCall(f)) =
                                rt.val.as_deref().and_then(|v| v.node.as_ref())
                            {
                                if cast_target(f).is_some()
                                    || builtin_alias::wanted(f)
                                    || typmod_cast::wanted(f)
                                {
                                    if let Some(name) = func_name(f) {
                                        rt.name = name;
                                    }
                                }
                            }
                        }
                        fix_box(&mut rt.val)
                    }
                    M::AExpr(e) => fix_box(&mut (*e).lexpr) || fix_box(&mut (*e).rexpr),
                    M::BoolExpr(e) => fix_all(&mut (*e).args),
                    M::FuncCall(f) => fix_all(&mut (*f).args),
                    M::TypeCast(t) => fix_box(&mut (*t).arg),
                    M::List(l) => fix_all(&mut (*l).items),
                    M::CaseExpr(c) => {
                        fix_box(&mut (*c).arg)
                            || fix_all(&mut (*c).args)
                            || fix_box(&mut (*c).defresult)
                    }
                    M::CaseWhen(w) => fix_box(&mut (*w).expr) || fix_box(&mut (*w).result),
                    M::CoalesceExpr(c) => fix_all(&mut (*c).args),
                    M::MinMaxExpr(m) => fix_all(&mut (*m).args),
                    M::NullTest(t) => fix_box(&mut (*t).arg),
                    M::BooleanTest(t) => fix_box(&mut (*t).arg),
                    M::RowExpr(r) => fix_all(&mut (*r).args),
                    M::AArrayExpr(a) => fix_all(&mut (*a).elements),
                    M::AIndirection(a) => fix_box(&mut (*a).arg),
                    M::SubLink(s) => fix_box(&mut (*s).testexpr),
                    M::SortBy(s) => fix_box(&mut (*s).node),
                    M::SelectStmt(s) => {
                        fix_box(&mut (*s).where_clause)
                            || fix_box(&mut (*s).having_clause)
                            || fix_all(&mut (*s).group_clause)
                    }
                    M::UpdateStmt(u) => fix_box(&mut (*u).where_clause),
                    M::DeleteStmt(d) => fix_box(&mut (*d).where_clause),
                    M::JoinExpr(j) => fix_box(&mut (*j).quals),
                    M::JsonValueExpr(v) => fix_box(&mut (*v).raw_expr),
                    _ => false,
                };
                if replaced {
                    break;
                }
            }
        }
        if !replaced {
            break;
        }
    }
    rewrite_unwalked(node);
}

/// The places `nodes_mut` does not walk into -- `DISTINCT ON`, `VALUES`,
/// `xmlelement`'s arguments, an aggregate's `FILTER` and `ORDER BY`, a
/// window's `PARTITION BY` and `ORDER BY` -- rewritten as `rewrite` does the
/// rest: each slot itself, then everything under it (RP-1505).
fn rewrite_unwalked(node: &mut N) {
    use pg_query::protobuf::Node as P;
    let mut slots: Vec<*mut P> = Vec::new();
    // SAFETY: the slots gathered here are not in `nodes_mut`'s list, nor
    // under one another (the walk does not enter them), so changing one
    // leaves every other pointer valid; the list is dropped before any.
    unsafe {
        let window = |w: &mut pg_query::protobuf::WindowDef, slots: &mut Vec<*mut P>| {
            slots.extend(w.partition_clause.iter_mut().map(|n| n as *mut P));
            slots.extend(w.order_clause.iter_mut().map(|n| n as *mut P));
        };
        for (n, _, _) in node.nodes_mut() {
            use pg_query::NodeMut as M;
            match n {
                M::SelectStmt(s) => {
                    let s = &mut *s;
                    slots.extend(s.distinct_clause.iter_mut().map(|n| n as *mut P));
                    for row in &mut s.values_lists {
                        if let Some(N::List(l)) = row.node.as_mut() {
                            slots.extend(l.items.iter_mut().map(|n| n as *mut P));
                        }
                    }
                    for w in &mut s.window_clause {
                        if let Some(N::WindowDef(w)) = w.node.as_mut() {
                            window(w, &mut slots);
                        }
                    }
                }
                M::FuncCall(f) => {
                    let f = &mut *f;
                    if let Some(b) = f.agg_filter.as_deref_mut() {
                        slots.push(b as *mut P);
                    }
                    slots.extend(f.agg_order.iter_mut().map(|n| n as *mut P));
                    if let Some(w) = f.over.as_deref_mut() {
                        window(w, &mut slots);
                    }
                }
                M::XmlExpr(x) => {
                    let x = &mut *x;
                    slots.extend(x.args.iter_mut().map(|n| n as *mut P));
                    slots.extend(x.named_args.iter_mut().map(|n| n as *mut P));
                }
                _ => {}
            }
        }
        for slot in slots {
            let slot = &mut *slot;
            for _ in 0..100 {
                if !fix(slot) {
                    break;
                }
            }
            if let Some(inner) = slot.node.as_mut() {
                rewrite(inner);
            }
        }
    }
}

/// `f(a, VARIADIC ARRAY[x, y])` is `f(a, x, y)`: VARIADIC hands the array
/// to the variadic parameter, which is what spreading its elements does
/// (`jsonb_extract_path(j, VARIADIC ARRAY['a', 'b'])`, `concat(VARIADIC
/// ARRAY['a', 'b'])`). Only an array CONSTRUCTOR with elements is spread; any
/// other array value keeps the VARIADIC form.
/// `concat(VARIADIC "any")`, `concat_ws(text, VARIADIC "any")` and
/// `format(text, VARIADIC "any")` take nothing beside the variadic array but
/// the one fixed argument: `concat('a', VARIADIC array['b'])` is 42883 on
/// PostgreSQL 15.19 (`function concat(unknown, text[]) does not exist`), at
/// the call. Checked before `spread_variadic` takes the array apart, when
/// every argument's type is known from the statement's text.
pub(crate) fn check_variadic_arity(node: &N) -> Result<()> {
    use pg_query::protobuf::a_const::Val;
    fn arg_type(n: &pg_query::protobuf::Node) -> Option<String> {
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
            N::TypeCast(tc) => {
                let t = crate::type_name_of(tc.type_name.as_ref()?);
                (!t.contains('(')).then_some(t)
            }
            // An array of untyped strings is `text[]`.
            N::AArrayExpr(a) => {
                let first = arg_type(a.elements.first()?)?;
                let element = if first == "unknown" {
                    "text".into()
                } else {
                    first
                };
                Some(format!("{element}[]"))
            }
            _ => None,
        }
    }
    for (n, _, _, _) in node.nodes() {
        let pg_query::NodeRef::FuncCall(f) = n else {
            continue;
        };
        if !f.func_variadic || f.funcname.len() != 1 {
            continue;
        }
        let Some(name) = func_name(f) else {
            continue;
        };
        let fixed = match name.as_str() {
            "concat" => 1,
            "concat_ws" | "format" => 2,
            _ => continue,
        };
        if f.args.len() == fixed || crate::correlated::user_function_named(&name) {
            continue;
        }
        let Some(types) = f.args.iter().map(arg_type).collect::<Option<Vec<_>>>() else {
            continue;
        };
        crate::set_error_location(f.location);
        return Err(Error::UndefinedFunction(format!(
            "function {name}({}) does not exist",
            types
                .iter()
                .map(|t| crate::display_type(t))
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    Ok(())
}

pub(crate) fn spread_variadic(node: &mut N) {
    // The json path functions and `jsonb_delete` are their operators over
    // the whole array (any array, not only a constructor): renamed to the
    // template `builtin_alias` rewrites them by.
    const AS_OPERATOR: [&str; 5] = [
        "jsonb_delete",
        "jsonb_extract_path",
        "jsonb_extract_path_text",
        "json_extract_path",
        "json_extract_path_text",
    ];
    let operator_form = |f: &pg_query::protobuf::FuncCall| {
        f.func_variadic
            && f.args.len() == 2
            && func_name(f).is_some_and(|n| AS_OPERATOR.contains(&n.as_str()))
    };
    // A one-dimensional `ARRAY[...]` spreads into the call as written; a
    // nested one is flattened when it runs, as any other value is.
    let literal_array = |f: &pg_query::protobuf::FuncCall| {
        matches!(
            f.args.last().and_then(|a| a.node.as_ref()),
            Some(N::AArrayExpr(a)) if !a.elements.is_empty()
                && !a.elements.iter().any(|e| matches!(e.node, Some(N::AArrayExpr(_))))
        )
    };
    // `VARIADIC x` over any other value for a `VARIADIC "any"` built-in:
    // `\u{1f}variadic_<name>` spreads the array when it runs (`scalar`).
    let runtime_form = |f: &pg_query::protobuf::FuncCall| {
        f.func_variadic
            && f.funcname.len() == 1
            && !literal_array(f)
            && func_name(f).is_some_and(|n| matches!(n.as_str(), "concat" | "concat_ws" | "format"))
    };
    let spreadable = |f: &pg_query::protobuf::FuncCall| {
        operator_form(f) || runtime_form(f) || f.func_variadic && literal_array(f)
    };
    if !node
        .nodes()
        .iter()
        .any(|(n, _, _, _)| matches!(n, pg_query::NodeRef::FuncCall(f) if spreadable(f)))
    {
        return;
    }
    for _ in 0..10_000 {
        let mut changed = false;
        // SAFETY: as in `rewrite`, each pointer is used only until the first
        // change, after which the walk restarts over a fresh list.
        unsafe {
            for (n, _, _) in node.nodes_mut() {
                let pg_query::NodeMut::FuncCall(f) = n else {
                    continue;
                };
                let f = &mut *f;
                if !spreadable(f) {
                    continue;
                }
                if operator_form(f) || runtime_form(f) {
                    let name = func_name(f).unwrap_or_default();
                    f.funcname = vec![pg_query::protobuf::Node {
                        node: Some(N::String(pg_query::protobuf::String {
                            sval: format!("\u{1f}variadic_{name}"),
                        })),
                    }];
                    f.func_variadic = false;
                    changed = true;
                    break;
                }
                let Some(N::AArrayExpr(a)) = f.args.pop().and_then(|a| a.node) else {
                    continue;
                };
                f.args.extend(a.elements);
                f.func_variadic = false;
                changed = true;
                break;
            }
        }
        if !changed {
            return;
        }
    }
}

/// What parse analysis refuses because it cannot type a value: `$1 IS NULL`
/// over a parameter the client left untyped is 42P18, and `to_json` /
/// `to_jsonb` / `array_to_json` of an untyped literal or parameter is 42804
/// (a polymorphic argument must have a type).
pub(crate) fn refuse_unresolved(node: &N) -> Result<()> {
    let untyped_param = |n: &pg_query::protobuf::Node| -> Option<i32> {
        match n.node.as_ref() {
            Some(N::ParamRef(p)) if !param_is_declared(usize::try_from(p.number).unwrap_or(0)) => {
                Some(p.number)
            }
            _ => None,
        }
    };
    let untyped_literal = |n: &pg_query::protobuf::Node| {
        matches!(n.node.as_ref(), Some(N::AConst(c))
            if matches!(c.val, Some(pg_query::protobuf::a_const::Val::Sval(_))))
    };
    for (n, _, _, _) in node.nodes() {
        match n {
            pg_query::NodeRef::NullTest(t) => {
                if let Some(p) = t.arg.as_deref().and_then(untyped_param) {
                    return Err(Error::Sqlstate(
                        "42P18",
                        format!("could not determine data type of parameter ${p}"),
                    ));
                }
            }
            pg_query::NodeRef::FuncCall(f)
                if matches!(
                    func_name(f).as_deref(),
                    Some("to_json" | "to_jsonb" | "array_to_json")
                ) && !correlated::user_function_named(&func_name(f).unwrap_or_default())
                    && f.args
                        .first()
                        .is_some_and(|a| untyped_literal(a) || untyped_param(a).is_some()) =>
            {
                return Err(Error::DatatypeMismatch(
                    "could not determine polymorphic type because input has type unknown".into(),
                ));
            }
            _ => {}
        }
    }
    Ok(())
}
