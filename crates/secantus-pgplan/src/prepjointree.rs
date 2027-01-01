//! PostgreSQL's `pull_up_subqueries` (`prepjointree.c`) for a statement
//! that is RUN: a simple FROM-subquery is merged into the query that reads
//! it, before any join or scan is planned.
//!
//! Left where it is, a subquery is computed whole: every output of every
//! row, whatever the query around it keeps or reads. Merged, its relations
//! are the query's own, so a WHERE on one of its columns reaches the scan
//! the column comes from, and an output is computed only for the rows that
//! reach the select list. asyncpg's type query is the case that showed it
//! (`INTRO_LOOKUP_TYPES`): a derived table over `pg_type` with four
//! sublinks a row, read for a handful of types.
//!
//! What `is_simple_subquery` refuses is refused here: a set operation, an
//! aggregate, a window function, a set-returning or volatile output, GROUP
//! BY, HAVING, DISTINCT, ORDER BY, LIMIT, FOR UPDATE, a WITH, an empty FROM.
//! So is a `MATERIALIZED` CTE's body, and a view, whose columns are the
//! view's own in a RowDescription here (and which a `security_barrier`
//! keeps whole in PostgreSQL).
//!
//! Each output is an expression over the subquery's relations, and replaces
//! every reference to its column. Below the nullable side of an outer join
//! PostgreSQL wraps such an expression in a PlaceHolderVar, evaluated under
//! the join so that it goes to NULL with it; there is no such node here, so
//! on that side only a subquery whose read outputs are plain columns is
//! merged.
//!
//! The rewrite works on names, so it declines -- the query then runs as
//! written -- wherever a name could come to mean something else: a
//! reference it cannot bind to one FROM item, a whole-row reference, a
//! USING, NATURAL or aliased join, a LATERAL item. A rewritten query that
//! does not plan is planned as written, so an error is always the written
//! query's own.
//!
//! A subquery that stays one is still not computed whole: the query's
//! conditions on it alone move into it ([`subquery_push_qual`]).

use super::subquery_pullup::{and_args, and_of, string_fields, string_node};
use super::*;
use pg_query::protobuf::{ColumnRef, JoinType, Node, SelectStmt};

thread_local! {
    /// Set while the query level being planned has had its chance: the
    /// rewrites `plan_select` makes of one level plan it again, and some
    /// make a FROM subquery of their own, which must stay one.
    static LEVEL_DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Set while an EXPLAIN is planned: its pull-up is `subquery_pullup`'s,
    /// which models what PostgreSQL prints.
    static EXPLAINING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// How many levels around this one were planned as written because
    /// their rewritten form did not plan.
    static FALLBACKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A nested pair of fallbacks is enough: each doubles the planning below it.
const MAX_FALLBACKS: usize = 2;

/// Restores a flag when dropped.
struct Restore(&'static std::thread::LocalKey<std::cell::Cell<bool>>, bool);

impl Drop for Restore {
    fn drop(&mut self) {
        self.0.with(|c| c.set(self.1));
    }
}

fn set(flag: &'static std::thread::LocalKey<std::cell::Cell<bool>>, to: bool) -> Restore {
    Restore(flag, flag.with(|c| c.replace(to)))
}

/// Run `f`, which plans a query level of its own (a FROM subquery's body, a
/// set operation's arm).
pub(crate) fn new_level<R>(f: impl FnOnce() -> R) -> R {
    let _level = set(&LEVEL_DONE, false);
    f()
}

/// Run `f`, which plans the statement an EXPLAIN draws.
pub(crate) fn explaining<R>(f: impl FnOnce() -> R) -> R {
    let _explain = set(&EXPLAINING, true);
    f()
}

/// Plan `s` with its simple FROM-subqueries pulled up, or `None` when it
/// has none (or this level has been through here).
pub(crate) fn plan(
    s: &SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<Result<Statement>> {
    if LEVEL_DONE.with(std::cell::Cell::get) || EXPLAINING.with(std::cell::Cell::get) {
        return None;
    }
    if !s.from_clause.iter().any(has_subselect) {
        return None;
    }
    let _level = set(&LEVEL_DONE, true);
    let written = || plan_select(s, lookup, params);
    if FALLBACKS.with(std::cell::Cell::get) >= MAX_FALLBACKS {
        return Some(written());
    }
    let pulled = pull_up(s, lookup, params);
    let pushed = subquery_push_qual::push_down(pulled.as_ref().unwrap_or(s), lookup, params);
    let Some(pulled) = pushed.or(pulled) else {
        return Some(written());
    };
    // Planning a FROM item with a side effect runs it, so such a query is
    // planned once (RP-476). What was pushed into it plans (`push_down`).
    if from_calls_volatile(&pulled) {
        return Some(plan_select(&pulled, lookup, params));
    }
    let joins = crate::joins::planned_joins_len();
    let warnings = crate::warnings_len();
    let notices = crate::fts::notices_len();
    if let Ok(planned) = plan_select(&pulled, lookup, params) {
        return Some(Ok(planned));
    }
    crate::joins::truncate_planned_joins(joins);
    crate::truncate_warnings(warnings);
    crate::fts::truncate_notices(notices);
    struct Fallback;
    impl Drop for Fallback {
        fn drop(&mut self) {
            FALLBACKS.with(|f| f.set(f.get().saturating_sub(1)));
        }
    }
    FALLBACKS.with(|f| f.set(f.get() + 1));
    let _fallback = Fallback;
    Some(written())
}

fn has_subselect(n: &Node) -> bool {
    match n.node.as_ref() {
        Some(N::RangeSubselect(_)) => true,
        Some(N::JoinExpr(j)) => [j.larg.as_deref(), j.rarg.as_deref()]
            .into_iter()
            .flatten()
            .any(has_subselect),
        _ => false,
    }
}

/// `s` with every simple FROM-subquery merged into it, one at a time: what
/// one brings up may be simple in turn.
fn pull_up(
    s: &SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<SelectStmt> {
    // A select that is not one query over its FROM, one that locks rows
    // (its clauses name the FROM items), and a table under row-level
    // security, whose policy quals this server reads as a subquery's WHERE
    // and which must run before the query's own.
    if s.op != pg_query::protobuf::SetOperation::SetopNone as i32
        || s.with_clause.is_some()
        || !s.values_lists.is_empty()
        || !s.locking_clause.is_empty()
        || rls::active()
    {
        return None;
    }
    let mut out: Option<SelectStmt> = None;
    while let Some(next) = pull_up_one(out.as_ref().unwrap_or(s), lookup, params) {
        cancel::check().ok()?;
        out = Some(next);
    }
    // A function with a side effect in FROM runs as its source is planned,
    // so a query holding one is planned once (RP-476). And a column beside
    // one grouped by is the subquery's, which has no primary key to depend
    // on (`check_functional_grouping` reads the query as written).
    out.filter(|p| {
        !from_calls_volatile(p)
            && (p.group_clause.is_empty()
                || matches!(functional_grouping::rewrite(p, lookup), Ok(None)))
    })
}

/// One FROM item of a query level: the name it is read under, where it is
/// (its index in the FROM list, then 0 for a join's left side and 1 for its
/// right), and whether a join above it can null-extend it.
pub(super) struct Item<'a> {
    pub(super) name: String,
    pub(super) path: Vec<usize>,
    pub(super) nullable: bool,
    pub(super) node: &'a Node,
    columns: std::cell::OnceCell<Option<Vec<String>>>,
}

impl Item<'_> {
    /// Its columns, when they can be told.
    pub(super) fn columns(
        &self,
        lookup: &dyn Fn(&str) -> Option<TableDef>,
        params: &[Bson],
    ) -> Option<&[String]> {
        self.columns
            .get_or_init(|| item_columns(self.node, lookup, params))
            .as_deref()
    }
}

fn item_columns(
    n: &Node,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<Vec<String>> {
    let (base, alias) = match n.node.as_ref()? {
        N::RangeVar(r) => {
            let def = lookup(&relation_name(r))?;
            let names = def.columns.iter().map(|c| c.name.clone()).collect();
            (names, r.alias.as_ref())
        }
        N::RangeSubselect(rs) => {
            let Some(N::SelectStmt(body)) = rs.subquery.as_deref()?.node.as_ref() else {
                return None;
            };
            (body_columns(body, lookup, params)?, rs.alias.as_ref())
        }
        // Named by planning it, its alias's column list included.
        N::RangeFunction(rf) => return crate::joins::function_columns(rf, lookup, params),
        _ => return None,
    };
    renamed(base, alias)
}

/// `names` with an alias's column list over the first of them.
fn renamed(
    mut names: Vec<String>,
    alias: Option<&pg_query::protobuf::Alias>,
) -> Option<Vec<String>> {
    let given: Vec<String> = alias
        .map(|a| a.colnames.iter().filter_map(alias_colname).collect())
        .unwrap_or_default();
    if given.len() > names.len() {
        return None;
    }
    for (slot, name) in names.iter_mut().zip(given) {
        *slot = name;
    }
    Some(names)
}

/// The names of a subquery body's outputs.
fn body_columns(
    body: &SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<Vec<String>> {
    if let Some(l) = body.larg.as_deref() {
        return body_columns(l, lookup, params);
    }
    if let Some(row) = body.values_lists.first() {
        let Some(N::List(l)) = row.node.as_ref() else {
            return None;
        };
        return Some((1..=l.items.len()).map(|i| format!("column{i}")).collect());
    }
    if body.with_clause.is_some() {
        return None;
    }
    let mut out = Vec::new();
    for t in &body.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_ref() else {
            return None;
        };
        let val = rt.val.as_deref()?;
        match star_of(val) {
            Some(rel) => {
                let items = items_of(&body.from_clause, true)?;
                let mut named = false;
                for i in items.iter().filter(|i| rel.is_none_or(|r| r == i.name)) {
                    out.extend(i.columns(lookup, params)?.iter().cloned());
                    named = true;
                }
                if !named {
                    return None;
                }
            }
            None if !rt.name.is_empty() => out.push(rt.name.clone()),
            None => out.push(expression_column_name(val)),
        }
    }
    Some(out)
}

/// `Some(None)` for `*`, `Some(Some(rel))` for `rel.*`.
pub(super) fn star_of(val: &Node) -> Option<Option<&str>> {
    let Some(N::ColumnRef(c)) = val.node.as_ref() else {
        return None;
    };
    match c.fields.as_slice() {
        [s] if matches!(s.node.as_ref(), Some(N::AStar(_))) => Some(None),
        [q, s] if matches!(s.node.as_ref(), Some(N::AStar(_))) => match q.node.as_ref() {
            Some(N::String(q)) => Some(Some(&q.sval)),
            _ => None,
        },
        _ => None,
    }
}

/// The items of a FROM list, or `None` where a name in it may mean more
/// than an item's column: two items of one name, a LATERAL item or a
/// function that reads the items before it, an aliased join, and -- `plain`
/// -- a USING or NATURAL one, which merges columns.
pub(super) fn items_of(from: &[Node], plain: bool) -> Option<Vec<Item<'_>>> {
    fn add<'a>(
        n: &'a Node,
        path: Vec<usize>,
        nullable: bool,
        plain: bool,
        out: &mut Vec<Item<'a>>,
    ) -> Option<()> {
        let name = match n.node.as_ref()? {
            N::JoinExpr(j) => {
                if j.alias.is_some()
                    || j.join_using_alias.is_some()
                    || (plain && (j.is_natural || !j.using_clause.is_empty()))
                {
                    return None;
                }
                let (l, r) = match JoinType::try_from(j.jointype).ok()? {
                    JoinType::JoinInner => (false, false),
                    JoinType::JoinLeft => (false, true),
                    JoinType::JoinRight => (true, false),
                    JoinType::JoinFull => (true, true),
                    _ => return None,
                };
                for (side, at, null) in [(j.larg.as_deref(), 0, l), (j.rarg.as_deref(), 1, r)] {
                    let mut path = path.clone();
                    path.push(at);
                    add(side?, path, nullable || null, plain, out)?;
                }
                return Some(());
            }
            N::RangeVar(r) => match r.alias.as_ref() {
                Some(a) => a.aliasname.clone(),
                None => r.relname.clone(),
            },
            N::RangeSubselect(rs) if !rs.lateral => rs.alias.as_ref()?.aliasname.clone(),
            N::RangeFunction(rf) => {
                if rf.functions.iter().any(|f| match f.node.as_ref() {
                    Some(N::List(l)) => l.items.iter().any(reads_a_column),
                    _ => reads_a_column(f),
                }) {
                    return None;
                }
                correlated::range_function_visible_name(rf)?
            }
            _ => return None,
        };
        if out.iter().any(|i| i.name == name) {
            return None;
        }
        out.push(Item {
            name,
            path,
            nullable,
            node: n,
            columns: std::cell::OnceCell::new(),
        });
        Some(())
    }
    let mut out = Vec::new();
    for (i, n) in from.iter().enumerate() {
        add(n, vec![i], false, plain, &mut out)?;
    }
    Some(out)
}

fn reads_a_column(n: &Node) -> bool {
    expr_any(n, &|n| matches!(n.node.as_ref(), Some(N::ColumnRef(_))))
}

/// A subquery as its parent takes it: its FROM list, its WHERE, and each
/// output's name and expression, every relation named apart from the
/// parent's and every column qualified.
struct Pulled {
    from: Vec<Node>,
    quals: Option<Node>,
    outputs: Vec<(String, Node)>,
}

/// `is_simple_subquery`.
fn is_simple(body: &SelectStmt) -> bool {
    body.op == pg_query::protobuf::SetOperation::SetopNone as i32
        && body.with_clause.is_none()
        && body.group_clause.is_empty()
        && body.having_clause.is_none()
        && body.distinct_clause.is_empty()
        && body.limit_count.is_none()
        && body.limit_offset.is_none()
        && body.sort_clause.is_empty()
        && body.window_clause.is_empty()
        && body.locking_clause.is_empty()
        && body.into_clause.is_none()
        && body.values_lists.is_empty()
        && !body.from_clause.is_empty()
        && !has_aggregate(body)
        && !has_window(body)
        && materialized_cte(body).is_none()
}

/// May an output with this node in it be moved and evaluated where its
/// column is read? Not one that returns a set or is volatile (a sublink's
/// own text included), nor a sublink still unresolved.
pub(super) fn is_movable(val: &Node) -> bool {
    if correlated::has_volatile_call(val) {
        return false;
    }
    !expr_any(val, &|n| match n.node.as_ref() {
        Some(N::SubLink(_)) => true,
        Some(N::FuncCall(f)) => {
            srf_place::is_srf(f)
                // A user function whose overload is not settled here.
                || func_name(f).is_some_and(|name| {
                    correlated::user_function_named(&name)
                        && correlated::user_function_for(&name, &f.args).is_none()
                })
                || correlated::correlated_sql(f).is_some_and(|sql| !sql_is_stable(&sql))
        }
        _ => false,
    })
}

/// Is a correlated sublink's query free of volatile calls
/// (`contain_volatile_functions` walks into a SubLink's query)?
fn sql_is_stable(sql: &str) -> bool {
    let Ok(parsed) = parse_one(sql) else {
        return false;
    };
    !parsed.nodes().iter().any(|(n, _, _, _)| match n {
        pg_query::NodeRef::FuncCall(f) => {
            correlated::has_volatile_call(&Node {
                node: Some(N::FuncCall(Box::new((*f).clone()))),
            }) || correlated::correlated_sql(f).is_some_and(|sql| !sql_is_stable(&sql))
        }
        _ => false,
    })
}

/// The FROM items of a subquery's body, for the references in it: `named`
/// is the name each item goes by from now on.
pub(super) struct Scope<'a> {
    pub(super) items: &'a [Item<'a>],
    pub(super) named: &'a dyn Fn(&str) -> String,
    pub(super) lookup: &'a dyn Fn(&str) -> Option<TableDef>,
    pub(super) params: &'a [Bson],
}

impl Scope<'_> {
    /// The item and the column a reference in the body reads.
    fn bind(&self, c: &ColumnRef) -> Option<Vec<Node>> {
        let parts = string_fields(c)?;
        let (item, col) = match parts.as_slice() {
            [col] => {
                let mut owner = None;
                for i in self.items {
                    if i.columns(self.lookup, self.params)?.contains(col) {
                        if owner.is_some() {
                            return None;
                        }
                        owner = Some(i);
                    }
                }
                (owner?, col)
            }
            [rel, col] => {
                let i = self.items.iter().find(|i| i.name == *rel)?;
                if !i.columns(self.lookup, self.params)?.contains(col) {
                    return None;
                }
                (i, col)
            }
            _ => return None,
        };
        Some(vec![
            string_node(&(self.named)(&item.name)),
            string_node(col),
        ])
    }

    /// `n` with every column qualified, or `None` where one cannot be.
    pub(super) fn qualified(&self, n: &Node) -> Option<Node> {
        let mut n = n.clone();
        let mut ok = true;
        walk_expr(&mut n, &mut |x| {
            match x.node.as_mut() {
                Some(N::ColumnRef(c)) => match self.bind(c) {
                    Some(fields) => c.fields = fields,
                    None => ok = false,
                },
                Some(N::SubLink(_)) => ok = false,
                _ => {}
            }
            Ok(())
        })
        .ok()?;
        ok.then_some(n)
    }
}

/// What the subquery `rs` merges as, its relations' names kept clear of
/// `taken`.
fn pulled(
    rs: &pg_query::protobuf::RangeSubselect,
    taken: &[String],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<Pulled> {
    let alias = rs.alias.as_ref()?;
    let Some(N::SelectStmt(body)) = rs.subquery.as_deref()?.node.as_ref() else {
        return None;
    };
    if !is_simple(body) || expanded_view_oid(&alias.aliasname).is_some() {
        return None;
    }
    let items = items_of(&body.from_clause, false)?;
    let merges = items_of(&body.from_clause, true).is_none();
    // `set_rtable_names`: `t`, `t_1`, ...
    let mut used: Vec<String> = taken.to_vec();
    used.extend(items.iter().map(|i| i.name.clone()));
    let mut names: Vec<(String, String)> = Vec::new();
    for i in &items {
        if !taken.contains(&i.name) {
            continue;
        }
        let new = (1..)
            .map(|n| format!("{}_{n}", i.name))
            .find(|n| !used.contains(n))?;
        used.push(new.clone());
        names.push((i.name.clone(), new));
    }
    let named = |old: &str| -> String {
        names
            .iter()
            .find(|(o, _)| o == old)
            .map_or_else(|| old.to_string(), |(_, n)| n.clone())
    };
    let scope = Scope {
        items: &items,
        named: &named,
        lookup,
        params,
    };
    let mut outputs: Vec<(String, Node)> = Vec::new();
    for t in &body.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_ref() else {
            return None;
        };
        let val = rt.val.as_deref()?;
        if let Some(rel) = star_of(val) {
            // A merging join's star is not its items' columns in order.
            if merges {
                return None;
            }
            let mut found = false;
            for i in items.iter().filter(|i| rel.is_none_or(|r| r == i.name)) {
                found = true;
                let name = named(&i.name);
                for c in i.columns(lookup, params)? {
                    outputs.push((c.clone(), column_node(&name, c)));
                }
            }
            if !found {
                return None;
            }
            continue;
        }
        if !is_movable(val) {
            return None;
        }
        let name = if rt.name.is_empty() {
            expression_column_name(val)
        } else {
            rt.name.clone()
        };
        outputs.push((name, resolved_literal(scope.qualified(val)?)?));
    }
    let given = renamed(
        outputs.iter().map(|(n, _)| n.clone()).collect(),
        Some(alias),
    )?;
    for (o, name) in outputs.iter_mut().zip(given) {
        o.0 = name;
    }
    let quals = match body.where_clause.as_deref() {
        Some(w) => Some(scope.qualified(w)?),
        None => None,
    };
    let mut from = body.from_clause.clone();
    if !names.is_empty() {
        for n in &mut from {
            rename_items(n, &names)?;
        }
    }
    Some(Pulled {
        from,
        quals,
        outputs,
    })
}

pub(super) fn column_node(rel: &str, col: &str) -> Node {
    Node {
        node: Some(N::ColumnRef(ColumnRef {
            fields: vec![string_node(rel), string_node(col)],
            location: -1,
        })),
    }
}

/// An output that is a literal of no type is `text` as a subquery's column
/// (`resolveTargetListUnknowns`), and would take its context's type where
/// the column is read. A parameter's type is the column's too: `None`.
pub(super) fn resolved_literal(val: Node) -> Option<Node> {
    use pg_query::protobuf::a_const::Val;
    let unknown = match val.node.as_ref() {
        Some(N::AConst(a)) => a.isnull || matches!(a.val, Some(Val::Sval(_))),
        Some(N::ParamRef(_)) => return None,
        _ => false,
    };
    if !unknown {
        return Some(val);
    }
    Some(Node {
        node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
            arg: Some(Box::new(val)),
            type_name: Some(type_name_node("text")),
            location: -1,
        }))),
    })
}

/// Read the FROM item `n` under its new names, where `names` has one.
fn rename_items(n: &mut Node, names: &[(String, String)]) -> Option<()> {
    let new = |old: &str| names.iter().find(|(o, _)| o == old).map(|(_, n)| n.clone());
    match n.node.as_mut()? {
        N::RangeVar(r) => {
            let shown = r
                .alias
                .as_ref()
                .map_or(r.relname.as_str(), |a| a.aliasname.as_str());
            if let Some(name) = new(shown) {
                r.alias.get_or_insert_with(Default::default).aliasname = name;
            }
        }
        N::RangeSubselect(rs) => {
            let alias = rs.alias.as_mut()?;
            if let Some(name) = new(&alias.aliasname) {
                // A view's subquery is known by its name.
                if expanded_view_oid(&alias.aliasname).is_some() {
                    return None;
                }
                alias.aliasname = name;
            }
        }
        // A scalar function's alias names its column too.
        N::RangeFunction(rf) => {
            let shown = correlated::range_function_visible_name(rf)?;
            if let Some(name) = new(&shown) {
                let alias = rf.alias.as_mut().filter(|a| !a.colnames.is_empty())?;
                alias.aliasname = name;
            }
        }
        N::JoinExpr(j) => {
            for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
                .into_iter()
                .flatten()
            {
                rename_items(side, names)?;
            }
            // A bare name in an ON reads the join's own sides, as before.
            if let Some(q) = j.quals.as_deref_mut() {
                let mut ok = true;
                walk_expr(q, &mut |x| {
                    match x.node.as_mut() {
                        Some(N::ColumnRef(c)) => match string_fields(c).as_deref() {
                            Some([_]) => {}
                            Some([rel, col]) => {
                                if let Some(name) = new(rel) {
                                    c.fields = vec![string_node(&name), string_node(col)];
                                }
                            }
                            _ => ok = false,
                        },
                        Some(N::SubLink(_)) => ok = false,
                        _ => {}
                    }
                    Ok(())
                })
                .ok()?;
                if !ok {
                    return None;
                }
            }
        }
        _ => return None,
    }
    Some(())
}

/// `s` with its first simple subquery merged into it.
fn pull_up_one(
    s: &SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<SelectStmt> {
    if !s.from_clause.iter().any(has_subselect) {
        return None;
    }
    let items = items_of(&s.from_clause, true)?;
    let taken: Vec<String> = items.iter().map(|i| i.name.clone()).collect();
    items
        .iter()
        .filter(|i| matches!(i.node.node.as_ref(), Some(N::RangeSubselect(_))))
        .find_map(|i| {
            let Some(N::RangeSubselect(rs)) = i.node.node.as_ref() else {
                return None;
            };
            let sub = pulled(rs, &taken, lookup, params)?;
            merged(s, &items, i, sub, lookup, params)
        })
}

/// `s` with the item `at` replaced by `sub`.
fn merged(
    s: &SelectStmt,
    items: &[Item<'_>],
    at: &Item<'_>,
    sub: Pulled,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<SelectStmt> {
    let mut out = s.clone();
    expand_targets(&mut out, items, at, &sub)?;
    // An output's name, which a bare ORDER BY, GROUP BY or DISTINCT ON item
    // may be rather than a column's (`findTargetlistEntrySQL92`).
    let named: Vec<String> = out
        .target_list
        .iter()
        .filter_map(|t| match t.node.as_ref() {
            Some(N::ResTarget(rt)) if !rt.name.is_empty() => Some(rt.name.clone()),
            _ => None,
        })
        .collect();
    let binder = Binder {
        items,
        at,
        sub: &sub,
        read: std::cell::RefCell::new(vec![false; sub.outputs.len()]),
        lookup,
        params,
    };
    for t in &mut out.target_list {
        binder.rewrite(t)?;
    }
    for n in [
        out.where_clause.as_deref_mut(),
        out.having_clause.as_deref_mut(),
    ]
    .into_iter()
    .flatten()
    .chain(out.window_clause.iter_mut())
    {
        binder.rewrite(n)?;
    }
    for item in &mut out.from_clause {
        rewrite_join_quals(item, &binder)?;
    }
    for (n, group) in (out.sort_clause.iter_mut().map(|n| (n, false)))
        .chain(out.distinct_clause.iter_mut().map(|n| (n, false)))
        .chain(out.group_clause.iter_mut().map(|n| (n, true)))
    {
        binder.rewrite_item(n, group, &named)?;
    }
    // An output nothing reads is dropped. One that is more than a column
    // could be refused by parse analysis, so its subquery must plan.
    let read = binder.read.into_inner();
    let unread_expression = sub
        .outputs
        .iter()
        .zip(&read)
        .any(|((_, e), read)| !read && !is_plain(e));
    if unread_expression {
        let Some(N::RangeSubselect(rs)) = at.node.node.as_ref() else {
            return None;
        };
        let Some(N::SelectStmt(body)) = rs.subquery.as_deref()?.node.as_ref() else {
            return None;
        };
        if !prune_outputs::body_plans(body, lookup, params) {
            return None;
        }
    }
    // The checks of GROUP BY and DISTINCT (`check_ungrouped_columns`) read
    // the query as written, where each output is a column of its own: one
    // that is part of another, or that reads no column, would pass here
    // ungrouped.
    if !out.distinct_clause.is_empty()
        || !out.group_clause.is_empty()
        || out.having_clause.is_some()
        || has_aggregate(&out)
    {
        let used: Vec<&Node> = sub
            .outputs
            .iter()
            .zip(&read)
            .filter_map(|((_, e), read)| read.then_some(e))
            .collect();
        let told_apart = used.iter().enumerate().all(|(i, e)| {
            reads_a_column(e)
                && used
                    .iter()
                    .enumerate()
                    .all(|(j, other)| i == j || !expr_any(e, &|n| same_expression(n, other)))
        });
        if !told_apart {
            return None;
        }
    }
    let Pulled {
        mut from,
        mut quals,
        outputs,
    } = sub;
    if at.nullable {
        // No PlaceHolderVar: only a column goes to NULL with its relation.
        let columns_only = outputs
            .iter()
            .zip(&read)
            .all(|((_, e), read)| !read || matches!(e.node.as_ref(), Some(N::ColumnRef(_))));
        if !columns_only {
            return None;
        }
    }
    if let ([top], false) = (at.path.as_slice(), at.nullable) {
        out.from_clause.splice(*top..*top + 1, from);
    } else {
        // A join's side is one item: a FROM list is a cross join.
        let mut item = from.remove(0);
        for next in from {
            item = Node {
                node: Some(N::JoinExpr(Box::new(pg_query::protobuf::JoinExpr {
                    jointype: JoinType::JoinInner as i32,
                    larg: Some(Box::new(item)),
                    rarg: Some(Box::new(next)),
                    ..Default::default()
                }))),
            };
        }
        // Under an outer join that null-extends it, the WHERE stays below:
        // in its own inner join's ON.
        if at.nullable {
            if let Some(q) = quals.take() {
                let Some(N::JoinExpr(j)) = item.node.as_mut() else {
                    return None;
                };
                if j.jointype != JoinType::JoinInner as i32
                    || j.is_natural
                    || !j.using_clause.is_empty()
                {
                    return None;
                }
                j.quals = Some(Box::new(conjoined(j.quals.take().map(|q| *q), q)));
            }
        }
        *slot_at(&mut out.from_clause, &at.path)? = item;
    }
    // Its quals go before the parent's (`deconstruct_recurse` distributes
    // the lower jointree's first).
    if let Some(q) = quals {
        let own = out.where_clause.take().map(|w| *w);
        out.where_clause = Some(Box::new(match own {
            Some(w) => conjoined(Some(q), w),
            None => q,
        }));
    }
    // What the walk did not reach would bind to whatever has the name now.
    let bare_left = N::SelectStmt(Box::new(SelectStmt {
        from_clause: Vec::new(),
        ..out.clone()
    }))
    .nodes()
    .into_iter()
    .any(|(n, _, _, _)| match n {
        pg_query::NodeRef::ColumnRef(c) => match string_fields(c).as_deref() {
            Some([name]) => !named.contains(name),
            Some([rel, _]) => *rel == at.name,
            Some(_) => true,
            None => c.fields.len() == 1,
        },
        pg_query::NodeRef::SubLink(_) => true,
        _ => false,
    });
    (!bare_left).then_some(out)
}

pub(super) fn conjoined(first: Option<Node>, then: Node) -> Node {
    let mut args = Vec::new();
    if let Some(f) = first {
        and_args(f, &mut args);
    }
    and_args(then, &mut args);
    and_of(args)
}

/// An output parse analysis cannot refuse once its columns are bound.
fn is_plain(e: &Node) -> bool {
    match e.node.as_ref() {
        Some(N::ColumnRef(_) | N::AConst(_)) => true,
        Some(N::TypeCast(t)) => matches!(
            t.arg.as_deref().and_then(|a| a.node.as_ref()),
            Some(N::AConst(a)) if a.isnull
        ),
        _ => false,
    }
}

/// The FROM item at `path`.
pub(super) fn slot_at<'a>(from: &'a mut [Node], path: &[usize]) -> Option<&'a mut Node> {
    let (first, rest) = path.split_first()?;
    let mut n = from.get_mut(*first)?;
    for side in rest {
        let Some(N::JoinExpr(j)) = n.node.as_mut() else {
            return None;
        };
        n = if *side == 0 {
            j.larg.as_deref_mut()?
        } else {
            j.rarg.as_deref_mut()?
        };
    }
    Some(n)
}

/// Each output of `s` by the name it has, and its stars written out as
/// `expandRelAttrs` does: `*` is each item's own, and the subquery's is its
/// columns.
fn expand_targets(
    s: &mut SelectStmt,
    items: &[Item<'_>],
    at: &Item<'_>,
    sub: &Pulled,
) -> Option<()> {
    let target = |name: &str, val: Node| Node {
        node: Some(N::ResTarget(Box::new(pg_query::protobuf::ResTarget {
            name: name.to_string(),
            val: Some(Box::new(val)),
            location: -1,
            ..Default::default()
        }))),
    };
    let own = |out: &mut Vec<Node>| {
        for (name, _) in &sub.outputs {
            out.push(target(name, column_node(&at.name, name)));
        }
    };
    // A column that shares its name is none a reference can name.
    let distinct = sub
        .outputs
        .iter()
        .enumerate()
        .all(|(i, (a, _))| sub.outputs[..i].iter().all(|(b, _)| a != b));
    let mut out = Vec::with_capacity(s.target_list.len());
    for mut t in std::mem::take(&mut s.target_list) {
        let Some(N::ResTarget(rt)) = t.node.as_mut() else {
            return None;
        };
        let val = rt.val.as_deref()?;
        match star_of(val) {
            Some(None) => {
                if !distinct {
                    return None;
                }
                for i in items {
                    if std::ptr::eq(i, at) {
                        own(&mut out);
                    } else {
                        out.push(Node {
                            node: Some(N::ResTarget(Box::new(pg_query::protobuf::ResTarget {
                                val: Some(Box::new(Node {
                                    node: Some(N::ColumnRef(ColumnRef {
                                        fields: vec![
                                            string_node(&i.name),
                                            Node {
                                                node: Some(N::AStar(pg_query::protobuf::AStar {})),
                                            },
                                        ],
                                        location: -1,
                                    })),
                                })),
                                location: -1,
                                ..Default::default()
                            }))),
                        });
                    }
                }
                continue;
            }
            Some(Some(rel)) if rel == at.name => {
                if !distinct {
                    return None;
                }
                own(&mut out);
                continue;
            }
            Some(Some(_)) => {}
            None if rt.name.is_empty() => rt.name = expression_column_name(val),
            None => {}
        }
        out.push(t);
    }
    s.target_list = out;
    Some(())
}

fn rewrite_join_quals(n: &mut Node, binder: &Binder<'_>) -> Option<()> {
    if let Some(N::JoinExpr(j)) = n.node.as_mut() {
        if let Some(q) = j.quals.as_deref_mut() {
            binder.rewrite(q)?;
        }
        for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
            .into_iter()
            .flatten()
        {
            rewrite_join_quals(side, binder)?;
        }
    }
    Some(())
}

/// What the parent's column references mean.
struct Binder<'a> {
    items: &'a [Item<'a>],
    at: &'a Item<'a>,
    sub: &'a Pulled,
    /// Which of the subquery's outputs the parent reads.
    read: std::cell::RefCell<Vec<bool>>,
    lookup: &'a dyn Fn(&str) -> Option<TableDef>,
    params: &'a [Bson],
}

enum Bound {
    /// The subquery's output, by position.
    Output(usize),
    /// Another item's column.
    Other(String),
}

impl Binder<'_> {
    /// What the reference `parts` reads; `Ok(None)` when no item has it.
    fn bind(&self, parts: &[String]) -> Option<Option<Bound>> {
        let output = |col: &str| -> Option<Option<usize>> {
            let mut hits = self
                .sub
                .outputs
                .iter()
                .enumerate()
                .filter(|(_, (n, _))| n == col)
                .map(|(i, _)| i);
            let first = hits.next();
            // 42702 is the written query's to raise.
            hits.next().is_none().then_some(first)
        };
        match parts {
            [col] => {
                let mut found = output(col)?.map(Bound::Output);
                for i in self.items.iter().filter(|i| !std::ptr::eq(*i, self.at)) {
                    if i.columns(self.lookup, self.params)?.contains(col) {
                        if found.is_some() {
                            return None;
                        }
                        found = Some(Bound::Other(i.name.clone()));
                    }
                }
                // An item's own name is its whole row.
                if found.is_none() && self.items.iter().any(|i| i.name == *col) {
                    return None;
                }
                Some(found)
            }
            [rel, col] if *rel == self.at.name => Some(Some(Bound::Output(output(col)??))),
            [rel, _] => self
                .items
                .iter()
                .any(|i| i.name == *rel)
                .then(|| Some(Bound::Other(rel.clone()))),
            _ => None,
        }
    }

    /// Rewrite every reference in the expression `n`, or `None` when one
    /// cannot be.
    fn rewrite(&self, n: &mut Node) -> Option<()> {
        // A node put in place of a reference is walked in its turn, and
        // reads the subquery's relations: names no item here has, which a
        // reference written here therefore may not use (42P01).
        if expr_any(n, &|x| match x.node.as_ref() {
            Some(N::ColumnRef(c)) => match string_fields(c).as_deref() {
                Some([rel, _]) => !self.items.iter().any(|i| i.name == *rel),
                _ => false,
            },
            _ => false,
        }) {
            return None;
        }
        let mut ok = true;
        walk_expr(n, &mut |x| {
            let replaced = match x.node.as_mut() {
                Some(N::ColumnRef(c)) => match self.replace(c) {
                    Some(r) => r,
                    None => {
                        ok = false;
                        None
                    }
                },
                // The values a correlated sublink takes from this row are
                // parameters typed by what they are: a column, or nothing.
                Some(N::FuncCall(f)) if correlated::is_correlated(f) => {
                    ok &= f.args.iter().skip(7).all(|a| match a.node.as_ref() {
                        Some(N::ColumnRef(c)) => self.takes_a_column(c),
                        Some(N::ParamRef(_)) => true,
                        _ => !reads_a_column(a),
                    });
                    None
                }
                Some(N::SubLink(_)) => {
                    ok = false;
                    None
                }
                _ => None,
            };
            if let Some(r) = replaced {
                *x = r;
            }
            Ok(())
        })
        .ok()?;
        ok.then_some(())
    }

    /// The node `c` becomes: `Some(None)` leaves it (qualified).
    fn replace(&self, c: &mut ColumnRef) -> Option<Option<Node>> {
        let Some(parts) = string_fields(c) else {
            // Another item's star is its own; `*` alone and the subquery's
            // are whole rows.
            return match star_of(&Node {
                node: Some(N::ColumnRef(c.clone())),
            }) {
                Some(Some(rel)) if rel != self.at.name => Some(None),
                _ => None,
            };
        };
        // A column of the subquery's own relations, put here already.
        if let [rel, _] = parts.as_slice() {
            if !self.items.iter().any(|i| i.name == *rel) && self.brought_up(rel) {
                return Some(None);
            }
        }
        match self.bind(&parts)?? {
            Bound::Output(i) => {
                if let Some(r) = self.read.borrow_mut().get_mut(i) {
                    *r = true;
                }
                Some(Some(self.sub.outputs[i].1.clone()))
            }
            Bound::Other(rel) => {
                if let [col] = parts.as_slice() {
                    c.fields = vec![string_node(&rel), string_node(col)];
                }
                Some(None)
            }
        }
    }

    /// Is `rel` one of the relations the subquery brings up, seen where an
    /// output put it?
    fn brought_up(&self, rel: &str) -> bool {
        items_of(&self.sub.from, false).is_some_and(|items| items.iter().any(|i| i.name == rel))
    }

    fn takes_a_column(&self, c: &ColumnRef) -> bool {
        let Some(parts) = string_fields(c) else {
            return false;
        };
        if let [rel, _] = parts.as_slice() {
            if !self.items.iter().any(|i| i.name == *rel) && self.brought_up(rel) {
                return true;
            }
        }
        match self.bind(&parts) {
            Some(Some(Bound::Output(i))) => {
                matches!(self.sub.outputs[i].1.node.as_ref(), Some(N::ColumnRef(_)))
            }
            Some(Some(Bound::Other(_))) => true,
            _ => false,
        }
    }

    /// Rewrite an item of ORDER BY, DISTINCT ON or GROUP BY. A bare name is
    /// an output's, where one has it, before a column's -- after one, in
    /// GROUP BY -- and a constant there is an output's position, so a
    /// reference that would become one is left to the written query.
    fn rewrite_item(&self, n: &mut Node, group: bool, named: &[String]) -> Option<()> {
        let item = match n.node.as_mut() {
            Some(N::SortBy(sb)) => sb.node.as_deref_mut()?,
            // A plain DISTINCT's.
            None => return Some(()),
            _ => n,
        };
        // GROUPING SETS null a grouped column where its set leaves it out,
        // which for an expression takes a PlaceHolderVar.
        if let Some(N::GroupingSet(_)) = item.node.as_ref() {
            return None;
        }
        if let Some(N::ColumnRef(c)) = item.node.as_ref() {
            let parts = string_fields(c)?;
            if let [name] = parts.as_slice() {
                if named.contains(name) {
                    if !group {
                        return Some(());
                    }
                    if self.bind(&parts)?.is_none() {
                        // An output's name, unless what comes up has a
                        // column of it.
                        let from = items_of(&self.sub.from, false)?;
                        for i in &from {
                            if i.columns(self.lookup, self.params)?.contains(name) {
                                return None;
                            }
                        }
                        return Some(());
                    }
                }
            }
            if let Some(Bound::Output(i)) = self.bind(&parts)? {
                if !matches!(
                    self.sub.outputs[i].1.node.as_ref(),
                    Some(N::ColumnRef(_) | N::AExpr(_) | N::FuncCall(_) | N::CaseExpr(_))
                ) {
                    return None;
                }
            }
        }
        self.rewrite(item)
    }
}
