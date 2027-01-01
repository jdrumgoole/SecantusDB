//! Correlated subqueries: a subquery whose value depends on the OUTER row.
//!
//! An uncorrelated subquery is run once at plan time and replaced by what it
//! returned (`resolve_one_sublink`). A correlated one has a different value
//! per outer row, so it is replaced instead by a call this module evaluates
//! PER ROW: its references to the outer query become `$N` parameters of the
//! stored inner SQL, and the outer query passes those columns as the call's
//! arguments. Everything around it -- a residual WHERE, a select-list
//! expression, a join -- already evaluates expressions per row, so the call
//! needs no new plan node.
//!
//! The inner query is planned and run by the EXECUTOR's runner, installed for
//! the duration of a statement's execution (`with_correlated_runner`); the
//! planner alone cannot read storage. Results are memoised by the parameter
//! values, so an outer column with few distinct values costs few runs.
//!
//! That is O(distinct outer values) plans and scans -- correct first. The
//! semi-join rewrite for `EXISTS` / `IN` that PostgreSQL itself does is the
//! better plan and is not done here.

use super::*;
use pg_query::protobuf::a_const::Val;

/// The internal function a correlated subquery becomes. A unit separator
/// keeps it out of any name a user can write.
pub(crate) const CORRELATED: &str = "\u{1f}correlated";

/// Separates a row comparison's operator, in a correlated call's operator
/// argument, from the subquery's column types and modifiers after it.
const ROW_TYPE_SEP: char = '\u{1f}';

/// Plans and runs a correlated subquery's SQL with its bound values.
pub type CorrelatedRunner<'a> = dyn Fn(&str, &[Bson]) -> Result<Vec<Vec<Bson>>> + 'a;
type Runner = CorrelatedRunner<'static>;

thread_local! {
    static RUNNER: std::cell::Cell<Option<*const Runner>> = const { std::cell::Cell::new(None) };
    /// Set while `correlate` plans a subquery's body only to check and type
    /// it, with its outer references bound to NULLs.
    static PROBING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` as a probe plan of a correlated subquery's body: a correlated
/// call nested in it (a subquery two levels down reading the outer row,
/// RP-445) is a NULL of its type, never run, as the probe's NULL bindings
/// are not the row it will see and the probe may be a Describe's, with no
/// executor to run it.
pub(crate) fn probing<R>(f: impl FnOnce() -> R) -> R {
    let previous = PROBING.with(|p| p.replace(true));
    let out = f();
    PROBING.with(|p| p.set(previous));
    out
}

/// Run `f` with `runner` as the way to run a correlated subquery's SQL. The
/// runner is only reachable while `f` runs, which is what makes the raw
/// pointer sound: it never outlives the borrow it was taken from.
pub fn with_correlated_runner<R>(runner: &CorrelatedRunner<'_>, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<*const Runner>);
    impl Drop for Restore {
        fn drop(&mut self) {
            RUNNER.with(|r| r.set(self.0));
        }
    }
    // SAFETY: only the lifetime is erased; `Restore` puts the previous
    // pointer back before `runner`'s borrow ends, on every exit from `f`.
    let ptr: *const Runner = unsafe {
        std::mem::transmute::<
            *const (dyn Fn(&str, &[Bson]) -> Result<Vec<Vec<Bson>>> + '_),
            *const Runner,
        >(runner)
    };
    let _restore = Restore(RUNNER.with(|r| r.replace(Some(ptr))));
    // A semi-join index is a snapshot of one statement's view of the data:
    // it must not outlive the runner it was built through.
    let _decor = semijoin_hash::Scope::enter();
    f()
}

fn run(sql: &str, params: &[Bson]) -> Result<Vec<Vec<Bson>>> {
    if SUPPRESSED.with(|s| s.get()) {
        return Err(Error::Unsupported(
            "a subquery evaluated for its type".into(),
        ));
    }
    if let Some(rows) = semijoin_hash::lookup(sql, params, run_direct)? {
        return Ok(rows);
    }
    run_direct(sql, params)
}

fn run_direct(sql: &str, params: &[Bson]) -> Result<Vec<Vec<Bson>>> {
    match RUNNER.with(|r| r.get()) {
        // SAFETY: set only inside `with_correlated_runner`, whose borrow is
        // still live while the pointer is installed.
        Some(runner) => semijoin_hash::as_subquery(|| unsafe { (*runner)(sql, params) }),
        None => Err(Error::Unsupported(
            "a correlated subquery evaluated outside a statement's execution".into(),
        )),
    }
}

/// Run a query's SQL through the executor -- what SPI does for a C
/// function that takes one as text (`ts_rewrite(query, select)`).
pub(crate) fn run_sql(sql: &str) -> Result<Vec<Vec<Bson>>> {
    run_direct(sql, &[])
}

/// The prefix that asks the runner for a query's result COLUMNS rather than
/// its rows: one row of `[name, type oid, domain name or NULL]` per column.
/// A unit separator keeps it out of any SQL a user can write.
pub const DESCRIBE_QUERY: &str = "\u{1f}describe\u{1f}";

/// The prefix that asks the runner for an open cursor's next rows:
/// `<prefix><count><unit separator><cursor name>`.
pub const FETCH_CURSOR: &str = "\u{1f}fetch\u{1f}";

/// The next `count` rows of the cursor `name`, as `SPI_cursor_fetch` reads
/// them (34000 when no cursor has that name).
pub(crate) fn fetch_cursor(name: &str, count: i64) -> Result<Vec<Vec<Bson>>> {
    // A FETCH moves the cursor: while a statement is only typed or planned
    // (`cursor_to_xml` in FROM is evaluated to learn its column), it reads
    // nothing, as a sequence is not drawn then (RP-963).
    if SUPPRESSED.with(|s| s.get()) || NO_CALLS.with(|s| s.get()) {
        return Ok(Vec::new());
    }
    run_direct(&format!("{FETCH_CURSOR}{count}\u{1f}{name}"), &[])
}

/// A query's result columns, which SPI reads from a prepared plan's tuple
/// descriptor whether or not the query returns any rows.
pub(crate) fn describe_sql(sql: &str) -> Result<Vec<Vec<Bson>>> {
    run_direct(&format!("{DESCRIBE_QUERY}{sql}"), &[])
}

fn int_const(v: i32) -> pg_query::protobuf::Node {
    pg_query::protobuf::Node {
        node: Some(N::AConst(pg_query::protobuf::AConst {
            isnull: false,
            location: -1,
            val: Some(Val::Ival(pg_query::protobuf::Integer { ival: v })),
        })),
    }
}

fn str_const(v: &str) -> pg_query::protobuf::Node {
    pg_query::protobuf::Node {
        node: Some(N::AConst(pg_query::protobuf::AConst {
            isnull: false,
            location: -1,
            val: Some(Val::Sval(pg_query::protobuf::String {
                sval: v.to_string(),
            })),
        })),
    }
}

fn null_const() -> pg_query::protobuf::Node {
    pg_query::protobuf::Node {
        node: Some(N::AConst(pg_query::protobuf::AConst {
            isnull: true,
            location: -1,
            val: None,
        })),
    }
}

/// Visit every expression node of a SELECT at every level -- its clauses,
/// its JOIN conditions, its FROM-subqueries, its CTEs, the sides of a set
/// operation, and the bodies of the subqueries inside its expressions.
pub(crate) fn walk_select(
    s: &mut pg_query::protobuf::SelectStmt,
    visit: &mut dyn FnMut(&mut pg_query::protobuf::Node) -> Result<()>,
) -> Result<()> {
    let expr = |n: &mut pg_query::protobuf::Node,
                visit: &mut dyn FnMut(&mut pg_query::protobuf::Node) -> Result<()>|
     -> Result<()> {
        walk_expr(n, &mut |node| {
            visit(node)?;
            if let Some(N::SubLink(sl)) = node.node.as_mut() {
                if let Some(N::SelectStmt(body)) =
                    sl.subselect.as_deref_mut().and_then(|q| q.node.as_mut())
                {
                    walk_select(body, visit)?;
                }
            }
            Ok(())
        })
    };
    for n in s
        .target_list
        .iter_mut()
        .chain(s.group_clause.iter_mut())
        .chain(s.sort_clause.iter_mut())
        .chain(s.distinct_clause.iter_mut())
        .chain(s.window_clause.iter_mut())
    {
        expr(n, visit)?;
    }
    for n in [
        s.where_clause.as_deref_mut(),
        s.having_clause.as_deref_mut(),
        // A level's LIMIT reads the rows outside it, never its own.
        s.limit_count.as_deref_mut(),
        s.limit_offset.as_deref_mut(),
    ]
    .into_iter()
    .flatten()
    {
        expr(n, visit)?;
    }
    // A VALUES list's rows are expressions of this query level too.
    for row in &mut s.values_lists {
        expr(row, visit)?;
    }
    for item in &mut s.from_clause {
        walk_from(item, visit)?;
    }
    for side in [s.larg.as_deref_mut(), s.rarg.as_deref_mut()]
        .into_iter()
        .flatten()
    {
        walk_select(side, visit)?;
    }
    if let Some(with) = s.with_clause.as_mut() {
        for cte in &mut with.ctes {
            if let Some(N::CommonTableExpr(c)) = cte.node.as_mut() {
                if let Some(N::SelectStmt(body)) =
                    c.ctequery.as_deref_mut().and_then(|q| q.node.as_mut())
                {
                    walk_select(body, visit)?;
                }
            }
        }
    }
    Ok(())
}

fn walk_from(
    item: &mut pg_query::protobuf::Node,
    visit: &mut dyn FnMut(&mut pg_query::protobuf::Node) -> Result<()>,
) -> Result<()> {
    match item.node.as_mut() {
        Some(N::JoinExpr(j)) => {
            for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
                .into_iter()
                .flatten()
            {
                walk_from(side, visit)?;
            }
            if let Some(q) = j.quals.as_deref_mut() {
                walk_expr(q, visit)?;
            }
            Ok(())
        }
        Some(N::RangeSubselect(rs)) => {
            match rs.subquery.as_deref_mut().and_then(|q| q.node.as_mut()) {
                Some(N::SelectStmt(body)) => walk_select(body, visit),
                _ => Ok(()),
            }
        }
        // A function in FROM: its argument expressions can read columns (of
        // an enclosing query, or -- LATERAL -- of the items to its left).
        Some(N::RangeFunction(rf)) => {
            for f in &mut rf.functions {
                if let Some(N::List(l)) = f.node.as_mut() {
                    for item in &mut l.items {
                        walk_expr(item, visit)?;
                    }
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Every name the FROM items of `s` can be addressed by, at every level:
/// its own FROM (and the FROM of each derived table, join side, CTE and set
/// operation arm inside it), and the FROM of every subquery in its
/// expressions. A name found only one level down is still the subquery's
/// own, never an outer reference: missing the derived tables made
/// `(SELECT r.id FROM t r WHERE ...)` read `r.id` from the OUTER query.
pub(crate) fn inner_names(s: &pg_query::protobuf::SelectStmt) -> Vec<String> {
    fn from_item(item: &pg_query::protobuf::Node, names: &mut Vec<String>) {
        // An aliased relation goes by its alias ONLY, so an inner `t r`
        // does not hide an outer `t`.
        match item.node.as_ref() {
            Some(N::RangeVar(r)) => names.push(
                r.alias
                    .as_ref()
                    .map(|a| a.aliasname.clone())
                    .unwrap_or_else(|| r.relname.clone()),
            ),
            // A join's own names: its alias, and a USING join's alias.
            Some(N::JoinExpr(j)) => {
                names.extend(j.alias.as_ref().map(|a| a.aliasname.clone()));
                names.extend(j.join_using_alias.as_ref().map(|a| a.aliasname.clone()));
            }
            _ => collect_from_names(item, names),
        }
        match item.node.as_ref() {
            Some(N::RangeSubselect(rs)) => {
                if let Some(N::SelectStmt(body)) =
                    rs.subquery.as_deref().and_then(|q| q.node.as_ref())
                {
                    select(body, names);
                }
            }
            Some(N::JoinExpr(j)) if j.alias.is_none() => {
                for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                    from_item(side, names);
                }
            }
            // An aliased JOIN hides its sides' names: `fs.a` over `(fs join
            // fe using (a)) as j` is the enclosing query's `fs` -- unless no
            // enclosing query has one, when it is this hidden entry, which
            // planning reports as PostgreSQL's "invalid reference".
            Some(N::JoinExpr(j)) => {
                let mut hidden = Vec::new();
                for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                    from_item(side, &mut hidden);
                }
                let outer = OUTER_RELATIONS.with(|o| o.borrow().clone());
                names.extend(hidden.into_iter().filter(|n| !outer.contains(n)));
            }
            _ => {}
        }
    }
    fn select(s: &pg_query::protobuf::SelectStmt, names: &mut Vec<String>) {
        for item in &s.from_clause {
            from_item(item, names);
        }
        for side in [s.larg.as_deref(), s.rarg.as_deref()].into_iter().flatten() {
            select(side, names);
        }
        if let Some(with) = s.with_clause.as_ref() {
            for cte in &with.ctes {
                if let Some(N::CommonTableExpr(c)) = cte.node.as_ref() {
                    names.push(c.ctename.clone());
                    if let Some(N::SelectStmt(body)) =
                        c.ctequery.as_deref().and_then(|q| q.node.as_ref())
                    {
                        select(body, names);
                    }
                }
            }
        }
        let mut copy = s.clone();
        let _ = walk_select(&mut copy, &mut |n| {
            if let Some(N::SubLink(sl)) = n.node.as_ref() {
                if let Some(N::SelectStmt(body)) =
                    sl.subselect.as_deref().and_then(|q| q.node.as_ref())
                {
                    for item in &body.from_clause {
                        from_item(item, names);
                    }
                }
            }
            Ok(())
        });
    }
    let mut names = Vec::new();
    select(s, &mut names);
    names
}

/// The names ONE query level binds, as PostgreSQL's namespace for that level
/// holds them: its FROM items (an aliased relation by its alias alone, a
/// join's alias, an aliased JOIN hiding its sides -- the rules of
/// `inner_names`) and its WITH's CTE names, but nothing inside a derived
/// table or a subquery, which are levels of their own.
pub(crate) fn level_names(s: &pg_query::protobuf::SelectStmt) -> Vec<String> {
    fn from_item(item: &pg_query::protobuf::Node, names: &mut Vec<String>) {
        match item.node.as_ref() {
            Some(N::RangeVar(r)) => names.push(
                r.alias
                    .as_ref()
                    .map(|a| a.aliasname.clone())
                    .unwrap_or_else(|| r.relname.clone()),
            ),
            Some(N::JoinExpr(j)) => {
                names.extend(j.alias.as_ref().map(|a| a.aliasname.clone()));
                names.extend(j.join_using_alias.as_ref().map(|a| a.aliasname.clone()));
                if j.alias.is_none() {
                    for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                        from_item(side, names);
                    }
                } else {
                    let mut hidden = Vec::new();
                    for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                        from_item(side, &mut hidden);
                    }
                    let outer = OUTER_RELATIONS.with(|o| o.borrow().clone());
                    names.extend(hidden.into_iter().filter(|n| !outer.contains(n)));
                }
            }
            _ => collect_from_names(item, names),
        }
    }
    let mut names = cte_names(s);
    for item in &s.from_clause {
        from_item(item, &mut names);
    }
    names
}

fn cte_names(s: &pg_query::protobuf::SelectStmt) -> Vec<String> {
    s.with_clause
        .iter()
        .flat_map(|w| &w.ctes)
        .filter_map(|cte| match cte.node.as_ref() {
            Some(N::CommonTableExpr(c)) => Some(c.ctename.clone()),
            _ => None,
        })
        .collect()
}

/// `walk_select` that also passes each node the names bound between it and
/// the top of `s` -- PostgreSQL's namespace stack, innermost level last. A
/// qualifier in it is a relation of the subquery; one that is not is the
/// enclosing query's. A derived table, a set operation's arm, a CTE body
/// and a subquery in an expression are each a level of their own, so a
/// name bound only inside one of them is NOT visible beside it:
/// `(select x.a from (select a from t where b < 0) x where t.b < 0)` reads
/// the OUTER `t` (RP-668). A non-LATERAL derived table does not see its
/// siblings (`scanNameSpaceForRefname` skips `p_lateral_only` items), only
/// the levels around them.
pub(crate) fn walk_select_scoped(
    s: &mut pg_query::protobuf::SelectStmt,
    bound: &[String],
    visit: &mut dyn FnMut(&mut pg_query::protobuf::Node, &[String]) -> Result<()>,
) -> Result<()> {
    let mut with_ctes = bound.to_vec();
    with_ctes.extend(cte_names(s));
    let mut here = bound.to_vec();
    here.extend(level_names(s));
    fn expr(
        n: &mut pg_query::protobuf::Node,
        here: &[String],
        visit: &mut dyn FnMut(&mut pg_query::protobuf::Node, &[String]) -> Result<()>,
    ) -> Result<()> {
        walk_expr(n, &mut |node| {
            visit(node, here)?;
            if let Some(N::SubLink(sl)) = node.node.as_mut() {
                if let Some(N::SelectStmt(body)) =
                    sl.subselect.as_deref_mut().and_then(|q| q.node.as_mut())
                {
                    walk_select_scoped(body, here, visit)?;
                }
            }
            Ok(())
        })
    }
    fn from(
        item: &mut pg_query::protobuf::Node,
        outside: &[String],
        here: &[String],
        visit: &mut dyn FnMut(&mut pg_query::protobuf::Node, &[String]) -> Result<()>,
    ) -> Result<()> {
        match item.node.as_mut() {
            Some(N::JoinExpr(j)) => {
                for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
                    .into_iter()
                    .flatten()
                {
                    from(side, outside, here, visit)?;
                }
                // An ON sees only its own join's sides and the levels
                // around this one: `transformFromClauseItem` transforms it
                // over the join's own namespace, and an earlier sibling is
                // `p_lateral_only` there, so a qualifier only a sibling
                // binds is an outer query's (RP-1637).
                if let Some(q) = j.quals.as_deref_mut() {
                    let sides = pg_query::protobuf::SelectStmt {
                        from_clause: [j.larg.as_deref(), j.rarg.as_deref()]
                            .into_iter()
                            .flatten()
                            .cloned()
                            .collect(),
                        ..Default::default()
                    };
                    let mut on_scope = outside.to_vec();
                    on_scope.extend(level_names(&sides));
                    expr(q, &on_scope, visit)?;
                }
                Ok(())
            }
            Some(N::RangeSubselect(rs)) => {
                let scope = if rs.lateral { here } else { outside };
                match rs.subquery.as_deref_mut().and_then(|q| q.node.as_mut()) {
                    Some(N::SelectStmt(body)) => walk_select_scoped(body, scope, visit),
                    _ => Ok(()),
                }
            }
            Some(N::RangeFunction(rf)) => {
                for f in &mut rf.functions {
                    if let Some(N::List(l)) = f.node.as_mut() {
                        for item in &mut l.items {
                            expr(item, here, visit)?;
                        }
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
    for n in s
        .target_list
        .iter_mut()
        .chain(s.group_clause.iter_mut())
        .chain(s.sort_clause.iter_mut())
        .chain(s.distinct_clause.iter_mut())
        .chain(s.window_clause.iter_mut())
    {
        expr(n, &here, visit)?;
    }
    for n in [
        s.where_clause.as_deref_mut(),
        s.having_clause.as_deref_mut(),
        // A level's LIMIT reads the rows outside it, never its own.
        s.limit_count.as_deref_mut(),
        s.limit_offset.as_deref_mut(),
    ]
    .into_iter()
    .flatten()
    {
        expr(n, &here, visit)?;
    }
    for row in &mut s.values_lists {
        expr(row, &here, visit)?;
    }
    for item in &mut s.from_clause {
        from(item, &with_ctes, &here, visit)?;
    }
    for side in [s.larg.as_deref_mut(), s.rarg.as_deref_mut()]
        .into_iter()
        .flatten()
    {
        walk_select_scoped(side, &with_ctes, visit)?;
    }
    if let Some(with) = s.with_clause.as_mut() {
        for cte in &mut with.ctes {
            if let Some(N::CommonTableExpr(c)) = cte.node.as_mut() {
                if let Some(N::SelectStmt(body)) =
                    c.ctequery.as_deref_mut().and_then(|q| q.node.as_mut())
                {
                    walk_select_scoped(body, &with_ctes, visit)?;
                }
            }
        }
    }
    Ok(())
}

/// The first qualified reference, inside one of the derived tables in the
/// FROM of `s`, whose qualifier no level between it and `s` binds: it reads
/// a query enclosing `s`, so `s` is correlated. A non-LATERAL derived table
/// sees `s`'s CTEs but not its FROM items; a LATERAL one sees both.
pub(crate) fn derived_outer_qualifier(s: &pg_query::protobuf::SelectStmt) -> Option<String> {
    fn item(
        n: &pg_query::protobuf::Node,
        outside: &[String],
        here: &[String],
        found: &mut Option<String>,
    ) {
        match n.node.as_ref() {
            Some(N::JoinExpr(j)) => {
                for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                    item(side, outside, here, found);
                }
            }
            Some(N::RangeSubselect(rs)) => {
                let Some(N::SelectStmt(body)) =
                    rs.subquery.as_deref().and_then(|q| q.node.as_ref())
                else {
                    return;
                };
                let scope = if rs.lateral { here } else { outside };
                let mut body = (**body).clone();
                let _ = walk_select_scoped(&mut body, scope, &mut |n, bound| {
                    if found.is_some() {
                        return Ok(());
                    }
                    // `q.c`, `schema.q.c` and `q.*` alike: the qualifier is
                    // the second-to-last part.
                    if let Some(N::ColumnRef(c)) = n.node.as_ref() {
                        if let Some(N::String(q)) = c
                            .fields
                            .len()
                            .checked_sub(2)
                            .and_then(|i| c.fields[i].node.as_ref())
                        {
                            if !bound.contains(&q.sval) {
                                *found = Some(format!(
                                    "{}.{}",
                                    q.sval,
                                    column_ref_name(c).unwrap_or_default()
                                ));
                            }
                        }
                    }
                    Ok(())
                });
            }
            _ => {}
        }
    }
    let outside = cte_names(s);
    let here = level_names(s);
    let mut found = None;
    for n in &s.from_clause {
        if found.is_none() {
            item(n, &outside, &here, &mut found);
        }
    }
    found
}

/// The bare column names in the arguments of the subquery's FROM functions,
/// one joined to another item (`f(x) join t on ...`) and one in a derived
/// table (`from (select ... from f(x)) s`) included.
fn function_arg_names(s: &pg_query::protobuf::SelectStmt) -> Vec<String> {
    fn from_item(item: &pg_query::protobuf::Node, out: &mut Vec<String>) {
        match item.node.as_ref() {
            Some(rf @ N::RangeFunction(_)) => {
                for (n, _, _, _) in rf.nodes() {
                    if let pg_query::NodeRef::ColumnRef(c) = n {
                        if let Some([name]) = parts_of(c).as_deref() {
                            if !out.contains(name) {
                                out.push(name.clone());
                            }
                        }
                    }
                }
            }
            Some(N::JoinExpr(j)) => {
                for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                    from_item(side, out);
                }
            }
            Some(N::RangeSubselect(rs)) => {
                if let Some(N::SelectStmt(sel)) =
                    rs.subquery.as_deref().and_then(|q| q.node.as_ref())
                {
                    for item in &sel.from_clause {
                        from_item(item, out);
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for item in &s.from_clause {
        from_item(item, &mut out);
    }
    out
}

/// The bare column names a subscript reads (`a.x[s]`), at the subquery's own
/// level. The plan of `$1[s]` over the NULL that stands for an outer array
/// folds to NULL without `s` being looked for, so nothing would report it.
fn subscript_names(s: &pg_query::protobuf::SelectStmt) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut probe = s.clone();
    // The walk's callback raises nothing.
    let _ = walk_select(&mut probe, &mut |n| {
        let Some(N::AIndirection(ind)) = n.node.as_ref() else {
            return Ok(());
        };
        for sub in &ind.indirection {
            for (inner, _, _, _) in sub.node.iter().flat_map(|n| n.nodes()) {
                if let pg_query::NodeRef::ColumnRef(c) = inner {
                    if let Some([name]) = parts_of(c).as_deref() {
                        if !out.contains(name) {
                            out.push(name.clone());
                        }
                    }
                }
            }
        }
        Ok(())
    });
    out
}

/// The bare names in FROM functions' arguments -- at this level or inside a
/// FROM subquery -- that no relation beside the function has: a function
/// has no columns of its own, so such a name is the row to the LEFT of a
/// LATERAL item (`unnest(a) WITH ORDINALITY`, which `rowsfrom` makes a
/// subquery).
pub(crate) fn left_function_args(
    s: &pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Vec<String> {
    let mut out: Vec<String> = function_arg_names(s)
        .into_iter()
        .filter(|n| !inner_column(s, n, lookup))
        .collect();
    for item in &s.from_clause {
        if let Some(N::RangeSubselect(rs)) = item.node.as_ref() {
            if let Some(N::SelectStmt(sel)) = rs.subquery.as_deref().and_then(|q| q.node.as_ref()) {
                for n in left_function_args(sel, lookup) {
                    if !out.contains(&n) && !inner_column(s, &n, lookup) {
                        out.push(n);
                    }
                }
            }
        }
    }
    out
}

/// Whether a FROM function's argument names a column of the outer query that
/// no relation of the subquery has (`unnest(evttags)` under psql's `\dy`).
pub(crate) fn function_arg_outer_ref(
    inner: &pg_query::protobuf::SelectStmt,
    outer: &[String],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> bool {
    function_arg_names(inner)
        .iter()
        .any(|n| outer.contains(n) && !inner_column(inner, n, lookup))
}

/// A bare name in a FROM function's arguments that no relation of the
/// subquery and nothing of the outer query has.
pub(crate) fn unknown_function_arg(
    inner: &pg_query::protobuf::SelectStmt,
    outer: &[String],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<String> {
    function_arg_names(inner)
        .into_iter()
        .find(|n| !outer.contains(n) && !inner_column(inner, n, lookup))
}

/// Does a relation in the subquery's FROM have a column `name`?
fn inner_column(
    s: &pg_query::protobuf::SelectStmt,
    name: &str,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> bool {
    s.from_clause
        .iter()
        .filter_map(|item| item.node.as_ref())
        .any(|item| {
            item.nodes().iter().any(|(n, _, _, _)| match n {
                pg_query::NodeRef::RangeVar(r) => {
                    lookup(&r.relname).is_some_and(|d| d.columns.iter().any(|c| c.name == name))
                }
                _ => false,
            })
        })
}

/// May the subquery's FROM have `name` where [`inner_column`] cannot see it:
/// a function's own name or alias, a derived table's column, a CTE's?
fn may_bind_name(
    s: &pg_query::protobuf::SelectStmt,
    name: &str,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> bool {
    s.from_clause
        .iter()
        .filter_map(|item| item.node.as_ref())
        .any(|item| {
            item.nodes().iter().any(|(n, _, _, _)| match n {
                pg_query::NodeRef::RangeVar(r) => lookup(&r.relname).is_none(),
                pg_query::NodeRef::RangeSubselect(_) => true,
                pg_query::NodeRef::RangeFunction(f) => f.alias.as_ref().is_none_or(|a| {
                    a.aliasname == name
                        || a.colnames.iter().any(
                            |c| matches!(c.node.as_ref(), Some(N::String(s)) if s.sval == name),
                        )
                }),
                _ => false,
            })
        })
}

fn parts_of(c: &pg_query::protobuf::ColumnRef) -> Option<Vec<String>> {
    c.fields
        .iter()
        .map(|f| match f.node.as_ref()? {
            N::String(s) => Some(s.sval.clone()),
            _ => None,
        })
        .collect()
}

/// Replace every reference in `outer_refs` with its `$N`.
///
/// A set operation's arms are query levels of their own: a bare name an
/// arm's FROM has is that arm's column, whatever the outer row also has
/// (`(select a from t intersect select v.a)`), so it is substituted only in
/// the arms that do not have it (RP-698). The set operation's own ORDER BY
/// names its output columns and is left as written.
fn substitute(
    s: &pg_query::protobuf::SelectStmt,
    outer_refs: &[Vec<String>],
    first_param: usize,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> pg_query::protobuf::SelectStmt {
    if s.larg.is_some() || s.rarg.is_some() {
        let mut out = s.clone();
        for arm in [out.larg.as_deref_mut(), out.rarg.as_deref_mut()]
            .into_iter()
            .flatten()
        {
            *arm = if arm.larg.is_some() || arm.rarg.is_some() {
                substitute(arm, outer_refs, first_param, lookup, params)
            } else {
                // An arm's own column is kept by blanking its ref, which
                // matches no written reference, so `$N` keeps its number.
                let own = level_columns(arm, lookup, params);
                let refs: Vec<Vec<String>> = outer_refs
                    .iter()
                    .map(|r| match (&own, r.as_slice()) {
                        (Some(cols), [name]) if cols.contains(name) => Vec::new(),
                        _ => r.clone(),
                    })
                    .collect();
                substitute_level(arm, &refs, first_param, lookup, params)
            };
        }
        return out;
    }
    substitute_level(s, outer_refs, first_param, lookup, params)
}

/// The column names one query level's FROM exposes, or `None` when one of
/// its items cannot be typed here.
fn level_columns(
    s: &pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<Vec<String>> {
    fn item(
        n: &pg_query::protobuf::Node,
        lookup: &dyn Fn(&str) -> Option<TableDef>,
        params: &[Bson],
        out: &mut Vec<String>,
    ) -> Option<()> {
        if let Some(N::JoinExpr(j)) = n.node.as_ref() {
            for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                item(side, lookup, params, out)?;
            }
            return Some(());
        }
        let (_, def) = from_item_def(n, lookup, params)?;
        out.extend(def.columns.into_iter().map(|c| c.name));
        Some(())
    }
    let mut out = Vec::new();
    for n in &s.from_clause {
        item(n, lookup, params, &mut out)?;
    }
    Some(out)
}

/// `substitute` over one query level and the levels inside it.
fn substitute_level(
    s: &pg_query::protobuf::SelectStmt,
    outer_refs: &[Vec<String>],
    first_param: usize,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> pg_query::protobuf::SelectStmt {
    let mut out = s.clone();
    let parameter = |i: usize, location: i32| {
        N::ParamRef(pg_query::protobuf::ParamRef {
            number: i32::try_from(first_param + i).unwrap_or(i32::MAX),
            location,
        })
    };
    // A bare name is the outer row's only where no level nearer to it has a
    // column of the name.
    let levels = has_levels_inside(s);
    if levels {
        for (i, r) in outer_refs.iter().enumerate() {
            if let [name] = r.as_slice() {
                crate::joins::BareName {
                    name,
                    unread_has_it: false,
                    bound: &|location| pg_query::protobuf::Node {
                        node: Some(parameter(i, location)),
                    },
                    lookup,
                    params,
                }
                .bind(&mut out);
            }
        }
    }
    let _ = walk_select_scoped(&mut out, &[], &mut |n, bound| {
        let Some(N::ColumnRef(c)) = n.node.as_ref() else {
            return Ok(());
        };
        let Some(parts) = parts_of(c) else {
            return Ok(());
        };
        // A qualified reference a level inside binds is that level's own,
        // whatever an outer one of the same text means (RP-668).
        if parts.len() >= 2 && bound.contains(&parts[parts.len() - 2]) || parts.len() == 1 && levels
        {
            return Ok(());
        }
        if let Some(i) = outer_refs.iter().position(|r| *r == parts) {
            n.node = Some(parameter(i, c.location));
        }
        Ok(())
    });
    out
}

/// Whether `s` holds a query level of its own: a derived table, a CTE or a
/// subquery in an expression.
fn has_levels_inside(s: &pg_query::protobuf::SelectStmt) -> bool {
    s.with_clause.is_some()
        || crate::select_any_node(s, &|n| {
            matches!(
                n,
                pg_query::NodeRef::SubLink(_) | pg_query::NodeRef::RangeSubselect(_)
            )
        })
}

/// A correlated subquery, as the per-row call that stands in for it.
///
/// `inner` has had its own uncorrelated subqueries resolved already; `outer`
/// is the column names the enclosing query's FROM exposes, which is what
/// tells a correlation from a typo for an UNQUALIFIED reference.
/// Whether a FROM-less subquery names a column of the outer query: it has
/// nothing else a bare name could mean, so it is correlated.
pub(crate) fn fromless_outer_ref(inner: &pg_query::protobuf::SelectStmt, outer: &[String]) -> bool {
    !fromless_outer_names(inner, outer).is_empty()
}

/// The bare names a FROM-less level reads from the outer row. A set
/// operation is FROM-less at its top, but each arm is a level of its own:
/// only an arm with no FROM has nothing else a bare name could mean
/// (RP-698: `(select a from t union select 9)` read the outer `a`).
fn fromless_outer_names(inner: &pg_query::protobuf::SelectStmt, outer: &[String]) -> Vec<String> {
    if inner.larg.is_some() || inner.rarg.is_some() {
        let mut names = Vec::new();
        for arm in [inner.larg.as_deref(), inner.rarg.as_deref()]
            .into_iter()
            .flatten()
        {
            for n in fromless_outer_names(arm, outer) {
                if !names.contains(&n) {
                    names.push(n);
                }
            }
        }
        return names;
    }
    if !inner.from_clause.is_empty() {
        return Vec::new();
    }
    let mut names = Vec::new();
    let mut probe = inner.clone();
    let _ = walk_select(&mut probe, &mut |n| {
        if let Some(N::ColumnRef(c)) = n.node.as_ref() {
            if let Some(parts) = parts_of(c) {
                if parts.len() == 1
                    && (outer.contains(&parts[0]) || crate::outer_whole_row(&parts[0]))
                    && !names.contains(&parts[0])
                {
                    names.push(parts[0].clone());
                }
            }
        }
        Ok(())
    });
    names
}

/// `transformSetOperationStmt`: a set operation's ORDER BY sees only its
/// output columns, so a name resolving to the outer row is a sort
/// expression, which it refuses (RP-767). A name neither level has stays
/// 42703, found by planning.
fn set_operation_order_by_outer(
    inner: &pg_query::protobuf::SelectStmt,
    outer: &[String],
    outer_refs: &[Vec<String>],
) -> Result<()> {
    if inner.larg.is_none() {
        return Ok(());
    }
    let mut leftmost = inner;
    while let Some(l) = leftmost.larg.as_deref() {
        leftmost = l;
    }
    let output: Vec<String> = leftmost
        .target_list
        .iter()
        .filter_map(|t| match t.node.as_ref()? {
            N::ResTarget(rt) if !rt.name.is_empty() => Some(rt.name.clone()),
            N::ResTarget(rt) => match rt.val.as_ref()?.node.as_ref()? {
                N::ColumnRef(c) => parts_of(c)?.pop(),
                _ => None,
            },
            _ => None,
        })
        .collect();
    for sb in &inner.sort_clause {
        let Some(N::SortBy(sb)) = sb.node.as_ref() else {
            continue;
        };
        let Some(N::ColumnRef(c)) = sb.node.as_deref().and_then(|n| n.node.as_ref()) else {
            continue;
        };
        let Some(parts) = parts_of(c) else {
            continue;
        };
        let is_outer = match parts.as_slice() {
            [name] => !output.contains(name) && outer.contains(name),
            _ => outer_refs.contains(&parts),
        };
        if is_outer {
            crate::set_error_location(c.location);
            return Err(Error::Sqlstate(
                "0A000",
                "invalid UNION/INTERSECT/EXCEPT ORDER BY clause\nDetail: Only result column \
                 names can be used, not expressions or functions."
                    .into(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn correlate(
    sl: &pg_query::protobuf::SubLink,
    shape: &pg_query::protobuf::SubLink,
    inner: &pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
    outer: &[String],
) -> Result<pg_query::protobuf::Node> {
    let kind = SubLinkType::try_from(sl.sub_link_type)
        .map_err(|_| Error::Unsupported("this subquery form".into()))?;
    if !matches!(
        kind,
        SubLinkType::ExistsSublink
            | SubLinkType::ExprSublink
            | SubLinkType::ArraySublink
            | SubLinkType::AnySublink
            | SubLinkType::AllSublink
            | SubLinkType::RowcompareSublink
    ) {
        return Err(Error::Unsupported("this correlated subquery form".into()));
    }
    // Qualified references whose qualifier no level between them and the
    // subquery's top binds (RP-668: a name bound only inside a derived
    // table is not visible beside it).
    let mut outer_refs: Vec<Vec<String>> = Vec::new();
    // Where each reference was first written, for the argument it becomes:
    // an error resolving it in the outer query (42P01, 42703) is reported
    // at the reference, as PostgreSQL's `transformColumnRef` reports it,
    // not at the subquery around it (RP-443).
    let mut locations: Vec<i32> = Vec::new();
    let mut probe = inner.clone();
    // With no FROM of its own, a bare name can only be the outer row's
    // (`SET v = (SELECT v + 1)`); a set operation's arms each count alone.
    let fromless = fromless_outer_names(inner, outer);
    walk_select_scoped(&mut probe, &[], &mut |n, bound| {
        if let Some(N::ColumnRef(c)) = n.node.as_ref() {
            if let Some(parts) = parts_of(c) {
                let bare_outer = parts.len() == 1 && fromless.contains(&parts[0]);
                if (bare_outer || parts.len() >= 2 && !bound.contains(&parts[parts.len() - 2]))
                    && !outer_refs.contains(&parts)
                {
                    outer_refs.push(parts);
                    locations.push(c.location);
                }
            }
        }
        Ok(())
    })?;
    for name in subscript_names(inner) {
        let read = vec![name];
        if outer.contains(&read[0])
            && !outer_refs.contains(&read)
            && !inner_column(inner, &read[0], lookup)
            && !may_bind_name(inner, &read[0], lookup)
        {
            outer_refs.push(read);
        }
    }
    set_operation_order_by_outer(inner, outer, &outer_refs)?;
    // Unqualified ones, found by planning: a name the subquery cannot resolve
    // that the outer query has is a correlation; anything else is a typo.
    let first = params.len() + 1;
    let (planned, body) = loop {
        let body = substitute(inner, &outer_refs, first, lookup, params);
        let mut probe_params = params.to_vec();
        probe_params.extend(std::iter::repeat_n(Bson::Null, outer_refs.len()));
        // Planned only to check and type the body, never to run it: a
        // FROM-less body's targets are evaluated as it is planned, so a
        // `nextval` there drew once more than the rows it ran for (RP-450).
        match probing(|| without_calls(|| plan_select(&body, lookup, &probe_params))) {
            Ok(p) => break (p, body),
            Err(Error::UndefinedColumn(name))
                if (outer.contains(&name) || crate::outer_whole_row(&name))
                    && !outer_refs.contains(&vec![name.clone()]) =>
            {
                outer_refs.push(vec![name]);
            }
            // A bare name in a FROM function's arguments
            // (`unnest(evttags)`, `pg_options_to_table(fdwoptions)`) is
            // refused before it can be found undefined: it is the outer
            // row's when the outer query has it and no relation of the
            // subquery does (a FROM function may read an earlier FROM item,
            // which is the nearer scope).
            Err(e @ Error::Unsupported(_)) => {
                let fresh: Vec<Vec<String>> = function_arg_names(inner)
                    .into_iter()
                    .filter(|n| outer.contains(n) && !inner_column(inner, n, lookup))
                    .map(|n| vec![n])
                    .filter(|r| !outer_refs.contains(r))
                    .collect();
                if fresh.is_empty() {
                    match typed_probe(inner, &outer_refs, first, lookup, params) {
                        Some(p) => break (p, body),
                        None => return Err(e),
                    }
                }
                outer_refs.extend(fresh);
            }
            // An untyped NULL parameter is `text`, which a call over the
            // outer value may not take (`max(s.x) over ()`): typed by the
            // outer columns, it plans.
            Err(e) => match typed_probe(inner, &outer_refs, first, lookup, params) {
                Some(p) => break (p, body),
                None => return Err(e),
            },
        }
    };
    // As wide as its sublink takes (RP-452): `(select a, 1)` is refused,
    // not answered from its first column.
    crate::check_sublink_width(
        shape,
        sub_plan_def(&planned, lookup).ok().map(|d| d.columns.len()),
        outer,
    )?;
    let mut typmod = -1;
    // An ARRAY sublink's own column type: its result type is the same
    // `int4[]` over an `int4` column and an `int4[]` one.
    let mut array_column = None;
    let result_type = match kind {
        SubLinkType::ExistsSublink
        | SubLinkType::AnySublink
        | SubLinkType::AllSublink
        | SubLinkType::RowcompareSublink => "bool".to_string(),
        _ => {
            // The parameters were planned as untyped NULLs, so an output
            // that IS an outer column (`(select s.x)`) came out `text`.
            // Planned again with each parameter cast to its outer column's
            // type, only for the type: the stored SQL keeps bare `$N`s.
            let typed = typed_probe(inner, &outer_refs, first, lookup, params);
            let def = match typed {
                Some(p) => sub_plan_def(&p, lookup).or_else(|_| sub_plan_def(&planned, lookup))?,
                None => sub_plan_def(&planned, lookup)?,
            };
            let first = def
                .columns
                .first()
                .map(|c| c.pg_type.clone())
                .unwrap_or_else(|| "text".into());
            // `exprTypmod` of an EXPR or ARRAY sublink is its column's: a
            // `(select f)` over a `char(3)` is described, and stored by a
            // FROM-subquery, as a `character(3)` (RP-679).
            typmod = def.columns.first().map_or(-1, |c| c.typmod);
            if kind == SubLinkType::ArraySublink {
                array_column = Some(first.clone());
                array_sublink_type(first)
            } else {
                first
            }
        }
    };
    let sql = pg_query::protobuf::Node {
        node: Some(N::SelectStmt(Box::new(body))),
    }
    .deparse()
    .map_err(|e| Error::Parse(e.to_string()))?;
    let op = sl
        .oper_name
        .first()
        .and_then(|n| match n.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "=".to_string());
    // A row on the left (`(a, b) in (...)`, `(a, b) = (select ...)`) is
    // compared with each subquery row pair by pair, each pair by the
    // operator its two types resolve to (`make_row_comparison_op`): the
    // subquery's column types travel after the operator, so each value is
    // compared as a value of its column's type (RP-697).
    let test = sl.testexpr.as_deref().cloned().unwrap_or_else(null_const);
    let mut op_arg = op.clone();
    if matches!(test.node.as_ref(), Some(N::RowExpr(_))) && kind != SubLinkType::ExprSublink {
        let typed = typed_probe(inner, &outer_refs, first, lookup, params);
        let def = typed
            .and_then(|p| sub_plan_def(&p, lookup).ok())
            .or_else(|| sub_plan_def(&planned, lookup).ok());
        for c in def.iter().flat_map(|d| d.columns.iter()) {
            op_arg.push_str(&format!(
                "{ROW_TYPE_SEP}{}{ROW_TYPE_SEP}{}",
                c.pg_type, c.typmod
            ));
        }
    }
    // An ARRAY sublink's column type travels the same way: over an array
    // column the rows are accumulated, which refuses some (RP-730).
    if let Some(column) = &array_column {
        op_arg.push_str(&format!("{ROW_TYPE_SEP}{column}{ROW_TYPE_SEP}{typmod}"));
    }
    let mut args = vec![
        int_const(kind as i32),
        str_const(&sql),
        str_const(&result_type),
        str_const(&op_arg),
        test,
        int_const(i32::try_from(params.len()).unwrap_or(i32::MAX)),
        int_const(typmod),
    ];
    // The statement's own parameters travel as arguments too: the inner SQL
    // numbers them `$1..$n`, exactly as the outer statement bound them.
    for i in 1..=params.len() {
        args.push(pg_query::protobuf::Node {
            node: Some(N::ParamRef(pg_query::protobuf::ParamRef {
                number: i32::try_from(i).unwrap_or(i32::MAX),
                location: -1,
            })),
        });
    }
    for (i, parts) in outer_refs.iter().enumerate() {
        // A reference found by planning has no location of its own here.
        let location = locations
            .get(i)
            .copied()
            .filter(|l| *l >= 0)
            .unwrap_or(sl.location);
        let column = pg_query::protobuf::Node {
            node: Some(N::ColumnRef(pg_query::protobuf::ColumnRef {
                fields: parts
                    .iter()
                    .map(|p| pg_query::protobuf::Node {
                        node: Some(N::String(pg_query::protobuf::String { sval: p.clone() })),
                    })
                    .collect(),
                location,
            })),
        };
        // A whole row is passed cast to its row type, which `eval` declares
        // as its parameter's: PostgreSQL's outer Var carries the row type,
        // so `exists (select 1 where fs is not null)` is typed with nothing
        // in the body to type it (RP-521).
        args.push(match outer_ref_whole_row(parts, lookup, params) {
            // Its name parts as they are, so a quoted `"Fs"` stays itself.
            Some(ty) => pg_query::protobuf::Node {
                node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                    arg: Some(Box::new(column)),
                    type_name: Some(pg_query::protobuf::TypeName {
                        names: ty.split('.').map(string_node).collect(),
                        typemod: -1,
                        location: -1,
                        ..Default::default()
                    }),
                    location: -1,
                }))),
            },
            None => column,
        });
    }
    Ok(pg_query::protobuf::Node {
        node: Some(N::FuncCall(Box::new(pg_query::protobuf::FuncCall {
            funcname: vec![string_node(CORRELATED)],
            args,
            // Deparsed when a correlated subquery nests inside another's
            // SQL, and libpg_query asserts on an Undefined enum there.
            funcformat: pg_query::protobuf::CoercionForm::CoerceExplicitCall as i32,
            location: sl.location,
            ..Default::default()
        }))),
    })
}

thread_local! {
    /// The FROM lists of the queries whose subqueries are being resolved,
    /// outermost first: where an outer reference's TYPE is found.
    static OUTER_FROM: std::cell::RefCell<Vec<Vec<pg_query::protobuf::Node>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub(crate) fn push_outer_from(from: &[pg_query::protobuf::Node]) -> usize {
    OUTER_FROM.with(|o| {
        let mut o = o.borrow_mut();
        o.push(from.to_vec());
        o.len() - 1
    })
}

pub(crate) fn pop_outer_from(depth: usize) {
    OUTER_FROM.with(|o| o.borrow_mut().truncate(depth));
}

/// The columns (name, type) of one FROM item, and the names it answers to.
pub(crate) fn from_item_def(
    item: &pg_query::protobuf::Node,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<(Vec<String>, TableDef)> {
    match item.node.as_ref()? {
        N::RangeVar(r) => {
            // An unqualified name an enclosing WITH declares is that CTE,
            // ahead of any table of the name (RP-453).
            let cte = if r.schemaname.is_empty() {
                visible_cte_def(&r.relname, lookup, params)
            } else {
                None
            };
            let def = match cte {
                Some(def) => def,
                None => lookup(&relation_name(r))?,
            };
            let name = r
                .alias
                .as_ref()
                .map(|a| a.aliasname.clone())
                .unwrap_or_else(|| r.relname.clone());
            Some((vec![name], def))
        }
        N::RangeSubselect(rs) => {
            let alias = rs.alias.as_ref()?;
            let Some(N::SelectStmt(b)) = rs.subquery.as_deref().and_then(|q| q.node.as_ref())
            else {
                return None;
            };
            // Planned as the statement plans it, with the WITH items around
            // it in scope: `(select * from w) t` reads a CTE's columns
            // (RP-506).
            let b = crate::under_visible_ctes(b).ok()?;
            let planned = without_side_effects(|| plan_select(&b, lookup, params)).ok()?;
            let mut def = sub_plan_def(&planned, lookup).ok()?;
            for (c, n) in def.columns.iter_mut().zip(&alias.colnames) {
                if let Some(N::String(s)) = n.node.as_ref() {
                    c.name = s.sval.clone();
                }
            }
            Some((vec![alias.aliasname.clone()], def))
        }
        // A FROM function's columns, typed by planning it (RP-699): an
        // outer `f.x` over `generate_series(1, 2) f(x)` is an integer.
        N::RangeFunction(rf) => {
            let def = crate::joins::function_def(rf, lookup, params)?;
            Some((vec![range_function_visible_name(rf)?], def))
        }
        _ => None,
    }
}

/// The name a FROM function answers to: its alias, or the function's name.
pub(crate) fn range_function_visible_name(
    rf: &pg_query::protobuf::RangeFunction,
) -> Option<String> {
    rf.alias
        .as_ref()
        .map(|a| a.aliasname.clone())
        .filter(|a| !a.is_empty())
        .or_else(|| crate::joins::range_function_name(rf))
}

/// `ty` as SQL writes it at the modifier `typmod`: `bpchar(3)`,
/// `numeric(6,2)`, `"interval"(1032,3)`.
fn spelled_with_modifier(ty: &str, typmod: i32) -> String {
    let (base, array) = match ty.strip_suffix("[]") {
        Some(b) => (b, "[]"),
        None => (ty, ""),
    };
    let mods: Vec<String> = length_typmods(base, typmod)
        .iter()
        .filter_map(|n| match n.node.as_ref() {
            Some(N::AConst(c)) => match c.val.as_ref() {
                Some(Val::Ival(i)) => Some(i.ival.to_string()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    if mods.is_empty() {
        return ty.to_string();
    }
    // `interval(...)` takes a precision alone: quoted, it is a plain type
    // name whose modifiers are the type's own.
    let base = if base == "interval" {
        "\"interval\""
    } else {
        base
    };
    format!("{base}({}){array}", mods.join(","))
}

/// The type of an outer reference, innermost enclosing query first.
pub(crate) fn outer_ref_type(
    parts: &[String],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<String> {
    // A write's hidden RETURNING entry, the joined row's value of a FROM
    // item's column, is of that column's type (RP-686).
    if let [one] = parts {
        if one.starts_with(crate::JOINED_RETURNING) {
            return crate::joined_returning_type(one).map(str::to_string);
        }
    }
    let levels = OUTER_FROM.with(|o| o.borrow().clone());
    let (qualifier, col) = match parts {
        [.., q, c] => (Some(q), c),
        [c] => (None, c),
        _ => return None,
    };
    for level in levels.iter().rev() {
        for item in level {
            if let Some(N::RangeVar(r)) = item.node.as_ref() {
                let name = r.alias.as_ref().map_or(&r.relname, |a| &a.aliasname);
                if qualifier.is_some_and(|q| q != name) {
                    continue;
                }
            } else if let Some(N::RangeSubselect(rs)) = item.node.as_ref() {
                if qualifier.is_some_and(|q| rs.alias.as_ref().is_none_or(|a| &a.aliasname != q)) {
                    continue;
                }
            } else if let Some(N::RangeFunction(rf)) = item.node.as_ref() {
                if qualifier.is_some_and(|q| range_function_visible_name(rf).as_ref() != Some(q)) {
                    continue;
                }
            } else if let Some(N::JoinExpr(_)) = item.node.as_ref() {
                // A join's column: a leaf's, a merged USING one, or one
                // of the join's alias (RP-468).
                match crate::optype::join_column_type(item, parts, lookup) {
                    Some(ty) => return ty,
                    None => continue,
                }
            } else {
                continue;
            }
            if let Some((_, def)) = from_item_def(item, lookup, params) {
                if let Some(c) = def.columns.iter().find(|c| &c.name == col) {
                    // With its length, so the probe's output carries the
                    // column's modifier: `(select s.f)` over a `char(3)` is
                    // a `character(3)` (`exprTypmod` of the outer Var), and
                    // the sublink is typed by it (RP-679).
                    return Some(spelled_with_modifier(&c.pg_type, c.typmod));
                }
            }
            if qualifier.is_some() {
                return None;
            }
        }
    }
    // No level has the bare name as a column, so it is a FROM item's whole
    // row (RP-479): a table's is of the table's row type, a subquery's a
    // record.
    if qualifier.is_some() {
        return None;
    }
    outer_whole_row_type(col, lookup)
}

/// The row type of the FROM item an enclosing query names `name`, when a
/// bare outer reference is that item's whole row rather than a column.
fn outer_whole_row_type(name: &str, lookup: &dyn Fn(&str) -> Option<TableDef>) -> Option<String> {
    fn whole_row_type(
        item: &pg_query::protobuf::Node,
        name: &str,
        lookup: &dyn Fn(&str) -> Option<TableDef>,
    ) -> Option<String> {
        match item.node.as_ref()? {
            N::RangeVar(r) => {
                let visible = r.alias.as_ref().map_or(&r.relname, |a| &a.aliasname);
                (visible == name && lookup(&relation_name(r)).is_some())
                    .then(|| table_rowtype(relation_name(r)))
            }
            // A subquery's is an anonymous record.
            N::RangeSubselect(rs) => rs
                .alias
                .as_ref()
                .is_some_and(|a| a.aliasname == name)
                .then(|| "record".to_string()),
            N::JoinExpr(j) if j.alias.is_none() => [j.larg.as_deref(), j.rarg.as_deref()]
                .into_iter()
                .flatten()
                .find_map(|side| whole_row_type(side, name, lookup)),
            // A function's is its result's type: the scalar a scalar
            // function returns, whatever its column is called (`f` over
            // `generate_series(1, 2) f(x)` is an integer), or its row type
            // (RP-699). Read from the planner, which types the whole row of
            // a FROM function as the statement's own select list does.
            N::RangeFunction(rf) if range_function_visible_name(rf).as_deref() == Some(name) => {
                function_whole_row_type(rf, name, lookup)
            }
            _ => None,
        }
    }
    OUTER_FROM
        .with(|o| o.borrow().clone())
        .iter()
        .rev()
        .flat_map(|level| level.iter())
        .find_map(|item| whole_row_type(item, name, lookup))
}

/// The type `select <name> from <rf>` gives its one column: a FROM
/// function's whole row. Its arguments' column references are planned as
/// NULLs, as `joins::function_def` plans them: the type does not depend on
/// the values.
fn function_whole_row_type(
    rf: &pg_query::protobuf::RangeFunction,
    name: &str,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<String> {
    let mut bare = rf.clone();
    bare.lateral = false;
    for f in &mut bare.functions {
        if let Some(N::List(l)) = f.node.as_mut() {
            for arg in &mut l.items {
                let _ = walk_expr(arg, &mut |n| {
                    if matches!(n.node.as_ref(), Some(N::ColumnRef(_))) {
                        *n = null_const();
                    }
                    Ok(())
                });
            }
        }
    }
    let select = pg_query::protobuf::SelectStmt {
        target_list: vec![pg_query::protobuf::Node {
            node: Some(N::ResTarget(Box::new(pg_query::protobuf::ResTarget {
                val: Some(Box::new(pg_query::protobuf::Node {
                    node: Some(N::ColumnRef(pg_query::protobuf::ColumnRef {
                        fields: vec![string_node(name)],
                        location: -1,
                    })),
                })),
                location: -1,
                ..Default::default()
            }))),
        }],
        from_clause: vec![pg_query::protobuf::Node {
            node: Some(N::RangeFunction(bare)),
        }],
        limit_option: pg_query::protobuf::LimitOption::Default as i32,
        op: pg_query::protobuf::SetOperation::SetopNone as i32,
        ..Default::default()
    };
    let plan = probing(|| without_calls(|| plan_select(&select, lookup, &[]))).ok()?;
    let def = sub_plan_def(&plan, lookup).ok()?;
    match def.columns.as_slice() {
        [only] => Some(only.pg_type.clone()),
        _ => None,
    }
}

/// The row type an outer reference carries when it is a FROM item's whole
/// row (`fs` in `exists (select 1 where fs is not null)`), or `None` for a
/// column.
fn outer_ref_whole_row(
    parts: &[String],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<String> {
    let [name] = parts else {
        return None;
    };
    let levels = OUTER_FROM.with(|o| o.borrow().clone());
    let is_column = levels
        .iter()
        .flatten()
        .any(|item| match item.node.as_ref() {
            Some(N::JoinExpr(_)) => crate::optype::join_column_type(item, parts, lookup).is_some(),
            _ => from_item_def(item, lookup, params)
                .is_some_and(|(_, def)| def.columns.iter().any(|c| &c.name == name)),
        });
    if is_column {
        return None;
    }
    // A FROM function's whole row is passed as it is: it is the function's
    // own value, typed for the probe by `outer_ref_type` (RP-699).
    let function = levels.iter().rev().find_map(|level| {
        level
            .iter()
            .find_map(|item| named_item(item, name))
            .map(|item| matches!(item.node.as_ref(), Some(N::RangeFunction(_))))
    });
    if function == Some(true) {
        return None;
    }
    outer_whole_row_type(name, lookup)
}

/// `q.*` in a subquery's select list, where `q` is a FROM item of an
/// enclosing query, is that item's columns (RP-517): `transformTargetList`
/// expands the star with `ExpandColumnRefStar`, which finds `q` by
/// `refnameNamespaceItem` at whichever level has it, so `select (select
/// v.*) from (values (1)) v(a)` is `(select v.a)`, and over `v(a, c)` the
/// sublink's width error. Rewritten here into the item's qualified
/// columns, which the correlated rewrite then reads as any other outer
/// reference. A set operation's arms are levels of their own; a nested
/// subquery is expanded when it is resolved, with this level around it.
/// A star whose qualifier this level binds is its own, and one no
/// enclosing FROM item answers to is left for the errors it has.
pub(crate) fn expand_outer_stars(
    s: &mut pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) {
    if s.larg.is_some() || s.rarg.is_some() {
        for arm in [s.larg.as_deref_mut(), s.rarg.as_deref_mut()]
            .into_iter()
            .flatten()
        {
            expand_outer_stars(arm, lookup);
        }
        return;
    }
    let own = level_names(s);
    let star_qualifier = |t: &pg_query::protobuf::Node| -> Option<(String, i32)> {
        let Some(N::ResTarget(rt)) = t.node.as_ref() else {
            return None;
        };
        let Some(N::ColumnRef(c)) = rt.val.as_deref().and_then(|v| v.node.as_ref()) else {
            return None;
        };
        match c.fields.as_slice() {
            [q, star] if matches!(star.node.as_ref(), Some(N::AStar(_))) => match q.node.as_ref() {
                Some(N::String(q)) => Some((q.sval.clone(), c.location)),
                _ => None,
            },
            _ => None,
        }
    };
    if !s
        .target_list
        .iter()
        .any(|t| star_qualifier(t).is_some_and(|(q, _)| !own.contains(&q)))
    {
        return;
    }
    let string = |v: &str| pg_query::protobuf::Node {
        node: Some(N::String(pg_query::protobuf::String {
            sval: v.to_string(),
        })),
    };
    let mut expanded = Vec::with_capacity(s.target_list.len());
    for t in std::mem::take(&mut s.target_list) {
        let columns = star_qualifier(&t)
            .filter(|(q, _)| !own.contains(q))
            .and_then(|(q, at)| Some((outer_item_columns(&q, lookup)?, q, at)));
        let Some((columns, q, at)) = columns else {
            expanded.push(t);
            continue;
        };
        for column in columns {
            expanded.push(pg_query::protobuf::Node {
                node: Some(N::ResTarget(Box::new(pg_query::protobuf::ResTarget {
                    val: Some(Box::new(pg_query::protobuf::Node {
                        node: Some(N::ColumnRef(pg_query::protobuf::ColumnRef {
                            fields: vec![string(&q), string(&column)],
                            location: at,
                        })),
                    })),
                    location: at,
                    ..Default::default()
                }))),
            });
        }
    }
    s.target_list = expanded;
}

/// `(v).a` and `(v).*` in a subquery, where `v` is the whole row of a FROM
/// item of an enclosing query, are that item's column `v.a` and its star
/// `v.*` (RP-699): PostgreSQL's `transformIndirection` selects the field
/// of the outer whole-row Var, which `ParseFuncOrColumn` turns into the
/// item's own column (`scanNSItemForColumn`), so `(select (v).a)` is
/// typed as `(select v.a)` is, and a field the item lacks is 42703 `column
/// v.zz does not exist` at the `v`. Rewritten here into the qualified
/// reference the correlated rewrite already reads (and `v.*` into the
/// columns `expand_outer_stars` expands it to, so this runs first).
///
/// Only at this level: a nested subquery is rewritten when it is resolved,
/// with this level around it. Not where `v` is a column of this level's
/// FROM or of an enclosing one -- a column is found before a relation of
/// the name -- and not over a FROM function, whose whole row is the
/// function's result (`(f).x` of an integer is 42809).
pub(crate) fn outer_field_selections(
    s: &mut pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Result<()> {
    if s.larg.is_some() || s.rarg.is_some() {
        for arm in [s.larg.as_deref_mut(), s.rarg.as_deref_mut()]
            .into_iter()
            .flatten()
        {
            outer_field_selections(arm, lookup, params)?;
        }
        return Ok(());
    }
    let own = level_names(s);
    let ctes = VISIBLE_CTES.with(|v| v.borrow().clone());
    let mut own_columns = Vec::new();
    for item in &s.from_clause {
        collect_from_columns(item, lookup, &ctes, &mut own_columns);
    }
    // The outer FROM item `name` is the whole row of, when `(name).x` is
    // that item's `name.x`.
    let whole_row = |name: &str| -> bool {
        if own.iter().any(|n| n == name) || own_columns.iter().any(|c| c == name) {
            return false;
        }
        let levels = OUTER_FROM.with(|o| o.borrow().clone());
        let Some(item) = levels
            .iter()
            .rev()
            .find_map(|level| level.iter().find_map(|item| named_item(item, name)))
        else {
            return false;
        };
        !matches!(item.node.as_ref(), Some(N::RangeFunction(_)))
            && outer_ref_whole_row(&[name.to_string()], lookup, params).is_some()
    };
    // `(name).field` / `(name).*`: the name, and the field (`None` for `*`).
    let selection = |n: &pg_query::protobuf::Node| -> Option<(String, Option<String>, i32)> {
        let Some(N::AIndirection(ind)) = n.node.as_ref() else {
            return None;
        };
        let Some(N::ColumnRef(c)) = ind.arg.as_deref().and_then(|a| a.node.as_ref()) else {
            return None;
        };
        let [name] = parts_of(c)?.try_into().ok()?;
        let field = match ind.indirection.as_slice() {
            [f] => match f.node.as_ref()? {
                N::String(f) => Some(f.sval.clone()),
                N::AStar(_) => None,
                _ => return None,
            },
            _ => return None,
        };
        Some((name, field, c.location))
    };
    let column = |fields: Vec<pg_query::protobuf::Node>, location: i32| {
        N::ColumnRef(pg_query::protobuf::ColumnRef { fields, location })
    };
    // A star selection is a star only as a select-list item of its own.
    for t in &mut s.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_mut() else {
            continue;
        };
        if !rt.name.is_empty() {
            continue;
        }
        let Some(val) = rt.val.as_deref_mut() else {
            continue;
        };
        if let Some((name, None, at)) = selection(val) {
            if whole_row(&name) {
                let star = pg_query::protobuf::Node {
                    node: Some(N::AStar(pg_query::protobuf::AStar {})),
                };
                val.node = Some(column(vec![string_node(&name), star], at));
            }
        }
    }
    // The whole row of an outer FROM function returning a base type is
    // that value, so a field of it is 42809 at the `f` (RP-702), as
    // `ParseFuncOrColumn` refuses column notation on a non-composite type.
    let base_function_row = |name: &str| -> Option<String> {
        if own.iter().any(|n| n == name) || own_columns.iter().any(|c| c == name) {
            return None;
        }
        let levels = OUTER_FROM.with(|o| o.borrow().clone());
        let item = levels
            .iter()
            .rev()
            .find_map(|level| level.iter().find_map(|item| named_item(item, name)))?;
        if !matches!(item.node.as_ref(), Some(N::RangeFunction(_))) {
            return None;
        }
        let ty = outer_ref_type(&[name.to_string()], lookup, params)?;
        let ty = crate::domains::domain_base(&ty).unwrap_or(ty);
        let base = !ty.ends_with("[]")
            && ty != "record"
            && crate::user_composite(&ty).is_none()
            && !crate::pgtypes::PSEUDO_TYPES.iter().any(|(_, n)| *n == ty)
            && crate::pgtypes::oid_of_name(&ty).is_some();
        base.then_some(ty)
    };
    let mut rewrite = |n: &mut pg_query::protobuf::Node| -> Result<()> {
        if let Some((name, Some(field), at)) = selection(n) {
            if let Some(ty) = base_function_row(&name) {
                if at >= 0 {
                    crate::set_error_location(at);
                }
                return Err(Error::Sqlstate(
                    "42809",
                    format!(
                        "column notation .{field} applied to type {}, which is not a composite type",
                        crate::display_type(&ty)
                    ),
                ));
            }
            if whole_row(&name) {
                n.node = Some(column(vec![string_node(&name), string_node(&field)], at));
            }
        }
        Ok(())
    };
    for n in s
        .target_list
        .iter_mut()
        .chain(s.group_clause.iter_mut())
        .chain(s.sort_clause.iter_mut())
        .chain(s.distinct_clause.iter_mut())
        .chain(s.where_clause.as_deref_mut())
        .chain(s.having_clause.as_deref_mut())
        .chain(s.limit_count.as_deref_mut())
        .chain(s.limit_offset.as_deref_mut())
    {
        walk_expr(n, &mut rewrite)?;
    }
    Ok(())
}

/// `(v).a` in a LATERAL subquery, where `v` is a FROM item to its left,
/// is that item's column `v.a` (RP-705), as `outer_field_selections` reads
/// it for an expression subquery: PostgreSQL's `transformIndirection`
/// selects the field of the left item's whole-row Var, which
/// `ParseFuncOrColumn` turns into the item's own column. `left_column`
/// answers whether the left side has `v.a`; a name the subquery's own FROM
/// answers to, or one of its columns, is the subquery's and stays.
pub(crate) fn lateral_field_selections(
    s: &mut pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    left_column: &dyn Fn(&str, &str) -> bool,
) -> Result<()> {
    let own = level_names(s);
    let ctes = VISIBLE_CTES.with(|v| v.borrow().clone());
    let mut own_columns = Vec::new();
    for item in &s.from_clause {
        collect_from_columns(item, lookup, &ctes, &mut own_columns);
    }
    walk_select(s, &mut |n| {
        let Some(N::AIndirection(ind)) = n.node.as_ref() else {
            return Ok(());
        };
        let Some(N::ColumnRef(c)) = ind.arg.as_deref().and_then(|a| a.node.as_ref()) else {
            return Ok(());
        };
        let Some(Ok::<[String; 1], _>([name])) = parts_of(c).map(|p| p.try_into()) else {
            return Ok(());
        };
        let [f] = ind.indirection.as_slice() else {
            return Ok(());
        };
        let Some(N::String(field)) = f.node.as_ref() else {
            return Ok(());
        };
        if own.contains(&name) || own_columns.contains(&name) || !left_column(&name, &field.sval) {
            return Ok(());
        }
        let location = c.location;
        let fields = vec![string_node(&name), string_node(&field.sval)];
        n.node = Some(N::ColumnRef(pg_query::protobuf::ColumnRef {
            fields,
            location,
        }));
        Ok(())
    })
}

/// The FROM item of one list that answers to `name`: a relation or a
/// derived table by its alias (a relation without one by its name), an
/// aliased JOIN by its alias alone, an unaliased one by its sides' names.
pub(crate) fn named_item<'a>(
    item: &'a pg_query::protobuf::Node,
    name: &str,
) -> Option<&'a pg_query::protobuf::Node> {
    let is = |a: Option<&pg_query::protobuf::Alias>| a.is_some_and(|a| a.aliasname == name);
    match item.node.as_ref()? {
        N::RangeVar(r) => {
            (r.alias.as_ref().map_or(&r.relname, |a| &a.aliasname) == name).then_some(item)
        }
        N::RangeSubselect(rs) => is(rs.alias.as_ref()).then_some(item),
        N::RangeFunction(rf) => is(rf.alias.as_ref()).then_some(item),
        N::JoinExpr(j) if j.alias.is_some() => is(j.alias.as_ref()).then_some(item),
        N::JoinExpr(j) => [j.larg.as_deref(), j.rarg.as_deref()]
            .into_iter()
            .flatten()
            .find_map(|side| named_item(side, name)),
        _ => None,
    }
}

/// The columns of the FROM item an enclosing query names `name`, innermost
/// level first, as `collect_from_columns` reads them.
fn outer_item_columns(
    name: &str,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<Vec<String>> {
    let levels = OUTER_FROM.with(|o| o.borrow().clone());
    let item = levels
        .iter()
        .rev()
        .find_map(|level| level.iter().find_map(|item| named_item(item, name)))?;
    let ctes = VISIBLE_CTES.with(|v| v.borrow().clone());
    let mut columns = Vec::new();
    collect_from_columns(item, lookup, &ctes, &mut columns);
    (!columns.is_empty()).then_some(columns)
}

/// The name of an expression subquery whose first target is a star
/// (`(select v.*)`, `(select * from w)`): `FigureColnameInternal` reads the
/// ANALYSED subquery's first target, so it is the star's first column, not
/// the qualifier the written `v.*` ends in (RP-517). `None` where the
/// first target is no star or its columns are not known here.
pub(crate) fn star_sublink_name(
    sel: &pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<String> {
    let Some(N::ResTarget(rt)) = sel.target_list.first()?.node.as_ref() else {
        return None;
    };
    if !rt.name.is_empty() {
        return None;
    }
    let is_star = |n: &pg_query::protobuf::Node| matches!(n.node.as_ref(), Some(N::AStar(_)));
    let qualifier = match rt.val.as_deref()?.node.as_ref()? {
        N::ColumnRef(c) => match c.fields.as_slice() {
            [star] if is_star(star) => None,
            [q, star] if is_star(star) => match q.node.as_ref() {
                Some(N::String(q)) => Some(q.sval.clone()),
                _ => return None,
            },
            _ => return None,
        },
        // `(v).*` over an outer item's whole row is its `v.*` (RP-699).
        N::AIndirection(ind) => match (
            ind.arg.as_deref().and_then(|a| a.node.as_ref()),
            ind.indirection.as_slice(),
        ) {
            (Some(N::ColumnRef(c)), [star]) if is_star(star) => match c.fields.as_slice() {
                [q] => match q.node.as_ref() {
                    Some(N::String(q)) => Some(q.sval.clone()),
                    _ => return None,
                },
                _ => return None,
            },
            _ => return None,
        },
        _ => return None,
    };
    let mut ctes = VISIBLE_CTES.with(|v| v.borrow().clone());
    ctes.extend(sel.with_clause.iter().flat_map(|w| w.ctes.iter().cloned()));
    let own = match &qualifier {
        None => sel.from_clause.first(),
        Some(q) => sel.from_clause.iter().find_map(|item| named_item(item, q)),
    };
    let columns = match (own, qualifier) {
        (Some(item), _) => {
            let mut columns = Vec::new();
            collect_from_columns(item, lookup, &ctes, &mut columns);
            columns
        }
        (None, Some(q)) if !level_names(sel).contains(&q) => outer_item_columns(&q, lookup)?,
        _ => return None,
    };
    columns.into_iter().next()
}

/// Name each expression subquery in `node` whose first target is a star
/// after the star's first column (`star_sublink_name`), as the analysed
/// tree names it, so `expression_column_name` over the result gives the
/// name `FigureColname` does. A subquery whose first target is another
/// subquery is named by that one in turn, with its own FROM around it:
/// `(select (select v.*))` is `a` (RP-517).
pub(crate) fn name_star_sublinks(
    node: &mut pg_query::protobuf::Node,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) {
    let _ = walk_expr(node, &mut |n| {
        let Some(N::SubLink(sl)) = n.node.as_mut() else {
            return Ok(());
        };
        if sl.sub_link_type != SubLinkType::ExprSublink as i32 {
            return Ok(());
        }
        let Some(N::SelectStmt(sel)) = sl.subselect.as_deref_mut().and_then(|q| q.node.as_mut())
        else {
            return Ok(());
        };
        let name = star_sublink_name(sel, lookup);
        let from = sel.from_clause.clone();
        let Some(N::ResTarget(first)) = sel.target_list.first_mut().and_then(|t| t.node.as_mut())
        else {
            return Ok(());
        };
        match name {
            Some(name) => first.name = name,
            None if first.name.is_empty() => {
                if let Some(v) = first.val.as_deref_mut() {
                    let depth = push_outer_from(&from);
                    name_star_sublinks(v, lookup);
                    pop_outer_from(depth);
                }
            }
            None => {}
        }
        Ok(())
    });
}

/// `inner` planned with each outer reference a `$N` cast to its type.
fn typed_probe(
    inner: &pg_query::protobuf::SelectStmt,
    outer_refs: &[Vec<String>],
    first: usize,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<Statement> {
    let types: Vec<Option<String>> = outer_refs
        .iter()
        .map(|p| outer_ref_type(p, lookup, params))
        .collect();
    if types.iter().all(Option::is_none) {
        return None;
    }
    let mut body = substitute(inner, outer_refs, first, lookup, params);
    let _ = walk_select(&mut body, &mut |n| {
        let Some(N::ParamRef(p)) = n.node.as_ref() else {
            return Ok(());
        };
        // Already wrapped (the walk descends into the cast it just made).
        if p.location == i32::MIN {
            return Ok(());
        }
        let mut p = *p;
        p.location = i32::MIN;
        let i = usize::try_from(p.number)
            .ok()
            .and_then(|n| n.checked_sub(first));
        if let Some(Some(t)) = i.and_then(|i| types.get(i)) {
            if let Ok(N::SelectStmt(cast)) = pg_query::parse(&format!("select null::{t}"))
                .map_err(|_| ())
                .and_then(|r| {
                    r.protobuf
                        .stmts
                        .first()
                        .and_then(|s| s.stmt.as_ref())
                        .and_then(|s| s.node.clone())
                        .ok_or(())
                })
            {
                if let Some(N::ResTarget(rt)) =
                    cast.target_list.first().and_then(|t| t.node.as_ref())
                {
                    if let Some(N::TypeCast(tc)) = rt.val.as_deref().and_then(|v| v.node.as_ref()) {
                        let mut tc = tc.clone();
                        tc.arg = Some(Box::new(pg_query::protobuf::Node {
                            node: Some(N::ParamRef(p)),
                        }));
                        n.node = Some(N::TypeCast(tc));
                    }
                }
            }
        }
        Ok(())
    });
    let mut probe_params = params.to_vec();
    probe_params.extend(std::iter::repeat_n(Bson::Null, outer_refs.len()));
    probing(|| without_side_effects(|| plan_select(&body, lookup, &probe_params))).ok()
}

/// Is `name` the function a correlated subquery's per-row call is named?
pub(crate) fn is_correlated_name(name: &str) -> bool {
    name == CORRELATED
}

pub(crate) fn is_correlated(f: &pg_query::protobuf::FuncCall) -> bool {
    matches!(
        f.funcname.as_slice(),
        [n] if matches!(n.node.as_ref(), Some(N::String(s)) if s.sval == CORRELATED)
    )
}

/// Is every overload of the built-in `name` taking `nargs` arguments
/// VOLATILE (`pg15_volatile_functions.tsv`, dumped from PostgreSQL 15.19's
/// `pg_proc`)?
pub(crate) fn volatile_builtin(name: &str, nargs: usize) -> bool {
    static SET: std::sync::OnceLock<std::collections::HashSet<(&'static str, usize)>> =
        std::sync::OnceLock::new();
    SET.get_or_init(|| {
        include_str!("pg15_volatile_functions.tsv")
            .lines()
            .filter_map(|l| {
                let (n, a) = l.split_once('\t')?;
                Some((n, a.trim().parse().ok()?))
            })
            .collect()
    })
    .contains(&(name, nargs))
}

/// Does `node` call a VOLATILE function -- a built-in PostgreSQL marks so,
/// or a user function declared so (or left at the default) -- where the
/// expression walk reaches? PostgreSQL never folds one: it runs once a row
/// (`random()`, `nextval(...)`).
pub(crate) fn has_volatile_call(node: &pg_query::protobuf::Node) -> bool {
    crate::expr_any(node, &|n| match n.node.as_ref() {
        Some(N::FuncCall(f)) => {
            func_name(f).is_some_and(|name| match user_function_for(&name, &f.args) {
                Some(u) => u.volatile,
                None => volatile_builtin(&name, f.args.len()),
            })
        }
        _ => false,
    })
}

/// Does `node` hold a correlated subquery's per-row call anywhere?
pub(crate) fn has_correlated_call(node: &pg_query::protobuf::Node) -> bool {
    let mut copy = node.clone();
    let mut found = false;
    let _ = walk_expr(&mut copy, &mut |n| {
        if let Some(N::FuncCall(f)) = n.node.as_ref() {
            found |= is_correlated(f);
        }
        Ok(())
    });
    found
}

/// Does `node` call a function the executor answers (`SEQUENCE_FUNCTIONS`:
/// `pg_relation_size`, `pg_type_is_visible`, ...)? No filter can hold one;
/// it is evaluated per row (RP-212).
pub(crate) fn calls_executor_function(node: &pg_query::protobuf::Node) -> bool {
    let mut copy = node.clone();
    let mut found = false;
    let _ = walk_expr(&mut copy, &mut |n| {
        if let Some(N::FuncCall(f)) = n.node.as_ref() {
            found |= func_name(f).is_some_and(|name| executor_answers(name.as_str()));
        }
        Ok(())
    });
    found
}

/// The query a correlated call runs, when `f` is one.
pub(crate) fn correlated_sql(f: &pg_query::protobuf::FuncCall) -> Option<String> {
    if !is_correlated(f) {
        return None;
    }
    match f.args.get(1)?.node.as_ref()? {
        N::AConst(pg_query::protobuf::AConst {
            val: Some(Val::Sval(s)),
            ..
        }) => Some(s.sval.clone()),
        _ => None,
    }
}

/// The static type of a correlated call, when `f` is one.
pub(crate) fn correlated_type(f: &pg_query::protobuf::FuncCall) -> Option<String> {
    if !is_correlated(f) {
        return None;
    }
    match f.args.get(2)?.node.as_ref()? {
        N::AConst(pg_query::protobuf::AConst {
            val: Some(Val::Sval(s)),
            ..
        }) => Some(s.sval.clone()),
        _ => None,
    }
}

/// The modifier of a correlated call's result (`exprTypmod` of its
/// sublink), when `f` is one and it carries one.
pub(crate) fn correlated_typmod(f: &pg_query::protobuf::FuncCall) -> Option<i32> {
    if !is_correlated(f) {
        return None;
    }
    match f.args.get(6)?.node.as_ref()? {
        N::AConst(pg_query::protobuf::AConst {
            val: Some(Val::Ival(i)),
            ..
        }) => Some(i.ival),
        _ => None,
    }
}

/// Evaluate a correlated call over the row its arguments were read from, or
/// `None` when `f` is not one.
pub(crate) fn eval_correlated(
    f: &pg_query::protobuf::FuncCall,
    params: &[Bson],
) -> Option<Result<Bson>> {
    if !is_correlated(f) {
        return None;
    }
    if PROBING.with(std::cell::Cell::get) {
        return Some(Ok(Bson::Null));
    }
    Some(eval(f, params))
}

fn eval(f: &pg_query::protobuf::FuncCall, params: &[Bson]) -> Result<Bson> {
    let arg = |i: usize| -> Result<&pg_query::protobuf::Node> {
        f.args
            .get(i)
            .ok_or_else(|| Error::Internal("a malformed correlated subquery".into()))
    };
    let text = |i: usize| -> Result<String> {
        match const_value(arg(i)?, params)? {
            Bson::String(s) => Ok(s),
            _ => Err(Error::Internal("a malformed correlated subquery".into())),
        }
    };
    let int = |i: usize| -> Result<i64> {
        match const_value(arg(i)?, params)? {
            Bson::Int32(v) => Ok(i64::from(v)),
            Bson::Int64(v) => Ok(v),
            _ => Err(Error::Internal("a malformed correlated subquery".into())),
        }
    };
    let kind = SubLinkType::try_from(i32::try_from(int(0)?).unwrap_or(0))
        .map_err(|_| Error::Internal("a malformed correlated subquery".into()))?;
    let sql = text(1)?;
    let op_arg = text(3)?;
    let mut op_parts = op_arg.split(ROW_TYPE_SEP);
    let op = op_parts.next().unwrap_or("=").to_string();
    let column_types: Vec<(String, i32)> = {
        let rest: Vec<&str> = op_parts.collect();
        rest.chunks(2)
            .map(|c| {
                (
                    c[0].to_string(),
                    c.get(1).and_then(|m| m.parse().ok()).unwrap_or(-1),
                )
            })
            .collect()
    };
    let n_params = usize::try_from(int(5)?).unwrap_or(0);
    let mut inner_params = Vec::new();
    // Argument 6 is the result's modifier, read only for its type.
    for arg in f.args.iter().skip(7) {
        inner_params.push(const_value(arg, params)?);
    }
    debug_assert!(inner_params.len() >= n_params);
    // The inner SQL numbers its parameters `$1..`, the statement's own and
    // then one per outer reference, so it is planned under THEIR types: each
    // argument is a parameter of the evaluation around it (a row's fields
    // are declared past the statement's own), whose declared type it takes.
    // Left as they were, `$1` took the outer row's first field's type, and
    // `outer.c = 'x'` over a `char(3)` compared an integer.
    let declared = PLAN_PARAM_TYPES.with(|t| t.borrow().clone());
    let inner_types: Vec<Option<String>> = f.args[7..]
        .iter()
        .map(|a| match a.node.as_ref() {
            Some(N::ParamRef(p)) => usize::try_from(p.number - 1)
                .ok()
                .and_then(|i| declared.get(i).cloned().flatten()),
            // An outer whole row, passed cast to its row type (RP-521).
            Some(N::TypeCast(tc)) => tc.type_name.as_ref().map(type_name_to_string),
            _ => None,
        })
        .collect();
    let previous = PLAN_PARAM_TYPES.with(|t| t.replace(inner_types));
    // Past the statement's own, its parameters are the outer row's.
    let rows = crate::func_join::with_known_params(n_params, || run(&sql, &inner_params));
    PLAN_PARAM_TYPES.with(|t| *t.borrow_mut() = previous);
    let rows = rows?;
    // The result is of its column's type at its column's modifier
    // (`exprTypmod` of an EXPR or ARRAY sublink): a `char(n)` value is
    // stored without its blanks, and PostgreSQL's carries them, so each is
    // padded to the width, as the uncorrelated sublink's cast to
    // `character(n)` / `character(n)[]` pads it (RP-666). Answered as the
    // inner rows stored them, `array(select t.f ...)` was `{a}` where
    // 15.19 answers `{"a  "}` (RP-683).
    let width = bpchar_width(&text(2)?, int(6)?);
    let first = |r: &Vec<Bson>| pad_bpchar_deep(r.first().cloned().unwrap_or(Bson::Null), width);
    match kind {
        SubLinkType::ExistsSublink => Ok(Bson::Boolean(!rows.is_empty())),
        SubLinkType::ExprSublink => {
            if rows.len() > 1 {
                return Err(Error::CardinalityViolation(
                    "more than one row returned by a subquery used as an expression".into(),
                ));
            }
            Ok(rows.first().map_or(Bson::Null, first))
        }
        SubLinkType::ArraySublink => {
            let values: Vec<Bson> = rows.iter().map(first).collect();
            // Over an array column the rows are accumulated into one more
            // dimension (`accumArrayResultArr`), as the uncorrelated
            // sublink's are (RP-730).
            // The result's inner dimensions take the first array's lower
            // bounds (RP-731).
            if column_types.first().is_some_and(|(t, _)| t.ends_with("[]")) {
                crate::arrays::check_accumulable(&values)?;
                return Ok(crate::arrays::accumulate(values));
            }
            Ok(Bson::Array(values))
        }
        // `(a, b) op ANY (subquery)`: the row against each of the
        // subquery's rows, pairwise, as `make_row_comparison_op` builds it
        // (RP-697) -- not the row against the first column.
        SubLinkType::AnySublink | SubLinkType::AllSublink if row_test(arg(4)?) => {
            let any = kind == SubLinkType::AnySublink;
            let mut saw_null = false;
            for r in &rows {
                match row_compare(arg(4)?, &op, &column_types, r, params)? {
                    Bson::Boolean(b) if b == any => return Ok(Bson::Boolean(any)),
                    Bson::Null => saw_null = true,
                    _ => {}
                }
            }
            Ok(if saw_null {
                Bson::Null
            } else {
                Bson::Boolean(!any)
            })
        }
        SubLinkType::AnySublink | SubLinkType::AllSublink => {
            // `x op ANY (values)` over what this row's subquery returned: the
            // constant evaluator already has ANY / ALL's three-valued rules.
            let test = const_value(arg(4)?, params)?;
            let values = Bson::Array(rows.iter().map(first).collect());
            eval_scalar_array_const(&op, test, values, kind == SubLinkType::AnySublink)
        }
        // `(a, b) op (subquery)`: one row at most, compared as a row
        // constructor; no row is NULL (`ExecScanSubPlan`'s ROWCOMPARE_SUBLINK).
        SubLinkType::RowcompareSublink => {
            if rows.len() > 1 {
                return Err(Error::CardinalityViolation(
                    "more than one row returned by a subquery used as an expression".into(),
                ));
            }
            let Some(r) = rows.first() else {
                return Ok(Bson::Null);
            };
            row_compare(arg(4)?, &op, &column_types, r, params)
        }
        _ => Err(Error::Unsupported("this correlated subquery form".into())),
    }
}

/// The type of an ARRAY sublink over a column of type `column`
/// (`get_promoted_array_type`): the column's array type, or, for an array
/// column, its own type -- the result is one more dimension of it, as the
/// uncorrelated sublink types it. `int4[][]` was described as text and
/// named so by `pg_typeof` (RP-729).
fn array_sublink_type(column: String) -> String {
    if column.ends_with("[]") {
        column
    } else {
        format!("{column}[]")
    }
}

/// The `char(n)` width of a correlated call's result: its type is `bpchar`
/// (or an array of it, any depth) at a modifier `n + 4`.
fn bpchar_width(result_type: &str, typmod: i64) -> Option<usize> {
    let base = result_type.trim_end_matches("[]");
    (base == "bpchar" && typmod > 4).then(|| usize::try_from(typmod - 4).ok())?
}

/// Pad a `char(n)` value, or each element of an array of them at any depth,
/// to its width.
fn pad_bpchar_deep(v: Bson, width: Option<usize>) -> Bson {
    match v {
        Bson::Array(items) if width.is_some() => Bson::Array(
            items
                .into_iter()
                .map(|i| pad_bpchar_deep(i, width))
                .collect(),
        ),
        v => crate::pad_bpchar(v, width),
    }
}

/// Is a correlated sublink's left side a row (`(a, b) in (...)`)?
fn row_test(n: &pg_query::protobuf::Node) -> bool {
    matches!(n.node.as_ref(), Some(N::RowExpr(_)))
}

/// `field op value`, the value of the subquery column's type at its
/// modifier: typed so, the pair takes the operator its two types resolve
/// to -- a `char(n)` pair ignores trailing blanks as `bpchareq` does -- as
/// each of `make_row_comparison_op`'s pairs is resolved by `make_op`.
fn pair_compare(
    field: &pg_query::protobuf::Node,
    op: &str,
    column: Option<&(String, i32)>,
    value: &Bson,
    params: &[Bson],
) -> Result<Bson> {
    // The value is one more parameter, past every one the field reads.
    let mut extended = params.to_vec();
    extended.push(value.clone());
    let param = pg_query::protobuf::Node {
        node: Some(N::ParamRef(pg_query::protobuf::ParamRef {
            number: i32::try_from(extended.len()).unwrap_or(i32::MAX),
            location: -1,
        })),
    };
    let rhs = match column.filter(|(t, _)| !matches!(t.as_str(), "" | "unknown")) {
        Some((ty, typmod)) => {
            let mut cast = relabel_cast(param, ty);
            if let Some(N::TypeCast(tc)) = cast.node.as_mut() {
                if let Some(t) = tc.type_name.as_mut() {
                    t.typmods = length_typmods(ty.strip_suffix("[]").unwrap_or(ty), *typmod);
                }
            }
            cast
        }
        None => param,
    };
    let pair = crate::row_pair_node(op, field.clone(), rhs);
    const_value(&pair, &extended)
}

/// A row compared with one subquery row, as `ExecEvalRowCompare` and the
/// AND / OR `make_row_comparison_op` builds for `=` / `<>` evaluate it: `=`
/// is every pair equal, `<>` any pair unequal, each with SQL's three-valued
/// logic; an ordering operator decides at the first pair that is not
/// equal, a NULL there or before it making the row comparison NULL, and
/// rows equal throughout satisfy only `<=` and `>=`.
fn row_compare(
    test: &pg_query::protobuf::Node,
    op: &str,
    columns: &[(String, i32)],
    row: &[Bson],
    params: &[Bson],
) -> Result<Bson> {
    let Some(N::RowExpr(t)) = test.node.as_ref() else {
        return Err(Error::Internal("a malformed correlated subquery".into()));
    };
    let pair = |i: usize, op: &str| {
        let value = row.get(i).cloned().unwrap_or(Bson::Null);
        pair_compare(&t.args[i], op, columns.get(i), &value, params)
    };
    match op {
        "=" | "<>" | "!=" => {
            // `=` is an AND of the pairs, `<>` an OR: a pair that decides
            // (false / true) settles it, a NULL leaves it unknown.
            let decides = op == "=";
            let mut saw_null = false;
            for i in 0..t.args.len() {
                match pair(i, op)? {
                    Bson::Boolean(b) if b != decides => return Ok(Bson::Boolean(b)),
                    Bson::Null => saw_null = true,
                    _ => {}
                }
            }
            Ok(if saw_null {
                Bson::Null
            } else {
                Bson::Boolean(decides)
            })
        }
        _ if crate::row_order_strict(op).is_some() => {
            let strict = crate::row_order_strict(op).expect("ordered");
            for i in 0..t.args.len() {
                match pair(i, "=")? {
                    Bson::Boolean(true) => continue,
                    Bson::Boolean(false) => return pair(i, strict),
                    _ => return Ok(Bson::Null),
                }
            }
            Ok(Bson::Boolean(matches!(op, "<=" | ">=" | "~<=~" | "~>=~")))
        }
        _ => Err(Error::Unsupported(format!(
            "a row comparison with {op} and a subquery"
        ))),
    }
}

/// Does this computed column read the database in the snapshot of the
/// statement that runs it: a correlated subquery, a user function that is
/// not VOLATILE, a function the executor answers that is not volatile, or
/// a user cast's function? PostgreSQL runs a non-volatile function in its
/// caller's snapshot, so in a cursor's select list such a column reads what
/// the DECLARE's snapshot holds whenever a FETCH computes it; a VOLATILE
/// one takes a snapshot of its own for each statement it runs.
pub fn reads_portal_snapshot(expr: &ColumnExpr) -> bool {
    let ColumnExpr::Row { expr, .. } = expr else {
        return false;
    };
    let mut node = (**expr).clone();
    let mut found = false;
    let _ = walk_expr(&mut node, &mut |n| {
        if let Some(N::FuncCall(f)) = n.node.as_ref() {
            found |= is_correlated(f)
                || func_name(f).is_some_and(|name| match user_function_for(&name, &f.args) {
                    Some(u) => !u.volatile,
                    None => {
                        executor_answers(name.as_str())
                            && !volatile_builtin(name.as_str(), f.args.len())
                    }
                });
        }
        if let Some(N::TypeCast(tc)) = n.node.as_ref() {
            found |= tc
                .type_name
                .as_ref()
                .is_some_and(|t| crate::user_casts::casts_to(&crate::type_name_of(t)));
        }
        Ok(())
    });
    found
}

/// Does this computed column call a VOLATILE function (`has_volatile_call`)?
/// PostgreSQL projects it again each time the executor reads its row, so a
/// cursor that reads a row again computes it again (RP-962).
pub fn is_volatile(expr: &ColumnExpr) -> bool {
    match expr {
        ColumnExpr::Row { expr, .. } => has_volatile_call(expr),
        ColumnExpr::Call { name, args, .. } => volatile_builtin(name, args.len()),
        _ => false,
    }
}

/// Is the select-list expression `node` a pseudoconstant
/// (`is_pseudo_constant_clause`): no column of the row, no subquery, no
/// aggregate or window call, and nothing VOLATILE? An ORDER BY key that is
/// one sits in an equivalence class with a constant (`ec_has_const`), whose
/// pathkey `pathkey_is_redundant` drops (RP-1747). A node this walk does
/// not know is not one, and neither is a call the executor answers.
pub(crate) fn pseudoconstant(node: &pg_query::protobuf::Node) -> bool {
    !has_volatile_call(node)
        && !crate::expr_any(node, &|n| match n.node.as_ref() {
            Some(N::FuncCall(f)) => {
                f.over.is_some()
                    || crate::is_aggregate_call(f)
                    || is_correlated(f)
                    || func_name(f).is_some_and(|name| executor_answers(name.as_str()))
            }
            Some(
                N::AConst(_)
                | N::ParamRef(_)
                | N::TypeCast(_)
                | N::AExpr(_)
                | N::BoolExpr(_)
                | N::CaseExpr(_)
                | N::CoalesceExpr(_)
                | N::NullTest(_)
                | N::BooleanTest(_)
                | N::MinMaxExpr(_)
                | N::SqlvalueFunction(_)
                | N::AArrayExpr(_)
                | N::RowExpr(_)
                | N::CollateClause(_)
                | N::NamedArgExpr(_)
                | N::List(_),
            ) => false,
            _ => true,
        })
}

/// [`pseudoconstant`] for a planned select-list column: a literal, or a
/// row expression that reads no column of the row (RP-1747).
pub fn is_pseudoconstant(expr: &ColumnExpr) -> bool {
    match expr {
        ColumnExpr::Const { .. } => true,
        ColumnExpr::Row { expr, fields, .. } => fields.is_empty() && pseudoconstant(expr),
        _ => false,
    }
}

/// Does this computed column contain a correlated subquery? Such a column
/// has to be evaluated where the executor's runner is installed, not lazily
/// inside a row stream that outlives it.
pub fn has_correlated(expr: &ColumnExpr) -> bool {
    let ColumnExpr::Row { expr, .. } = expr else {
        return false;
    };
    let mut node = (**expr).clone();
    let mut found = false;
    let _ = walk_expr(&mut node, &mut |n| {
        if let Some(N::FuncCall(f)) = n.node.as_ref() {
            // A correlated subquery, a user-defined function and a sequence
            // function all run through the EXECUTOR's hooks.
            found |= is_correlated(f)
                || func_name(f).is_some_and(|name| {
                    executor_answers(name.as_str()) || user_function_for(&name, &f.args).is_some()
                });
        }
        // So does a cast that may take a user cast's function.
        if let Some(N::TypeCast(tc)) = n.node.as_ref() {
            found |= tc
                .type_name
                .as_ref()
                .is_some_and(|t| crate::user_casts::casts_to(&crate::type_name_of(t)));
        }
        Ok(())
    });
    found
}

/// Is `name` a user-defined function at SOME arity? A call at another arity
/// is then PostgreSQL's 42883, not an unimplemented built-in.
pub(crate) fn user_function_named(name: &str) -> bool {
    // With no user function there is nothing to look for, and no search
    // path to work out (RP-131).
    if USER_FUNCTIONS.with(|f| f.borrow().is_empty()) {
        return false;
    }
    let path = crate::schemas::routine_search_path();
    USER_FUNCTIONS.with(|f| {
        f.borrow()
            .iter()
            .any(|u| u.answers_to(name, &path).is_some())
    })
}

/// For a call `name` that may reach a user function: whether every one it
/// may reach, at any arity, is STRICT, and the first argument one that is
/// VARIADIC packs into its array. `None` when it reaches none. Asked of
/// the name alone, as a column argument's type is not known everywhere a
/// call's strictness is.
pub(crate) fn user_strictness(name: &str) -> Option<(bool, Option<usize>)> {
    if USER_FUNCTIONS.with(|f| f.borrow().is_empty()) {
        return None;
    }
    let path = crate::schemas::routine_search_path();
    USER_FUNCTIONS.with(|f| {
        let f = f.borrow();
        let mut reached = f
            .iter()
            .filter(|u| u.answers_to(name, &path).is_some())
            .peekable();
        reached.peek()?;
        Some(reached.fold((true, None), |(strict, from), u| {
            let packs = u.variadic.then(|| u.arg_types.len().saturating_sub(1));
            let from = match (from, packs) {
                (Some(a), Some(b)) => Some(std::cmp::min::<usize>(a, b)),
                (a, b) => a.or(b),
            };
            (strict && u.strict, from)
        }))
    })
}

/// Does the session have a temporary function or procedure (one in
/// `pg_temp`)? Its first one makes the session's temp namespace, as a
/// temporary relation does.
pub(crate) fn temp_routine_exists() -> bool {
    USER_FUNCTIONS.with(|f| {
        f.borrow()
            .iter()
            .any(|u| u.name.starts_with("pg_temp.") || crate::is_pg_temp_schema(&u.schema))
    }) || USER_PROCEDURES.with(|p| {
        p.borrow()
            .iter()
            .any(|(s, _, _)| crate::is_pg_temp_schema(s))
    })
}

/// Is there a user-defined function or procedure of this bare name in any
/// schema, or one that answers to this qualified name?
pub(crate) fn user_function_bare_named(name: &str) -> bool {
    USER_FUNCTIONS.with(|f| f.borrow().iter().any(|u| u.name == name))
        || USER_PROCEDURES.with(|p| p.borrow().iter().any(|(_, n, _)| n == name))
}

/// Runs a sequence function -- `nextval` / `currval` / `setval` / `lastval`
/// -- against the store. Supplied by the executor for the same reason as the
/// correlated runner: the planner cannot write.
pub type SequenceHook<'a> = dyn Fn(&str, &[Bson]) -> Result<Bson> + 'a;
type Hook = SequenceHook<'static>;

thread_local! {
    static SEQUENCE_HOOK: std::cell::Cell<Option<*const Hook>> = const { std::cell::Cell::new(None) };
}

/// Run `f` able to call sequence functions anywhere in an expression -- in
/// `VALUES`, in arithmetic, in an UPDATE's SET -- not only as a bare target.
pub fn with_sequence_hook<R>(hook: &SequenceHook<'_>, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<*const Hook>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SEQUENCE_HOOK.with(|r| r.set(self.0));
        }
    }
    // SAFETY: as `with_correlated_runner` -- only the lifetime is erased, and
    // `Restore` reinstates the previous pointer before the borrow ends.
    let ptr: *const Hook =
        unsafe { std::mem::transmute::<*const SequenceHook<'_>, *const Hook>(hook) };
    let _restore = Restore(SEQUENCE_HOOK.with(|r| r.replace(Some(ptr))));
    f()
}

/// The sequence functions.
/// The executor-answered functions that return a record of OUT parameters,
/// with those parameters' names and types (PostgreSQL 15.19's `pg_proc`).
pub(crate) fn executor_record_columns(
    name: &str,
) -> Option<&'static [(&'static str, &'static str)]> {
    Some(match name {
        "pg_identify_object" => &[
            ("type", "text"),
            ("schema", "text"),
            ("name", "text"),
            ("identity", "text"),
        ],
        "pg_identify_object_as_address" => &[
            ("type", "text"),
            ("object_names", "text[]"),
            ("object_args", "text[]"),
        ],
        "pg_get_object_address" => &[("classid", "oid"), ("objid", "oid"), ("objsubid", "int4")],
        // A slot's logical-decoding counters (RP-1712).
        "pg_stat_get_replication_slot" => &[
            ("slot_name", "text"),
            ("spill_txns", "int8"),
            ("spill_count", "int8"),
            ("spill_bytes", "int8"),
            ("stream_txns", "int8"),
            ("stream_count", "int8"),
            ("stream_bytes", "int8"),
            ("total_txns", "int8"),
            ("total_bytes", "int8"),
            ("stats_reset", "timestamptz"),
        ],
        // A row per backend running the command (RP-100).
        "pg_stat_get_progress_info" => &[
            ("pid", "int4"),
            ("datid", "oid"),
            ("relid", "oid"),
            ("param1", "int8"),
            ("param2", "int8"),
            ("param3", "int8"),
            ("param4", "int8"),
            ("param5", "int8"),
            ("param6", "int8"),
            ("param7", "int8"),
            ("param8", "int8"),
            ("param9", "int8"),
            ("param10", "int8"),
            ("param11", "int8"),
            ("param12", "int8"),
            ("param13", "int8"),
            ("param14", "int8"),
            ("param15", "int8"),
            ("param16", "int8"),
            ("param17", "int8"),
            ("param18", "int8"),
            ("param19", "int8"),
            ("param20", "int8"),
        ],
        _ => return None,
    })
}

/// Is `name` a function the executor answers?
pub(crate) fn executor_answers(name: &str) -> bool {
    SEQUENCE_FUNCTIONS.contains(&name) || PGSTAT_FUNCTIONS.contains(&name)
}

/// A statistics function's result type, as `pg_proc` declares it.
fn pgstat_function_type(name: &str) -> &'static str {
    match name {
        "pg_stat_force_next_flush"
        | "pg_stat_clear_snapshot"
        | "pg_stat_reset"
        | "pg_stat_reset_single_table_counters"
        | "pg_stat_reset_single_function_counters" => "void",
        "pg_stat_get_db_numbackends" => "int4",
        "pg_stat_get_progress_info" | "pg_stat_get_replication_slot" => "record",
        "pg_stat_get_snapshot_timestamp"
        | "pg_stat_get_db_stat_reset_time"
        | "pg_stat_get_db_checksum_last_failure" => "timestamptz",
        n if n.starts_with("pg_stat_get_last_") => "timestamptz",
        n if n.ends_with("_time") => "float8",
        _ => "int8",
    }
}

/// The cumulative statistics' functions (RP-070): the counters live in the
/// executor.
pub(crate) const PGSTAT_FUNCTIONS: &[&str] = &[
    "pg_stat_get_analyze_count",
    "pg_stat_get_autoanalyze_count",
    "pg_stat_get_autovacuum_count",
    "pg_stat_get_blocks_fetched",
    "pg_stat_get_blocks_hit",
    "pg_stat_get_db_active_time",
    "pg_stat_get_db_blk_read_time",
    "pg_stat_get_db_blk_write_time",
    "pg_stat_get_db_blocks_fetched",
    "pg_stat_get_db_blocks_hit",
    "pg_stat_get_db_checksum_failures",
    "pg_stat_get_db_checksum_last_failure",
    "pg_stat_get_db_conflict_all",
    "pg_stat_get_db_deadlocks",
    "pg_stat_get_db_idle_in_transaction_time",
    "pg_stat_get_db_numbackends",
    "pg_stat_get_db_session_time",
    "pg_stat_get_db_sessions",
    "pg_stat_get_db_sessions_abandoned",
    "pg_stat_get_db_sessions_fatal",
    "pg_stat_get_db_sessions_killed",
    "pg_stat_get_db_stat_reset_time",
    "pg_stat_get_db_temp_bytes",
    "pg_stat_get_db_temp_files",
    "pg_stat_get_db_tuples_deleted",
    "pg_stat_get_db_tuples_fetched",
    "pg_stat_get_db_tuples_inserted",
    "pg_stat_get_db_tuples_returned",
    "pg_stat_get_db_tuples_updated",
    "pg_stat_get_db_xact_commit",
    "pg_stat_get_db_xact_rollback",
    "pg_stat_get_dead_tuples",
    "pg_stat_get_function_calls",
    "pg_stat_get_function_self_time",
    "pg_stat_get_function_total_time",
    "pg_stat_get_ins_since_vacuum",
    "pg_stat_get_last_analyze_time",
    "pg_stat_get_last_autoanalyze_time",
    "pg_stat_get_last_autovacuum_time",
    "pg_stat_get_last_vacuum_time",
    "pg_stat_get_live_tuples",
    "pg_stat_get_mod_since_analyze",
    "pg_stat_get_numscans",
    "pg_stat_get_tuples_deleted",
    "pg_stat_get_tuples_fetched",
    "pg_stat_get_tuples_hot_updated",
    "pg_stat_get_tuples_inserted",
    "pg_stat_get_tuples_returned",
    "pg_stat_get_tuples_updated",
    "pg_stat_get_vacuum_count",
    "pg_stat_get_xact_function_calls",
    "pg_stat_get_xact_function_self_time",
    "pg_stat_get_xact_function_total_time",
    "pg_stat_get_xact_numscans",
    "pg_stat_get_xact_tuples_deleted",
    "pg_stat_get_xact_tuples_fetched",
    "pg_stat_get_xact_tuples_hot_updated",
    "pg_stat_get_xact_tuples_inserted",
    "pg_stat_get_xact_tuples_returned",
    "pg_stat_get_xact_tuples_updated",
    "pg_stat_get_xact_blocks_fetched",
    "pg_stat_get_xact_blocks_hit",
    "pg_stat_get_snapshot_timestamp",
    "pg_stat_force_next_flush",
    "pg_stat_clear_snapshot",
    "pg_stat_reset",
    "pg_stat_reset_single_table_counters",
    "pg_stat_reset_single_function_counters",
    "pg_stat_get_progress_info",
    "pg_stat_get_replication_slot",
];

pub(crate) const SEQUENCE_FUNCTIONS: &[&str] = &[
    // `pg_trgm`'s `set_limit` writes the session's threshold.
    "set_limit",
    // `set_config` over a row's values (`set_config(name, v, false) FROM
    // pg_settings`, which pg_dump sends) writes the session's settings.
    "set_config",
    // `pg_notify('channel', p) from unnest(...) p`: one a row.
    "pg_notify",
    "pg_my_temp_schema",
    "pg_get_serial_sequence",
    // An object's description reads every catalog (RP-199), and so does
    // whether a name finds it (RP-210).
    "pg_describe_object",
    // So does printing a system view's definition (RP-798).
    "pg_get_viewdef",
    // A trigger's and a rule's, whose names follow the search path of the
    // statement that asks.
    "pg_get_triggerdef",
    "pg_get_ruledef",
    "pg_identify_object",
    "pg_identify_object_as_address",
    "pg_get_object_address",
    "pg_type_is_visible",
    "pg_function_is_visible",
    "pg_operator_is_visible",
    "pg_opclass_is_visible",
    "pg_opfamily_is_visible",
    "pg_collation_is_visible",
    "pg_conversion_is_visible",
    "pg_statistics_obj_is_visible",
    "pg_ts_config_is_visible",
    "pg_ts_dict_is_visible",
    "pg_ts_parser_is_visible",
    "pg_ts_template_is_visible",
    "nextval",
    "currval",
    "setval",
    "lastval",
    // The storage-size functions ride the same executor hook: they read the
    // store, which the planner cannot.
    "pg_relation_size",
    "pg_total_relation_size",
    "pg_table_size",
    "pg_indexes_size",
    "pg_database_size",
    // Advisory locks: session state the executor keeps.
    "pg_advisory_lock",
    "pg_advisory_lock_shared",
    "pg_try_advisory_lock",
    "pg_try_advisory_lock_shared",
    "pg_advisory_unlock",
    "pg_advisory_unlock_shared",
    "pg_advisory_unlock_all",
    "pg_advisory_xact_lock",
    "pg_advisory_xact_lock_shared",
    "pg_try_advisory_xact_lock",
    "pg_try_advisory_xact_lock_shared",
    // Who blocks whom lives in the executor's wait-for graph.
    "pg_blocking_pids",
    "pg_safe_snapshot_blocking_pids",
    "pg_isolation_test_session_is_blocked",
    // The write-ahead log's position and a relation's file are the store's.
    "pg_current_wal_lsn",
    "pg_current_wal_insert_lsn",
    "pg_current_wal_flush_lsn",
    "pg_walfile_name",
    "pg_wal_lsn_diff",
    "pg_relation_filepath",
    "pg_relation_filenode",
    // The role graph lives in the executor's catalog.
    "pg_has_role",
    // Large objects live in the store.
    "lo_creat",
    "lo_create",
    "lo_unlink",
    "lo_open",
    "lo_close",
    "loread",
    "lowrite",
    "lo_lseek",
    "lo_lseek64",
    "lo_tell",
    "lo_tell64",
    "lo_truncate",
    "lo_truncate64",
    "lo_get",
    "lo_put",
    "lo_from_bytea",
    // Signalling another backend reaches the executor's proc array, from
    // any expression and over any rows (RP-2006).
    "pg_terminate_backend",
    "pg_cancel_backend",
];

/// The result type of an executor-answered function other than the
/// sequence ones.
pub fn executor_function_type(name: &str) -> Option<&'static str> {
    if PGSTAT_FUNCTIONS.contains(&name) {
        return Some(pgstat_function_type(name));
    }
    Some(match name {
        n if n.starts_with("pg_") && n.ends_with("_size") => "int8",
        n if n.starts_with("pg_try_advisory")
            || n.starts_with("pg_advisory_unlock") && n != "pg_advisory_unlock_all" =>
        {
            "bool"
        }
        n if n.contains("advisory") => "void",
        "pg_has_role" | "pg_terminate_backend" | "pg_cancel_backend" => "bool",
        n if n.starts_with("pg_") && n.ends_with("_is_visible") => "bool",
        "set_limit" => "float4",
        "set_config" => "text",
        "pg_my_temp_schema" => "oid",
        "pg_get_serial_sequence"
        | "pg_describe_object"
        | "pg_get_viewdef"
        | "pg_get_triggerdef"
        | "pg_get_ruledef" => "text",
        "pg_identify_object" | "pg_identify_object_as_address" | "pg_get_object_address" => {
            "record"
        }
        "lo_creat" | "lo_create" | "lo_from_bytea" => "oid",
        "lo_unlink" | "lo_open" | "lo_close" | "lowrite" | "lo_lseek" | "lo_tell"
        | "lo_truncate" | "lo_truncate64" => "int4",
        "lo_lseek64" | "lo_tell64" => "int8",
        "loread" | "lo_get" => "bytea",
        "lo_put" | "pg_notify" => "void",
        "pg_current_wal_lsn" | "pg_current_wal_insert_lsn" | "pg_current_wal_flush_lsn" => "pg_lsn",
        "pg_walfile_name" | "pg_relation_filepath" => "text",
        "pg_wal_lsn_diff" => "numeric",
        "pg_relation_filenode" => "oid",
        "pg_safe_snapshot_blocking_pids" => "int4[]",
        "pg_isolation_test_session_is_blocked" => "bool",
        _ => return None,
    })
}

/// Call a sequence function. With no hook installed -- a Describe, or any
/// plan that will not execute -- the call must NOT advance anything, and its
/// value is not needed, so it is NULL.
/// Is the executor's hook installed -- will an executor-answered call be
/// answered, rather than read as NULL?
pub(crate) fn executor_hook_installed() -> bool {
    !SUPPRESSED.with(|s| s.get())
        && !NO_CALLS.with(|s| s.get())
        && SEQUENCE_HOOK.with(|r| r.get()).is_some()
}

pub(crate) fn call_sequence(name: &str, args: &[Bson]) -> Result<Bson> {
    if SUPPRESSED.with(|s| s.get()) || NO_CALLS.with(|s| s.get()) {
        return Ok(Bson::Null);
    }
    // A `regclass` argument (`nextval('s'::regclass)`) names the sequence
    // by oid; the hook takes its name. A `pg_stat_*` function takes an
    // `oid`, to which every object-identifier type is binary coercible
    // (`pg_stat_get_numscans('pg_class'::regclass)`), so it keeps the
    // value and its oid: a name resolves only a user relation (RP-1143).
    // `pg_get_viewdef` has a form of its own for a name, and a trigger's or
    // a rule's definition is asked for by oid alone.
    let by_oid = name.starts_with("pg_stat_")
        || matches!(
            name,
            "pg_get_viewdef" | "pg_get_triggerdef" | "pg_get_ruledef"
        );
    let args: Vec<Bson> = args
        .iter()
        .map(|a| match crate::regclass_oid(a) {
            Some(oid) if !by_oid => Bson::String(crate::regclass_text(oid)),
            _ => a.clone(),
        })
        .collect();
    match SEQUENCE_HOOK.with(|r| r.get()) {
        // SAFETY: set only inside `with_sequence_hook`, whose borrow is live.
        Some(hook) => unsafe { (*hook)(name, &args) },
        None => Ok(Bson::Null),
    }
}

thread_local! {
    /// Set while an expression is evaluated only to learn its TYPE (a row
    /// expression's sample row): nothing may be drawn or run then.
    static SUPPRESSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// Set while a statement is planned and not run (an EXPLAIN without
    /// ANALYZE, a PREPARE): no user function is called and no sequence is
    /// drawn, each read as NULL, as with no executor hook installed.
    static NO_CALLS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with user function calls and sequence draws switched off.
pub(crate) fn without_calls<R>(f: impl FnOnce() -> R) -> R {
    let previous = NO_CALLS.with(|s| s.replace(true));
    let out = f();
    NO_CALLS.with(|s| s.set(previous));
    out
}

/// Run `f` with sequence draws and correlated subqueries switched off.
/// The text-search NOTICEs it raises are dropped too: a probe evaluation
/// (an argument typed over a sample row, where a text column reads `''`)
/// is not the statement's, and PostgreSQL plans `numnode(c::tsquery)`
/// without parsing any tsquery (RP-1783).
pub(crate) fn without_side_effects<R>(f: impl FnOnce() -> R) -> R {
    let previous = SUPPRESSED.with(|s| s.replace(true));
    let notices = crate::fts::notices_len();
    let out = f();
    crate::fts::truncate_notices(notices);
    SUPPRESSED.with(|s| s.set(previous));
    out
}

/// A user-defined function (`LANGUAGE sql` / `plpgsql`) as the planner knows
/// it: enough to type a call and to route one.
#[derive(Debug, Clone, PartialEq)]
pub struct UserFn {
    /// The bare name (`pg_temp.<name>` for a session's temp function).
    pub name: String,
    /// Declared `VOLATILE` (PostgreSQL's default for a function).
    pub volatile: bool,
    /// Declared `IMMUTABLE`: an index or a generated column may call it.
    pub immutable: bool,
    /// The schema it lives in (`public` unless created in another).
    pub schema: String,
    pub arg_types: Vec<String>,
    /// Each input parameter's name (`proargnames`), `""` where it has none;
    /// empty when none is known. A call's named arguments bind to these.
    pub arg_names: Vec<String>,
    /// The return type; for a set-returning function, of one row's column.
    pub return_type: String,
    pub returns_set: bool,
    /// `RETURNS TABLE (...)` / OUT columns, `(name, type)`.
    pub columns: Vec<(String, String)>,
    /// The last parameter is `VARIADIC`: trailing arguments are packed into
    /// its array.
    pub variadic: bool,
    /// The catalog key the executor finds the function's body under.
    pub key: String,
    /// `STRICT`: any NULL argument answers NULL (no rows, for a set-returning
    /// function) without the body running.
    pub strict: bool,
    /// Each input parameter's `DEFAULT` as SQL, `None` where it has none.
    pub defaults: Vec<Option<String>>,
    /// `procost`: its `COST`, 100 by default for `sql` and `plpgsql`.
    pub cost: f64,
    /// A `LANGUAGE sql` function `inline_function` inlines: its one
    /// `SELECT <expression>`, parameters as `$n`. `None` for any other.
    pub inline_body: Option<String>,
}

impl UserFn {
    /// Whether a call written `name` (as `func_name` writes it) may be this
    /// function, and how early on the search path (`schemas::routine_rank`).
    pub(crate) fn answers_to(&self, name: &str, path: &[String]) -> Option<usize> {
        if self.name.starts_with("pg_temp.") || name.starts_with("pg_temp.") {
            return (self.name == name).then_some(0);
        }
        // A function named like a built-in is reached by its qualified name:
        // a bare call of it is resolved before planning, against the
        // built-in, and rewritten to that name where the user function
        // wins (`schemas::resolve_shadowed_calls`, RP-173).
        if !name.contains('.') && crate::funcsig::is_builtin_function_name(&self.name) {
            return None;
        }
        crate::schemas::routine_rank(name, &self.schema, &self.name, path)
    }
}

/// What a user function call produced.
pub enum FnResult {
    Value(Bson),
    /// `(column names, column types, rows)`.
    Rows(Vec<String>, Vec<String>, Vec<Vec<Bson>>),
}

/// Runs a user-defined function. Supplied by the executor.
pub type FunctionHook<'a> = dyn Fn(&UserFn, &[Bson]) -> Result<FnResult> + 'a;
type FHook = FunctionHook<'static>;

thread_local! {
    static FUNCTION_HOOK: std::cell::Cell<Option<*const FHook>> = const { std::cell::Cell::new(None) };
    static USER_FUNCTIONS: std::cell::RefCell<Vec<UserFn>> = const { std::cell::RefCell::new(Vec::new()) };
    static USER_PROCEDURES: std::cell::RefCell<Vec<(String, String, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Install the user-defined PROCEDURES, `(schema, name, number of inputs)`:
/// a procedure is not a function, so a call of one in an expression is
/// PostgreSQL's 42809.
pub fn set_user_procedures(procs: Vec<(String, String, usize)>) {
    USER_PROCEDURES.with(|p| *p.borrow_mut() = procs);
}

/// Whether a procedure of this name takes `nargs` inputs -- what an
/// expression calling it resolves to, before 42809 refuses it.
pub fn is_user_procedure(name: &str, nargs: usize) -> bool {
    let path = crate::schemas::routine_search_path();
    USER_PROCEDURES.with(|p| {
        p.borrow().iter().any(|(s, n, k)| {
            *k == nargs && crate::schemas::routine_rank(name, s, n, &path).is_some()
        })
    })
}

/// Install the user-defined functions for the statements that follow.
pub fn set_user_functions(fns: Vec<UserFn>) {
    USER_FUNCTIONS.with(|f| *f.borrow_mut() = fns);
}

/// The installed user functions.
pub(crate) fn user_functions() -> Vec<UserFn> {
    USER_FUNCTIONS.with(|f| f.borrow().clone())
}

/// The user function a call resolves to: by name and argument count, and --
/// when overloads share the count -- by the arguments' types, an untyped
/// literal matching any. Several equally good candidates are PostgreSQL's
/// `42725 function ... is not unique`, surfaced by the caller as no match.
pub(crate) fn user_function_for(name: &str, args: &[pg_query::protobuf::Node]) -> Option<UserFn> {
    let path = crate::schemas::routine_search_path();
    let mut candidates: Vec<(usize, UserFn)> = USER_FUNCTIONS.with(|f| {
        f.borrow()
            .iter()
            .filter_map(|u| u.answers_to(name, &path).map(|rank| (rank, u)))
            .filter(|(_, u)| {
                u.arg_types.len() == args.len()
                    || (u.variadic && args.len() >= u.arg_types.len())
                    // Trailing parameters with a DEFAULT may be left out.
                    || (args.len() < u.arg_types.len()
                        && (args.len()..u.arg_types.len())
                            .all(|i| u.defaults.get(i).is_some_and(Option::is_some)))
            })
            .map(|(rank, u)| (rank, u.clone()))
            .collect()
    });
    // A routine in an earlier schema on the path hides a later one's of the
    // same argument types.
    candidates.sort_by_key(|c| c.0);
    let mut seen: Vec<Vec<String>> = Vec::new();
    let candidates: Vec<UserFn> = candidates
        .into_iter()
        .filter(|(_, u)| {
            let fresh = !seen.contains(&u.arg_types);
            seen.push(u.arg_types.clone());
            fresh
        })
        .map(|(_, u)| u)
        .collect();
    if candidates.len() <= 1 {
        return candidates.into_iter().next();
    }
    let canon = |t: &str| {
        crate::pgtypes::oid_of_name(t)
            .map(|o| o.to_string())
            .unwrap_or_else(|| t.to_ascii_lowercase())
    };
    let untyped = |n: &pg_query::protobuf::Node| {
        matches!(
            n.node.as_ref(),
            Some(pg_query::protobuf::node::Node::AConst(c))
                if matches!(c.val, Some(pg_query::protobuf::a_const::Val::Sval(_)))
        )
    };
    let arg_types: Vec<Option<String>> = args
        .iter()
        .map(|a| (!untyped(a)).then(|| canon(&crate::static_type(a, &Bson::Null))))
        .collect();
    // Score: exact type matches; an untyped literal prefers a string type.
    let score = |u: &UserFn| -> Option<i32> {
        let mut s = 0;
        for (i, t) in arg_types.iter().enumerate() {
            let want = canon(u.arg_types.get(i).or(u.arg_types.last())?);
            match t {
                Some(t) if *t == want => s += 2,
                Some(_) => return None,
                None if want == canon("text") => s += 1,
                None => {}
            }
        }
        Some(s)
    };
    let mut best: Vec<(i32, UserFn)> = candidates
        .into_iter()
        .filter_map(|u| score(&u).map(|s| (s, u)))
        .collect();
    best.sort_by_key(|b| std::cmp::Reverse(b.0));
    match best.as_slice() {
        [(s1, _), (s2, _), ..] if s1 == s2 => None,
        [(_, u), ..] => Some(u.clone()),
        [] => None,
    }
}

/// Run `f` able to call user-defined functions.
pub fn with_function_hook<R>(hook: &FunctionHook<'_>, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<*const FHook>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FUNCTION_HOOK.with(|r| r.set(self.0));
        }
    }
    // SAFETY: as `with_correlated_runner`.
    let ptr: *const FHook =
        unsafe { std::mem::transmute::<*const FunctionHook<'_>, *const FHook>(hook) };
    let _restore = Restore(FUNCTION_HOOK.with(|r| r.replace(Some(ptr))));
    f()
}

/// What a user function call's arguments are, as PostgreSQL's planner sees
/// them -- which decides whether an inlinable `LANGUAGE sql` function is
/// folded while planning (an error then carries `SQL function "f" during
/// inlining`) or runs with the statement (no frame at all).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallArgs {
    /// Something only known per row or per call: a column, a volatile or
    /// built-in function, a subquery. Not folded.
    Runtime,
    /// Constants only (and calls of user functions over constants).
    Constant,
    /// Constants and the statement's bound parameters, which a custom plan
    /// folds like constants -- unless the statement runs inside a function
    /// body, where they are that body's variables.
    WithParams,
}

thread_local! {
    static CALL_ARGS: std::cell::Cell<CallArgs> = const { std::cell::Cell::new(CallArgs::Runtime) };
    static ROW_PARAMS_FROM: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
}

thread_local! {
    static CALL_COMPILE_KEY: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The part of `compute_function_hashkey` a call adds to the routine: the
/// polymorphic inputs' resolved types and the call's input collation, as
/// [`compile_key`] writes them. `None` where the call site did not say.
pub fn current_call_compile_key() -> Option<String> {
    CALL_COMPILE_KEY.with(|c| c.borrow().clone())
}

/// Run `f` as a call whose compile key is `key`.
pub(crate) fn with_call_compile_key<R>(key: String, f: impl FnOnce() -> R) -> R {
    let previous = CALL_COMPILE_KEY.with(|c| c.replace(Some(key)));
    let out = f();
    CALL_COMPILE_KEY.with(|c| *c.borrow_mut() = previous);
    out
}

/// The type `plpgsql_resolve_polymorphic_argtypes` gives the polymorphic
/// parameter type `ty` when `plpgsql_validator` compiles (`int4`'s
/// family); `None` for a type that is not polymorphic.
pub fn validator_polymorphic_type(ty: &str) -> Option<&'static str> {
    Some(match ty.trim().to_ascii_lowercase().as_str() {
        "anyelement" | "anynonarray" | "anyenum" | "anycompatible" | "anycompatiblenonarray" => {
            "int4"
        }
        "anyarray" | "anycompatiblearray" => "int4[]",
        "anyrange" | "anycompatiblerange" => "int4range",
        "anymultirange" | "anycompatiblemultirange" => "int4multirange",
        _ => return None,
    })
}

/// What `compute_function_hashkey` keys a compile by beyond the routine
/// and its trigger: each polymorphic input's resolved type (`resolved[i]`,
/// or the validator's `int4` family where `None`) and the input collation
/// -- `collation` where the inputs carry one (`None` is the validator's
/// `InvalidOid`), and none where no input is collatable.
pub fn compile_key(
    declared: &[String],
    resolved: &[Option<String>],
    collation: Option<&str>,
) -> String {
    // The routine fixes its other inputs' types, so only the polymorphic
    // ones' are written.
    let mut polymorphic = Vec::new();
    let mut collatable = false;
    for (i, ty) in declared.iter().enumerate() {
        let ty = match validator_polymorphic_type(ty) {
            Some(v) => {
                let t = resolved
                    .get(i)
                    .cloned()
                    .flatten()
                    .unwrap_or_else(|| v.to_string());
                polymorphic.push(t.clone());
                t
            }
            None => ty.clone(),
        };
        collatable |= crate::collation::collatable(ty.trim_end_matches("[]"));
    }
    let coll = if collatable {
        collation.unwrap_or("")
    } else {
        ""
    };
    format!("{}|{coll}", polymorphic.join(","))
}

/// The kind of the user function call now running (`Runtime` outside one).
pub fn current_call_args() -> CallArgs {
    CALL_ARGS.with(|c| c.get())
}

pub(crate) fn with_call_args_kind<R>(kind: CallArgs, f: impl FnOnce() -> R) -> R {
    let previous = CALL_ARGS.with(|c| c.replace(kind));
    let out = f();
    CALL_ARGS.with(|c| c.set(previous));
    out
}

/// The number of statement parameters the row expression now running has:
/// a `$n` past it is one of the row's columns (`usize::MAX` outside one).
pub(crate) fn row_params_from() -> usize {
    ROW_PARAMS_FROM.with(|c| c.get())
}

/// Evaluate `f` with parameters numbered past `n` being a row's columns.
pub(crate) fn with_row_params_from<R>(n: usize, f: impl FnOnce() -> R) -> R {
    let previous = ROW_PARAMS_FROM.with(|c| c.replace(n));
    let out = f();
    ROW_PARAMS_FROM.with(|c| c.set(previous));
    out
}

/// Is every PostgreSQL 15 built-in `name` taking `nargs` arguments
/// IMMUTABLE (`pg15_immutable_functions.tsv`, dumped from `pg_proc`)?
pub(crate) fn immutable_builtin(name: &str, nargs: usize) -> bool {
    static SET: std::sync::OnceLock<std::collections::HashSet<(&'static str, usize)>> =
        std::sync::OnceLock::new();
    SET.get_or_init(|| {
        include_str!("pg15_immutable_functions.tsv")
            .lines()
            .filter_map(|l| {
                let (n, a) = l.split_once('\t')?;
                Some((n, a.trim().parse().ok()?))
            })
            .collect()
    })
    .contains(&(name, nargs))
}

/// Classify a call's arguments (see [`CallArgs`]).
pub(crate) fn call_args_kind(args: &[pg_query::protobuf::Node]) -> CallArgs {
    let row_from = ROW_PARAMS_FROM.with(|c| c.get());
    let mut kind = CallArgs::Constant;
    for a in args {
        let mut node = a.clone();
        let _ = crate::walk_expr(&mut node, &mut |n| {
            match n.node.as_ref() {
                Some(N::ColumnRef(_)) | Some(N::SubLink(_)) => kind = CallArgs::Runtime,
                Some(N::ParamRef(p)) => {
                    if p.number as usize > row_from {
                        kind = CallArgs::Runtime;
                    } else if kind == CallArgs::Constant {
                        kind = CallArgs::WithParams;
                    }
                }
                Some(N::FuncCall(f)) => {
                    let user = func_name(f).is_some_and(|name| {
                        user_function_for(&name, &f.args).is_some_and(|u| !u.returns_set)
                    });
                    // An IMMUTABLE built-in is folded over constants while
                    // planning (`f(abs(0))` is inlined and folded); a stable
                    // or volatile one, or an aggregate / window call, runs.
                    let folded = f.over.is_none()
                        && !f.agg_star
                        && f.agg_order.is_empty()
                        && func_name(f).is_some_and(|name| {
                            !user_function_named(&name) && immutable_builtin(&name, f.args.len())
                        });
                    if !user && !folded {
                        kind = CallArgs::Runtime;
                    }
                }
                _ => {}
            }
            Ok(())
        });
        if kind == CallArgs::Runtime {
            break;
        }
    }
    kind
}

/// A routine parameter's DEFAULT (its SQL as stored), evaluated now and
/// cast to the parameter's type, as a call that leaves it out takes it.
pub fn evaluate_default(sql: &str, ty: &str) -> Result<Bson> {
    let node = crate::domains::parse_default_sql(sql)?;
    let v = crate::const_value(&node, &[])?;
    crate::cast_value(v, ty)
}

/// Whether a call that does not come from SQL (an aggregate's state
/// function, a cast's function) passes a VARIADIC function its last
/// parameter's array itself: as many arguments as parameters, the last an
/// array.
pub(crate) fn passes_its_array(u: &UserFn, args: &[Bson]) -> bool {
    u.variadic
        && !u.arg_types.is_empty()
        && args.len() == u.arg_types.len()
        && matches!(args.last(), Some(Bson::Array(_)))
}

/// Call a user function. With no hook installed (a Describe), or while only
/// a TYPE is wanted, nothing runs and the answer is NULL.
///
/// `func_variadic` is the call's `VARIADIC` (`FuncCall.func_variadic`): the
/// last argument is the array itself. Without it a VARIADIC function's
/// trailing arguments are packed into an array, as the parser does
/// (`ParseFuncOrColumn` builds an `ArrayExpr`), BEFORE a STRICT function's
/// NULL test: `uvar(null, 'x')` runs, with `{NULL,x}`, and only
/// `uvar(variadic null::text[])` is NULL (PostgreSQL 15.20, RP-1427).
pub(crate) fn call_user_function(
    u: &UserFn,
    args: &[Bson],
    func_variadic: bool,
) -> Result<FnResult> {
    if SUPPRESSED.with(|s| s.get()) || NO_CALLS.with(|s| s.get()) {
        return Ok(FnResult::Value(Bson::Null));
    }
    // Parameters the call left out take their DEFAULT, evaluated now and
    // cast to the parameter's type.
    let defaulted;
    let args = if args.len() < u.arg_types.len() && !u.variadic {
        let mut out = args.to_vec();
        for i in args.len()..u.arg_types.len() {
            let sql = u.defaults.get(i).cloned().flatten().ok_or_else(|| {
                Error::UndefinedFunction(format!("function {}() does not exist", u.name))
            })?;
            out.push(evaluate_default(&sql, &u.arg_types[i])?);
        }
        defaulted = out;
        &defaulted[..]
    } else {
        args
    };
    // An untyped literal given for a `vector` (or an array of them) is one.
    let read;
    let unread = |a: &Bson, ty: &str| {
        matches!(a, Bson::String(_))
            && (crate::vector::is_vector_type(ty)
                || ty
                    .strip_suffix("[]")
                    .is_some_and(crate::vector::is_vector_type))
    };
    let args = if args.iter().zip(&u.arg_types).any(|(a, ty)| unread(a, ty)) {
        read = args
            .iter()
            .enumerate()
            .map(|(i, a)| match u.arg_types.get(i) {
                Some(ty) if unread(a, ty) => crate::cast_value(a.clone(), ty),
                _ => Ok(a.clone()),
            })
            .collect::<Result<Vec<_>>>()?;
        &read[..]
    } else {
        args
    };
    // A VARIADIC call packs its trailing arguments into the last parameter's
    // array, unless it passed that array itself (`VARIADIC ARRAY[...]`).
    let packed;
    let args = if u.variadic && !u.arg_types.is_empty() && !func_variadic {
        let fixed = u.arg_types.len() - 1;
        let mut out = args[..fixed.min(args.len())].to_vec();
        out.push(Bson::Array(args[fixed.min(args.len())..].to_vec()));
        packed = out;
        &packed[..]
    } else {
        args
    };
    // A STRICT function is not called when an argument is NULL; the packed
    // array is not NULL, whatever its elements are.
    if u.strict && args.contains(&Bson::Null) {
        return Ok(if u.returns_set {
            FnResult::Rows(Vec::new(), Vec::new(), Vec::new())
        } else {
            FnResult::Value(Bson::Null)
        });
    }
    match FUNCTION_HOOK.with(|r| r.get()) {
        // SAFETY: set only inside `with_function_hook`, whose borrow is live.
        Some(hook) => unsafe { (*hook)(u, args) },
        None => Ok(if u.returns_set {
            FnResult::Rows(Vec::new(), Vec::new(), Vec::new())
        } else {
            FnResult::Value(Bson::Null)
        }),
    }
}

/// Is a DEFAULT, kept as SQL, volatile (`contain_volatile_functions`): an
/// ADD COLUMN with one fills the rows by a rewrite, where any other is
/// stored once as `attmissingval` (RP-1734).
pub fn default_sql_is_volatile(sql: &str) -> bool {
    crate::enum_order::parse_expr(&format!("SELECT {sql}")).is_some_and(|n| has_volatile_call(&n))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `uvar(variadic text[]) strict`, called through a hook that answers
    /// the length of the array it was handed.
    fn uvar(args: &[Bson], func_variadic: bool) -> Bson {
        let u = UserFn {
            name: "uvar".into(),
            volatile: true,
            immutable: false,
            schema: "public".into(),
            arg_types: vec!["text[]".into()],
            arg_names: Vec::new(),
            return_type: "int4".into(),
            returns_set: false,
            columns: Vec::new(),
            variadic: true,
            key: String::new(),
            strict: true,
            defaults: vec![None],
            cost: 100.0,
            inline_body: None,
        };
        let hook = |_: &UserFn, a: &[Bson]| -> Result<FnResult> {
            Ok(FnResult::Value(match a {
                [Bson::Array(v)] => Bson::Int32(v.len() as i32),
                _ => Bson::String(format!("{a:?}")),
            }))
        };
        match with_function_hook(&hook, || call_user_function(&u, args, func_variadic)) {
            Ok(FnResult::Value(v)) => v,
            _ => panic!("a value"),
        }
    }

    // A STRICT VARIADIC function's trailing arguments are packed before the
    // NULL test, so a NULL among them reaches the body; only an explicit
    // `VARIADIC NULL` is NULL. PostgreSQL 15.20: 2, 1, NULL (RP-1427).
    #[test]
    fn a_strict_variadic_call_packs_before_its_null_test() {
        let s = |v: &str| Bson::String(v.into());
        assert_eq!(uvar(&[Bson::Null, s("x")], false), Bson::Int32(2));
        assert_eq!(uvar(&[Bson::Null], false), Bson::Int32(1));
        assert_eq!(uvar(&[Bson::Null], true), Bson::Null);
        assert_eq!(
            uvar(&[Bson::Array(vec![s("a"), Bson::Null])], true),
            Bson::Int32(2)
        );
    }

    // A correlated `array(select t.f ...)` over an `integer[]` column is
    // `integer[]` on 15.19, not `integer[][]` (RP-729).
    #[test]
    fn an_array_sublink_over_an_array_column_is_its_own_type() {
        assert_eq!(array_sublink_type("int4".into()), "int4[]");
        assert_eq!(array_sublink_type("int4[]".into()), "int4[]");
        assert_eq!(array_sublink_type("bpchar[]".into()), "bpchar[]");
    }

    // `array(select t.f ...)` over a `char(3)` column, correlated, is
    // `{"a  ","xy ",NULL}` on 15.19: each element at the column's width
    // (RP-683). A `char(3)[]` column's arrays are padded inside, and a
    // value with no modifier, or not a `bpchar`, is left as it is.
    #[test]
    fn a_correlated_char_n_result_is_padded_to_its_width() {
        assert_eq!(bpchar_width("bpchar[]", 7), Some(3));
        assert_eq!(bpchar_width("bpchar", 7), Some(3));
        assert_eq!(bpchar_width("bpchar[][]", 7), Some(3));
        assert_eq!(bpchar_width("bpchar", -1), None);
        assert_eq!(bpchar_width("varchar[]", 7), None);
        assert_eq!(bpchar_width("text", 7), None);
        let width = bpchar_width("bpchar[]", 7);
        assert_eq!(
            pad_bpchar_deep(
                Bson::Array(vec![
                    Bson::String("a".into()),
                    Bson::String("xy".into()),
                    Bson::Null,
                    Bson::Array(vec![Bson::String("é".into())]),
                ]),
                width,
            ),
            Bson::Array(vec![
                Bson::String("a  ".into()),
                Bson::String("xy ".into()),
                Bson::Null,
                Bson::Array(vec![Bson::String("é  ".into())]),
            ])
        );
        assert_eq!(
            pad_bpchar_deep(Bson::String("a".into()), None),
            Bson::String("a".into())
        );
    }

    /// The row constructor a `select (...)` target is.
    fn row(sql: &str) -> pg_query::protobuf::Node {
        let tree = pg_query::parse(&format!("select {sql}")).expect("parses");
        let Some(N::SelectStmt(s)) = tree.protobuf.stmts[0]
            .stmt
            .as_ref()
            .and_then(|n| n.node.as_ref())
        else {
            panic!("a SELECT");
        };
        let Some(N::ResTarget(rt)) = s.target_list[0].node.as_ref() else {
            panic!("a target");
        };
        let node = *rt.val.clone().expect("a value");
        assert!(row_test(&node), "{sql} is a row");
        node
    }

    /// A row, an operator, the subquery's column types, its row's values
    /// and the answer.
    type Case = (
        &'static str,
        &'static str,
        Vec<(String, i32)>,
        Vec<Bson>,
        Bson,
    );

    /// `ExecEvalRowCompare`'s rules for a row against a subquery's row
    /// (RP-697), each answer measured on PostgreSQL 15.19 as `select (...)
    /// op (select ...)`.
    #[test]
    fn a_row_compares_with_a_subquery_row_pair_by_pair() {
        let int = ("int4".to_string(), -1);
        let text = ("text".to_string(), -1);
        let null = Bson::Null;
        let i = |v: i32| Bson::Int32(v);
        let s = |v: &str| Bson::String(v.into());
        let cases: Vec<Case> = vec![
            (
                "(1, 'y')",
                "=",
                vec![int.clone(), text.clone()],
                vec![i(1), s("y")],
                Bson::Boolean(true),
            ),
            (
                "(1, 'y')",
                "=",
                vec![int.clone(), text.clone()],
                vec![i(2), null.clone()],
                Bson::Boolean(false),
            ),
            (
                "(1, 'y')",
                "=",
                vec![int.clone(), text.clone()],
                vec![i(1), null.clone()],
                Bson::Null,
            ),
            (
                "(1, 'y')",
                "<>",
                vec![int.clone(), text.clone()],
                vec![i(2), null.clone()],
                Bson::Boolean(true),
            ),
            (
                "(1, 'y')",
                "<>",
                vec![int.clone(), text.clone()],
                vec![i(1), null.clone()],
                Bson::Null,
            ),
            (
                "(1, 'y')",
                "<>",
                vec![int.clone(), text.clone()],
                vec![i(1), s("y")],
                Bson::Boolean(false),
            ),
            // An ordering operator decides at the first unequal pair...
            (
                "(1, 'y')",
                "<",
                vec![int.clone(), text.clone()],
                vec![i(2), null.clone()],
                Bson::Boolean(true),
            ),
            (
                "(1, 'z')",
                "<",
                vec![int.clone(), text.clone()],
                vec![i(1), s("y")],
                Bson::Boolean(false),
            ),
            // ...a NULL before it is NULL...
            (
                "(1, 'y')",
                "<",
                vec![int.clone(), text.clone()],
                vec![null.clone(), s("z")],
                Bson::Null,
            ),
            (
                "(1, 'y')",
                ">=",
                vec![int.clone(), text.clone()],
                vec![i(1), null.clone()],
                Bson::Null,
            ),
            // ...and equal rows satisfy only `<=` and `>=`.
            (
                "(1, 'y')",
                "<=",
                vec![int.clone(), text.clone()],
                vec![i(1), s("y")],
                Bson::Boolean(true),
            ),
            (
                "(1, 'y')",
                ">",
                vec![int.clone(), text.clone()],
                vec![i(1), s("y")],
                Bson::Boolean(false),
            ),
            // A `char(n)` value is compared as `bpchar`: its blanks do not count.
            (
                "('ab'::char(3), 2)",
                "=",
                vec![("bpchar".to_string(), 7), int.clone()],
                vec![s("ab "), i(2)],
                Bson::Boolean(true),
            ),
        ];
        for (left, op, columns, values, want) in cases {
            let got = row_compare(&row(left), op, &columns, &values, &[]).expect(left);
            assert_eq!(got, want, "{left} {op} {values:?}");
        }
    }
}
