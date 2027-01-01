//! The join order PostgreSQL picks for three tables (RP-028).
//!
//! A join of two tables already runs in the plan PostgreSQL picks for it
//! (`order_general_join_inputs`); a chain of three, `x JOIN y ON .. JOIN z
//! ON ..`, is planned by `standard_join_search` over every order the
//! joins allow, and the order it picks decides the order its rows come
//! out in. This is that search for three stored tables joined by two
//! column equalities, inner or LEFT, or an inner pair under a RIGHT join
//! (whose nullable side is the whole pair, so it joins first). Inner joins
//! of any shape -- a FROM list's, a CROSS JOIN, one nested in another --
//! are one list of tables and of clauses, the ONs' and the WHERE's
//! equalities (`deconstruct_jointree`, `listed_tables`). It weighs the
//! joins of two tables a clause
//! connects (`join_search_one_level`'s level 2), each priced as two
//! tables are and kept by its cheapest path, then the three-table
//! relation built from each of them with the third table
//! (`make_rels_by_clause_joins`), every path in one `add_path` list
//! (`joincost::JoinRel`). An outer join's order follows the identities
//! PostgreSQL's `join_is_legal` allows: a LEFT join commutes with an
//! inner join whose clause reads only its preserved side, and with a LEFT
//! join below it whose nullable side its strict clause reads.
//!
//! The rows are then built in that plan: each join's inputs put in its
//! method's order (`reorder_join_inputs`, `hash_table_order`) and joined
//! by `join_rows_core`, the side the plan reads first outer. Anything else
//! -- a WHERE equality beside an outer join, two clauses between the same
//! tables (but in one class), a constant on a join key, a lock -- is
//! declined, and the join runs as written. A LIMIT is `join_order`'s
//! search to plan.

use super::*;
use secantus_pgplan::joincost::{JoinChoice, JoinMethod, JoinRel, JoinSide};

/// `cpu_operator_cost`.
const CPU_OPERATOR_COST: f64 = 0.0025;
use secantus_pgplan::joins::{node_keys, JoinKind, JoinNode, SEP};

thread_local! {
    /// One of the WHERE conjuncts over more than one table of the join
    /// source being read is an equality (`JoinRows::where_spans_equality`).
    static WHERE_SPANS_EQUALITY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The tables each spanning conjunct reads (`JoinRows::where_span_aliases`).
    static WHERE_SPAN_ALIASES: std::cell::RefCell<Vec<Vec<String>>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Its equalities between two tables (`JoinRows::where_equalities`).
    static WHERE_EQUALITIES: std::cell::RefCell<Vec<(String, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The keys its WHERE fixes to a constant (`JoinRows::where_const_keys`).
    static WHERE_CONST_KEYS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Every conjunct of its WHERE is evaluated at or below the join
    /// (`JoinRows::where_modelled`).
    static WHERE_MODELLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Those conjuncts as join filters (`JoinRows::where_filters`).
    /// The join that WHERE is over, by address: compared, never read.
    static WHERE_TREE: std::cell::Cell<*const secantus_pgplan::joins::JoinNode> =
        const { std::cell::Cell::new(std::ptr::null()) };
    static WHERE_FILTERS: std::cell::RefCell<Vec<secantus_pgplan::joins::JoinFilter>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The aliases of the join source being read in FROM order, its range
    /// table's (`JoinRows::def`, whose columns are the FROM's): the tree
    /// joins a FROM list's items in an order of its own.
    static FROM_ORDER: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    /// The joined-row keys the query reads above the join source being
    /// read (`JoinRows::needed`); `None` outside one.
    static NEEDED: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
    /// The keys the join source being read carries (`JoinRows::project`);
    /// `None` outside one, and for one whose reads cannot be told.
    static PROJECT: std::cell::RefCell<Option<std::sync::Arc<std::collections::HashSet<String>>>> =
        const { std::cell::RefCell::new(None) };
}

/// The keys the join source being read carries (`JoinRows::project`), when
/// it carries fewer than all.
pub(crate) fn projection() -> Option<std::sync::Arc<std::collections::HashSet<String>>> {
    PROJECT.with(|p| p.borrow().clone())
}

/// Run `f` with `project` as the join projection, restoring the one before.
/// Every way into a join's rows other than [`with_join_where`] -- the
/// streamed join, a statement run inside a join's -- runs under `None`, so
/// no join builds its rows by another join's projection.
pub(crate) fn with_projection<T>(
    project: Option<std::sync::Arc<std::collections::HashSet<String>>>,
    f: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<Option<std::sync::Arc<std::collections::HashSet<String>>>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(previous) = self.0.take() {
                PROJECT.with(|p| *p.borrow_mut() = previous);
            }
        }
    }
    let _restore = Restore(Some(PROJECT.with(|p| p.replace(project))));
    f()
}

/// The keys the query reads above the join source being read, when known.
pub(crate) fn needed_keys() -> Option<Vec<String>> {
    NEEDED.with(|n| n.borrow().clone())
}

/// What [`where_shape`] reads of a join source's WHERE.
pub(crate) type WhereShape = (bool, usize, Vec<(String, String)>, bool);

/// The join source's WHERE as [`PgHandler::cte_join_estimate`] reads it
/// from its `JoinRows`: whether every conjunct is evaluated at or below
/// the join (`where_modelled`), how many read more than one table
/// (`where_filters`), those that equate two tables' columns
/// (`where_equalities`), and whether one is an equality
/// (`where_spans_equality`). `None` outside a join source.
///
/// [`PgHandler::cte_join_estimate`]: crate::PgHandler::cte_join_estimate
pub(crate) fn where_shape() -> Option<WhereShape> {
    NEEDED.with(|n| n.borrow().is_some()).then(|| {
        (
            WHERE_MODELLED.with(std::cell::Cell::get),
            WHERE_FILTERS.with(|c| c.borrow().len()),
            WHERE_EQUALITIES.with(|c| c.borrow().clone()),
            WHERE_SPANS_EQUALITY.with(std::cell::Cell::get),
        )
    })
}

/// How many of the join source's WHERE conjuncts read more than one table.
pub(crate) fn where_spans() -> usize {
    WHERE_SPAN_ALIASES.with(|c| c.borrow().len())
}

/// The join source's WHERE equalities between two tables, when every
/// conjunct of its WHERE over more than one table is one: the join clauses
/// the search adds to the ONs' (`None` when some other conjunct spans).
pub(crate) fn where_join_clauses() -> Option<Vec<(String, String)>> {
    let equalities = WHERE_EQUALITIES.with(|c| c.borrow().clone());
    let spans = WHERE_SPAN_ALIASES.with(|c| c.borrow().len());
    (spans == equalities.len()).then_some(equalities)
}

/// A WHERE's equalities between two tables and its join filters (by index
/// in `JoinRows::where_filters`).
pub(crate) type WhereClauses = (
    Vec<(String, String)>,
    Vec<(usize, secantus_pgplan::joins::JoinFilter)>,
);

/// The join source's WHERE over more than one table, under a LIMIT's
/// search: its equalities between two tables (join clauses) and its other
/// conjuncts as join filters, when every one is either; `None` when one
/// is neither, or a filter's selectivity is not estimated
/// (`FilterKind::Other`).
pub(crate) fn where_clauses_and_filters() -> Option<WhereClauses> {
    use secantus_pgplan::joins::FilterKind;
    let equalities = WHERE_EQUALITIES.with(|c| c.borrow().clone());
    let spans = WHERE_SPAN_ALIASES.with(|c| c.borrow().len());
    let filters: Vec<(usize, secantus_pgplan::joins::JoinFilter)> = WHERE_FILTERS
        .with(|c| c.borrow().clone())
        .into_iter()
        .enumerate()
        .collect();
    let estimated: Vec<(usize, secantus_pgplan::joins::JoinFilter)> = filters
        .into_iter()
        .filter(|(_, f)| f.kind != FilterKind::Other)
        .collect();
    (spans == equalities.len() + estimated.len()).then_some((equalities, estimated))
}

/// Whether the join source's WHERE equates the joined-row key `key` to a
/// constant in an equivalence class (`JoinRows::where_const_keys`).
pub(crate) fn where_fixes_key(key: &str) -> bool {
    WHERE_CONST_KEYS.with(|c| c.borrow().iter().any(|k| k == key))
}

/// The WHERE's join filter `i` (`JoinRows::where_filters`).
pub(crate) fn where_filter(i: usize) -> Option<secantus_pgplan::joins::JoinFilter> {
    WHERE_FILTERS.with(|c| c.borrow().get(i).cloned())
}

/// A join filter's selectivity with no statistics, as `clause_selectivity`
/// estimates it; `nd_of` gives a joined key's distinct count.
pub(crate) fn filter_selectivity(
    kind: &secantus_pgplan::joins::FilterKind,
    nd_of: &dyn Fn(&str) -> Option<f64>,
) -> Option<f64> {
    use secantus_pgplan::joins::FilterKind;
    Some(match kind {
        // `DEFAULT_INEQ_SEL`.
        FilterKind::Inequality => 1.0 / 3.0,
        // `neqjoinsel`: one minus `eqjoinsel`.
        FilterKind::NotEqual(l, r) => 1.0 - 1.0 / nd_of(l)?.max(nd_of(r)?).max(1.0),
        // `var_eq_const`: one value of the column's distinct ones.
        FilterKind::EqualsConst(k, _) => 1.0 / nd_of(k)?.max(1.0),
        FilterKind::ExprConst { negate } => secantus_pgplan::joins::expr_const_selectivity(*negate),
        FilterKind::Or(arms) => {
            let mut s = 0.0;
            for a in arms {
                let x = filter_selectivity(a, nd_of)?;
                s = s + x - s * x;
            }
            s
        }
        // A cast key's statistics are not read here.
        FilterKind::NotEqualCast(..) | FilterKind::Other => return None,
    })
}

/// The aliases of `join`'s tables in FROM order.
fn from_order(join: &secantus_pgplan::joins::JoinRows) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in &join.def.columns {
        let alias = alias_of(&c.name);
        if !out.iter().any(|a| a == alias) {
            out.push(alias.to_string());
        }
    }
    out
}

/// The WHERE's conditions over two or more tables, when `node` is the whole
/// join it is over: a join beneath it may be on an outer join's nullable
/// side, where a row left out is another NULL-extended one.
pub(crate) fn where_filters(
    node: &secantus_pgplan::joins::JoinNode,
) -> Vec<secantus_pgplan::joins::JoinFilter> {
    if WHERE_TREE.with(std::cell::Cell::get) != std::ptr::from_ref(node) {
        return Vec::new();
    }
    WHERE_FILTERS.with(|c| c.borrow().clone())
}

/// Run `f` with the join source `join`'s WHERE recorded for the search.
pub(crate) fn with_join_where<T>(
    join: &secantus_pgplan::joins::JoinRows,
    f: impl FnOnce() -> T,
) -> T {
    let outer_tree = WHERE_TREE.with(|c| c.replace(std::ptr::from_ref(&join.tree)));
    let outer_eq = WHERE_SPANS_EQUALITY.with(|c| c.replace(join.where_spans_equality));
    let outer_aliases = WHERE_SPAN_ALIASES.with(|c| c.replace(join.where_span_aliases.clone()));
    let outer_filters = WHERE_FILTERS.with(|c| c.replace(join.where_filters.clone()));
    let outer_equalities = WHERE_EQUALITIES.with(|c| c.replace(join.where_equalities.clone()));
    let outer_consts = WHERE_CONST_KEYS.with(|c| c.replace(join.where_const_keys.clone()));
    let outer_modelled = WHERE_MODELLED.with(|c| c.replace(join.where_modelled));
    let outer_order = FROM_ORDER.with(|c| c.replace(from_order(join)));
    let outer_needed = NEEDED.with(|n| n.replace(Some(join.needed.clone())));
    let out = with_projection(join.project.clone(), f);
    WHERE_TREE.with(|c| c.set(outer_tree));
    WHERE_SPANS_EQUALITY.with(|c| c.set(outer_eq));
    WHERE_SPAN_ALIASES.with(|c| *c.borrow_mut() = outer_aliases);
    WHERE_FILTERS.with(|c| *c.borrow_mut() = outer_filters);
    WHERE_EQUALITIES.with(|c| *c.borrow_mut() = outer_equalities);
    WHERE_CONST_KEYS.with(|c| *c.borrow_mut() = outer_consts);
    WHERE_MODELLED.with(|c| c.set(outer_modelled));
    FROM_ORDER.with(|c| *c.borrow_mut() = outer_order);
    NEEDED.with(|n| *n.borrow_mut() = outer_needed);
    out
}

/// Run `f`, what consumes a join source's rows as they are made, outside
/// the context [`with_join_where`] gave it: a join `f` runs (a subquery in
/// the select above) has a WHERE and a projection of its own.
pub(crate) fn outside_join_where<T>(f: impl FnOnce() -> T) -> T {
    let tree = WHERE_TREE.with(|c| c.replace(std::ptr::null()));
    let spans_equality = WHERE_SPANS_EQUALITY.with(std::cell::Cell::take);
    let span_aliases = WHERE_SPAN_ALIASES.with(std::cell::RefCell::take);
    let filters = WHERE_FILTERS.with(std::cell::RefCell::take);
    let equalities = WHERE_EQUALITIES.with(std::cell::RefCell::take);
    let consts = WHERE_CONST_KEYS.with(std::cell::RefCell::take);
    let modelled = WHERE_MODELLED.with(std::cell::Cell::take);
    let order = FROM_ORDER.with(std::cell::RefCell::take);
    let needed = NEEDED.with(std::cell::RefCell::take);
    let out = with_projection(None, f);
    WHERE_TREE.with(|c| c.set(tree));
    WHERE_SPANS_EQUALITY.with(|c| c.set(spans_equality));
    WHERE_SPAN_ALIASES.with(|c| *c.borrow_mut() = span_aliases);
    WHERE_FILTERS.with(|c| *c.borrow_mut() = filters);
    WHERE_EQUALITIES.with(|c| *c.borrow_mut() = equalities);
    WHERE_CONST_KEYS.with(|c| *c.borrow_mut() = consts);
    WHERE_MODELLED.with(|c| c.set(modelled));
    FROM_ORDER.with(|c| *c.borrow_mut() = order);
    NEEDED.with(|n| *n.borrow_mut() = needed);
    out
}

/// A chain of three tables as EXPLAIN draws it
/// ([`PgHandler::reorder_three_table_chain`]).
pub(crate) struct DrawnChain {
    /// The query over the plan's joins.
    pub(crate) select: secantus_pgplan::Select,
    /// Each join's condition, post-order.
    pub(crate) conds: Vec<String>,
    /// How to draw its merge joins and nested loops.
    pub(crate) merges: Option<explain::ChainMerges>,
    /// The alias of the first of the two tables joined first, whose
    /// `joininfo` the top join's filters are read from before the other's
    /// (`build_joinrel_restrictlist`).
    pub(crate) pair_first: String,
}

/// One table of the three.
pub(crate) struct Base {
    alias: String,
    table: String,
    filter: Document,
}

/// A join clause of the three tables, an equality of a column of table
/// `u` and one of table `v` (`u` before `v` in the range table): an ON's
/// (its join's number, 1 the lower), or a WHERE conjunct's (`None`).
struct Edge {
    u: usize,
    u_key: String,
    v: usize,
    v_key: String,
    on: Option<usize>,
    /// It is written `v_key = u_key`.
    rev: bool,
}

/// Three stored tables under two joins, as the search reads them
/// ([`three_tables`]).
struct Three<'a> {
    /// The tables, in range table order.
    nodes: [&'a JoinNode; 3],
    aliases: [String; 3],
    /// The lower join's kind, and the top one's.
    kinds: [JoinKind; 2],
    /// Their ONs: `None` for a FROM list's join, whose clauses are the
    /// WHERE's.
    ons: [Option<&'a secantus_pgplan::ColumnExpr>; 2],
    /// Whether each ON holds a conjunct that is no equality.
    on_other: [bool; 2],
    /// The join clauses, in the order `deconstruct_jointree` distributes
    /// them: the ONs' bottom-up, then the WHERE's as written
    /// (`deconstruct_recurse` distributes a FROM list's quals after its
    /// items').
    edges: Vec<Edge>,
    /// The WHERE's equalities are among `edges`.
    listed: bool,
}

/// The members of the equivalence class `edges` make, in the order
/// `process_equivalence` adds them: each clause's two columns as written,
/// one already there not added again.
fn class_members(edges: &[Edge]) -> Vec<String> {
    let mut members: Vec<String> = Vec::new();
    for e in edges {
        let pair = if e.rev {
            [&e.v_key, &e.u_key]
        } else {
            [&e.u_key, &e.v_key]
        };
        for k in pair {
            if !members.contains(k) {
                members.push(k.clone());
            }
        }
    }
    members
}

/// Each of the three tables' key when `edges` read one per table, and so
/// make one class of the three.
fn class_keys(edges: &[Edge]) -> Option<[&String; 3]> {
    let mut keys: [Option<&String>; 3] = [None; 3];
    for e in edges {
        for (t, key) in [(e.u, &e.u_key), (e.v, &e.v_key)] {
            if *keys[t].get_or_insert(key) != key {
                return None;
            }
        }
    }
    Some([keys[0]?, keys[1]?, keys[2]?])
}

impl Three<'_> {
    /// The table `key` is a column of.
    fn table_of(&self, key: &str) -> Option<usize> {
        self.aliases.iter().position(|a| a == alias_of(key))
    }
}

/// `node` as three tables under two joins: inner joins of any shape whose
/// clauses are their ONs' and the WHERE's ([`listed_tables`], RP-1322); or,
/// with no WHERE equality of two tables, a chain `(x JOIN y) JOIN z`, each
/// join on one column equality of its ON. `None` for any other join.
fn three_tables(node: &JoinNode) -> Option<Three<'_>> {
    if let Some(three) = listed_tables(node) {
        return Some(three);
    }
    if WHERE_SPANS_EQUALITY.with(|c| c.get()) {
        return None;
    }
    let JoinNode::Join {
        kind: k2,
        left: lower,
        right: z_node,
        on: on2,
        equi: e2,
        equi_reversed: r2,
        merged: m2,
        expr_keys: x2,
        ec: None,
        on_aliases: a2,
        on_other: other2,
        ..
    } = node
    else {
        return None;
    };
    let JoinNode::Join {
        kind: k1,
        left: x_node,
        right: y_node,
        on: on1,
        equi: e1,
        equi_reversed: r1,
        merged: m1,
        expr_keys: x1,
        ec: None,
        on_aliases: a1,
        on_other: other1,
        ..
    } = lower.as_ref()
    else {
        return None;
    };
    if !m1.is_empty() || !m2.is_empty() || !x1.is_empty() || !x2.is_empty() {
        return None;
    }
    let ([(xk, yk)], [(wk, zk)]) = (e1.as_slice(), e2.as_slice()) else {
        return None;
    };
    let nodes = [x_node.as_ref(), y_node.as_ref(), z_node.as_ref()];
    let [x, y, z] = leaf_aliases(nodes)?;
    // The two clauses: x-y, and w-z with w one of x and y; each ON reads
    // only its two tables.
    if alias_of(xk) != x || alias_of(yk) != y || alias_of(zk) != z {
        return None;
    }
    let w = [&x, &y].iter().position(|a| **a == alias_of(wk))?;
    let w_alias = [&x, &y][w];
    // A FULL join atop the pair, or a RIGHT one (`z LEFT JOIN (x JOIN
    // y)`, `right_chain`), joins it whole (a FULL join's minimum sides are
    // its syntactic ones, a LEFT join's nullable side the inner joins
    // below it, `make_outerjoininfo`), so its ON may read either of the
    // pair's tables (RP-1762); any other top join's reads only its
    // clause's two.
    let whole = matches!(k2, JoinKind::Full | JoinKind::Right);
    let top_reads = |a: &String| a == w_alias || *a == z || (whole && (*a == x || *a == y));
    if a1.iter().any(|a| *a != x && *a != y) || !a2.iter().all(top_reads) {
        return None;
    }
    let edge = |u, u_key: &String, v, v_key: &String, on, reversed: &[bool]| Edge {
        u,
        u_key: u_key.clone(),
        v,
        v_key: v_key.clone(),
        on: Some(on),
        rev: reversed.first().copied().unwrap_or(false),
    };
    let edges = vec![edge(0, xk, 1, yk, 1, r1), edge(w, wk, 2, zk, 2, r2)];
    Some(Three {
        nodes,
        aliases: [x, y, z],
        kinds: [*k1, *k2],
        ons: [on1.as_ref(), on2.as_ref()],
        on_other: [*other1, *other2],
        edges,
        listed: false,
    })
}

/// The alias of each of three stored tables.
fn leaf_aliases(nodes: [&JoinNode; 3]) -> Option<[String; 3]> {
    let alias = |n: &JoinNode| match n {
        JoinNode::Leaf { columns, .. } => columns.first().map(|(k, _)| alias_of(k).to_string()),
        _ => None,
    };
    Some([alias(nodes[0])?, alias(nodes[1])?, alias(nodes[2])?])
}

/// `node` as three tables under two inner joins, the WHERE's equalities
/// among its clauses as PostgreSQL's one list of a FROM's quals holds them
/// (RP-1322): a FROM list's join, or an explicit one on one column
/// equality. Its rows are matched on a WHERE clause's keys with no ON to
/// decide them (the WHERE above does), so each is of one type whose equal
/// values hash alike. `None` where a join is another kind, a comma join
/// holds a clause the WHERE's equalities do not, or a WHERE conjunct over
/// several tables is neither an equality nor an estimated filter.
fn listed_tables(node: &JoinNode) -> Option<Three<'_>> {
    fn walk<'a>(
        n: &'a JoinNode,
        leaves: &mut Vec<&'a JoinNode>,
        joins: &mut Vec<&'a JoinNode>,
    ) -> Option<()> {
        match n {
            JoinNode::Leaf { .. } if leaves.len() < 3 => leaves.push(n),
            JoinNode::Join { left, right, .. } => {
                walk(left, leaves, joins)?;
                walk(right, leaves, joins)?;
                joins.push(n);
            }
            _ => return None,
        }
        Some(())
    }
    let (wheres, filters) = where_clauses_and_filters()?;
    if WHERE_FILTERS.with(|c| c.borrow().len()) != wheres.len() + filters.len() {
        return None;
    }
    let (mut leaves, mut joins) = (Vec::new(), Vec::new());
    walk(node, &mut leaves, &mut joins)?;
    let order = FROM_ORDER.with(|c| c.borrow().clone());
    let place = |n: &&JoinNode| {
        let JoinNode::Leaf { columns, .. } = n else {
            return None;
        };
        let alias = alias_of(&columns.first()?.0);
        order.iter().position(|a| a == alias)
    };
    if leaves.iter().any(|n| place(n).is_none()) {
        return None;
    }
    leaves.sort_by_key(place);
    let (nodes, joins) = (
        <[&JoinNode; 3]>::try_from(leaves).ok()?,
        <[&JoinNode; 2]>::try_from(joins).ok()?,
    );
    let mut three = Three {
        nodes,
        aliases: leaf_aliases(nodes)?,
        kinds: [JoinKind::Inner; 2],
        ons: [None; 2],
        on_other: [false; 2],
        edges: Vec::new(),
        listed: true,
    };
    // A clause as written, `first = second`; one already there adds none.
    let add = |three: &mut Three<'_>, first: &String, second: &String, on| -> Option<()> {
        let (t1, t2) = (three.table_of(first)?, three.table_of(second)?);
        let rev = t2 < t1;
        let ((u, u_key), (v, v_key)) = if rev {
            ((t2, second), (t1, first))
        } else {
            ((t1, first), (t2, second))
        };
        let known = |e: &Edge| e.u_key == *u_key && e.v_key == *v_key;
        if u == v {
            return None;
        }
        if !three.edges.iter().any(known) {
            three.edges.push(Edge {
                u,
                u_key: u_key.clone(),
                v,
                v_key: v_key.clone(),
                on,
                rev,
            });
        }
        Some(())
    };
    for (i, join) in joins.into_iter().enumerate() {
        let JoinNode::Join {
            kind: JoinKind::Inner,
            on,
            on_aliases,
            on_other: false,
            equi,
            equi_reversed,
            merged,
            expr_keys,
            ec: None,
            ..
        } = join
        else {
            return None;
        };
        if !merged.is_empty() || !expr_keys.is_empty() {
            return None;
        }
        three.ons[i] = on.as_ref();
        if on.is_none() {
            let in_where = |(l, r): &(String, String)| {
                wheres
                    .iter()
                    .any(|(a, b)| (a, b) == (l, r) || (b, a) == (l, r))
            };
            if !equi.iter().all(in_where) {
                return None;
            }
            continue;
        }
        let [(l, r)] = equi.as_slice() else {
            return None;
        };
        if on_aliases
            .iter()
            .any(|a| a != alias_of(l) && a != alias_of(r))
        {
            return None;
        }
        if equi_reversed.first().copied().unwrap_or(false) {
            add(&mut three, r, l, Some(i + 1))?;
        } else {
            add(&mut three, l, r, Some(i + 1))?;
        }
    }
    for (l, r) in &wheres {
        let ty = |k: &str| nodes.iter().find_map(|n| leaf_key_type(n, k));
        let (lt, rt) = (ty(l)?, ty(r)?);
        if lt != rt
            || !matches!(
                lt.as_str(),
                "int2" | "int4" | "int8" | "oid" | "text" | "name" | "varchar"
            )
        {
            return None;
        }
        add(&mut three, l, r, None)?;
    }
    Some(three)
}

/// `z LEFT JOIN (x JOIN y)` -- a RIGHT join atop a chain of two tables
/// with its sides swapped, as `joins::build_join` swaps one -- as the
/// chain `(x JOIN y) RIGHT JOIN z`, its ON's equalities turned back, for
/// the search to read as one (RP-1063): PostgreSQL plans the two alike.
/// `z FULL JOIN (x JOIN y)` likewise as `(x JOIN y) FULL JOIN z`: a FULL
/// join's sides are interchangeable, the search weighs either as outer
/// (`add_full_paths`), and PostgreSQL returns the two in one order
/// (RP-1333). `None` for any other node, and for an ON whose equalities
/// are not plain column pairs.
pub(crate) fn right_chain(node: &JoinNode) -> Option<JoinNode> {
    let JoinNode::Join {
        kind: kind @ (JoinKind::Left | JoinKind::Full),
        left,
        right,
        on,
        on_aliases,
        on_other,
        on_filters,
        equi,
        equi_reversed,
        merged,
        expr_keys,
        ec: None,
        left_keys,
        right_keys,
    } = node
    else {
        return None;
    };
    if !matches!(left.as_ref(), JoinNode::Leaf { .. })
        || !matches!(
            right.as_ref(),
            JoinNode::Join {
                kind: JoinKind::Inner,
                ..
            }
        )
        || !merged.is_empty()
        || !expr_keys.is_empty()
    {
        return None;
    }
    Some(JoinNode::Join {
        kind: if *kind == JoinKind::Full {
            JoinKind::Full
        } else {
            JoinKind::Right
        },
        left: right.clone(),
        right: left.clone(),
        on: on.clone(),
        on_aliases: on_aliases.clone(),
        on_other: *on_other,
        on_filters: on_filters.clone(),
        equi: equi.iter().map(|(l, r)| (r.clone(), l.clone())).collect(),
        equi_reversed: equi_reversed.iter().map(|r| !r).collect(),
        merged: Vec::new(),
        expr_keys: Vec::new(),
        ec: None,
        left_keys: right_keys.clone(),
        right_keys: left_keys.clone(),
    })
}

/// One join of the plan: how, which side is preserved, and what it joins
/// on.
pub(crate) struct Step {
    pub(crate) method: JoinMethod,
    pub(crate) left: bool,
    pub(crate) a_key: String,
    pub(crate) b_key: String,
    /// The estimated rows of `a`, which a hash right join's table is sized
    /// by, and of `b`, which a hash full join with `a` outer sizes its by.
    pub(crate) a_rows: f64,
    pub(crate) b_rows: f64,
    /// The ON (1 or 2) the join evaluates, if one reads only its inputs,
    /// and the ONs it checks its rows against after (an equivalence
    /// class's derived clause stood in for them below).
    pub(crate) on: Option<usize>,
    pub(crate) filters: Vec<usize>,
    /// A hash join whose table is split into batches: its buckets, its
    /// batches and its OUTER key's type, whose hash places an outer row
    /// in its batch. `None` for one batch.
    pub(crate) batches: Option<(u64, u64, String)>,
    /// A hash join's hashed side's columns in its tuples' order, with
    /// their layouts, when its tuples' sizes are known: a table that
    /// outgrows its buckets is rebuilt in chunk order, and one that outgrows
    /// `hash_mem` splits into batches (`hash_batches`).
    pub(crate) hash_tuple: Option<Vec<(String, crate::TupleCol)>>,
    /// Further clauses' keys `(a_key, b_key)`, sorted and matched on after
    /// the first (a join of two relations on several clauses).
    pub(crate) extra: Vec<(String, String)>,
    /// A merge join on the ORDER BY's class under a DESC ORDER BY: both
    /// sides sorted descending (`select_outer_pathkeys_for_merge` takes
    /// the query's pathkeys' direction for the merge's).
    pub(crate) desc: bool,
    /// A merge join on the ORDER BY's class under an ORDER BY with its
    /// NULLs against the direction's default: both sides sorted with NULLs
    /// first in the ascending comparator, which `desc` reverses -- ASC
    /// NULLS FIRST, or DESC NULLS LAST with `desc`
    /// (`select_outer_pathkeys_for_merge` takes the query's pathkey).
    pub(crate) nulls_first: bool,
}

/// The search's answer: which two tables join first (by index into the
/// three, `a` side first), that join, and the join of its output with the
/// third table (`joinrel_first`: the two-table output is `a`).
pub(crate) struct ThreePlan {
    first: (usize, usize),
    first_step: Step,
    /// The WHERE's join filters (by index) the first join evaluates.
    first_filters: Vec<usize>,
    joinrel_first: bool,
    second_step: Step,
    /// Whether each join is a hash join (`JoinChoice::hash`), which a
    /// nested loop and a hash join on a unique `b` share a method with.
    first_hash: bool,
    second_hash: bool,
    /// The chain's clauses share a key: one equivalence class over the
    /// three tables, whose derived clause each join prints.
    ec: bool,
    /// The first join as a merge join, for EXPLAIN to draw (RP-1059):
    /// whether it reads its inner through a Materialize, and the index
    /// each of its tables' ordered paths reads (`first.0`'s, then
    /// `first.1`'s) with whether that scan is index-only. `None` for any
    /// other method, or a merge whose Materialize is not known.
    first_merge: Option<StepMerge>,
    /// The second join likewise: the index is the third table's, `None`
    /// for the first join's side.
    second_merge: Option<StepMerge>,
    /// Each join as a nested loop, for EXPLAIN to draw; `None` for any
    /// other method.
    first_nest: Option<StepNest>,
    second_nest: Option<StepNest>,
    /// The key a Sort of the first join's output under the second, a merge
    /// join, prints (`prepare_sort_from_pathkeys`): the first column of its
    /// target list in the key's equivalence class, which need not be the
    /// one the merge clause reads. `None` where that list is not known.
    pair_sort_key: Option<String>,
    /// Each table with a WHERE of its own, by its alias, and the index the
    /// scan the search priced reads (`None` a sequential scan), for
    /// EXPLAIN to draw: every analysed one, and one never analysed that is
    /// read by a sequential scan.
    scans: Vec<(String, Option<String>)>,
}

/// [`ThreePlan::first_merge`]: `index` is `a`'s, then `b`'s.
pub(crate) struct StepMerge {
    pub(crate) material: bool,
    pub(crate) index: [Option<(String, bool)>; 2],
}

/// [`ThreePlan::first_nest`]: how a nested loop reads its inner side.
pub(crate) enum StepNest {
    /// Whole for each outer row, through a Materialize or not.
    Whole { material: bool },
    /// A table's scan parameterized by the outer row (RP-1059).
    Probe(StepProbe),
}

/// A nested loop's inner scan, parameterized by the outer side's row: the
/// index it reads and how, its key and the outer side's, whether that
/// index enforces the join's own clause (`ProbePath::enforces`), whether
/// it is under a Memoize, and whether its own WHERE adds an index qual.
pub(crate) struct StepProbe {
    index: String,
    only: bool,
    bitmap: bool,
    memoized: bool,
    key: String,
    outer_key: String,
    enforces: bool,
    own_index_qual: bool,
}

/// A planned join's input: its rows and the joined-row keys they carry.
pub(crate) struct Input {
    pub(crate) rows: Vec<Document>,
    pub(crate) keys: Vec<String>,
}

pub(crate) fn alias_of(key: &str) -> &str {
    key.split(SEP).next().unwrap_or("")
}

pub(crate) fn column_of(key: &str) -> Option<&str> {
    key.split(SEP).nth(1)
}

/// Whether a filter document holds an equality of `field` to a constant
/// anywhere (its bare value, or `$eq`): an equivalence class with a
/// constant, which this search does not model.
pub(crate) fn filter_fixes(filter: &Document, field: &str) -> bool {
    filter.iter().any(|(k, v)| match v {
        Bson::Document(d) if k == field => {
            d.contains_key("$eq") || !d.keys().any(|k| k.starts_with('$'))
        }
        Bson::Document(d) => filter_fixes(d, field),
        Bson::Array(items) => items.iter().any(|i| match i {
            Bson::Document(d) => filter_fixes(d, field),
            _ => false,
        }),
        _ => k == field,
    })
}

/// A join relation's output as the next join's input
/// (`joincost::JoinSide`): its estimated rows and the cost of its cheapest
/// path, the key's statistics its base table's, never unique. `keyed`,
/// when the key is one its merge join's output is ordered by: its cheapest
/// path in that order, and whether that is its cheapest path overall.
pub(crate) fn joinrel_side(
    rows: f64,
    choice: &JoinChoice,
    keyed: Option<&JoinChoice>,
    base: &JoinSide,
) -> JoinSide {
    JoinSide {
        rows,
        scan: (choice.startup, choice.total),
        startup_scan: (choice.startup, choice.total),
        ordered: keyed.map(|k| (k.startup, k.total)),
        scan_ordered: keyed.is_some_and(|k| k == choice),
        unique: false,
        key_ops: 0.0,
        markable: false,
        ..*base
    }
}

/// One join of two tables the search weighs (`join_search_one_level`'s
/// level 2): the tables by index, `a` first, their keys, whether it is a
/// LEFT join (`a` preserved), and the ON it evaluates.
struct Pair {
    a: usize,
    b: usize,
    a_key: String,
    b_key: String,
    left: bool,
    /// A FULL join (`left` false).
    full: bool,
    on: Option<usize>,
}

/// A pair's planning: its rows, its cheapest path, and its cheapest path
/// in key order.
struct PairRel {
    rows: f64,
    total: JoinChoice,
    keyed: Option<JoinChoice>,
    /// Whether each of those, a merge join, reads its inner through a
    /// Materialize (`JoinRel::merge_materializes`).
    total_material: Option<bool>,
    keyed_material: Option<bool>,
}

/// One way to build the three-table relation (level 3): a pair with the
/// third table, on the pair's key `pair_key` and the table's `base_key`;
/// `pair_first`: the pair is `a`.
struct Combo {
    pair: usize,
    base: usize,
    pair_key: String,
    base_key: String,
    left: bool,
    /// A FULL join (`left` false).
    full: bool,
    pair_first: bool,
}

/// The tables of `c`'s pair that can probe its third one, each with its
/// key and whether the join's clause is theirs: the one the clause reads
/// first, and over one class (`ec`) the pair's other.
fn combo_probers<'k>(
    c: &'k Combo,
    pairs: &'k [Pair],
    bases: &[Base],
    ec: bool,
) -> Vec<(usize, &'k str, bool)> {
    let p = &pairs[c.pair];
    let a_owns = alias_of(&c.pair_key) == bases[p.a].alias;
    let mut out = vec![(if a_owns { p.a } else { p.b }, c.pair_key.as_str(), true)];
    if ec {
        let (t, key) = if a_owns {
            (p.b, &p.b_key)
        } else {
            (p.a, &p.a_key)
        };
        out.push((t, key.as_str(), false));
    }
    out
}

impl PgHandler {
    /// `column` of `table`, which ANALYZE measured, equal to `value`:
    /// `var_eq_const` over its statistics, as a WHERE of that one clause
    /// over the table is estimated (`analyzed_where`). `None` where the
    /// table has no statistics or the constant's selectivity is not
    /// modelled.
    fn analysed_eq_const_sel(&self, table: &str, column: &str, value: &Bson) -> Option<f64> {
        let count = self
            .storage
            .count_matching(self.db(), table, &Document::new(), None)
            .ok()?;
        let pt = self.planner_table(table, count)?;
        let stats = pt.analyzed.as_ref()?;
        let field = pt.def.field_of(column)?;
        let filter = bson::doc! { field: { "$eq": value.clone() } };
        let w = self.analyzed_where(table, &pt.def, &pt.unique, stats, pt.tuples, &filter, &[])?;
        Some(w.selectivity)
    }

    /// The plan PostgreSQL picks for `node`, a chain of three stored tables
    /// on two column equalities; `None` for any other join.
    pub(crate) fn three_table_plan(&self, node: &JoinNode) -> Option<ThreePlan> {
        use secantus_pgplan::joincost::join_rows;
        let chain = right_chain(node);
        // `z FULL JOIN (x JOIN y)` read as `(x JOIN y) FULL JOIN z`: `z` is
        // still the join's first side, whose paths as outer are weighed
        // first (`make_join_rel` turns a `reversed` pair back to the
        // written order), and keeps a tie of cost.
        let base_first = chain.as_ref().is_some_and(|c| {
            matches!(
                c,
                JoinNode::Join {
                    kind: JoinKind::Full,
                    ..
                }
            )
        });
        let node = chain.as_ref().unwrap_or(node);
        // A WHERE over two of the three tables that is no equality is a
        // join filter of the top join, where it is first evaluable, and its
        // rows' estimate and cost are the same for every order the search
        // compares; the WHERE runs over the joined rows above, in their
        // order. An equality is one of the clauses (`listed_tables`).
        if LOCK_ROW_IDS.with(|c| c.get()) {
            return None;
        }
        let three = three_tables(node)?;
        let ([k1, k2], [other1, other2]) = (three.kinds, three.on_other);
        let edges = &three.edges;
        // A FULL join with a join filter is a hash full join only
        // (`select_mergejoin_clauses`: a merge full join cannot apply it),
        // which the search weighs at the top (RP-1762). Below it the
        // pair's rows would take the filter's selectivity, which is not
        // estimated here.
        if k1 == JoinKind::Full && other1 {
            return None;
        }
        let modelled = |k: JoinKind| matches!(k, JoinKind::Inner | JoinKind::Left | JoinKind::Full);
        // A RIGHT join atop an inner pair is the LEFT join of its right
        // table to the pair (`deconstruct_recurse` swaps a JOIN_RIGHT's
        // sides), whose minimum nullable side is the whole pair
        // (`make_outerjoininfo` adds the inner joins below it), so the
        // pair is joined first (RP-1063).
        let right2 = k2 == JoinKind::Right && k1 == JoinKind::Inner;
        if !modelled(k1) || !(modelled(k2) || right2) {
            return None;
        }
        // The clauses make one class of the three tables, or join two
        // pairs of them, one clause each.
        let class_keys = class_keys(edges);
        let two_pairs = matches!(edges.as_slice(),
            [e, f] if (e.u, e.v) != (f.u, f.v));
        if class_keys.is_none() && !two_pairs {
            return None;
        }
        let mut bases = Vec::new();
        for (n, alias) in three.nodes.iter().zip(&three.aliases) {
            let (table, filter) = plain_leaf_table(n)?;
            bases.push(Base {
                alias: alias.clone(),
                table,
                filter,
            });
        }
        // Every clause's keys.
        let clause_keys: Vec<&String> = edges.iter().flat_map(|e| [&e.u_key, &e.v_key]).collect();
        // The table of the first two the second clause reads (a chain's).
        let w = edges[1].u;
        // A spanning conjunct is a join filter of the first join holding
        // its tables: one over a pair the search may join first (x-y, or
        // w-z) filters that pair, with its selectivity in the pair's rows
        // and its cost on each of the pair's rows; one over x and z (or y
        // and z, past the pair) is the top join's. A conjunct whose
        // selectivity is not estimated here is declined below the top.
        if WHERE_SPAN_ALIASES.with(|c| {
            c.borrow()
                .iter()
                .any(|set| !set.iter().all(|t| bases.iter().any(|b| b.alias == *t)))
        }) {
            return None;
        }
        let filters = WHERE_FILTERS.with(|c| c.borrow().clone());
        if filters.len() != WHERE_SPAN_ALIASES.with(|c| c.borrow().len()) {
            return None;
        }
        // Those that are no clause: `listed_tables` takes a WHERE whose
        // every other conjunct is an equality, `FilterKind::Other`.
        let join_filters: Vec<(usize, &secantus_pgplan::joins::JoinFilter)> = filters
            .iter()
            .enumerate()
            .filter(|(_, f)| !three.listed || f.kind != secantus_pgplan::joins::FilterKind::Other)
            .collect();
        // A WHERE conjunct over two tables is not placed against a RIGHT
        // join: one strict on the pair would reduce it
        // (`reduce_outer_joins`), which the search does not model.
        if right2 && !join_filters.is_empty() {
            return None;
        }
        // An analysed table is priced from its statistics (RP-1059 (1),
        // `PgHandler::analysed_join_side`), each scan reading the columns
        // the query needs of it and its join keys and filters. A join filter
        // of an ON is then declined, and a WHERE's beside an outer join:
        // their selectivities are not read there.
        let mut analysed = Vec::new();
        for b in &bases {
            let count = self
                .storage
                .count_matching(self.db(), &b.table, &Document::new(), None)
                .ok()?;
            analysed.push(self.planner_table(&b.table, count)?.analyzed.is_some());
        }
        let any_analysed = analysed.iter().any(|a| *a);
        let all_inner = k1 == JoinKind::Inner && k2 == JoinKind::Inner;
        if any_analysed && (other1 || other2 || !(join_filters.is_empty() || all_inner)) {
            return None;
        }
        let mut filter_keys = std::collections::HashSet::new();
        for (_, f) in &join_filters {
            if !secantus_pgplan::joins::expr_reads(&f.expr, &mut filter_keys) && any_analysed {
                return None;
            }
        }
        // Over tables never analysed the reads only tell EXPLAIN an
        // index-only scan: the search runs without them.
        let table_reads = || -> Option<Vec<Vec<String>>> {
            let needed = needed_keys()?;
            let mut reads: Vec<Vec<String>> = vec![Vec::new(); 3];
            for (i, b) in bases.iter().enumerate() {
                let def = self.lookup(&b.table)?;
                let read = needed.iter().chain(clause_keys.iter().copied());
                for k in read.chain(&filter_keys) {
                    if alias_of(k) != b.alias {
                        continue;
                    }
                    let f = def.field_of(column_of(k)?)?;
                    if !reads[i].contains(&f) {
                        reads[i].push(f);
                    }
                }
                crate::scan_estimate::add_removed_reads(&mut reads[i], &b.alias, &def);
            }
            Some(reads)
        };
        let reads = table_reads();
        if any_analysed && reads.is_none() {
            return None;
        }
        for b in &bases {
            if !self.join_small_enough(&b.table) {
                return None;
            }
            // A constant on a join key joins an equivalence class.
            let def = self.lookup(&b.table)?;
            for key in &clause_keys {
                if alias_of(key) == b.alias {
                    let field = def.field_of(column_of(key)?)?;
                    if filter_fixes(&b.filter, &field) {
                        return None;
                    }
                }
            }
        }
        // `reduce_outer_joins`: an inner join whose clause reads the
        // nullable side of the LEFT join below it makes that join inner.
        let k1 = if k2 == JoinKind::Inner && k1 == JoinKind::Left && w == 1 {
            JoinKind::Inner
        } else {
            k1
        };
        let left1 = k1 == JoinKind::Left;
        let left2 = k2 == JoinKind::Left;
        let (full1, full2) = (k1 == JoinKind::Full, k2 == JoinKind::Full);
        // A key's side: over an analysed table the two-table join's side,
        // its statistics measured (RP-1059); over one never analysed the
        // planner's defaults (`join_side`, which declines an analysed one).
        // Each is read many times over one plan, from the same statistics:
        // once per table and key.
        type KeySide = (
            JoinSide,
            Option<std::rc::Rc<crate::scan_estimate::AnalysedSide>>,
        );
        let build_key_side = |i: usize, key: &str| -> Option<KeySide> {
            let b = &bases[i];
            let column = column_of(key)?;
            if analysed[i] {
                let a =
                    self.analysed_join_side(&b.table, column, &b.filter, &reads.as_ref()?[i])?;
                return Some((a.side, Some(std::rc::Rc::new(a))));
            }
            let s = self.join_side(&b.table, JoinKey::Column(column), &b.filter, 0)?;
            Some((s, None))
        };
        let key_sides = std::cell::RefCell::new(HashMap::<(usize, String), Option<KeySide>>::new());
        let key_side = |i: usize, key: &str| -> Option<KeySide> {
            let at = (i, key.to_string());
            if let Some(known) = key_sides.borrow().get(&at) {
                return known.clone();
            }
            let built = build_key_side(i, key);
            key_sides.borrow_mut().insert(at, built.clone());
            built
        };
        let side = |i: usize, key: &str| key_side(i, key).map(|(s, _)| s);
        // The clause joining table `i`'s key, the join's `a`, with table
        // `j`'s: its selectivity, `eqjoinsel_inner` over their statistics
        // where either is measured (a joined relation's key is its base
        // table's column, whose statistics `examine_variable` finds),
        // `None` -- the sides' defaults -- where neither is; and its merge
        // joins' `mergejoinscansel` fractions, `(a start, a end, b start,
        // b end)`, each input read whole where a side has no statistics.
        type ScanSel = (f64, f64, f64, f64);
        let clause_sel =
            |i: usize, ki: &str, j: usize, kj: &str| -> Option<(Option<f64>, ScanSel)> {
                use secantus_pgplan::joincost::KeyStats;
                let (si, ai) = key_side(i, ki)?;
                let (sj, aj) = key_side(j, kj)?;
                if ai.is_none() && aj.is_none() {
                    return Some((None, (0.0, 1.0, 0.0, 1.0)));
                }
                let scansel = match (&ai, &aj) {
                    (Some(x), Some(y)) => x.merge_scansel(y)?,
                    _ => (0.0, 1.0, 0.0, 1.0),
                };
                fn stats<'a>(
                    s: &JoinSide,
                    a: &'a Option<std::rc::Rc<crate::scan_estimate::AnalysedSide>>,
                ) -> KeyStats<'a> {
                    match a {
                        Some(a) => a.key_stats(),
                        None => KeyStats {
                            ndistinct: s.ndistinct,
                            default_ndistinct: s.default_ndistinct,
                            null_frac: 0.0,
                            mcv: &[],
                        },
                    }
                }
                let (ki, kj) = (stats(&si, &ai), stats(&sj, &aj));
                Some((
                    Some(secantus_pgplan::joincost::eqjoinsel_inner(&ki, &kj)),
                    scansel,
                ))
            };
        let rows_of = |a: &JoinSide, b: &JoinSide, left: bool, full: bool, sel: Option<f64>| {
            use secantus_pgplan::joincost::{full_join_rows, full_join_rows_sel, join_rows_sel};
            match (full, sel) {
                (true, Some(s)) => full_join_rows_sel(a, b, s),
                (true, None) => full_join_rows(a, b),
                (false, Some(s)) => join_rows_sel(a, b, left, s),
                (false, None) => join_rows(a, b, left),
            }
        };
        let leaves = three.nodes;
        // Inner joins whose clauses share a key: one equivalence class
        // over three tables, which joins any two of them on its derived
        // clause (`generate_join_implied_equalities`: its first member on
        // each side, in the order the clauses gave them). Its derived
        // clauses are matched by their keys' hash alone, so only for
        // integer keys, where that is equality; the ONs still decide every
        // row at the top, and the WHERE above.
        let class_keys = class_keys.filter(|_| !left1 && !left2 && !full1 && !full2 && !right2);
        let ec = class_keys.is_some();
        let (pairs, combos) = if let Some([xk, yk, zk]) = class_keys {
            let types: Vec<Option<String>> = [(0, xk), (1, yk), (2, zk)]
                .iter()
                .map(|(i, k)| leaf_key_type(leaves[*i], k))
                .collect();
            let int = |t: &Option<String>| matches!(t.as_deref(), Some("int2" | "int4" | "int8"));
            if !types.iter().all(int) || types.windows(2).any(|t| t[0] != t[1]) {
                return None;
            }
            let on_of = |a: usize, b: usize| {
                let clause = edges.iter().find(|e| (e.u, e.v) == (a, b));
                clause.and_then(|e| e.on)
            };
            let pair = |a: usize, b: usize, ak: &String, bk: &String| Pair {
                a,
                b,
                a_key: ak.clone(),
                b_key: bk.clone(),
                left: false,
                full: false,
                on: on_of(a, b),
            };
            let pairs = vec![pair(0, 1, xk, yk), pair(0, 2, xk, zk), pair(1, 2, yk, zk)];
            // A pair joins the third table on the class's first member in
            // it (`generate_join_implied_equalities_normal`), whose
            // statistics size the join and its hash buckets.
            let members = class_members(&three.edges);
            let first_in = |a: usize, b: usize| {
                members
                    .iter()
                    .find(|m| {
                        let t = alias_of(m);
                        t == bases[a].alias || t == bases[b].alias
                    })
                    .cloned()
            };
            let (xy, xz, yz) = (first_in(0, 1)?, first_in(0, 2)?, first_in(1, 2)?);
            let combo = |pair: usize, base: usize, pk: &String, bk: &String| Combo {
                pair,
                base,
                pair_key: pk.clone(),
                base_key: bk.clone(),
                left: false,
                full: false,
                pair_first: true,
            };
            let combos = vec![
                combo(0, 2, &xy, zk),
                combo(1, 1, &xz, yk),
                combo(2, 0, &yz, xk),
            ];
            (pairs, combos)
        } else if right2 {
            // The pair, then the right table preserved: the LEFT join's
            // `a` (`make_join_rel` swaps its preserved side first).
            let pairs = vec![Pair {
                a: 0,
                b: 1,
                a_key: edges[0].u_key.clone(),
                b_key: edges[0].v_key.clone(),
                left: false,
                full: false,
                on: Some(1),
            }];
            let combos = vec![Combo {
                pair: 0,
                base: 2,
                pair_key: edges[1].u_key.clone(),
                base_key: edges[1].v_key.clone(),
                left: true,
                full: false,
                pair_first: false,
            }];
            (pairs, combos)
        } else {
            // Each clause's pair, in the order `join_search_one_level`
            // comes to it: a chain's x-y, then its w-z.
            let mut clauses = [(&edges[0], left1, full1), (&edges[1], left2, full2)];
            clauses.sort_by_key(|(e, ..)| (e.u, e.v));
            let pairs: Vec<Pair> = clauses
                .iter()
                .map(|(e, left, full)| Pair {
                    a: e.u,
                    b: e.v,
                    a_key: e.u_key.clone(),
                    b_key: e.v_key.clone(),
                    left: *left,
                    full: *full,
                    on: e.on,
                })
                .collect();
            // Level 3: each pair with the third table, on the other
            // clause. A LEFT join's preserved side is `a` (`make_join_rel`
            // swaps it first): the third table where it is the other
            // clause's, else the pair.
            let mut combos: Vec<Combo> = (0..2)
                .map(|pair| {
                    let (p, (e, left, full)) = (&pairs[pair], &clauses[1 - pair]);
                    let base_is_u = e.u != p.a && e.u != p.b;
                    let (base, base_key, pair_key) = if base_is_u {
                        (e.u, &e.u_key, &e.v_key)
                    } else {
                        (e.v, &e.v_key, &e.u_key)
                    };
                    Combo {
                        pair,
                        base,
                        pair_key: pair_key.clone(),
                        base_key: base_key.clone(),
                        left: *left,
                        full: *full,
                        pair_first: !(*left && base_is_u),
                    }
                })
                .collect();
            // A FULL join's minimum sides are its whole syntactic ones
            // (`make_outerjoininfo`), so with one in the chain x-y is
            // joined first, then z (`join_is_legal`).
            if full1 || full2 {
                combos.truncate(1);
                if base_first {
                    combos[0].pair_first = false;
                }
            }
            (pairs, combos)
        };
        // A spanning conjunct's selectivity: an analysed key's `<>` is
        // `neqjoinsel` over the two's statistics.
        let nd_of = |key: &str| -> Option<f64> {
            let b = &bases[three.table_of(key)?];
            self.join_side(&b.table, JoinKey::Column(column_of(key)?), &b.filter, 0)
                .map(|s| s.ndistinct)
        };
        // A column of an analysed table equal to a constant is
        // `var_eq_const` over its statistics (`eqsel`: the clause reads one
        // table); an OR is `clauselist_selectivity_or` of its arms, each
        // estimated as a clause of its own (RP-1671).
        fn filter_sel_of(
            kind: &secantus_pgplan::joins::FilterKind,
            any_analysed: bool,
            leaf: &dyn Fn(&secantus_pgplan::joins::FilterKind) -> Option<f64>,
        ) -> Option<f64> {
            use secantus_pgplan::joins::FilterKind;
            match kind {
                FilterKind::Or(arms) if any_analysed => {
                    let mut s = 0.0;
                    for a in arms {
                        let x = filter_sel_of(a, any_analysed, leaf)?;
                        s = s + x - s * x;
                    }
                    Some(s)
                }
                _ => leaf(kind),
            }
        }
        let leaf_sel = |kind: &secantus_pgplan::joins::FilterKind| -> Option<f64> {
            use secantus_pgplan::joins::FilterKind;
            match kind {
                FilterKind::NotEqual(l, r) if any_analysed => {
                    let (sel, _) = clause_sel(three.table_of(l)?, l, three.table_of(r)?, r)?;
                    match sel {
                        Some(sel) => Some(1.0 - sel),
                        None => filter_selectivity(kind, &nd_of),
                    }
                }
                FilterKind::EqualsConst(k, value) if any_analysed => {
                    let t = three.table_of(k)?;
                    if !analysed[t] {
                        return filter_selectivity(kind, &nd_of);
                    }
                    self.analysed_eq_const_sel(&bases[t].table, column_of(k)?, value.as_ref()?)
                }
                _ => filter_selectivity(kind, &nd_of),
            }
        };
        let filter_sel = |kind: &secantus_pgplan::joins::FilterKind| -> Option<f64> {
            filter_sel_of(kind, any_analysed, &leaf_sel)
        };
        // `(filter, selectivity)` of each pair's filters.
        let mut pair_filters: Vec<Vec<(usize, f64)>> = vec![Vec::new(); pairs.len()];
        for (i, f) in &join_filters {
            let held = |p: &Pair| {
                f.aliases
                    .iter()
                    .all(|t| *t == bases[p.a].alias || *t == bases[p.b].alias)
            };
            if let Some(place) = pairs.iter().position(held) {
                pair_filters[place].push((*i, filter_sel(&f.kind)?));
            }
        }
        // Whether a pair's merge join is in the order of the key `c` joins
        // it on: either of its keys for an inner join, the preserved
        // side's for a LEFT one.
        let pair_in_order =
            |p: &Pair, c: &Combo| c.pair_key == p.a_key || (!p.left && c.pair_key == p.b_key);
        // A table's scans parameterized by the row of another, a nested
        // loop's inner (`create_index_paths`' join clauses): between two
        // analysed tables. Every join path they make needs no outer table,
        // but where `param_source_rels` lets a pair be parameterized too,
        // an outer join's nullable side whole: a RIGHT join's pair
        // (`nested_param_loop` below), or the pair of a LEFT join's
        // nullable side with the one a LEFT join above adds to it. Those
        // pairs' paths are not modelled, so none is probed beside them.
        let probing = !right2 && !full1 && !full2 && !(left1 && left2 && w == 1);
        let memoize = !self.setting_is("enable_memoize", "off");
        // Table `t`'s scans on `key`, probed by each of `others`: its
        // table, its key, and whether the join's clause is theirs.
        let probes_of = |t: usize, key: &str, others: &[(usize, &str, bool)]| {
            use crate::scan_estimate::SideProbe;
            let none: (Vec<SideProbe>, i64) = (Vec::new(), 0);
            if !probing || !analysed[t] || others.iter().any(|(u, ..)| !analysed[*u]) {
                return Some(none);
            }
            let inner = key_side(t, key)?.1?;
            let outers = others
                .iter()
                .map(|(u, k, own)| Some((key_side(*u, k)?.1?, *own)))
                .collect::<Option<Vec<_>>>()?;
            let outers: Vec<_> = outers.iter().map(|(s, own)| (s.as_ref(), *own)).collect();
            inner.probes(&outers, memoize)
        };
        let paths_of = |(list, width): &(Vec<crate::scan_estimate::SideProbe>, i64)| {
            (list.iter().map(|p| p.probe).collect::<Vec<_>>(), *width)
        };
        // How `choice`, a nested loop, reads its inner side: `sides` its
        // two, each a table's key and what can probe it, `None` the pair.
        type Probed<'k> = Option<(usize, &'k str, Vec<(usize, &'k str, bool)>)>;
        let nest_of = |rel: &JoinRel,
                       choice: &JoinChoice,
                       (a, b): (&JoinSide, &JoinSide),
                       sides: [Probed<'_>; 2]|
         -> Option<StepNest> {
            if let Some(material) = rel.nest_materializes(choice, a, b) {
                return Some(StepNest::Whole { material });
            }
            let [a_side, b_side] = sides;
            let (inner, at) = match choice.method {
                JoinMethod::Other if !choice.hash => (b_side, choice.b_path),
                JoinMethod::NestOuterB => (a_side, choice.a_path),
                _ => return None,
            };
            let (t, key, others) = inner?;
            let probe = *probes_of(t, key, &others)?.0.get(at)?;
            let (index, only, own_index_qual) = key_side(t, key)?.1?.probe_index()?;
            Some(StepNest::Probe(StepProbe {
                index,
                only,
                bitmap: probe.bitmap,
                memoized: choice.memoized,
                key: key.to_string(),
                outer_key: others.get(probe.by)?.1.to_string(),
                enforces: probe.probe.enforces,
                own_index_qual,
            }))
        };
        // Level 2, in `join_search_one_level`'s order.
        let mut rels = Vec::new();
        let mut pair_rels = Vec::new();
        let filters_sel = |list: &[(usize, f64)]| list.iter().map(|(_, s)| s).product::<f64>();
        // Their operators, each costed on every row the join makes.
        let filters_ops =
            |list: &[(usize, f64)]| -> f64 { list.iter().map(|(i, _)| filters[*i].ops).sum() };
        for (pi, p) in pairs.iter().enumerate() {
            let (a, b) = (side(p.a, &p.a_key)?, side(p.b, &p.b_key)?);
            let mut rel = JoinRel::new(false);
            let own: &[(usize, f64)] = &pair_filters[pi];
            let (sel, scansel) = clause_sel(p.a, &p.a_key, p.b, &p.b_key)?;
            rel.set_selectivity(sel);
            rel.set_merge_scansel(scansel);
            let pre = rows_of(&a, &b, p.left, p.full, sel);
            // Its join filters: an operator each on every row the join makes.
            rel.set_extra_cost(CPU_OPERATOR_COST * filters_ops(own) * pre);
            // Its merge joins' order is kept only where the join above is
            // on its key (`truncate_useless_pathkeys`).
            let class = if combos.iter().any(|c| c.pair == pi && pair_in_order(p, c)) {
                0
            } else {
                secantus_pgplan::joincost::USELESS_KEYS
            };
            if p.full {
                rel.add_full_paths(0, &a, &b, true);
            } else {
                rel.set_probes([
                    paths_of(&probes_of(p.b, &p.b_key, &[(p.a, &p.a_key, true)])?),
                    paths_of(&probes_of(p.a, &p.a_key, &[(p.b, &p.b_key, true)])?),
                ]);
                rel.add_paths_on(0, class, &a, &b, p.left, true);
            }
            let rows = secantus_pgplan::costsize::clamp_row_est(pre * filters_sel(own));
            let total = rel.cheapest(None, rows)?;
            let keyed = rel.cheapest_keyed();
            let material = |c: &JoinChoice| rel.merge_materializes(c, &a, &b, p.left);
            rels.push(PairRel {
                rows,
                total_material: material(&total),
                keyed_material: keyed.as_ref().and_then(material),
                total,
                keyed,
            });
            pair_rels.push((rel, a, b));
        }
        // Level 3: every combo's paths in one relation.
        let mut top = JoinRel::new(false);
        let mut rows3 = None;
        let mut sides = Vec::new();
        // Each combo's clause's selectivity and merge fractions.
        let mut sels = Vec::new();
        for (i, c) in combos.iter().enumerate() {
            let p = &pairs[c.pair];
            let rel = &rels[c.pair];
            let in_order = pair_in_order(p, c);
            let key_rel = if alias_of(&c.pair_key) == bases[p.a].alias {
                p.a
            } else {
                p.b
            };
            let pair_side = joinrel_side(
                rel.rows,
                &rel.total,
                rel.keyed.as_ref().filter(|_| in_order),
                &side(key_rel, &c.pair_key)?,
            );
            let base_side = side(c.base, &c.base_key)?;
            let (a, b) = if c.pair_first {
                (pair_side, base_side)
            } else {
                (base_side, pair_side)
            };
            // The other pairs' filters are this combo's top join's.
            let others = (0..pairs.len()).filter(|pi| *pi != c.pair);
            let at_top: Vec<(usize, f64)> =
                others.flat_map(|pi| pair_filters[pi].clone()).collect();
            let (sel, scansel) = if c.pair_first {
                clause_sel(key_rel, &c.pair_key, c.base, &c.base_key)?
            } else {
                clause_sel(c.base, &c.base_key, key_rel, &c.pair_key)?
            };
            top.set_selectivity(sel);
            top.set_merge_scansel(scansel);
            sels.push((sel, scansel));
            let pre = rows_of(&a, &b, c.left, c.full, sel);
            top.set_extra_cost(CPU_OPERATOR_COST * filters_ops(&at_top) * pre);
            // The three-table relation's order is of no use: no join is
            // above it, and the search weighs no ORDER BY
            // (`truncate_useless_pathkeys`), so a merge join's path there
            // competes with the rest on cost alone.
            if c.full {
                // Its join filter's cost is the same on either side's hash
                // join (`approx_tuple_count` of the hash clause alone), so
                // it decides nothing here.
                top.add_full_paths(i, &a, &b, !other2);
            } else {
                let base = paths_of(&probes_of(
                    c.base,
                    &c.base_key,
                    &combo_probers(c, &pairs, &bases, ec),
                )?);
                top.set_probes(if c.pair_first {
                    [base, Default::default()]
                } else {
                    [Default::default(), base]
                });
                top.add_paths_on(
                    i,
                    secantus_pgplan::joincost::USELESS_KEYS,
                    &a,
                    &b,
                    c.left,
                    true,
                );
            }
            rows3.get_or_insert(secantus_pgplan::costsize::clamp_row_est(
                pre * filters_sel(&at_top),
            ));
            sides.push((a, b));
        }
        let mut choice = top.cheapest(None, rows3?)?;
        let c = &combos[choice.combo];
        let p = &pairs[c.pair];
        let rel = &rels[c.pair];
        // A LEFT join to the pair as a nested loop into it parameterized by
        // its row (RP-978), as EXPLAIN draws it: the preserved table outer,
        // and for each row the pair's other table probing its key table
        // hashed.
        let mut param_first = None;
        if right2 {
            let key = if alias_of(&c.pair_key) == bases[p.a].alias {
                p.a
            } else {
                p.b
            };
            let key_first = key == p.a;
            let pair_key = if key_first { &p.a_key } else { &p.b_key };
            if let (Some(x), Some(y), Some(s), Some(k)) = (
                key_side(p.a, &p.a_key)?.1,
                key_side(p.b, &p.b_key)?.1,
                key_side(c.base, &c.base_key)?.1,
                key_side(key, &c.pair_key)?.1,
            ) {
                if crate::scan_estimate::AnalysedSide::nested_param_loop(
                    (&x, &y),
                    &s,
                    &k,
                    key_first,
                    *pair_key == c.pair_key,
                ) {
                    choice.method = JoinMethod::Other;
                    choice.hash = false;
                    param_first = Some(if key_first {
                        JoinMethod::HashOuterB
                    } else {
                        JoinMethod::Other
                    });
                }
            }
        }
        // The pair runs in its key order when the top merge join reads it
        // unsorted.
        let pair_unsorted =
            choice
                .method
                .merge_inputs()
                .is_some_and(|(a, b)| if c.pair_first { a } else { b });
        let (first, first_material) = if pair_unsorted {
            (rel.keyed.as_ref()?, rel.keyed_material)
        } else {
            (&rel.total, rel.total_material)
        };
        let param_pair = param_first.map(|method| JoinChoice {
            method,
            hash: true,
            ..rel.total
        });
        let (first, first_material) = match &param_pair {
            Some(pair) => (pair, None),
            None => (first, first_material),
        };
        // A merge join's tables read through the index leading with each
        // key.
        let ordered_index = |i: usize, key: &str| -> Option<Option<(String, bool)>> {
            if analysed[i] {
                return Some(key_side(i, key)?.1.and_then(|a| a.ordered_index()));
            }
            let b = &bases[i];
            Some(reads.as_ref().and_then(|reads| {
                self.unanalysed_ordered_index(&b.table, column_of(key)?, &b.filter, &reads[i])
            }))
        };
        let first_merge = match first_material {
            Some(material) => Some(StepMerge {
                material,
                index: [ordered_index(p.a, &p.a_key)?, ordered_index(p.b, &p.b_key)?],
            }),
            None => None,
        };
        let mut scans = Vec::new();
        for (i, b) in bases.iter().enumerate() {
            let key = clause_keys.iter().find(|k| alias_of(k) == b.alias);
            if let (false, Some(key)) = (b.filter.is_empty(), key) {
                match key_side(i, key)? {
                    (_, Some(a)) => scans.push((b.alias.clone(), a.scan_index())),
                    // Over a table never analysed `join_side` prices the
                    // sequential scan apart: where its cheapest path is
                    // that one, it is drawn. Which index any other path
                    // reads is not known here.
                    (s, None) if s.scan == s.startup_scan => {
                        scans.push((b.alias.clone(), None));
                    }
                    _ => {}
                }
            }
        }
        let (a, b) = &sides[choice.combo];
        let (sel, scansel) = sels[choice.combo];
        top.set_selectivity(sel);
        top.set_merge_scansel(scansel);
        let second_merge = match top.merge_materializes(&choice, a, b, c.left) {
            Some(material) => {
                let base = ordered_index(c.base, &c.base_key)?;
                Some(StepMerge {
                    material,
                    index: if c.pair_first {
                        [None, base]
                    } else {
                        [base, None]
                    },
                })
            }
            None => None,
        };
        let first_nest = {
            let (rel, a, b) = &pair_rels[c.pair];
            let sides: [Probed<'_>; 2] = [
                Some((p.a, &p.a_key, vec![(p.b, &p.b_key, true)])),
                Some((p.b, &p.b_key, vec![(p.a, &p.a_key, true)])),
            ];
            nest_of(rel, first, (a, b), sides)
        };
        let base_probed: Probed<'_> =
            Some((c.base, &c.base_key, combo_probers(c, &pairs, &bases, ec)));
        let second_nest = nest_of(
            &top,
            &choice,
            (a, b),
            if c.pair_first {
                [None, base_probed]
            } else {
                [base_probed, None]
            },
        );
        let mut rest: Vec<usize> = [1, 2]
            .into_iter()
            .filter(|o| three.ons[o - 1].is_some() && p.on != Some(*o))
            .collect();
        let top_on = (!rest.is_empty()).then(|| rest.remove(0));
        let (a_key, b_key) = if c.pair_first {
            (c.pair_key.clone(), c.base_key.clone())
        } else {
            (c.base_key.clone(), c.pair_key.clone())
        };
        let first_filters: Vec<usize> = pair_filters[c.pair].iter().map(|(i, _)| *i).collect();
        // The tuples a hash join stores: the hashed relation's target list
        // (`build_joinrel_tlist`), its tables in range-table order (x, y,
        // z, a RIGHT join's preserved table only ever hashed alone), each
        // table's columns in its target list's order -- those the query
        // reads, in the order its text reads them (`build_base_rel_tlists`),
        // then each clause's keys (`Three::edges`' order), a key kept where a
        // table outside the relation needs it: the other side of its
        // clause, or, over one class, every member
        // (`generate_base_implied_equalities_normal`). A join filter's
        // columns are not modelled: no layout.
        let target_list = |set: &[usize]| -> Option<Vec<(usize, String)>> {
            if other1 || other2 || !join_filters.is_empty() {
                return None;
            }
            let needed = needed_keys()?;
            let inside = |k: &str| set.iter().any(|&t| bases[t].alias == alias_of(k));
            let mut cols: Vec<(usize, String)> = Vec::new();
            for (t, base) in bases.iter().enumerate() {
                if !set.contains(&t) {
                    continue;
                }
                let mine = |k: &str| alias_of(k) == base.alias;
                let mut keys: Vec<&str> = needed
                    .iter()
                    .map(String::as_str)
                    .filter(|k| mine(k))
                    .collect();
                for e in edges {
                    let (l, r) = (&e.u_key, &e.v_key);
                    for (k, other) in [(l, r), (r, l)] {
                        if mine(k) && (ec || !inside(other)) {
                            keys.push(k);
                        }
                    }
                }
                for k in keys {
                    if !cols.iter().any(|(_, c)| c == k) {
                        cols.push((t, k.to_string()));
                    }
                }
            }
            Some(cols)
        };
        let tuple = |set: &[usize]| -> Option<Vec<(String, crate::TupleCol)>> {
            target_list(set)?
                .into_iter()
                .map(|(t, k)| {
                    let col = crate::TupleCol::of_type(&leaf_key_type(leaves[t], &k)?)?;
                    Some((k, col))
                })
                .collect()
        };
        // The pair's columns in its key's class: every one over one class,
        // both keys of an inner join on it, the key alone otherwise.
        let pair_class: Vec<&str> = if let Some(keys) = class_keys {
            keys.map(String::as_str).to_vec()
        } else if !p.left && !p.full && (c.pair_key == p.a_key || c.pair_key == p.b_key) {
            vec![&p.a_key, &p.b_key]
        } else {
            vec![&c.pair_key]
        };
        let pair_sort_key = target_list(&[p.a, p.b]).and_then(|cols| {
            cols.into_iter()
                .map(|(_, k)| k)
                .find(|k| pair_class.contains(&k.as_str()))
        });
        // The hashed side of a hash join of `a` and `b`, and its estimated
        // rows: a table split into batches never grows its buckets.
        let hashed = |method: JoinMethod, a: Vec<usize>, b: Vec<usize>, rows: (f64, f64)| {
            let (set, rows) = match method {
                JoinMethod::HashOuterA | JoinMethod::HashFullA => (b, rows.1),
                JoinMethod::HashOuterB | JoinMethod::HashRightB | JoinMethod::HashFullB => {
                    (a, rows.0)
                }
                _ => return None,
            };
            let cols = tuple(&set)?;
            // Its width with no statistics (`get_typavgwidth`: 32 for a
            // varlena), which sizes its batches.
            let width = cols
                .iter()
                .map(|(_, c)| match c {
                    crate::TupleCol::Fixed { len, .. } => *len as i64,
                    crate::TupleCol::Varlena => 32,
                })
                .sum();
            let (_, nbatch) = secantus_pgplan::joincost::hash_table_size(rows, width);
            (nbatch == 1).then_some(cols)
        };
        let first_rows = (side(p.a, &p.a_key)?.rows, side(p.b, &p.b_key)?.rows);
        let first_tuple = hashed(first.method, vec![p.a], vec![p.b], first_rows);
        let (pair_set, base_set) = (vec![p.a, p.b], vec![c.base]);
        let (second_a, second_b) = if c.pair_first {
            (pair_set, base_set)
        } else {
            (base_set, pair_set)
        };
        let second_tuple = hashed(
            choice.method,
            second_a,
            second_b,
            (a.rows, sides[choice.combo].1.rows),
        );
        let plan = ThreePlan {
            first_filters,
            first: (p.a, p.b),
            first_step: Step {
                method: first.method,
                left: p.left,
                a_key: p.a_key.clone(),
                b_key: p.b_key.clone(),
                a_rows: side(p.a, &p.a_key)?.rows,
                b_rows: side(p.b, &p.b_key)?.rows,
                on: p.on,
                filters: Vec::new(),
                batches: None,
                extra: Vec::new(),
                hash_tuple: first_tuple,
                desc: false,
                nulls_first: false,
            },
            joinrel_first: c.pair_first,
            first_hash: first.hash,
            second_hash: choice.hash,
            ec,
            first_merge,
            second_merge,
            first_nest,
            second_nest,
            pair_sort_key,
            scans,
            second_step: Step {
                method: choice.method,
                left: c.left,
                a_key,
                b_key,
                a_rows: a.rows,
                b_rows: sides[choice.combo].1.rows,
                on: top_on,
                filters: rest,
                batches: None,
                extra: Vec::new(),
                hash_tuple: second_tuple,
                desc: false,
                nulls_first: false,
            },
        };
        Some(plan)
    }

    /// `sel` with its chain of three tables in the plan the search picks
    /// (`three_table_plan`), for EXPLAIN to draw (RP-1059): each join's
    /// outer side its left child and its hashed side its right, under the
    /// Hash `join_tree` puts there. With it, each join's condition as its
    /// node prints it, post-order (`ExplainOptions::join_conds`): the ON
    /// it evaluates, as written (`written`), or, over one equivalence
    /// class, the clause `generate_join_implied_equalities_normal` derives
    /// -- the class's first member each side, the outer one first, as
    /// `create_hashjoin_plan` switches it. Inner and LEFT joins, or a
    /// RIGHT join atop an inner pair (RP-1063), each join as the search
    /// plans it: an inner one, or a LEFT one as a `Hash Left Join` with
    /// its preserved side outer or a `Hash Right Join` hashing it (RP-1064:
    /// the FULL JOIN an inner join above reduces to a LEFT one too). Each
    /// join a hash or a merge join or a nested loop (RP-1059: how to draw
    /// the last two is `DrawnChain::merges`, `explain::merge_chain_joins`),
    /// under no LIMIT, ORDER BY or DISTINCT (whose paths the search does
    /// not weigh). The WHERE's equalities are its clauses (RP-1322), and
    /// its other conjuncts over several tables the Join Filters of hash and
    /// merge joins, over inner joins alone; `None` for any other chain,
    /// which is drawn as written.
    pub(crate) fn reorder_three_table_chain(
        &self,
        sel: &secantus_pgplan::Select,
        written: &[String],
    ) -> Option<DrawnChain> {
        use secantus_pgplan::Statement;
        let sub = sel.sub.as_ref()?;
        let Statement::JoinRows(j) = sub.plan.as_ref() else {
            return None;
        };
        if sel.series.is_some()
            || sel.join.is_some()
            || !sel.windows.is_empty()
            || sel.limit.is_some()
            || sel.offset != 0
            || !sel.order.is_empty()
            || !matches!(sel.distinct, secantus_pgplan::Distinct::None)
            || sel.lock.is_some()
            || !sel.lock_clauses.is_empty()
            || sel.casts.iter().any(Option::is_some)
            || ((!sel.filter.is_empty() || sel.residual.is_some()) && !j.where_modelled)
        {
            return None;
        }
        let chain = right_chain(&j.tree);
        let tree = chain.as_ref().unwrap_or(&j.tree);
        let (three, plan) = with_join_where(j, || {
            Some((three_tables(tree)?, self.three_table_plan(tree)?))
        })?;
        // A RIGHT join atop the pair (RP-1063): the third table preserved.
        // A FULL join keeps both sides, which a `Step` does not record: it
        // is drawn as written.
        let [lower_kind, top_kind] = three.kinds;
        let right = top_kind == JoinKind::Right;
        if !matches!(lower_kind, JoinKind::Inner | JoinKind::Left)
            || !matches!(top_kind, JoinKind::Inner | JoinKind::Left | JoinKind::Right)
            || three.on_other != [false; 2]
            || !(written.len() == 2 || written.len() == three.ons.iter().flatten().count())
        {
            return None;
        }
        // The WHERE's equalities are its clauses; its other conjuncts over
        // several tables are not drawn where an outer join is beside them.
        let filtered = j.where_filters.len() > j.where_equalities.len();
        if !j.where_filters.is_empty() && !three.listed {
            return None;
        }
        if !(plan.first_hash || plan.first_merge.is_some() || plan.first_nest.is_some())
            || !(plan.second_hash || plan.second_merge.is_some() || plan.second_nest.is_some())
            || (filtered && (plan.first_nest.is_some() || plan.second_nest.is_some()))
        {
            return None;
        }
        // Which side a hash join hashes: `b`, or `a` with `b` outer (an
        // inner join's, or a LEFT join's hash right join); for a merge
        // join, whether `a` is outer.
        let hashes_b = |m: JoinMethod| match m {
            JoinMethod::HashOuterA | JoinMethod::Other | JoinMethod::MergeOuterA { .. } => {
                Some(true)
            }
            JoinMethod::HashOuterB
            | JoinMethod::HashRightB
            | JoinMethod::NestOuterB
            | JoinMethod::MergeOuterB { .. }
            | JoinMethod::MergeRightB { .. } => Some(false),
            _ => None,
        };
        let (leaves, aliases) = (three.nodes, &three.aliases);
        let members = class_members(&three.edges);
        // An ON's text: `written` holds each explicit JOIN's, a CROSS
        // JOIN's empty, and none of a FROM list's joins.
        let written_on = |on: usize| {
            if written.len() == 2 {
                return written.get(on - 1);
            }
            written.get(three.ons[..on - 1].iter().flatten().count())
        };
        let text = |key: &str| -> Option<String> {
            Some(format!(
                "{}.{}",
                secantus_pgplan::scalar::quote_identifier(alias_of(key)),
                secantus_pgplan::scalar::quote_identifier(column_of(key)?)
            ))
        };
        // A join's condition: its ON as written, or the class's clause
        // between the members on each side -- a WHERE equality's class is
        // its two columns, over no other clause's.
        let cond = |step: &Step, outer: &[&str], inner: &[&str]| -> Option<String> {
            if let (false, Some(on)) = (plan.ec, step.on) {
                return written_on(on).cloned();
            }
            let pair = [step.a_key.clone(), step.b_key.clone()];
            let class: &[String] = if plan.ec { &members } else { &pair };
            let first = |side: &[&str]| class.iter().find(|m| side.contains(&alias_of(m)));
            Some(format!(
                "({} = {})",
                text(first(outer)?)?,
                text(first(inner)?)?
            ))
        };
        // A nested loop's: an inner join's clause is its class's, the
        // search's `a` side first (`generate_join_implied_equalities`), and
        // no plan commutes it; an outer join's its ON. None is left where
        // the inner scan's index enforces it.
        let nest_cond = |nest: &StepNest, step: &Step| -> Option<String> {
            match nest {
                StepNest::Probe(p) if p.enforces => Some(String::new()),
                _ if step.left => written_on(step.on?).cloned(),
                _ => Some(format!("({} = {})", text(&step.a_key)?, text(&step.b_key)?)),
            }
        };
        // And how its inner side is drawn. `None` where the scan's own
        // WHERE adds to its `Index Cond`, which is not drawn.
        let chain_nest = |nest: &StepNest, step: &Step| -> Option<explain::ChainNest> {
            let p = match nest {
                StepNest::Whole { material } => {
                    return Some(explain::ChainNest::Whole {
                        material: *material,
                    })
                }
                StepNest::Probe(p) if p.own_index_qual => return None,
                StepNest::Probe(p) => p,
            };
            let column = secantus_pgplan::scalar::quote_identifier(column_of(&p.key)?);
            let outer = text(&p.outer_key)?;
            let cond = format!("({column} = {outer})");
            // A bitmap heap scan rechecks the clause as it stands: an outer
            // join's is its ON, its own columns unqualified.
            let recheck = if step.left {
                let own = format!(
                    "{}.",
                    secantus_pgplan::scalar::quote_identifier(alias_of(&p.key))
                );
                written_on(step.on?)?.replace(&own, "")
            } else {
                cond.clone()
            };
            Some(explain::ChainNest::Probe {
                index: p.index.clone(),
                only: p.only,
                recheck: p.bitmap.then_some(recheck),
                cond,
                cache_key: p.memoized.then_some(outer),
            })
        };
        let nest_drawn = |nest: &Option<StepNest>, step: &Step| match nest {
            Some(n) => chain_nest(n, step).map(Some),
            None => Some(None),
        };
        let first_nest = nest_drawn(&plan.first_nest, &plan.first_step)?;
        let top_nest = nest_drawn(&plan.second_nest, &plan.second_step)?;
        let on_expr = |on: Option<usize>| on.and_then(|i| three.ons[i - 1].cloned());
        // A join's kind and its sides, outer first: an inner join's, or a
        // LEFT join's (`a` preserved) as a hash left join with `a` outer or
        // a hash right join hashing it.
        let sides = |step: &Step, hashes_b: bool| match (step.left, hashes_b) {
            (false, _) => JoinKind::Inner,
            (true, true) => JoinKind::Left,
            (true, false) => JoinKind::Right,
        };
        let join = |kind: JoinKind,
                    left: JoinNode,
                    right: JoinNode,
                    keys: (String, String),
                    on: Option<secantus_pgplan::ColumnExpr>| {
            let (left_keys, right_keys) = (node_keys(&left), node_keys(&right));
            let on_aliases = vec![alias_of(&keys.0).to_string(), alias_of(&keys.1).to_string()];
            JoinNode::Join {
                kind,
                left: Box::new(left),
                right: Box::new(right),
                on,
                on_aliases,
                on_other: false,
                on_filters: Vec::new(),
                equi: vec![keys],
                equi_reversed: vec![false],
                merged: Vec::new(),
                expr_keys: Vec::new(),
                ec: None,
                left_keys,
                right_keys,
            }
        };
        // The first join: its outer side left.
        let (fa, fb) = plan.first;
        let step = &plan.first_step;
        let first_b = hashes_b(step.method)?;
        let (outer, inner, keys) = if first_b {
            (fa, fb, (step.a_key.clone(), step.b_key.clone()))
        } else {
            (fb, fa, (step.b_key.clone(), step.a_key.clone()))
        };
        let first_cond = match &plan.first_nest {
            Some(nest) => nest_cond(nest, step)?,
            None => cond(step, &[aliases[outer].as_str()], &[aliases[inner].as_str()])?,
        };
        // A merge join's inputs (RP-1059), `a` first: a table read through
        // the index leading with its key or sorted on it, the pair in its
        // key's order already or sorted. A table's own WHERE prints by the
        // index its scan reads (`explain::quals_on_scan`).
        let table_input = |by_index: bool, index: &Option<(String, bool)>, key: &str| {
            if !by_index {
                return Some(explain::MergeInput::Sort(text(key)?));
            }
            let (name, only) = index.clone()?;
            Some(explain::MergeInput::Index(name, only))
        };
        // `a` outer, or `b`.
        let chain_merge = |a_outer: bool, a, b, material| {
            let (outer, inner) = if a_outer { (a, b) } else { (b, a) };
            explain::ChainMerge {
                outer,
                inner,
                material,
            }
        };
        let first_merge = match (step.method.merge_inputs(), &plan.first_merge) {
            (Some((a_by, b_by)), Some(m)) => Some(chain_merge(
                first_b,
                table_input(a_by, &m.index[0], &step.a_key)?,
                table_input(b_by, &m.index[1], &step.b_key)?,
                m.material,
            )),
            _ => None,
        };
        let pair = join(
            sides(step, first_b),
            leaves[outer].clone(),
            leaves[inner].clone(),
            keys,
            on_expr(step.on),
        );
        // The second: the pair and the third table, `a` first.
        let third = (0..3).find(|i| *i != fa && *i != fb)?;
        let pair_aliases = [aliases[fa].as_str(), aliases[fb].as_str()];
        let third_alias = [aliases[third].as_str()];
        let step = &plan.second_step;
        // The search's LEFT join keeps `a`, the third table: a hash left
        // join with it outer, or a hash right join hashing it.
        if right && (plan.joinrel_first || !step.left) {
            return None;
        }
        let (a, a_aliases, b, b_aliases) = if plan.joinrel_first {
            (
                pair,
                &pair_aliases[..],
                leaves[third].clone(),
                &third_alias[..],
            )
        } else {
            (
                leaves[third].clone(),
                &third_alias[..],
                pair,
                &pair_aliases[..],
            )
        };
        let second_b = hashes_b(step.method)?;
        let pair_input = |in_order: bool| {
            if in_order {
                Some(explain::MergeInput::InOrder)
            } else {
                Some(explain::MergeInput::Sort(text(
                    plan.pair_sort_key.as_ref()?,
                )?))
            }
        };
        let top_merge = match (step.method.merge_inputs(), &plan.second_merge) {
            (Some((a_by, b_by)), Some(m)) => {
                let (a_in, b_in) = if plan.joinrel_first {
                    (
                        pair_input(a_by)?,
                        table_input(b_by, &m.index[1], &step.b_key)?,
                    )
                } else {
                    (
                        table_input(a_by, &m.index[0], &step.a_key)?,
                        pair_input(b_by)?,
                    )
                };
                Some(chain_merge(second_b, a_in, b_in, m.material))
            }
            _ => None,
        };
        let kind = sides(step, second_b);
        let (top, top_cond) = if second_b {
            let c = cond(step, a_aliases, b_aliases)?;
            (
                join(
                    kind,
                    a,
                    b,
                    (step.a_key.clone(), step.b_key.clone()),
                    on_expr(step.on),
                ),
                c,
            )
        } else {
            let c = cond(step, b_aliases, a_aliases)?;
            (
                join(
                    kind,
                    b,
                    a,
                    (step.b_key.clone(), step.a_key.clone()),
                    on_expr(step.on),
                ),
                c,
            )
        };
        let top_cond = match &plan.second_nest {
            Some(nest) => nest_cond(nest, step)?,
            None => top_cond,
        };
        let mut j = j.clone();
        j.tree = top;
        let mut out = sel.clone();
        let mut s = sub.clone();
        s.plan = Box::new(Statement::JoinRows(j));
        out.sub = Some(s);
        let merges = explain::ChainMerges {
            first: first_merge,
            top: top_merge,
            first_nest,
            top_nest,
            scans: plan.scans.clone(),
        };
        let merges = (merges.first.is_some()
            || merges.top.is_some()
            || merges.first_nest.is_some()
            || merges.top_nest.is_some()
            || !merges.scans.is_empty())
        .then_some(merges);
        Some(DrawnChain {
            select: out,
            conds: vec![first_cond, top_cond],
            merges,
            pair_first: aliases[fa].clone(),
        })
    }

    /// Each join's condition, post-order (`ExplainOptions::join_conds`),
    /// of a chain drawn as written whose ONs' equalities make an
    /// equivalence class of three or more columns (RP-1057, RP-1061).
    /// `deconstruct_jointree` hands each ON's equality to
    /// `process_equivalence` bottom-up, left side first, which adds its two
    /// columns in the order written (`equi_reversed`), appends a column
    /// new to a class to it, and merges two classes the first one's
    /// members first. A join then evaluates the clause
    /// `generate_join_implied_equalities_normal` derives from the class:
    /// its first member on each side (both plain columns of one type, so
    /// the first pair scores best), which `create_hashjoin_plan` prints
    /// outer side first. A LEFT join an inner ON above reduced
    /// (`reduce_outer_joins`) is inner here already. Inner joins only, each
    /// ON one equality of two columns of one type and nothing else, no
    /// WHERE equality or constant on a member (either joins the class to
    /// more); `None` otherwise, and for a chain whose every class is one
    /// ON's own (whose clause is its ON).
    pub(crate) fn class_chain_conds(
        &self,
        sel: &secantus_pgplan::Select,
        written: &[String],
    ) -> Option<Vec<String>> {
        use secantus_pgplan::Statement;
        let sub = sel.sub.as_ref()?;
        let Statement::JoinRows(j) = sub.plan.as_ref() else {
            return None;
        };
        if sel.join.is_some()
            || ((!sel.filter.is_empty() || sel.residual.is_some()) && !j.where_modelled)
        {
            return None;
        }
        // Each join, post-order; every leaf's aliases and key types.
        struct Step {
            left: Vec<String>,
            right: Vec<String>,
            /// Its ON's equality as written.
            pair: [String; 2],
            /// A comma join's, whose equality is a WHERE conjunct's
            /// (RP-1154).
            comma: bool,
        }
        struct Walk {
            joins: Vec<Step>,
            types: Vec<(String, String)>,
            /// Every comma join's equalities: one, or more of one class
            /// (`k2.a = e.a and k2.a = k.a`), each a WHERE conjunct.
            comma: Vec<(String, String)>,
        }
        fn walk(n: &JoinNode, out: &mut Walk) -> Option<Vec<String>> {
            match n {
                JoinNode::Leaf { def, columns, .. } => {
                    let (_, filter) = plain_leaf_table(n)?;
                    let alias = alias_of(&columns.first()?.0).to_string();
                    for (key, field) in columns {
                        // A constant on a column joins its class to it.
                        if filter_fixes(&filter, field) {
                            return None;
                        }
                        let ty = def.columns.iter().find(|c| c.field() == *field)?;
                        out.types.push((key.clone(), ty.pg_type.clone()));
                    }
                    Some(vec![alias])
                }
                JoinNode::Join {
                    kind: JoinKind::Inner,
                    left,
                    right,
                    on,
                    on_other: false,
                    on_filters,
                    equi,
                    equi_reversed,
                    merged,
                    expr_keys,
                    ec: None,
                    ..
                } if on_filters.is_empty() && merged.is_empty() && expr_keys.is_empty() => {
                    let (l, r) = match equi.as_slice() {
                        [one] => one,
                        [first, ..] if on.is_none() => first,
                        _ => return None,
                    };
                    if on.is_none() {
                        out.comma.extend(equi.iter().cloned());
                    }
                    let la = walk(left, out)?;
                    let ra = walk(right, out)?;
                    let pair = if equi_reversed.first().copied().unwrap_or(false) {
                        [r.clone(), l.clone()]
                    } else {
                        [l.clone(), r.clone()]
                    };
                    let mut all = la.clone();
                    all.extend(ra.iter().cloned());
                    out.joins.push(Step {
                        left: la,
                        right: ra,
                        pair,
                        comma: on.is_none(),
                    });
                    Some(all)
                }
                _ => None,
            }
        }
        let mut w = Walk {
            joins: Vec::new(),
            types: Vec::new(),
            comma: Vec::new(),
        };
        walk(&j.tree, &mut w)?;
        let comma = std::mem::take(&mut w.comma);
        let on_joins = w.joins.iter().filter(|s| !s.comma).count();
        if w.joins.len() < 2 || on_joins != written.len() {
            return None;
        }
        // The WHERE's conjuncts over more than one table are exactly the
        // comma joins' equalities, each one join's clause (none without a
        // comma join); the executor re-checks them above the join as the
        // select's residual.
        let same_pair = |(l, r): &(String, String), (x, y): &(String, String)| {
            (l, r) == (x, y) || (l, r) == (y, x)
        };
        if j.where_spans_equality == comma.is_empty()
            || j.where_filters.len() != comma.len()
            || j.where_span_aliases.len() != comma.len()
            || j.where_equalities.len() != comma.len()
            || !comma
                .iter()
                .all(|p| j.where_equalities.iter().any(|q| same_pair(p, q)))
            || !j
                .where_equalities
                .iter()
                .all(|q| comma.iter().any(|p| same_pair(p, q)))
        {
            return None;
        }
        match &sel.residual {
            None => {}
            Some(r) if !comma.is_empty() && crate::scan_estimate::is_key_equality(r, &comma, 0) => {
            }
            Some(_) => return None,
        }
        let type_of = |key: &str| w.types.iter().find(|(k, _)| k == key).map(|(_, t)| t);
        // `process_equivalence`, clause by clause: the ONs' bottom-up, then
        // the WHERE's in the order written (`deconstruct_recurse`
        // distributes a FROM list's own quals after its items').
        let ons = w.joins.iter().filter(|s| !s.comma).map(|s| s.pair.clone());
        let wheres = j
            .where_equalities
            .iter()
            .map(|(a, b)| [a.clone(), b.clone()]);
        let clauses: Vec<[String; 2]> = ons.chain(wheres).collect();
        let mut classes: Vec<Vec<String>> = Vec::new();
        for [a, b] in &clauses {
            if type_of(a)? != type_of(b)? {
                return None;
            }
            let ia = classes.iter().position(|c| c.contains(a));
            let ib = classes.iter().position(|c| c.contains(b));
            match (ia, ib) {
                (Some(x), Some(y)) if x == y => {}
                (Some(x), Some(y)) => {
                    let moved = classes[y].clone();
                    classes[x].extend(moved);
                    classes.remove(y);
                }
                (Some(x), None) => classes[x].push(b.clone()),
                (None, Some(y)) => classes[y].push(a.clone()),
                (None, None) => classes.push(vec![a.clone(), b.clone()]),
            }
        }
        // A comma join's clause is the class's whatever its size: no ON
        // wrote it.
        if comma.is_empty() && classes.iter().all(|c| c.len() < 3) {
            return None;
        }
        let text = |key: &str| -> Option<String> {
            Some(format!(
                "{}.{}",
                secantus_pgplan::scalar::quote_identifier(alias_of(key)),
                secantus_pgplan::scalar::quote_identifier(column_of(key)?)
            ))
        };
        let mut conds = Vec::new();
        for Step {
            left: la,
            right: ra,
            pair: [a, _],
            ..
        } in &w.joins
        {
            let class = classes.iter().find(|c| c.contains(a))?;
            // Another class over both sides would add a second clause,
            // whose order is not modelled.
            let spans = |c: &Vec<String>| {
                c.iter().any(|m| la.iter().any(|t| t == alias_of(m)))
                    && c.iter().any(|m| ra.iter().any(|t| t == alias_of(m)))
            };
            if classes.iter().filter(|c| spans(c)).count() != 1 {
                return None;
            }
            let first =
                |side: &[String]| class.iter().find(|m| side.iter().any(|t| t == alias_of(m)));
            conds.push(format!("({} = {})", text(first(la)?)?, text(first(ra)?)?));
        }
        Some(conds)
    }

    /// `node`'s rows in the plan `three_table_plan` picks, or `None` when it
    /// picks none (or the plan's order cannot be reproduced).
    pub(crate) fn three_table_join(
        &self,
        node: &JoinNode,
        limit: Option<usize>,
    ) -> PgWireResult<Option<Vec<Document>>> {
        if limit.is_some() {
            return Ok(None);
        }
        let mut rows = Vec::new();
        let ran = self.three_table_rows(node, &mut |docs| {
            rows.extend(docs);
            Ok(true)
        })?;
        Ok(ran.then_some(rows))
    }

    /// [`PgHandler::three_table_join`] with no LIMIT, its rows handed to
    /// `emit` as its second join makes them: the first join's are held, and
    /// the second's only where its method places them once all are made
    /// (`run_step_into`). `false`, with nothing handed on, where it picks
    /// no plan.
    pub(crate) fn three_table_rows(
        &self,
        node: &JoinNode,
        emit: &mut dyn FnMut(Vec<Document>) -> PgWireResult<bool>,
    ) -> PgWireResult<bool> {
        let Some(plan) = self.three_table_plan(node) else {
            return Ok(false);
        };
        let chain = right_chain(node);
        let node = chain.as_ref().unwrap_or(node);
        let Some(Three { nodes, ons, .. }) = three_tables(node) else {
            return Ok(false);
        };
        let mut inputs: Vec<Option<Input>> = Vec::new();
        for n in nodes {
            inputs.push(Some(Input {
                rows: self.join_rows(n)?,
                keys: secantus_pgplan::joins::node_keys(n),
            }));
        }
        let on = |i: Option<usize>| i.and_then(|i| ons[i - 1]);
        let (fa, fb) = plan.first;
        let a = inputs[fa].take().expect("each table read once");
        let b = inputs[fb].take().expect("each table read once");
        let a_type = leaf_key_type(nodes[fa], &plan.first_step.a_key);
        let b_type = leaf_key_type(nodes[fb], &plan.first_step.b_key);
        let Some(mut joined) = self.run_step(
            &plan.first_step,
            a,
            b,
            a_type,
            b_type,
            on(plan.first_step.on),
        )?
        else {
            return Ok(false);
        };
        // The WHERE's join filters on the first pair, evaluated as it makes
        // its rows (the WHERE above still decides every row).
        let filters = WHERE_FILTERS.with(|c| c.borrow().clone());
        for &i in &plan.first_filters {
            let Some(f) = filters.get(i) else {
                return Ok(false);
            };
            let mut kept = Vec::with_capacity(joined.rows.len());
            for d in joined.rows {
                let keep = matches!(
                    secantus_pgplan::apply_row_expr(&f.expr, &d).map_err(|e| Self::err(&e))?,
                    Bson::Boolean(true)
                );
                if keep {
                    kept.push(d);
                }
            }
            joined.rows = kept;
        }
        let third = inputs.into_iter().flatten().next().expect("one table left");
        // A key's type is its base table's.
        let type_of = |key: &str| nodes.iter().find_map(|n| leaf_key_type(n, key));
        let (a_type, b_type) = (
            type_of(&plan.second_step.a_key),
            type_of(&plan.second_step.b_key),
        );
        let (a, b) = if plan.joinrel_first {
            (joined, third)
        } else {
            (third, joined)
        };
        // The ONs a derived clause stood in for decide every row.
        let checked: Vec<&secantus_pgplan::ColumnExpr> = plan
            .second_step
            .filters
            .iter()
            .filter_map(|f| on(Some(*f)))
            .collect();
        let ran = self.run_step_into(
            &plan.second_step,
            a,
            b,
            a_type,
            b_type,
            on(plan.second_step.on),
            &mut |mut rows| {
                for expr in &checked {
                    let mut kept = Vec::with_capacity(rows.len());
                    for d in rows {
                        let keep = matches!(
                            secantus_pgplan::apply_row_expr(expr, &d).map_err(|e| Self::err(&e))?,
                            Bson::Boolean(true)
                        );
                        if keep {
                            kept.push(d);
                        }
                    }
                    rows = kept;
                }
                emit(rows)
            },
        )?;
        Ok(ran.is_some())
    }

    /// One join of a planned order: `a` and `b` put in the order `step`'s
    /// method reads them, then joined with its outer side first. `None`
    /// when a hash right join's table order is not reproducible.
    pub(crate) fn run_step(
        &self,
        step: &Step,
        a: Input,
        b: Input,
        a_type: Option<String>,
        b_type: Option<String>,
        on: Option<&secantus_pgplan::ColumnExpr>,
    ) -> PgWireResult<Option<Input>> {
        let mut rows = Vec::new();
        let keys = self.run_step_into(step, a, b, a_type, b_type, on, &mut |docs| {
            rows.extend(docs);
            Ok(true)
        })?;
        Ok(keys.map(|keys| Input { rows, keys }))
    }

    /// [`PgHandler::run_step`], its rows handed to `emit` a bounded number
    /// at a time as they are made (`false` stops); its rows' keys. Those of
    /// a full merge or a merge right join are placed once all are made, so
    /// they are held first. Where it answers `None` it has handed on
    /// nothing.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_step_into(
        &self,
        step: &Step,
        mut a: Input,
        mut b: Input,
        a_type: Option<String>,
        b_type: Option<String>,
        on: Option<&secantus_pgplan::ColumnExpr>,
        emit: &mut dyn FnMut(Vec<Document>) -> PgWireResult<bool>,
    ) -> PgWireResult<Option<Vec<String>>> {
        let a_first = (step.a_key.clone(), step.b_key.clone());
        let b_first = (step.b_key.clone(), step.a_key.clone());
        // Several clauses: every key, sorted on in clause order and matched
        // on. The fills and table orders below are single-key.
        if !step.extra.is_empty() {
            if step.desc || step.nulls_first {
                return Ok(None);
            }
            return self.run_step_on_keys(step, a, b, on, emit);
        }
        // A descending merge: an inner, LEFT or right one. A full merge
        // places its unmatched rows by the ascending order
        // (`merge_full_place`), which is not modelled descending.
        if (step.desc || step.nulls_first)
            && matches!(
                step.method,
                JoinMethod::MergeFullA { .. } | JoinMethod::MergeFullB { .. }
            )
        {
            return Ok(None);
        }
        // A hash table built from tuples of known sizes (`hash_batches`).
        // One that outgrows the buckets its estimate sized leaves its rows
        // in its rebuilt chains' order, which every arm below keeps; one
        // that outgrows `hash_mem` splits into batches, joined batch by
        // batch below (`batched`).
        let mut grown = false;
        let mut batched: Option<crate::hash_batches::HashBuild> = None;
        let outer_type = match step.method {
            JoinMethod::HashOuterA | JoinMethod::HashFullA => a_type.clone(),
            JoinMethod::HashOuterB | JoinMethod::HashRightB | JoinMethod::HashFullB => {
                b_type.clone()
            }
            _ => None,
        };
        if let (None, Some(cols)) = (&step.batches, &step.hash_tuple) {
            let (rows, key, ty, estimate, keep_nulls) = match step.method {
                JoinMethod::HashOuterA => (&mut b.rows, &step.b_key, &b_type, step.b_rows, false),
                JoinMethod::HashFullA => (&mut b.rows, &step.b_key, &b_type, step.b_rows, true),
                JoinMethod::HashOuterB => (&mut a.rows, &step.a_key, &a_type, step.a_rows, false),
                JoinMethod::HashRightB | JoinMethod::HashFullB => {
                    (&mut a.rows, &step.a_key, &a_type, step.a_rows, true)
                }
                _ => (&mut a.rows, &step.a_key, &None, 0.0, false),
            };
            if let Some(ty) = ty {
                let spec = crate::hash_batches::HashSpec {
                    key,
                    ty,
                    more: &[],
                    cols,
                    keep_nulls,
                    nbuckets: secantus_pgplan::joincost::hash_buckets(estimate),
                    nbatch: 1,
                    space_allowed: self.hash_mem_bytes(),
                };
                if let Some(build) = crate::hash_batches::build(rows, &spec) {
                    let sizes = build.sizes();
                    if sizes.nbatch > 1 {
                        batched = Some(build);
                        grown = true;
                    } else if sizes.nbuckets != sizes.nbuckets_original {
                        let mut taken: Vec<Option<Document>> =
                            std::mem::take(rows).into_iter().map(Some).collect();
                        *rows = build
                            .table_order()
                            .into_iter()
                            .filter_map(|i| taken[i].take())
                            .collect();
                        grown = true;
                    }
                }
            }
        }
        let (outer, inner, kind, (outer_key, inner_key)) = match step.method {
            // A FULL join: a hash full join's hashed side in its table's
            // order, which its probes' matches and the rows nothing matched
            // both keep; a merge full join's sides in key order.
            JoinMethod::HashFullA => {
                let ordered = grown
                    || b_type.is_some_and(|ty| {
                        hash_table_order(&mut b.rows, &step.b_key, &ty, step.b_rows)
                    });
                if !ordered {
                    return Ok(None);
                }
                (a, b, JoinKind::Full, a_first)
            }
            JoinMethod::HashFullB => {
                let ordered = grown
                    || a_type.is_some_and(|ty| {
                        hash_table_order(&mut a.rows, &step.a_key, &ty, step.a_rows)
                    });
                if !ordered {
                    return Ok(None);
                }
                (b, a, JoinKind::Full, b_first)
            }
            JoinMethod::MergeFullA { .. } => {
                reorder_join_inputs(
                    step.method,
                    &mut a.rows,
                    &step.a_key,
                    &mut b.rows,
                    &step.b_key,
                );
                (a, b, JoinKind::Full, a_first)
            }
            JoinMethod::MergeFullB { .. } => {
                reorder_join_inputs(
                    step.method,
                    &mut a.rows,
                    &step.a_key,
                    &mut b.rows,
                    &step.b_key,
                );
                (b, a, JoinKind::Full, b_first)
            }
            JoinMethod::MergeRightB {
                a_by_index,
                b_by_index,
            } => {
                crate::reorder_join_inputs_dir(
                    JoinMethod::MergeOuterB {
                        a_by_index,
                        b_by_index,
                    },
                    &mut a.rows,
                    std::slice::from_ref(&step.a_key),
                    &mut b.rows,
                    std::slice::from_ref(&step.b_key),
                    step.desc,
                    step.nulls_first,
                );
                (b, a, JoinKind::Right, b_first)
            }
            JoinMethod::HashRightB => {
                let ordered = grown
                    || a_type.is_some_and(|ty| {
                        hash_table_order(&mut a.rows, &step.a_key, &ty, step.a_rows)
                    });
                if !ordered {
                    return Ok(None);
                }
                (b, a, JoinKind::Right, b_first)
            }
            method => {
                if !grown {
                    crate::reorder_join_inputs_dir(
                        method,
                        &mut a.rows,
                        std::slice::from_ref(&step.a_key),
                        &mut b.rows,
                        std::slice::from_ref(&step.b_key),
                        step.desc,
                        step.nulls_first,
                    );
                }
                let kind = if step.left {
                    JoinKind::Left
                } else {
                    JoinKind::Inner
                };
                if !joincost_outer_is_b(method) {
                    (a, b, kind, a_first)
                } else if step.left {
                    return Ok(None);
                } else {
                    (b, a, kind, b_first)
                }
            }
        };
        // A table that split into batches as it was built: each batch's
        // outer rows joined with its table in turn, a right or full join's
        // unmatched rows after each batch's probes.
        if let Some(build) = batched {
            let Some(ty) = outer_type else {
                return Ok(None);
            };
            let fill_outer = matches!(kind, JoinKind::Left | JoinKind::Full);
            let fill_inner = matches!(kind, JoinKind::Right | JoinKind::Full);
            let Some(batches) = build.probe(&outer.rows, &outer_key, &ty, fill_outer, fill_inner)
            else {
                return Ok(None);
            };
            let mut outer_rows: Vec<Option<Document>> = outer.rows.into_iter().map(Some).collect();
            let mut inner_rows: Vec<Option<Document>> = inner.rows.into_iter().map(Some).collect();
            let equi = [(outer_key, inner_key)];
            let mut stopped = false;
            for batch in batches {
                if stopped {
                    break;
                }
                let probed: Vec<Document> = batch
                    .outer
                    .iter()
                    .filter_map(|&i| outer_rows[i].take())
                    .collect();
                let table: Vec<Document> = batch
                    .inner
                    .iter()
                    .filter_map(|&i| inner_rows[i].take())
                    .collect();
                let mut probed = Some(probed);
                self.join_rows_core(
                    kind,
                    on,
                    &equi,
                    &[],
                    &outer.keys,
                    &inner.keys,
                    &mut |sink| {
                        if let Some(rows) = probed.take() {
                            sink(rows)?;
                        }
                        Ok(())
                    },
                    table,
                    &mut |docs| {
                        stopped = !emit(docs)?;
                        Ok(!stopped)
                    },
                )?;
            }
            return Ok(Some(outer.keys.into_iter().chain(inner.keys).collect()));
        }
        // A hash table split into batches joins each outer row in its key's
        // batch: batch 0's as the outer side is read, every later batch's
        // after it, in the order they were read (`ExecHashJoinNewBatch`). A
        // NULL key matches nothing and is not saved (a LEFT join's row comes
        // out where it is read). A right or full join's unmatched rows would
        // come out batch by batch too, which is not modelled.
        let mut outer = outer;
        if let Some((nbuckets, nbatch, ty)) = &step.batches {
            match step.method {
                JoinMethod::HashOuterA | JoinMethod::HashOuterB => {
                    let mut tagged = Vec::with_capacity(outer.rows.len());
                    for d in std::mem::take(&mut outer.rows) {
                        let batch = match d.get(&outer_key) {
                            None | Some(Bson::Null) => 0,
                            Some(v) => {
                                let Some(h) = secantus_pgplan::joincost::hash_value(v, ty) else {
                                    return Ok(None);
                                };
                                secantus_pgplan::joincost::hash_batch(h, *nbuckets, *nbatch)
                            }
                        };
                        tagged.push((batch, d));
                    }
                    tagged.sort_by_key(|(b, _)| *b);
                    outer.rows = tagged.into_iter().map(|(_, d)| d).collect();
                }
                JoinMethod::HashRightB | JoinMethod::HashFullA | JoinMethod::HashFullB => {
                    return Ok(None)
                }
                _ => {}
            }
        }
        let merge_full = matches!(
            step.method,
            JoinMethod::MergeFullA { .. } | JoinMethod::MergeFullB { .. }
        );
        let inner_max = if merge_full {
            inner
                .rows
                .iter()
                .filter_map(|r| r.get(&inner_key).filter(|v| **v != Bson::Null))
                .max_by(|p, q| secantus_pgplan::compare_values(p, q).unwrap_or(Ordering::Equal))
                .cloned()
        } else {
            None
        };
        let (fill_outer, fill_inner) = (outer_key.clone(), inner_key.clone());
        let merge_right = matches!(step.method, JoinMethod::MergeRightB { .. });
        let mut outer_rows = outer.rows.into_iter();
        let mut out = Vec::new();
        // Where the last batch begins: a FULL join's last is the inner rows
        // nothing matched.
        let mut last = 0;
        self.join_rows_core(
            kind,
            on,
            &[(outer_key, inner_key)],
            &[],
            &outer.keys,
            &inner.keys,
            &mut |sink| feed_chunks(&mut outer_rows, sink),
            inner.rows,
            &mut |docs| {
                if !merge_full && !merge_right {
                    return emit(docs);
                }
                last = out.len();
                out.extend(docs);
                Ok(true)
            },
        )?;
        if merge_full {
            let tail = out.split_off(last);
            out = crate::merge_full_place(out, tail, &fill_outer, &fill_inner, inner_max.as_ref());
        }
        if merge_right {
            out = merge_right_fill(out, &step.b_key, &step.a_key, step.desc, step.nulls_first);
        }
        feed_chunks(&mut out.into_iter(), emit)?;
        Ok(Some(outer.keys.into_iter().chain(inner.keys).collect()))
    }
}

/// Hand `rows` to `sink` some at a time, until it stops.
pub(crate) fn feed_chunks(
    rows: &mut std::vec::IntoIter<Document>,
    sink: &mut dyn FnMut(Vec<Document>) -> PgWireResult<bool>,
) -> PgWireResult<()> {
    const CHUNK: usize = 256;
    loop {
        let chunk: Vec<Document> = rows.by_ref().take(CHUNK).collect();
        if chunk.is_empty() || !sink(chunk)? {
            return Ok(());
        }
    }
}

impl PgHandler {
    /// [`PgHandler::run_step_into`] for a join on several clauses (`step.extra`):
    /// an inner or LEFT merge join with each side sorted on all its keys,
    /// or an inner hash join; anything else is not modelled (`None`).
    fn run_step_on_keys(
        &self,
        step: &Step,
        mut a: Input,
        mut b: Input,
        on: Option<&secantus_pgplan::ColumnExpr>,
        emit: &mut dyn FnMut(Vec<Document>) -> PgWireResult<bool>,
    ) -> PgWireResult<Option<Vec<String>>> {
        if step.batches.is_some() {
            return Ok(None);
        }
        let a_keys: Vec<String> = std::iter::once(step.a_key.clone())
            .chain(step.extra.iter().map(|(k, _)| k.clone()))
            .collect();
        let b_keys: Vec<String> = std::iter::once(step.b_key.clone())
            .chain(step.extra.iter().map(|(_, k)| k.clone()))
            .collect();
        let kind = if step.left {
            JoinKind::Left
        } else {
            JoinKind::Inner
        };
        match step.method {
            JoinMethod::MergeOuterA { .. } | JoinMethod::HashOuterA | JoinMethod::Other => {}
            JoinMethod::MergeOuterB { .. } | JoinMethod::HashOuterB | JoinMethod::NestOuterB
                if !step.left => {}
            _ => return Ok(None),
        }
        crate::reorder_join_inputs_on(step.method, &mut a.rows, &a_keys, &mut b.rows, &b_keys);
        let (outer, inner, outer_keys, inner_keys) = if joincost_outer_is_b(step.method) {
            (b, a, b_keys, a_keys)
        } else {
            (a, b, a_keys, b_keys)
        };
        let equi: Vec<(String, String)> = outer_keys.into_iter().zip(inner_keys).collect();
        let mut outer_rows = outer.rows.into_iter();
        self.join_rows_core(
            kind,
            on,
            &equi,
            &[],
            &outer.keys,
            &inner.keys,
            &mut |sink| feed_chunks(&mut outer_rows, sink),
            inner.rows,
            emit,
        )?;
        Ok(Some(outer.keys.into_iter().chain(inner.keys).collect()))
    }
}

/// A merge right join's rows: `rows` as the RIGHT join built them (the
/// matched rows in key order, then the preserved rows nothing matched, in
/// key order too), with each unmatched row moved to its key's place, after
/// the matched rows of an equal key -- where the merge passes it
/// (`ExecMergeJoin` fills an inner tuple once the outer has moved past
/// it). A row is unmatched when its outer key is NULL, which a matched
/// row's never is. A descending merge (`desc`) reads both sides in the
/// exact reverse order, NULLs first, and places by that order.
fn merge_right_fill(
    rows: Vec<Document>,
    outer_key: &str,
    inner_key: &str,
    desc: bool,
    nulls_first: bool,
) -> Vec<Document> {
    let is_null = |d: &Document, k: &str| matches!(d.get(k), None | Some(Bson::Null));
    let (matched, unmatched): (Vec<Document>, Vec<Document>) =
        rows.into_iter().partition(|d| !is_null(d, outer_key));
    let key_cmp = |x: &Document, y: &Document| match (
        x.get(inner_key).filter(|v| **v != Bson::Null),
        y.get(inner_key).filter(|v| **v != Bson::Null),
    ) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) if nulls_first => Ordering::Less,
        (Some(_), None) if nulls_first => Ordering::Greater,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(p), Some(q)) => secantus_pgplan::compare_values(p, q).unwrap_or(Ordering::Equal),
    };
    let key_cmp = |x: &Document, y: &Document| {
        let o = key_cmp(x, y);
        if desc {
            o.reverse()
        } else {
            o
        }
    };
    let mut out = Vec::with_capacity(matched.len() + unmatched.len());
    let mut m = matched.into_iter().peekable();
    for u in unmatched {
        while m
            .peek()
            .is_some_and(|d| key_cmp(d, &u) != Ordering::Greater)
        {
            out.push(m.next().expect("peeked"));
        }
        out.push(u);
    }
    out.extend(m);
    out
}

#[cfg(test)]
mod tests {
    use super::{class_keys, class_members, merge_right_fill, Edge, SEP};
    use bson::{doc, Bson, Document};

    #[test]
    fn a_hashed_tuple_packs_short_text_and_aligns_what_follows() {
        use crate::{tuple_data_size, TupleCol};
        // `x.c, x.a, y.c` of `u1 x join t4 y` (RP-1114): 'u6' packs into a
        // one-byte header (3 bytes), x.a waits for the int boundary at 4,
        // and 'x85' packs again: 12 bytes of data.
        let cols = vec![
            ("x.c".to_string(), TupleCol::Varlena),
            ("x.a".to_string(), TupleCol::Fixed { len: 4, align: 4 }),
            ("y.c".to_string(), TupleCol::Varlena),
        ];
        let row = doc! {"x.c": "u6", "x.a": 6, "y.c": "x85"};
        assert_eq!(tuple_data_size(&row, &cols), Some((0, 12)));
        // A NULL takes no data, only its bit in the bitmap.
        let row = doc! {"x.c": "u6", "x.a": Bson::Null, "y.c": "x85"};
        assert_eq!(tuple_data_size(&row, &cols), Some((1, 7)));
        // Past 126 bytes a text keeps its four-byte header, int-aligned.
        let long = "w".repeat(127);
        let row = doc! {"x.c": "u", "x.a": 6, "y.c": long};
        assert_eq!(tuple_data_size(&row, &cols), Some((0, 4 + 4 + 4 + 127)));
        // A value long enough for TOAST is not modelled.
        let row = doc! {"x.c": "w".repeat(2000), "x.a": 6, "y.c": "x"};
        assert_eq!(tuple_data_size(&row, &cols), None);
    }

    /// The clause `first = second` of tables `t1` and `t2`, as written.
    fn edge(t1: usize, first: &str, t2: usize, second: &str, on: Option<usize>) -> Edge {
        let rev = t2 < t1;
        let (u, u_key, v, v_key) = if rev {
            (t2, second, t1, first)
        } else {
            (t1, first, t2, second)
        };
        Edge {
            u,
            u_key: u_key.to_string(),
            v,
            v_key: v_key.to_string(),
            on,
            rev,
        }
    }

    #[test]
    fn a_class_takes_each_clause_s_columns_as_written() {
        // `e join k on k.a = e.a join e e2 on k.a = e2.a`: the first ON is
        // written right key first, so `k.a` leads (`process_equivalence`),
        // and `e2.a` comes last.
        let key = |t: &str| format!("{t}{SEP}a");
        let (e, k, e2) = (key("e"), key("k"), key("e2"));
        let ons = [edge(1, &k, 0, &e, Some(1)), edge(1, &k, 2, &e2, Some(2))];
        assert_eq!(class_members(&ons), vec![k.clone(), e.clone(), e2.clone()]);
        let ons = [edge(0, &e, 1, &k, Some(1)), edge(2, &e2, 1, &k, Some(2))];
        assert_eq!(class_members(&ons), vec![e.clone(), k.clone(), e2.clone()]);
        // `k k2, e join k on e.a = k.a where k2.a = e.a` (RP-1322): the ON's
        // columns, then the WHERE's, though `k2` is first in the FROM.
        let k2 = key("k2");
        let listed = [edge(1, &e, 2, &k, Some(1)), edge(0, &k2, 1, &e, None)];
        assert_eq!(
            class_members(&listed),
            vec![e.clone(), k.clone(), k2.clone()]
        );
        assert_eq!(class_keys(&listed), Some([&k2, &e, &k]));
        // Two columns of one table are not one class's.
        let eb = format!("e{SEP}b");
        let two = [edge(1, &e, 2, &k, Some(1)), edge(0, &k2, 1, &eb, None)];
        assert_eq!(class_keys(&two), None);
        // Nor is a class of two tables one of the three.
        assert_eq!(class_keys(&listed[..1]), None);
    }

    fn rows(keys: &[(Option<i32>, i32, &str)]) -> Vec<Document> {
        keys.iter()
            .map(|(o, i, tag)| {
                let outer = o.map_or(Bson::Null, Bson::Int32);
                doc! { "o": outer, "i": *i, "t": *tag }
            })
            .collect()
    }

    fn tags(rows: &[Document]) -> Vec<&str> {
        rows.iter().map(|d| d.get_str("t").unwrap()).collect()
    }

    /// A descending merge right join passes an unmatched inner row once the
    /// outer has moved below its key: after the matched rows of a greater
    /// or equal key, before those of a smaller one.
    #[test]
    fn a_descending_merge_right_join_fills_in_descending_key_order() {
        let built = rows(&[
            (Some(5), 5, "m5"),
            (Some(3), 3, "m3"),
            (Some(1), 1, "m1"),
            (None, 4, "u4"),
            (None, 3, "u3"),
            (None, 0, "u0"),
        ]);
        let out = merge_right_fill(built.clone(), "o", "i", true, false);
        assert_eq!(tags(&out), ["m5", "u4", "m3", "u3", "m1", "u0"]);
        let asc: Vec<Document> = built.into_iter().rev().collect();
        let asc = [&asc[3..], &asc[..3]].concat();
        let out = merge_right_fill(asc, "o", "i", false, false);
        assert_eq!(tags(&out), ["u0", "m1", "m3", "u3", "u4", "m5"]);
    }

    /// Under an ascending ORDER BY with its NULLs first, a merge right join
    /// sorted NULLS FIRST passes an unmatched inner row whose key is NULL
    /// before every matched row, and after them when NULLs sort last.
    #[test]
    fn an_ascending_nulls_first_merge_right_join_fills_a_null_key_first() {
        let built = vec![
            doc! { "o": 1, "i": 1, "t": "m1" },
            doc! { "o": 3, "i": 3, "t": "m3" },
            doc! { "o": Bson::Null, "i": Bson::Null, "t": "uN" },
        ];
        let out = merge_right_fill(built.clone(), "o", "i", false, true);
        assert_eq!(tags(&out), ["uN", "m1", "m3"]);
        let out = merge_right_fill(built, "o", "i", false, false);
        assert_eq!(tags(&out), ["m1", "m3", "uN"]);
    }

    /// Under a DESC NULLS LAST ORDER BY a merge right join sorted that way
    /// passes an unmatched inner row whose key is NULL after every matched
    /// row, and first under a plain DESC (NULLS FIRST).
    #[test]
    fn a_descending_nulls_last_merge_right_join_fills_a_null_key_last() {
        let built = vec![
            doc! { "o": 3, "i": 3, "t": "m3" },
            doc! { "o": 1, "i": 1, "t": "m1" },
            doc! { "o": Bson::Null, "i": Bson::Null, "t": "uN" },
        ];
        let out = merge_right_fill(built.clone(), "o", "i", true, true);
        assert_eq!(tags(&out), ["m3", "m1", "uN"]);
        let out = merge_right_fill(built, "o", "i", true, false);
        assert_eq!(tags(&out), ["uN", "m3", "m1"]);
    }
}
