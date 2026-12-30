//! The functions and sequences a STORED expression names.
//!
//! PostgreSQL keeps a view, a default, a CHECK or an index expression as a
//! node tree, whose calls are function oids and whose `nextval('sq')` is a
//! `regclass` constant: neither follows a later `search_path`. This server
//! keeps SQL text, so each such name is written with its schema as the
//! statement that stores it is planned ([`pin`]), printed as visible to the
//! reader ([`shown`]), and rewritten when its object is renamed.

use crate::correlated::{user_function_for, user_functions};
use crate::schemas::{dotted, resolve_unqualified, routine_search_path, split_key};
use pg_query::protobuf::Token;
use pg_query::protobuf::{a_const::Val, Node, TypeCast, TypeName};
use pg_query::NodeEnum as N;

thread_local! {
    /// Set while a statement that stores expressions is planned: the printer
    /// then writes a user function with its schema, whatever the path.
    static STORING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While it lives, user functions print with their schema.
pub(crate) struct Storing(bool);

impl Storing {
    pub(crate) fn start(on: bool) -> Self {
        Storing(STORING.with(|s| s.replace(on || s.get())))
    }
}

/// Is what is printed now kept, to be read under any search path?
pub(crate) fn storing() -> bool {
    STORING.with(std::cell::Cell::get)
}

impl Drop for Storing {
    fn drop(&mut self) {
        STORING.with(|s| s.set(self.0));
    }
}

/// A user function's name as `generate_function_name` prints it, or with its
/// schema while its call is being stored.
pub(crate) fn function_text(schema: &str, name: &str) -> String {
    if !storing() && function_is_visible(schema, name) {
        crate::scalar::quote_identifier(name)
    } else {
        dotted(schema, name)
    }
}

/// `FunctionIsVisible`, by name: the first schema on the path with a
/// function of the name is `schema`, and no built-in hides it.
fn function_is_visible(schema: &str, name: &str) -> bool {
    if crate::funcsig::is_builtin_function_name(name) {
        return false;
    }
    let user = user_functions();
    routine_search_path()
        .iter()
        .find(|s| user.iter().any(|u| u.schema == **s && u.name == name))
        .is_some_and(|s| s == schema)
}

/// Does `node` keep an expression it holds, to be read by later statements?
fn stores_expressions(node: &N) -> bool {
    match node {
        N::CreateStmt(_)
        | N::CreateForeignTableStmt(_)
        | N::AlterTableStmt(_)
        | N::IndexStmt(_)
        | N::ViewStmt(_)
        | N::RuleStmt(_)
        | N::CreateDomainStmt(_)
        | N::AlterDomainStmt(_)
        | N::CreateTrigStmt(_)
        | N::CreatePolicyStmt(_)
        | N::AlterPolicyStmt(_)
        | N::CreateStatsStmt(_) => true,
        // A materialized view; CREATE TABLE AS keeps nothing.
        N::CreateTableAsStmt(c) => {
            c.objtype == pg_query::protobuf::ObjectType::ObjectMatview as i32
        }
        _ => false,
    }
}

type Visit<'a> = &'a mut dyn FnMut(&mut Node) -> crate::Result<()>;

/// Write each user function and sequence `node` names in an expression it
/// stores with its schema. Whether `node` stores expressions.
pub(crate) fn pin(node: &mut N) -> crate::Result<bool> {
    if !stores_expressions(node) {
        return Ok(false);
    }
    each_expression(node, &mut |n| pin_expr(n))?;
    match node {
        N::ViewStmt(v) => pin_query(v.query.as_deref_mut()),
        N::CreateTableAsStmt(c) => pin_query(c.query.as_deref_mut()),
        N::RuleStmt(r) => r.actions.iter_mut().for_each(|a| pin_query(Some(a))),
        _ => {}
    }
    Ok(true)
}

/// Each expression a definition keeps outside a query: a default, a check, an
/// index's key, a trigger's WHEN. pg_query's own walk reaches none of them.
pub(crate) fn each_expression(node: &mut N, visit: Visit<'_>) -> crate::Result<()> {
    match node {
        N::CreateStmt(c) => table_expressions(c, visit)?,
        N::CreateForeignTableStmt(c) => {
            if let Some(c) = c.base_stmt.as_mut() {
                table_expressions(c, visit)?;
            }
        }
        N::AlterTableStmt(a) => {
            for cmd in &mut a.cmds {
                if let Some(N::AlterTableCmd(cmd)) = cmd.node.as_mut() {
                    if let Some(def) = cmd.def.as_deref_mut() {
                        definition_expressions(def, visit)?;
                    }
                }
            }
        }
        N::IndexStmt(i) => {
            for elem in &mut i.index_params {
                if let Some(N::IndexElem(e)) = elem.node.as_mut() {
                    one(visit, e.expr.as_deref_mut())?;
                }
            }
            one(visit, i.where_clause.as_deref_mut())?;
        }
        N::CreateDomainStmt(d) => d
            .constraints
            .iter_mut()
            .try_for_each(|n| definition_expressions(n, visit))?,
        N::AlterDomainStmt(d) => {
            if let Some(def) = d.def.as_deref_mut() {
                definition_expressions(def, visit)?;
            }
        }
        N::CreateTrigStmt(t) => one(visit, t.when_clause.as_deref_mut())?,
        N::CreatePolicyStmt(p) => {
            one(visit, p.qual.as_deref_mut())?;
            one(visit, p.with_check.as_deref_mut())?;
        }
        N::AlterPolicyStmt(p) => {
            one(visit, p.qual.as_deref_mut())?;
            one(visit, p.with_check.as_deref_mut())?;
        }
        N::CreateStatsStmt(s) => {
            for e in &mut s.exprs {
                if let Some(N::StatsElem(e)) = e.node.as_mut() {
                    one(visit, e.expr.as_deref_mut())?;
                }
            }
        }
        N::RuleStmt(r) => {
            one(visit, r.where_clause.as_deref_mut())?;
        }
        _ => {}
    }
    Ok(())
}

fn table_expressions(
    c: &mut pg_query::protobuf::CreateStmt,
    visit: Visit<'_>,
) -> crate::Result<()> {
    c.table_elts
        .iter_mut()
        .try_for_each(|n| definition_expressions(n, visit))?;
    if let Some(spec) = c.partspec.as_mut() {
        for p in &mut spec.part_params {
            if let Some(N::PartitionElem(e)) = p.node.as_mut() {
                one(visit, e.expr.as_deref_mut())?;
            }
        }
    }
    Ok(())
}

/// A column, a constraint, or an expression where a statement takes one
/// (`SET DEFAULT`).
fn definition_expressions(n: &mut Node, visit: Visit<'_>) -> crate::Result<()> {
    match n.node.as_mut() {
        Some(N::ColumnDef(c)) => {
            one(visit, c.raw_default.as_deref_mut())?;
            c.constraints
                .iter_mut()
                .try_for_each(|n| definition_expressions(n, visit))?;
        }
        Some(N::Constraint(c)) => {
            one(visit, c.raw_expr.as_deref_mut())?;
            one(visit, c.where_clause.as_deref_mut())?;
        }
        Some(N::PartitionCmd(_) | N::RangeVar(_) | N::List(_)) | None => {}
        Some(_) => visit(n)?,
    }
    Ok(())
}

fn one(visit: Visit<'_>, n: Option<&mut Node>) -> crate::Result<()> {
    n.map_or(Ok(()), visit)
}

fn pin_expr(n: &mut Node) -> crate::Result<()> {
    crate::walk_expr(n, &mut |n| {
        match n.node.as_mut() {
            Some(N::FuncCall(f)) => pin_call(f),
            Some(N::TypeCast(c)) => pin_cast(c),
            Some(N::SubLink(s)) => pin_query(s.subselect.as_deref_mut()),
            _ => {}
        }
        Ok(())
    })
}

fn pin_query(n: Option<&mut Node>) {
    let Some(n) = n.and_then(|n| n.node.as_mut()) else {
        return;
    };
    // SAFETY: the pointers `nodes_mut` hands out point into `n`, which
    // outlives the loop and is not otherwise touched while they are used. A
    // call's argument is replaced only after the walk collected every node,
    // and a literal has none below it.
    unsafe {
        for (n, _, _) in n.nodes_mut() {
            match n {
                pg_query::NodeMut::FuncCall(f) => pin_call(&mut *f),
                pg_query::NodeMut::TypeCast(c) => pin_cast(&mut *c),
                _ => {}
            }
        }
    }
}

fn pin_call(f: &mut pg_query::protobuf::FuncCall) {
    let [only] = f.funcname.as_slice() else {
        return;
    };
    let Some(N::String(name)) = only.node.as_ref() else {
        return;
    };
    let name = name.sval.clone();
    if matches!(name.as_str(), "nextval" | "currval" | "setval") {
        if let Some(arg) = f.args.first_mut() {
            pin_relation(arg);
        }
        return;
    }
    if let Some(u) = user_function_for(&name, &f.args) {
        if !u.name.starts_with("pg_temp.") {
            f.funcname.insert(0, string_node(&u.schema));
        }
    }
}

fn pin_cast(c: &mut TypeCast) {
    if c.type_name.as_ref().is_some_and(is_regclass) {
        if let Some(key) = c.arg.as_deref().and_then(literal_relation) {
            set_literal(c.arg.as_deref_mut(), key);
        }
    }
}

fn string_node(v: &str) -> Node {
    Node {
        node: Some(N::String(pg_query::protobuf::String { sval: v.into() })),
    }
}

fn is_regclass(t: &TypeName) -> bool {
    t.array_bounds.is_empty()
        && matches!(
            t.names.last().and_then(|n| n.node.as_ref()),
            Some(N::String(s)) if s.sval == "regclass"
        )
}

/// The relation the literal `n` names, as `schema.name`; `None` when it is
/// no literal or names nothing there is.
fn literal_relation(n: &Node) -> Option<String> {
    let Some(N::AConst(c)) = n.node.as_ref() else {
        return None;
    };
    let Some(Val::Sval(text)) = c.val.as_ref() else {
        return None;
    };
    let text = text.sval.trim();
    // A qualified name already says where it is.
    if text.is_empty() || text.contains('.') || text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let name = match text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
        Some(quoted) => quoted.replace("\"\"", "\""),
        None => text.to_lowercase(),
    };
    let key = resolve_unqualified(&name);
    if !crate::schemas::relation_exists(&key) || crate::is_pg_catalog_relation(&key) {
        return None;
    }
    let (schema, name) = split_key(&key);
    (!schema.starts_with("pg_temp")).then(|| dotted(&schema, &name))
}

fn set_literal(n: Option<&mut Node>, text: String) {
    if let Some(N::AConst(c)) = n.and_then(|n| n.node.as_mut()) {
        if let Some(Val::Sval(s)) = c.val.as_mut() {
            s.sval = text;
        }
    }
}

/// `nextval('sq')`'s argument as `nextval('s.sq'::regclass)`'s.
fn pin_relation(arg: &mut Node) {
    let Some(text) = literal_relation(arg) else {
        return;
    };
    set_literal(Some(arg), text);
    let literal = std::mem::take(arg);
    *arg = Node {
        node: Some(N::TypeCast(Box::new(TypeCast {
            arg: Some(Box::new(literal)),
            type_name: Some(TypeName {
                names: vec![string_node("regclass")],
                typemod: -1,
                location: -1,
                ..Default::default()
            }),
            location: -1,
        }))),
    };
}

fn unquoted(token: &str) -> String {
    match token.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
        Some(q) => q.replace("\"\"", "\""),
        None => token.to_string(),
    }
}

/// How many arguments the call whose `(` is the token `open` of `t` has.
fn argument_count(open: usize, text: &dyn Fn(usize) -> String, len: usize) -> usize {
    if text(open + 1) == ")" {
        return 0;
    }
    let (mut depth, mut count) = (0usize, 1);
    for i in open..len {
        match text(i).as_str() {
            "(" | "[" => depth += 1,
            ")" | "]" if depth <= 1 => break,
            ")" | "]" => depth -= 1,
            "," if depth == 1 => count += 1,
            _ => {}
        }
    }
    count
}

/// `sql` with each call `schema.name(` replaced by what `call` answers for
/// it and its number of arguments, and each `'name'::regclass` by what `relation` does; `None` from
/// either leaves the text. `None` when nothing changed.
fn rewritten(
    sql: &str,
    call: &dyn Fn(&str, &str, usize) -> Option<String>,
    relation: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    if !sql.contains('.') && !sql.contains("::") {
        return None;
    }
    let t = pg_query::scan(sql).ok()?.tokens;
    let text = |i: usize| {
        t.get(i)
            .map_or("", |k| &sql[k.start as usize..k.end as usize])
    };
    let mut out = String::with_capacity(sql.len());
    let mut cursor = 0;
    let mut i = 0;
    while i < t.len() {
        let from = t[i].start as usize;
        if text(i + 1) == "." && text(i + 3) == "(" && (i == 0 || text(i - 1) != ".") {
            let nargs = argument_count(i + 3, &|k| text(k).to_string(), t.len());
            if let Some(new) = call(&unquoted(text(i)), &unquoted(text(i + 2)), nargs) {
                out.push_str(&sql[cursor..from]);
                out.push_str(&new);
                cursor = t[i + 2].end as usize;
            }
            i += 3;
            continue;
        }
        if t[i].token == Token::Sconst as i32
            && text(i + 1) == "::"
            && text(i + 2).eq_ignore_ascii_case("regclass")
        {
            let lit = text(i);
            if let Some(new) = lit
                .strip_prefix('\'')
                .and_then(|l| l.strip_suffix('\''))
                .and_then(|l| relation(&l.replace("''", "'")))
            {
                out.push_str(&sql[cursor..from]);
                out.push_str(&crate::scalar::quote_literal(&new));
                cursor = t[i].end as usize;
            }
        }
        i += 1;
    }
    if cursor == 0 {
        return None;
    }
    out.push_str(&sql[cursor..]);
    Some(out)
}

/// Stored SQL as PostgreSQL prints it to this session: a user function by
/// its name alone where the search path finds it.
pub fn shown(sql: &str) -> String {
    let user = user_functions();
    if user.is_empty() || !sql.contains('.') {
        return sql.to_string();
    }
    rewritten(
        sql,
        &|schema, name, _| {
            user.iter()
                .any(|u| u.schema == schema && u.name == name)
                .then(|| function_text(schema, name))
        },
        &|_| None,
    )
    .unwrap_or_else(|| sql.to_string())
}

/// [`shown`], and each relation constant (`'s.sq'::regclass`) and user type
/// likewise by its name alone where the path finds it.
pub fn printed(sql: &str) -> String {
    crate::scalar::regclass_constants_visible(&shown(sql))
}

/// Stored SQL after the function `from`, `(schema, name)`, became `to`, or
/// `None` when it does not call it. `takes` tells its calls from another
/// overload's by their number of arguments.
pub fn function_moved(
    sql: &str,
    from: (&str, &str),
    to: (&str, &str),
    takes: &dyn Fn(usize) -> bool,
) -> Option<String> {
    rewritten(
        sql,
        &|schema, name, n| ((schema, name) == from && takes(n)).then(|| dotted(to.0, to.1)),
        &|_| None,
    )
}

/// Stored SQL after the relation of the key `from` took the key `to`, or
/// `None` when it names none such as a `regclass`.
pub fn relation_moved(sql: &str, from: &str, to: &str) -> Option<String> {
    let text = |key: &str| {
        let (schema, name) = split_key(key);
        dotted(&schema, &name)
    };
    let (from, to) = (text(from), text(to));
    rewritten(sql, &|_, _, _| None, &|r| (r == from).then(|| to.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moved_object_is_followed_in_stored_sql() {
        let sql = "((s.fd(1) + nextval('s.sq'::regclass)) > x.fd(2))";
        assert_eq!(
            function_moved(sql, ("s", "fd"), ("s", "Fe"), &|n| n == 1).as_deref(),
            Some("((s.\"Fe\"(1) + nextval('s.sq'::regclass)) > x.fd(2))")
        );
        assert_eq!(
            function_moved(sql, ("s", "fd"), ("s", "Fe"), &|n| n == 0),
            None
        );
        assert_eq!(
            function_moved(sql, ("public", "fd"), ("s", "fe"), &|_| true),
            None
        );
        assert_eq!(
            relation_moved("nextval('public.sq'::regclass)", "sq", "sq2").as_deref(),
            Some("nextval('public.sq2'::regclass)")
        );
        assert_eq!(relation_moved(sql, "sq", "sq2"), None);
    }
}
