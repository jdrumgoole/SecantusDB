//! `remove_useless_joins` for an EXPLAINed SELECT (RP-1060): a LEFT JOIN
//! whose inner side is one plain table, read nowhere but in the join's own
//! ON, and unique on the columns that ON equates to the outer side or to a
//! constant, is removed, and the query is planned as its outer side alone
//! (`join_is_removable`). Each outer row then matches at most one inner
//! row, and nothing reads that row, so the join only ever returns its
//! outer rows once each.
//!
//! The planner does not know the unique indexes, so it plans the removed
//! form beside the written one, as `reduce_unique_semijoins` is (RP-411):
//! each [`JoinRemoval`] names the inner table and the columns its ON fixes,
//! and the server takes the removed plan when a unique index of that table
//! -- immediate, without a predicate, on plain columns -- has every key
//! fixed (`relation_has_unique_index_for`).
//!
//! The removed relation stays in PostgreSQL's range table, so EXPLAIN
//! still prefixes the column names it would prefix in a plan of two
//! relations (`useprefix`): [`joins_removed`] tells the planning of the
//! removed form so.
//!
//! A join is judged as `reduce_outer_joins` leaves it (RP-1118,
//! [`joins::reduced_join_kinds`]): a FULL join the WHERE or a join above
//! reduces to a LEFT join is removable as a written one is. A RIGHT join,
//! written or reduced from a FULL one, is the LEFT join of its sides
//! swapped (`reduce_outer_joins_pass2` flips it, RP-1166): its inner side
//! is `larg` and the side it keeps `rarg`.
//!
//! Recognised here: an ON equality whose inner operand is a bare column and
//! whose other operand is a column of the outer side, a literal or a cast
//! of either, of the inner column's type or one its B-tree operator family
//! compares across (the integers, the floats, `text` and `varchar`), and a
//! USING column. An equality of any other shape does not fix its column
//! here, which only ever leaves the join in place.
//!
//! The inner side is taken as `pull_up_subqueries` leaves it (RP-1106): a
//! view, a CTE `inline_cte` inlines and a FROM subquery are each pulled up
//! when `is_simple_subquery` holds, so a chain of them over one plain
//! table is that table, each column it shows mapped to the table's column
//! it is, and the WHERE it carries a restriction of that table (an equality
//! to a constant there fixes its column, as a `baserestrictinfo` does for
//! `relation_has_unique_index_for`). One with no FROM and no WHERE pulls
//! up to an `RTE_RESULT`, a single row, and a LEFT JOIN to that is removed
//! whatever its ON says (`remove_useless_result_rtes`), before any unique
//! index is asked. One whose ON folds to TRUE is an inner join, removed
//! even when its columns are read: each is then its expression, evaluated
//! at the scan (a PlaceHolderVar `remove_result_refs` moves there). That
//! is done here for what the select list alone reads, of a join that is
//! the whole FROM ([`read_one_row`]): a PlaceHolderVar is not folded, sorted on
//! or matched to an index as its expression would be.
//!
//! A subquery that is not pulled up needs no index: its own DISTINCT,
//! GROUP BY, aggregate or set operation proves its rows distinct on the
//! columns the ON equates to the outer side's (`query_is_distinct_for`,
//! [`distinct_query`]). A restriction to a constant does not count there,
//! as `rel_is_distinct_for` takes none of a subquery's.
//!
//! A NATURAL join is judged as the USING join it is, and a `*` as the
//! columns it lists ([`from_columns::resolved`]), so a `*` reads only the
//! inner columns that are not merged.
//!
//! `remove_useless_result_rtes` runs once, before `remove_useless_joins`,
//! so a join to one row that a removed join's ON read stays ([`after`]).
//!
//! `remove_rel_from_query` takes the removed relation out of the others'
//! `attr_needed`, never a column out of their target lists: what the
//! removed join's ON read of its outer side, which `distribute_qual_to_rels`
//! put there, its scan still reads. That scan is index-only only where the
//! index holds those columns too (`check_index_only`), and is as wide as
//! they make it; no join above it carries them (RP-1486,
//! [`removed_reads`]). A join to one row is gone before any of that
//! (`remove_useless_result_rtes`) and leaves none.
//!
//! What such a column is needed by is the removed join's `ojscope`, its
//! `min_lefthand` and `min_righthand` (`make_outerjoininfo`), less the
//! removed relation. A join of that column's relation is removable only
//! when what is left lies inside its own minimum sides (`join_is_removable`
//! asks `attr_needed` to be a subset of them): a removed ON that tied it to
//! a third table keeps it (RP-1540, [`outer_join_infos`]).

use super::*;
use pg_query::protobuf::{ColumnRef, CommonTableExpr, JoinExpr, JoinType, Node, SelectStmt};

/// A LEFT JOIN the server removes when its inner table is unique on
/// `fixed`.
#[derive(Debug, Clone, PartialEq)]
pub struct JoinRemoval {
    /// The inner table, as the catalog names it; empty for a subquery
    /// distinct on what its ON equates, which is removed with no index.
    pub table: String,
    /// The inner table's columns the join's ON fixes: each equated to a
    /// column of the outer side or to a constant.
    pub fixed: Vec<String>,
    /// The EXPLAIN of the query with the join replaced by its outer side.
    pub removed: Box<Statement>,
}

/// Why a join is removable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Proof {
    /// Its inner side is one row (`remove_useless_result_rtes`).
    OneRow,
    /// Its inner side is a subquery distinct on what its ON equates
    /// (`query_is_distinct_for`).
    Distinct,
    /// Its inner side is a table, if an index makes it unique.
    Index,
}

thread_local! {
    /// Whether `remove_useless_joins` has removed a join of the EXPLAIN
    /// being planned.
    static JOINS_PHASE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static REMOVED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static REMOVED_READS: std::cell::RefCell<Vec<(String, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Each column a removed join's ON read, with the relations that ON
    /// still needs it at (`attr_needed` once `remove_rel_from_query` has
    /// taken the removed relation out).
    static REMOVED_NEEDS: std::cell::RefCell<Vec<(String, String, Vec<String>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Whether the EXPLAIN being planned is one with a join removed: its range
/// table holds more relations than its FROM shows.
pub(crate) fn joins_removed() -> bool {
    REMOVED.with(std::cell::Cell::get)
}

/// The columns the ONs of the joins removed from the EXPLAIN being planned
/// read of what is left, each a relation's name and a column of it.
pub(crate) fn removed_reads() -> Vec<(String, String)> {
    REMOVED_READS.with(|r| r.borrow().clone())
}

/// `f`, planned as a query with a join removed whose ON read `reads` of its
/// outer side, beside what those removed before it read. `scope` is the
/// relations that ON needs them at: its `ojscope`, less the removed
/// relation.
pub(crate) fn with_joins_removed<R>(
    reads: &[(String, String)],
    scope: &[String],
    f: impl FnOnce() -> R,
) -> R {
    let was = REMOVED.with(|r| r.replace(true));
    let needs_before = REMOVED_NEEDS.with(|n| {
        let mut n = n.borrow_mut();
        let before = n.clone();
        n.extend(
            reads
                .iter()
                .map(|(rel, col)| (rel.clone(), col.clone(), scope.to_vec())),
        );
        before
    });
    let before = REMOVED_READS.with(|r| {
        let mut r = r.borrow_mut();
        let before = r.clone();
        for read in reads {
            if !r.contains(read) {
                r.push(read.clone());
            }
        }
        before
    });
    let out = f();
    REMOVED_NEEDS.with(|n| *n.borrow_mut() = needs_before);
    REMOVED_READS.with(|r| *r.borrow_mut() = before);
    REMOVED.with(|r| r.set(was));
    out
}

/// `f`, planned as a query a join was removed from by `proof`: once
/// `remove_useless_joins` has removed one, none to one row goes.
pub(crate) fn after<R>(proof: Proof, f: impl FnOnce() -> R) -> R {
    let was = JOINS_PHASE.with(|p| p.replace(p.get() || proof != Proof::OneRow));
    let out = f();
    JOINS_PHASE.with(|p| p.set(was));
    out
}

/// A removable LEFT JOIN of `query`: the inner table, the columns its ON
/// fixes, and the query without it.
pub(crate) struct Candidate {
    pub(crate) table: String,
    pub(crate) fixed: Vec<String>,
    /// What its ON reads of its outer side ([`removed_reads`]).
    pub(crate) reads: Vec<(String, String)>,
    /// The relations its ON needs those at once it is removed: its
    /// `ojscope` less its inner relation ([`with_joins_removed`]).
    pub(crate) scope: Vec<String>,
    pub(crate) query: N,
    /// Why; only [`Proof::Index`] asks an index, and names a `table`.
    pub(crate) proof: Proof,
}

/// Every LEFT JOIN of `query`'s FROM that is removable if its inner table
/// is unique on the columns its ON fixes, in the order the FROM writes
/// them.
pub(crate) fn candidates(query: &N, lookup: &dyn Fn(&str) -> Option<TableDef>) -> Vec<Candidate> {
    let N::SelectStmt(s) = query else {
        return Vec::new();
    };
    // A row mark reads every relation's row identity above the join.
    if s.op != pg_query::protobuf::SetOperation::SetopNone as i32
        || !s.locking_clause.is_empty()
        || s.into_clause.is_some()
        || !s.values_lists.is_empty()
        // No FROM item, no join to remove; said before the statement is
        // copied (RP-303).
        || s.from_clause.is_empty()
    {
        return Vec::new();
    }
    let ctes = statement_ctes(s);
    let cte_exprs: Vec<&CommonTableExpr> = ctes.iter().map(|(c, _)| *c).collect();
    let s = &from_columns::resolved(s, &cte_exprs, lookup);
    // A join is removable as `reduce_outer_joins` leaves it: a FULL join
    // the WHERE or a join above reduces to a LEFT join is one (RP-1118).
    // The reduced kinds keep the tree's shape, so its joins are numbered
    // as the written ones, which the rewrite below replaces.
    let reduced = joins::reduced_join_kinds(s, lookup);
    let mut joins = Vec::new();
    for item in &reduced.from_clause {
        collect_joins(item, &mut joins);
    }
    let mut written = Vec::new();
    for item in &s.from_clause {
        collect_joins(item, &mut written);
    }
    let infos = outer_join_infos(&reduced, &written, &cte_exprs, lookup);
    let mut present = Vec::new();
    for item in &reduced.from_clause {
        joins::subtree_aliases(item, &mut present);
    }
    let needs = REMOVED_NEEDS.with(|n| n.borrow().clone());
    let mut out = Vec::new();
    for (i, j) in joins.iter().enumerate() {
        // A FULL USING join's merged column is `COALESCE` of its sides
        // whatever kind it is reduced to (RP-1168), so it reads the inner
        // side as well.
        let merged_reads_both = written
            .get(i)
            .is_some_and(|w| w.jointype == JoinType::JoinFull as i32);
        let Some(Removable {
            inner,
            table,
            fixed,
            reads,
            proof,
            targets,
        }) = removable(&reduced, &joins, i, j, merged_reads_both, &ctes, lookup)
        else {
            continue;
        };
        if proof == Proof::OneRow && JOINS_PHASE.with(std::cell::Cell::get) {
            continue;
        }
        let info = infos.get(i).and_then(Option::as_ref);
        // What a removed join's ON read of the inner relation is needed at
        // the relations its `ojscope` left, less those removed since
        // (`remove_rel_from_query`): all must lie inside this join's own
        // minimum sides (`join_is_removable`).
        if proof != Proof::OneRow {
            let joinrelids = info.map(|o| [o.min_left.as_slice(), &o.min_right].concat());
            let needed_outside =
                needs
                    .iter()
                    .filter(|(rel, _, _)| *rel == inner)
                    .any(|(_, _, scope)| {
                        scope
                            .iter()
                            .filter(|r| present.contains(r))
                            .any(|r| !joinrelids.as_ref().is_some_and(|ids| ids.contains(r)))
                    });
            if needed_outside {
                continue;
            }
        }
        // Its `ojscope` less its inner relation; when that cannot be told,
        // every relation of the query, which only ever keeps a join.
        let scope: Vec<String> = match info {
            Some(o) => o
                .min_left
                .iter()
                .chain(&o.min_right)
                .filter(|r| **r != inner)
                .cloned()
                .collect(),
            None => present.iter().filter(|r| **r != inner).cloned().collect(),
        };
        let keep_right = j.jointype == JoinType::JoinRight as i32;
        let mut rewritten: SelectStmt = s.clone();
        if let Some(targets) = targets {
            rewritten.target_list = targets;
        }
        let mut seen = 0;
        for item in &mut rewritten.from_clause {
            if replace_join(item, i, keep_right, &mut seen) {
                break;
            }
        }
        // A CTE read only there is read nowhere now (`inline_cte` leaves
        // no CTE behind).
        if let Some(N::RangeVar(rv)) = sides(j)
            .map(|(_, inner)| inner)
            .and_then(|r| r.node.as_ref())
        {
            if ctes
                .iter()
                .any(|(c, refs)| c.ctename == rv.relname && *refs == 1)
            {
                if let Some(with) = rewritten.with_clause.as_mut() {
                    with.ctes.retain(|c| {
                        !matches!(c.node.as_ref(),
                            Some(N::CommonTableExpr(c)) if c.ctename == rv.relname)
                    });
                    if with.ctes.is_empty() {
                        rewritten.with_clause = None;
                    }
                }
            }
        }
        out.push(Candidate {
            table,
            fixed,
            reads,
            scope,
            query: N::SelectStmt(Box::new(rewritten)),
            proof,
        });
    }
    out
}

/// The FROM item's joins, each before its sides, left before right.
fn collect_joins<'a>(n: &'a Node, out: &mut Vec<&'a JoinExpr>) {
    if let Some(N::JoinExpr(j)) = n.node.as_ref() {
        out.push(j);
        for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
            collect_joins(side, out);
        }
    }
}

/// A LEFT or RIGHT join's outer side and its inner side. A RIGHT join is
/// the LEFT join of its sides swapped (`reduce_outer_joins_pass2`).
fn sides(j: &JoinExpr) -> Option<(&Node, &Node)> {
    let (l, r) = (j.larg.as_deref()?, j.rarg.as_deref()?);
    match JoinType::try_from(j.jointype).ok()? {
        JoinType::JoinLeft => Some((l, r)),
        JoinType::JoinRight => Some((r, l)),
        _ => None,
    }
}

/// The `target`-th join (in [`collect_joins`]'s order) replaced by its
/// outer side: `larg`, or `rarg` when `keep_right` (a RIGHT join as
/// `reduce_outer_joins` leaves it).
fn replace_join(n: &mut Node, target: usize, keep_right: bool, seen: &mut usize) -> bool {
    let Some(N::JoinExpr(j)) = n.node.as_mut() else {
        return false;
    };
    if *seen == target {
        let kept = if keep_right {
            j.rarg.take()
        } else {
            j.larg.take()
        };
        if let Some(kept) = kept {
            *n = *kept;
        }
        return true;
    }
    *seen += 1;
    for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
        .into_iter()
        .flatten()
    {
        if replace_join(side, target, keep_right, seen) {
            return true;
        }
    }
    false
}

/// The `target`-th join's ON and inner side dropped, so that what is left
/// reads only what the query reads outside them: a subquery's own column
/// references are its own. The inner side is `larg` when `inner_left` (a
/// RIGHT join).
fn clear_quals(n: &mut Node, target: usize, inner_left: bool, seen: &mut usize) -> bool {
    let Some(N::JoinExpr(j)) = n.node.as_mut() else {
        return false;
    };
    if *seen == target {
        j.quals = None;
        if inner_left {
            j.larg = None;
        } else {
            j.rarg = None;
        }
        return true;
    }
    *seen += 1;
    for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
        .into_iter()
        .flatten()
    {
        if clear_quals(side, target, inner_left, seen) {
            return true;
        }
    }
    false
}

/// A relation of a join's outer side: its name and its table.
struct Rel {
    refname: String,
    def: TableDef,
}

/// The plain relations of a join's outer side, or `None` when it holds
/// anything else (a subquery, a function, a CTE), whose columns are not
/// known here.
fn outer_rels(
    n: &Node,
    ctes: &[String],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    out: &mut Vec<Rel>,
) -> Option<()> {
    match n.node.as_ref()? {
        N::RangeVar(rv) if rv.schemaname.is_empty() && !ctes.contains(&rv.relname) => {
            if rv.alias.as_ref().is_some_and(|a| !a.colnames.is_empty()) {
                return None;
            }
            let def = lookup(&rv.relname)?;
            out.push(Rel {
                refname: shown_name(rv),
                def,
            });
            Some(())
        }
        N::JoinExpr(j) => {
            outer_rels(j.larg.as_deref()?, ctes, lookup, out)?;
            outer_rels(j.rarg.as_deref()?, ctes, lookup, out)
        }
        // A table a pulled-up subquery filters is that table (RP-1328).
        N::RangeSubselect(_) => {
            let (item, _, _) = subquery_pullup::filtered_relation(n, lookup)?;
            outer_rels(&item, ctes, lookup, out)
        }
        _ => None,
    }
}

pub(crate) fn shown_name(rv: &pg_query::protobuf::RangeVar) -> String {
    rv.alias
        .as_ref()
        .map(|a| a.aliasname.clone())
        .unwrap_or_else(|| rv.relname.clone())
}

pub(crate) fn string_names(list: &[Node]) -> Vec<String> {
    list.iter()
        .filter_map(|n| match n.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.clone()),
            _ => None,
        })
        .collect()
}

/// The statement's CTEs, each with how many references to its name the
/// statement holds (`cterefcount`): any relation of that name, anywhere in
/// it, so an over-count only keeps a CTE whole.
pub(crate) fn statement_ctes(s: &SelectStmt) -> Vec<(&CommonTableExpr, usize)> {
    let Some(with) = s.with_clause.as_ref() else {
        return Vec::new();
    };
    let whole = N::SelectStmt(Box::new(s.clone()));
    let names: Vec<String> = whole
        .nodes()
        .into_iter()
        .filter_map(|(n, _, _, _)| match n {
            pg_query::NodeRef::RangeVar(rv) if rv.schemaname.is_empty() => Some(rv.relname.clone()),
            _ => None,
        })
        .collect();
    with.ctes
        .iter()
        .filter_map(|c| match c.node.as_ref() {
            Some(N::CommonTableExpr(c)) => Some(&**c),
            _ => None,
        })
        .map(|c| (c, names.iter().filter(|n| **n == c.ctename).count()))
        .collect()
}

/// What a FROM item names, read where a LEFT JOIN's inner side is: the
/// statement's CTEs, or (inside a subquery or a view) none of them.
struct Scope<'a> {
    /// The statement's CTEs and their reference counts; `recursive` for
    /// `WITH RECURSIVE`, which inlines none.
    ctes: &'a [(&'a CommonTableExpr, usize)],
    recursive: bool,
    /// Inside a subquery a reference to one of the statement's CTEs is
    /// left alone; inside a view none is visible.
    nested: bool,
    lookup: &'a dyn Fn(&str) -> Option<TableDef>,
}

/// A LEFT JOIN's inner side as `pull_up_subqueries` leaves it.
enum Pulled {
    /// One plain table: each column the inner side shows, by the name the
    /// query reads it under, with the table's column it is (`None` for an
    /// expression), and the table's columns a pulled-up WHERE equates to
    /// a constant.
    Table {
        def: Box<TableDef>,
        shown: Vec<(String, Option<String>)>,
        restricted: Vec<String>,
    },
    /// No FROM and no WHERE: one row, an `RTE_RESULT` once pulled up; the
    /// columns it shows, each with its expression (`None` when that is
    /// not one that reads nothing).
    OneRow(Vec<(String, Option<Node>)>),
    /// A subquery that stays one, distinct on some of its columns: each
    /// column the inner side shows, with the subquery's column it is (by
    /// position, `None` for an expression), the subquery's columns'
    /// types, and the sets of them it is distinct on.
    Distinct {
        shown: Vec<(String, Option<usize>)>,
        types: Vec<String>,
        proofs: Vec<Vec<usize>>,
    },
}

impl Pulled {
    fn names(&self) -> Vec<String> {
        match self {
            Pulled::Table { shown, .. } => shown.iter().map(|(n, _)| n.clone()).collect(),
            Pulled::OneRow(cols) => cols.iter().map(|(n, _)| n.clone()).collect(),
            Pulled::Distinct { shown, .. } => shown.iter().map(|(n, _)| n.clone()).collect(),
        }
    }

    /// The columns it shows as a relation `refname`, each typed as the
    /// table's column it is (`unknown` for any other).
    fn relation(&self, refname: &str) -> TableDef {
        let columns = match self {
            Pulled::Table { def, shown, .. } => shown
                .iter()
                .map(|(n, base)| {
                    let t = base
                        .as_deref()
                        .and_then(|b| column(def, b))
                        .map_or("unknown", |c| c.pg_type.as_str());
                    secantus_pgcatalog::Column::new(n, t, false)
                })
                .collect(),
            Pulled::OneRow(cols) => cols
                .iter()
                .map(|(n, _)| secantus_pgcatalog::Column::new(n, "unknown", false))
                .collect(),
            Pulled::Distinct { shown, types, .. } => shown
                .iter()
                .map(|(n, at)| {
                    let t = at.map_or("unknown", |at| types[at].as_str());
                    secantus_pgcatalog::Column::new(n, t, false)
                })
                .collect(),
        };
        TableDef::new(refname, columns)
    }

    /// Renamed by a column alias list, as `AS s(x, y)` renames the first
    /// columns; `None` for more names than columns.
    fn renamed(mut self, names: &[String]) -> Option<Self> {
        if names.is_empty() {
            return Some(self);
        }
        if names.len() > self.names().len() {
            return None;
        }
        match &mut self {
            Pulled::Table { shown, .. } => {
                for (col, name) in shown.iter_mut().zip(names) {
                    col.0 = name.clone();
                }
            }
            Pulled::OneRow(cols) => {
                for (col, name) in cols.iter_mut().zip(names) {
                    col.0 = name.clone();
                }
            }
            Pulled::Distinct { shown, .. } => {
                for (col, name) in shown.iter_mut().zip(names) {
                    col.0 = name.clone();
                }
            }
        }
        Some(self)
    }
}

/// The FROM item `n` as `pull_up_subqueries` leaves it -- a plain table, or
/// a view, an inlined CTE or a FROM subquery simple enough to pull up --
/// and the name it is read under. `None` for anything else.
fn pulled_item(n: &Node, scope: &Scope<'_>, depth: usize) -> Option<(String, Pulled)> {
    if depth > 16 {
        return None;
    }
    match n.node.as_ref()? {
        N::RangeVar(rv) => {
            if !rv.schemaname.is_empty() {
                return None;
            }
            let colnames = rv
                .alias
                .as_ref()
                .map(|a| string_names(&a.colnames))
                .unwrap_or_default();
            let cte = scope
                .ctes
                .iter()
                .find(|(c, _)| c.ctename == rv.relname)
                .copied();
            let pulled = if let Some((cte, refs)) = cte {
                if scope.nested {
                    return None;
                }
                let body = inlined_cte(cte, refs, scope.recursive)?;
                let inner = Scope {
                    nested: true,
                    ..*scope
                };
                pulled_select(body, &inner, depth + 1)?
                    .renamed(&string_names(&cte.aliascolnames))?
            } else if crate::is_view(&rv.relname) {
                let N::SelectStmt(body) = parse_one(&crate::view_definition(&rv.relname)?).ok()?
                else {
                    return None;
                };
                let inner = Scope {
                    ctes: &[],
                    recursive: false,
                    nested: true,
                    lookup: scope.lookup,
                };
                // A security barrier view is not pulled up
                // (`is_simple_subquery`).
                if crate::is_security_barrier_view(&rv.relname) {
                    distinct_select(&body, &inner)?
                } else {
                    pulled_select(&body, &inner, depth + 1)?
                }
            } else {
                // A parent with children reads them too, which its own
                // indexes do not cover (`get_relation_info` gives an
                // inheritance parent none).
                if rv.inh && !crate::inherit::descendants(&rv.relname).is_empty() {
                    return None;
                }
                let def = (scope.lookup)(&rv.relname)?;
                let shown = def
                    .columns
                    .iter()
                    .map(|c| (c.name.clone(), Some(c.name.clone())))
                    .collect();
                Pulled::Table {
                    def: Box::new(def),
                    shown,
                    restricted: Vec::new(),
                }
            };
            Some((shown_name(rv), pulled.renamed(&colnames)?))
        }
        N::RangeSubselect(rs) if !rs.lateral => {
            let alias = rs.alias.as_ref()?;
            let Some(N::SelectStmt(body)) = rs.subquery.as_deref()?.node.as_ref() else {
                return None;
            };
            let inner = Scope {
                nested: true,
                ..*scope
            };
            let pulled = pulled_select(body, &inner, depth + 1)?;
            Some((
                alias.aliasname.clone(),
                pulled.renamed(&string_names(&alias.colnames))?,
            ))
        }
        _ => None,
    }
}

/// The body of a CTE `inline_cte` inlines: not recursive, not
/// MATERIALIZED, read once (or NOT MATERIALIZED), a SELECT with no
/// volatile call anywhere in it.
pub(crate) fn inlined_cte(
    cte: &CommonTableExpr,
    refs: usize,
    recursive: bool,
) -> Option<&SelectStmt> {
    use pg_query::protobuf::CteMaterialize;
    let m = cte.ctematerialized;
    if recursive
        || cte.cterecursive
        || m == CteMaterialize::Always as i32
        || (m != CteMaterialize::Never as i32 && refs != 1)
    {
        return None;
    }
    let Some(N::SelectStmt(body)) = cte.ctequery.as_deref()?.node.as_ref() else {
        return None;
    };
    let whole = N::SelectStmt(body.clone());
    let volatile = whole.nodes().into_iter().any(|(n, _, _, _)| match n {
        pg_query::NodeRef::FuncCall(f) => volatile_call(f),
        _ => false,
    });
    (!volatile).then_some(&**body)
}

/// A call `contain_volatile_functions` finds: a volatile built-in, or a
/// user function (whose volatility is not known here).
pub(crate) fn volatile_call(f: &pg_query::protobuf::FuncCall) -> bool {
    crate::func_name(f).is_none_or(|name| {
        crate::correlated::volatile_builtin(&name, f.args.len())
            || crate::correlated::user_function_named(&name)
    })
}

/// The subquery `sub` pulled up, or left a subquery that proves its rows
/// distinct. `None` for any other.
fn pulled_select(sub: &SelectStmt, scope: &Scope<'_>, depth: usize) -> Option<Pulled> {
    simple_select(sub, scope, depth).or_else(|| distinct_select(sub, scope))
}

/// A subquery that stays one, with what it is distinct on
/// (`query_is_distinct_for`). A query that proves anything has a clause
/// `is_simple_subquery` refuses, so it is never pulled up.
fn distinct_select(sub: &SelectStmt, scope: &Scope<'_>) -> Option<Pulled> {
    let mut ctes: Vec<&CommonTableExpr> = scope.ctes.iter().map(|(c, _)| *c).collect();
    let own = sub.with_clause.as_ref();
    ctes.extend(
        own.iter()
            .flat_map(|w| &w.ctes)
            .filter_map(|c| match c.node.as_ref() {
                Some(N::CommonTableExpr(c)) => Some(&**c),
                _ => None,
            }),
    );
    let item = derived(sub.clone());
    let columns = crate::optype::from_item_columns(&item, &ctes, scope.lookup)?;
    let types = output_types(sub, columns.len(), &ctes, scope.lookup)
        .unwrap_or_else(|| columns.iter().map(|c| c.pg_type.clone()).collect());
    let mut from = sub.from_clause.clone();
    let inner = from_columns::of_from(&mut from, &ctes, scope.lookup);
    let proofs = distinct_query::proofs(sub, columns.len(), inner.as_deref());
    if proofs.is_empty() {
        return None;
    }
    // Two columns are equal under an ON's collation only as they are under
    // the subquery's when both are deterministic
    // (`collations_agree_on_equality`); which collation each has is not
    // told here, so with a nondeterministic one about none is compared.
    let nondeterministic = crate::collation::user_collations()
        .iter()
        .any(|c| !c.deterministic);
    Some(Pulled::Distinct {
        shown: columns
            .iter()
            .enumerate()
            .map(|(i, c)| (c.name.clone(), Some(i)))
            .collect(),
        types: types
            .into_iter()
            .map(|t| {
                if nondeterministic && crate::collation::collatable(&t) {
                    String::new()
                } else {
                    t
                }
            })
            .collect(),
        proofs,
    })
}

/// A set operation's `width` column types: its arms' common ones, empty
/// where there is none or it cannot be told. `None` for any other query.
fn output_types(
    sub: &SelectStmt,
    width: usize,
    ctes: &[&CommonTableExpr],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<Vec<String>> {
    if sub.op == pg_query::protobuf::SetOperation::SetopNone as i32 {
        return None;
    }
    let arm = |arm: &SelectStmt| -> Option<Vec<String>> {
        let types = output_types(arm, width, ctes, lookup).or_else(|| {
            let columns = crate::optype::from_item_columns(&derived(arm.clone()), ctes, lookup)?;
            Some(columns.into_iter().map(|c| c.pg_type).collect())
        })?;
        (types.len() == width).then_some(types)
    };
    let (l, r) = (arm(sub.larg.as_deref()?)?, arm(sub.rarg.as_deref()?)?);
    Some(
        l.iter()
            .zip(&r)
            .map(|(l, r)| {
                if l.is_empty() || r.is_empty() {
                    String::new()
                } else {
                    crate::optype::select_common(l, r).unwrap_or_default()
                }
            })
            .collect(),
    )
}

/// `sub` as a FROM item.
fn derived(sub: SelectStmt) -> Node {
    Node {
        node: Some(N::RangeSubselect(Box::new(
            pg_query::protobuf::RangeSubselect {
                lateral: false,
                subquery: Some(Box::new(Node {
                    node: Some(N::SelectStmt(Box::new(sub))),
                })),
                alias: Some(pg_query::protobuf::Alias {
                    aliasname: "s".into(),
                    colnames: Vec::new(),
                }),
            },
        ))),
    }
}

/// The subquery `sub` pulled up (`is_simple_subquery`, then
/// `pull_up_simple_subquery`): a plain SELECT of one FROM item that pulls
/// up in turn, or of none, whose select list has no aggregate, window
/// function, set-returning or volatile call. `None` when it stays a
/// subquery.
fn simple_select(sub: &SelectStmt, scope: &Scope<'_>, depth: usize) -> Option<Pulled> {
    let plain = sub.op == pg_query::protobuf::SetOperation::SetopNone as i32
        && sub.with_clause.is_none()
        && sub.group_clause.is_empty()
        && sub.having_clause.is_none()
        && sub.distinct_clause.is_empty()
        && sub.limit_count.is_none()
        && sub.limit_offset.is_none()
        && sub.sort_clause.is_empty()
        && sub.window_clause.is_empty()
        && sub.locking_clause.is_empty()
        && sub.into_clause.is_none();
    if !plain {
        return None;
    }
    // A VALUES list of one row is a SELECT of it with no FROM
    // (`is_simple_values`, `pull_up_simple_values`).
    let mut items: Vec<(String, &Node)> = Vec::new();
    match sub.values_lists.as_slice() {
        [] => {
            for t in &sub.target_list {
                let Some(N::ResTarget(rt)) = t.node.as_ref() else {
                    return None;
                };
                items.push((rt.name.clone(), rt.val.as_deref()?));
            }
        }
        [row] => {
            let Some(N::List(row)) = row.node.as_ref() else {
                return None;
            };
            let names = (1..).map(|i| format!("column{i}"));
            items.extend(names.zip(&row.items));
        }
        _ => return None,
    }
    // A WHERE that folds to TRUE is none.
    let where_clause = sub.where_clause.as_deref().filter(|w| !folds_true(w));
    let mut targets = Vec::new();
    for (name, val) in items {
        // A sublink in the select list is left to the planner: its own
        // aggregates are not this level's.
        let refused = val
            .node
            .as_ref()?
            .nodes()
            .into_iter()
            .any(|(n, _, _, _)| match n {
                pg_query::NodeRef::SubLink(_) => true,
                pg_query::NodeRef::FuncCall(f) => {
                    f.over.is_some()
                        || crate::is_aggregate_call(f)
                        || crate::srf_place::is_srf(f)
                        || volatile_call(f)
                }
                _ => false,
            });
        if refused {
            return None;
        }
        targets.push((name, val));
    }
    match sub.from_clause.as_slice() {
        [] => {
            if where_clause.is_some() {
                return None;
            }
            let mut cols = Vec::new();
            for (name, val) in targets {
                if is_star(val) {
                    return None;
                }
                cols.push((output_name(&name, val), one_row_expr(val)));
            }
            Some(Pulled::OneRow(cols))
        }
        [item] => {
            let (refname, inner) = pulled_item(item, scope, depth)?;
            let inner_names = inner.names();
            // Each output: the inner column it reads, by position, when it
            // reads one bare.
            let mut outputs: Vec<(String, Option<usize>)> = Vec::new();
            for (name, val) in targets {
                if let Some(N::ColumnRef(c)) = val.node.as_ref() {
                    let p = parts(c)?;
                    let col = match p.as_slice() {
                        [None] => None,
                        [Some(q), None] if *q == refname => None,
                        [Some(col)] => Some(*col),
                        [Some(q), Some(col)] if *q == refname => Some(*col),
                        _ => return None,
                    };
                    match col {
                        // `*`: every inner column, in order.
                        None => outputs.extend(
                            inner_names
                                .iter()
                                .cloned()
                                .zip(0..)
                                .map(|(n, i)| (n, Some(i))),
                        ),
                        Some(col) => {
                            let i = inner_names.iter().position(|n| n == col)?;
                            outputs.push((output_name(&name, val), Some(i)));
                        }
                    }
                    continue;
                }
                outputs.push((output_name(&name, val), None));
            }
            match inner {
                Pulled::OneRow(cols) => {
                    if where_clause.is_some() {
                        return None;
                    }
                    Some(Pulled::OneRow(
                        outputs
                            .into_iter()
                            .map(|(n, i)| (n, i.and_then(|i| cols[i].1.clone())))
                            .collect(),
                    ))
                }
                // Its WHERE restricts the subquery under it, which
                // `rel_is_distinct_for` does not consider.
                Pulled::Distinct {
                    shown,
                    types,
                    proofs,
                } => Some(Pulled::Distinct {
                    shown: outputs
                        .into_iter()
                        .map(|(n, i)| (n, i.and_then(|i| shown[i].1)))
                        .collect(),
                    types,
                    proofs,
                }),
                Pulled::Table {
                    def,
                    shown,
                    mut restricted,
                } => {
                    if let Some(w) = where_clause {
                        let mut conjuncts = Vec::new();
                        and_conjuncts(w, &mut conjuncts);
                        for c in conjuncts {
                            let Some(base) = restricted_column(c, &refname, &shown, &def) else {
                                continue;
                            };
                            if !restricted.contains(&base) {
                                restricted.push(base);
                            }
                        }
                    }
                    let shown_out = outputs
                        .into_iter()
                        .map(|(n, i)| (n, i.and_then(|i| shown[i].1.clone())))
                        .collect();
                    Some(Pulled::Table {
                        def,
                        shown: shown_out,
                        restricted,
                    })
                }
            }
        }
        _ => None,
    }
}

fn is_star(n: &Node) -> bool {
    matches!(n.node.as_ref(), Some(N::ColumnRef(c))
        if c.fields.iter().any(|f| matches!(f.node, Some(N::AStar(_)))))
}

/// The name a select-list item shows: its alias, else the name
/// `FigureColname` gives it.
pub(crate) fn output_name(alias: &str, val: &Node) -> String {
    if !alias.is_empty() {
        return alias.to_string();
    }
    fn figure(n: &Node) -> Option<String> {
        match n.node.as_ref()? {
            N::ColumnRef(c) => match c.fields.last()?.node.as_ref()? {
                N::String(s) => Some(s.sval.clone()),
                _ => None,
            },
            N::FuncCall(f) => match f.funcname.last()?.node.as_ref()? {
                N::String(s) => Some(s.sval.clone()),
                _ => None,
            },
            N::TypeCast(tc) => figure(tc.arg.as_deref()?).or_else(|| {
                tc.type_name
                    .as_ref()
                    .and_then(|t| t.names.last())
                    .and_then(|n| match n.node.as_ref()? {
                        N::String(s) => Some(s.sval.clone()),
                        _ => None,
                    })
            }),
            N::CaseExpr(_) => Some("case".into()),
            _ => None,
        }
    }
    figure(val).unwrap_or_else(|| "?column?".into())
}

/// A one-row subquery's column as the query around it reads it: its
/// expression, which reads nothing and (`simple_select`) is not volatile,
/// an untyped literal being `text` (`resolveTargetListUnknowns`). `None`
/// for one that reads a column or a parameter.
fn one_row_expr(n: &Node) -> Option<Node> {
    use pg_query::protobuf::a_const::Val;
    if let Some(N::AConst(c)) = n.node.as_ref() {
        if c.isnull || matches!(c.val, Some(Val::Sval(_))) {
            return Some(Node {
                node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                    arg: Some(Box::new(n.clone())),
                    type_name: Some(pg_query::protobuf::TypeName {
                        names: vec![Node {
                            node: Some(N::String(pg_query::protobuf::String {
                                sval: "text".into(),
                            })),
                        }],
                        typemod: -1,
                        location: -1,
                        ..Default::default()
                    }),
                    location: -1,
                }))),
            });
        }
        return Some(n.clone());
    }
    let reads = |n: &N| {
        matches!(n, N::ColumnRef(_) | N::ParamRef(_))
            || n.nodes().into_iter().any(|(r, _, _, _)| {
                matches!(
                    r,
                    pg_query::NodeRef::ColumnRef(_) | pg_query::NodeRef::ParamRef(_)
                )
            })
    };
    (!reads(n.node.as_ref()?)).then(|| n.clone())
}

/// Whether a qual folds to TRUE (`eval_const_expressions`), as no qual at
/// all.
fn folds_true(n: &Node) -> bool {
    let mut n = n.clone();
    const_quals::fold_calls(&mut n).is_ok()
        && matches!(
            const_quals::simplify_where(&n),
            Ok(const_quals::Simplified::Constant(
                const_quals::ConstQual::True
            ))
        )
}

/// The table column a pulled-up WHERE conjunct `col = constant` fixes:
/// `col` one of the inner relation's columns (`refname`, `shown`) that is
/// a column of the table, the constant of its type or of one its B-tree
/// operator family compares across.
fn restricted_column(
    c: &Node,
    refname: &str,
    shown: &[(String, Option<String>)],
    def: &TableDef,
) -> Option<String> {
    let N::AExpr(e) = c.node.as_ref()? else {
        return None;
    };
    if e.kind != pg_query::protobuf::AExprKind::AexprOp as i32 || !is_equals(&e.name) {
        return None;
    }
    let (l, r) = (e.lexpr.as_deref()?, e.rexpr.as_deref()?);
    for (col, other) in [(l, r), (r, l)] {
        let Some(N::ColumnRef(cr)) = col.node.as_ref() else {
            continue;
        };
        let name = match parts(cr)?.as_slice() {
            [Some(n)] => *n,
            [Some(q), Some(n)] if *q == refname => *n,
            _ => continue,
        };
        let base = shown.iter().find(|(n, _)| n == name)?.1.clone()?;
        let t = constant_type(other)?;
        return compatible(&t, &column(def, &base)?.pg_type).then_some(base);
    }
    None
}

/// The type of a constant: a literal (`unknown` for a quoted one), or a
/// cast of one.
fn constant_type(n: &Node) -> Option<String> {
    match n.node.as_ref()? {
        N::AConst(c) => literal_type(c),
        N::TypeCast(tc) if matches!(tc.arg.as_deref()?.node.as_ref(), Some(N::AConst(_))) => {
            constant_type(tc.arg.as_deref()?)?;
            let t = type_name_of(tc.type_name.as_ref()?);
            (!t.ends_with("[]")).then_some(t)
        }
        _ => None,
    }
}

fn literal_type(c: &pg_query::protobuf::AConst) -> Option<String> {
    use pg_query::protobuf::a_const::Val;
    if c.isnull {
        return None;
    }
    match c.val.as_ref()? {
        Val::Ival(_) => Some("int4".into()),
        Val::Fval(f) if f.fval.bytes().all(|b| b.is_ascii_digit()) => Some(
            if f.fval.parse::<i64>().is_ok() {
                "int8"
            } else {
                "numeric"
            }
            .into(),
        ),
        Val::Fval(_) => Some("numeric".into()),
        Val::Sval(_) => Some("unknown".into()),
        _ => None,
    }
}

/// A LEFT or FULL join's `SpecialJoinInfo`, as much of it as join removal
/// reads: the fewest relations of each side the join must have below it
/// (`min_lefthand`, `min_righthand`). A RIGHT join is the LEFT join of its
/// sides swapped.
#[derive(Debug, Clone, PartialEq)]
struct OuterJoin {
    full: bool,
    min_left: Vec<String>,
    min_right: Vec<String>,
    /// Whether its ON is strict for a relation of its outer side.
    lhs_strict: bool,
}

/// `make_outerjoininfo` for each join of `s`'s FROM, by its place in
/// [`collect_joins`]' order, built as `deconstruct_jointree` builds them:
/// bottom up, each seeing the outer joins built before it
/// (`join_info_list`). `None` for an inner join, and for an outer join
/// whose ON reads a column this cannot place, or that a join this cannot
/// tell overlaps. `written` is the FROM's joins as written, whose kind
/// says what a sublink in an ON may read. The PlaceHolderVars of a
/// pulled-up subquery's expressions, which can widen a minimum side, are
/// not modelled.
fn outer_join_infos(
    s: &SelectStmt,
    written: &[&JoinExpr],
    ctes: &[&CommonTableExpr],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Vec<Option<OuterJoin>> {
    let mut walk = InfoWalk {
        written,
        ctes,
        lookup,
        built: Vec::new(),
        out: Vec::new(),
    };
    for item in &s.from_clause {
        walk.item(item);
    }
    walk.out
}

struct InfoWalk<'a> {
    written: &'a [&'a JoinExpr],
    ctes: &'a [&'a CommonTableExpr],
    lookup: &'a dyn Fn(&str) -> Option<TableDef>,
    /// The outer joins built so far, each with its sides' relations.
    built: Vec<(Vec<String>, Vec<String>, Option<OuterJoin>)>,
    out: Vec<Option<OuterJoin>>,
}

fn overlaps(a: &[String], b: &[String]) -> bool {
    a.iter().any(|x| b.contains(x))
}

fn add_all(to: &mut Vec<String>, from: &[String]) {
    for r in from {
        if !to.contains(r) {
            to.push(r.clone());
        }
    }
}

impl InfoWalk<'_> {
    /// Builds the joins of `n`, returning its relations an inner join
    /// joins below its top (`inner_join_rels`).
    fn item(&mut self, n: &Node) -> Vec<String> {
        let Some(N::JoinExpr(j)) = n.node.as_ref() else {
            return Vec::new();
        };
        let index = self.out.len();
        self.out.push(None);
        let (Some(l), Some(r)) = (j.larg.as_deref(), j.rarg.as_deref()) else {
            return Vec::new();
        };
        let mut inner_join_rels = self.item(l);
        add_all(&mut inner_join_rels, &self.item(r));
        let kind = JoinType::try_from(j.jointype).ok();
        let (outer, inner) = match kind {
            Some(JoinType::JoinLeft | JoinType::JoinFull) => (l, r),
            Some(JoinType::JoinRight) => (r, l),
            _ => {
                let mut all = Vec::new();
                joins::subtree_aliases(n, &mut all);
                return all;
            }
        };
        let mut left = Vec::new();
        joins::subtree_aliases(outer, &mut left);
        let mut right = Vec::new();
        joins::subtree_aliases(inner, &mut right);
        let info = if kind == Some(JoinType::JoinFull) {
            Some(OuterJoin {
                full: true,
                min_left: left.clone(),
                min_right: right.clone(),
                lhs_strict: false,
            })
        } else {
            self.make_outerjoininfo(j, index, outer, inner, &left, &right, &inner_join_rels)
        };
        self.built.push((left, right, info.clone()));
        self.out[index] = info;
        inner_join_rels
    }

    /// `make_outerjoininfo` for the LEFT join `j` of `outer` to `inner`,
    /// whose relations are `left` and `right`.
    #[allow(clippy::too_many_arguments)]
    fn make_outerjoininfo(
        &self,
        j: &JoinExpr,
        index: usize,
        outer: &Node,
        inner: &Node,
        left: &[String],
        right: &[String],
        inner_join_rels: &[String],
    ) -> Option<OuterJoin> {
        let all = [left, right].concat();
        let shown_of =
            |side: &Node| from_columns::of_item(&mut side.clone(), self.ctes, self.lookup);
        let (outer_shown, inner_shown) = (shown_of(outer), shown_of(inner));
        // The relation a column of `shown` by that name is of.
        let source = |shown: &[from_columns::Shown], name: &str| {
            let (rel, _) = from_columns::named(shown, name)?.source.clone()?;
            all.contains(&rel).then_some(rel)
        };
        let both: Option<Vec<from_columns::Shown>> = outer_shown
            .clone()
            .zip(inner_shown.clone())
            .map(|(o, i)| [o, i].concat());
        let owner = |name: &str| source(both.as_deref()?, name);
        // `pull_varnos` of the ON, and of the equalities a USING makes.
        let mut clause: Vec<String> = Vec::new();
        let mut strict: Vec<String> = Vec::new();
        for u in string_names(&j.using_clause) {
            for shown in [&outer_shown, &inner_shown] {
                let rel = source(shown.as_deref()?, &u)?;
                add_all(&mut clause, std::slice::from_ref(&rel));
                add_all(&mut strict, &[rel]);
            }
        }
        if let Some(q) = j.quals.as_deref() {
            let refs = nonnullable::column_refs(q)
                .into_iter()
                .chain(nonnullable::escaping_refs(q));
            for c in refs {
                let rel = match parts(&c)?.as_slice() {
                    [.., Some(q), _] => q.to_string(),
                    [Some(name)] => {
                        owner(name).or_else(|| all.iter().find(|r| r == name).cloned())?
                    }
                    _ => return None,
                };
                if !all.contains(&rel) {
                    return None;
                }
                add_all(&mut clause, &[rel]);
            }
            // `find_nonnullable_rels` of the ON.
            let item = Node {
                node: Some(N::JoinExpr(Box::new(j.clone()))),
            };
            let type_of =
                |n: &Node| optype::type_in_from(std::slice::from_ref(&item), n, self.lookup);
            let reach = self
                .written
                .get(index)
                .and_then(|w| joins::on_sublink_reach(w));
            let mut conjuncts = Vec::new();
            and_conjuncts(q, &mut conjuncts);
            for c in conjuncts {
                let proven =
                    nonnullable::strict_aliases(c, &owner, &type_of, self.lookup, reach.as_deref());
                add_all(&mut strict, &proven);
            }
        }
        let mut min_left: Vec<String> = left
            .iter()
            .filter(|r| clause.contains(r))
            .cloned()
            .collect();
        let mut min_right: Vec<String> = right
            .iter()
            .filter(|r| clause.contains(r) || inner_join_rels.contains(r))
            .cloned()
            .collect();
        for (syn_left, syn_right, other) in &self.built {
            let touches = overlaps(left, syn_left)
                || overlaps(left, syn_right)
                || overlaps(right, syn_left)
                || overlaps(right, syn_right);
            let Some(other) = other else {
                if touches {
                    return None;
                }
                continue;
            };
            let syn = [syn_left.as_slice(), syn_right].concat();
            // A FULL join is a barrier: a side it overlaps takes it whole.
            if other.full {
                if overlaps(left, syn_left) || overlaps(left, syn_right) {
                    add_all(&mut min_left, &syn);
                }
                if overlaps(right, syn_left) || overlaps(right, syn_right) {
                    add_all(&mut min_right, &syn);
                }
                continue;
            }
            // A lower outer join in the outer side whose nullable side the
            // ON reads, not strictly, keeps its place below this one.
            if overlaps(left, syn_right)
                && overlaps(&clause, syn_right)
                && !overlaps(&strict, &other.min_right)
            {
                add_all(&mut min_left, &syn);
            }
            // One in the inner side this join cannot commute with.
            if overlaps(right, syn_right)
                && (overlaps(&clause, syn_right)
                    || !overlaps(&clause, &other.min_left)
                    || !other.lhs_strict)
            {
                add_all(&mut min_right, &syn);
            }
        }
        if min_left.is_empty() {
            min_left = left.to_vec();
        }
        if min_right.is_empty() {
            min_right = right.to_vec();
        }
        Some(OuterJoin {
            full: false,
            min_left,
            min_right,
            lhs_strict: overlaps(&strict, left),
        })
    }
}

/// What [`removable`] finds of a join.
struct Removable {
    /// The inner relation's name in the query.
    inner: String,
    /// The inner table; empty when its inner side is not one.
    table: String,
    /// The table's columns the ON fixes ([`JoinRemoval::fixed`]).
    fixed: Vec<String>,
    /// What the ON reads of the outer side ([`removed_reads`]).
    reads: Vec<(String, String)>,
    proof: Proof,
    /// The select list without the inner side, when it read it
    /// ([`read_one_row`]).
    targets: Option<Vec<Node>>,
}

impl Removable {
    /// A join to one row: its ON leaves nothing read.
    fn one_row(inner: &str, targets: Option<Vec<Node>>) -> Self {
        Removable {
            inner: inner.to_string(),
            table: String::new(),
            fixed: Vec::new(),
            reads: Vec::new(),
            proof: Proof::OneRow,
            targets,
        }
    }
}

/// Whether `j`, the `index`-th of `joins`, is a LEFT JOIN (or a RIGHT
/// one, its sides swapped) that is removable: as its [`Proof`] says, and
/// by an index if its table is unique on `fixed`.
/// `merged_reads_both` when the join was written FULL: its USING columns
/// then read the inner side too.
fn removable(
    s: &SelectStmt,
    joins: &[&JoinExpr],
    index: usize,
    j: &JoinExpr,
    merged_reads_both: bool,
    ctes: &[(&CommonTableExpr, usize)],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<Removable> {
    if j.is_natural || j.alias.is_some() || j.join_using_alias.is_some() {
        return None;
    }
    let (larg, rarg) = sides(j)?;
    let inner_left = j.jointype == JoinType::JoinRight as i32;
    let scope = Scope {
        ctes,
        recursive: s.with_clause.as_ref().is_some_and(|w| w.recursive),
        nested: false,
        lookup,
    };
    let (refname, pulled) = pulled_item(rarg, &scope, 0)?;
    let def = pulled.relation(&refname);
    let cte_names: Vec<String> = ctes.iter().map(|(c, _)| c.ctename.clone()).collect();
    let using = string_names(&j.using_clause);
    // Another join's USING or NATURAL can read the inner table's columns
    // by name.
    for (i, other) in joins.iter().enumerate() {
        if i == index {
            continue;
        }
        if other.is_natural
            || string_names(&other.using_clause)
                .iter()
                .any(|u| has_column(&def, u) && !using.contains(u))
        {
            return None;
        }
    }
    // Nothing outside the join's ON may read the inner relation
    // (`attr_needed` within the join). The CTE it reads is its own scope.
    let mut probe = s.clone();
    let mut seen = 0;
    for item in &mut probe.from_clause {
        if clear_quals(item, index, inner_left, &mut seen) {
            break;
        }
    }
    if let (Some(with), Some(N::RangeVar(rv))) = (probe.with_clause.as_mut(), rarg.node.as_ref()) {
        with.ctes.retain(
            |c| !matches!(c.node.as_ref(), Some(N::CommonTableExpr(c)) if c.ctename == rv.relname),
        );
    }
    // A table filtered below its join reads only its own columns, `*`
    // included (RP-1328).
    if let Some((plain, _)) = subquery_pullup::filtered_relations(&probe, lookup) {
        probe = plain;
    }
    let probe = N::SelectStmt(Box::new(probe));
    // A USING column the outer side's alone, unless the join was written
    // FULL: then it is `COALESCE` of both sides.
    let outer_using: &[String] = if merged_reads_both { &[] } else { &using };
    // A subquery's own column is never the inner relation's (RP-1339).
    let read_by = |n: &N| {
        let own = subquery_own_refs(n, ctes, lookup);
        n.nodes().into_iter().any(|(r, _, _, _)| match r {
            pg_query::NodeRef::ColumnRef(c) => {
                !own.contains(&std::ptr::from_ref(c)) && may_read(c, &refname, &def, outer_using)
            }
            _ => false,
        })
    };
    // A column its ON names that a one-row or derived inner side does not
    // show is the statement's error (42703), which planning it without
    // the join would not raise. A table's may be a system column.
    if !matches!(pulled, Pulled::Table { .. })
        && j.quals
            .as_deref()
            .and_then(|q| q.node.as_ref())
            .is_some_and(|q| {
                q.nodes().into_iter().any(|(r, _, _, _)| match r {
                    pg_query::NodeRef::ColumnRef(c) => matches!(
                        parts(c).as_deref(),
                        Some([Some(q), Some(col)]) if *q == refname && !has_column(&def, col)
                    ),
                    _ => false,
                })
            })
    {
        return None;
    }
    if read_by(&probe) {
        let Pulled::OneRow(cols) = &pulled else {
            return None;
        };
        let targets = read_one_row(s, j, &refname, cols)?;
        let N::SelectStmt(mut rest) = probe else {
            return None;
        };
        rest.target_list = targets.clone();
        return (!read_by(&N::SelectStmt(rest)))
            .then(|| Removable::one_row(&refname, Some(targets)));
    }
    let (base, shown, restricted) = match pulled {
        // `remove_useless_result_rtes`: nothing reads a row that is always
        // there, so the join returns each outer row once.
        Pulled::OneRow(_) => return Some(Removable::one_row(&refname, None)),
        Pulled::Table {
            def,
            shown,
            restricted,
        } => (Base::Table(def), shown, restricted),
        // The subquery's columns, numbered, stand for a table's.
        Pulled::Distinct {
            shown,
            types,
            proofs,
        } => {
            let columns = types
                .iter()
                .enumerate()
                .map(|(i, t)| secantus_pgcatalog::Column::new(&i.to_string(), t, false))
                .collect();
            let shown = shown
                .into_iter()
                .map(|(n, at)| (n, at.map(|at| at.to_string())))
                .collect();
            let def = Box::new(TableDef::new(&refname, columns));
            (Base::Subquery(def, proofs), shown, Vec::new())
        }
    };
    let (Base::Table(base_def) | Base::Subquery(base_def, _)) = &base;
    // The table's column an inner column the query reads is, and its type.
    let base_column = |inner: &str| -> Option<&Column> {
        let b = shown.iter().find(|(n, _)| n == inner)?.1.as_deref()?;
        column(base_def, b)
    };
    let mut outer = Vec::new();
    let outer_complete = outer_rels(larg, &cte_names, lookup, &mut outer).is_some();
    let cte_exprs: Vec<&CommonTableExpr> = ctes.iter().map(|(c, _)| *c).collect();
    let outer_shown = from_columns::of_item(&mut larg.clone(), &cte_exprs, lookup);
    let mut fixed: Vec<String> = restricted;
    for u in &using {
        let Some(inner) = base_column(u) else {
            continue;
        };
        // The outer side's one column of that name, a join's merged one
        // included.
        let outer_type = outer_shown
            .as_deref()
            .and_then(|o| from_columns::named(o, u));
        if outer_type.is_some_and(|o| compatible(&o.pg_type, &inner.pg_type))
            && !fixed.contains(&inner.name)
        {
            fixed.push(inner.name.clone());
        }
    }
    let mut conjuncts = Vec::new();
    if let Some(q) = j.quals.as_deref() {
        and_conjuncts(q, &mut conjuncts);
    }
    for c in conjuncts {
        let Some(N::AExpr(e)) = c.node.as_ref() else {
            continue;
        };
        if e.kind != pg_query::protobuf::AExprKind::AexprOp as i32 || !is_equals(&e.name) {
            continue;
        }
        let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) else {
            continue;
        };
        for (inner, other) in [(l, r), (r, l)] {
            let Some(col) = inner_column(inner, &refname, &def, &outer, outer_complete) else {
                continue;
            };
            let side = Side {
                refname: &refname,
                def: &def,
                outer: &outer,
                outer_complete,
                larg,
                lookup,
            };
            // An equality to a constant restricts the inner side alone: it
            // is no join clause, and only a table's uniqueness takes it.
            let joins = matches!(base, Base::Table(_))
                || other.node.as_ref().is_some_and(|n| {
                    n.nodes()
                        .iter()
                        .any(|(r, _, _, _)| matches!(r, pg_query::NodeRef::ColumnRef(_)))
                        || matches!(n, N::ColumnRef(_))
                });
            if !joins {
                break;
            }
            if let (Some(t), Some(b)) = (other_type(other, &side), base_column(&col.name)) {
                if compatible(&t, &b.pg_type) && !fixed.contains(&b.name) {
                    fixed.push(b.name.clone());
                }
            }
            break;
        }
    }
    let (table, proof) = match &base {
        Base::Table(_) if fixed.is_empty() => return None,
        Base::Table(def) => (def.name.clone(), Proof::Index),
        Base::Subquery(_, proofs) => {
            let distinct = proofs
                .iter()
                .any(|p| p.iter().all(|at| fixed.contains(&at.to_string())));
            if !distinct {
                return None;
            }
            (String::new(), Proof::Distinct)
        }
    };
    let mut reads = outer_reads(j, &using, &refname, &def, &outer, outer_complete);
    // A merged column of the outer side's is the column it reads.
    for u in &using {
        let source = outer_shown
            .as_deref()
            .and_then(|o| from_columns::named(o, u))
            .and_then(|c| c.source.clone());
        if let Some(source) = source.filter(|s| !reads.contains(s)) {
            reads.push(source);
        }
    }
    Some(Removable {
        inner: refname,
        table,
        fixed,
        reads,
        proof,
        targets: None,
    })
}

/// What a join's inner side is once pulled up: a table, or a subquery (its
/// columns named by position) and the sets of them it is distinct on.
enum Base {
    Table(Box<TableDef>),
    Subquery(Box<TableDef>, Vec<Vec<usize>>),
}

/// The select list of `s` with the columns of `j`'s one-row inner side
/// `refname` as their constants, when `j` is ON TRUE: then it is an inner
/// join to a row that is always there, and `remove_result_refs` evaluates
/// them at the outer side. `None` when its ON does not fold to TRUE, or
/// where a constant would not plan as the PlaceHolderVar it is: under
/// anything but a plain SELECT whose whole FROM is `j`, in a window or
/// ordered call, or for an ORDER BY item that names such a column. (A reference
/// anywhere else is left for the caller to find.)
fn read_one_row(
    s: &SelectStmt,
    j: &JoinExpr,
    refname: &str,
    cols: &[(String, Option<Node>)],
) -> Option<Vec<Node>> {
    let [from] = s.from_clause.as_slice() else {
        return None;
    };
    // `j` is the whole FROM, so nothing above it reads the PlaceHolderVar.
    let whole = matches!(from.node.as_ref(), Some(N::JoinExpr(top)) if **top == *j);
    if !whole
        || !j.using_clause.is_empty()
        || !s.group_clause.is_empty()
        || !s.distinct_clause.is_empty()
        || !s.window_clause.is_empty()
        || s.having_clause.is_some()
        || distinct_query::has_aggregate(s)
    {
        return None;
    }
    // Whether each reference to the inner side was a constant column.
    let substitute = |n: &mut Node| -> Option<bool> {
        let (mut ok, mut changed) = (true, false);
        walk_expr(n, &mut |x| {
            let Some(N::ColumnRef(c)) = x.node.as_ref() else {
                return Ok(());
            };
            let name = match parts(c).as_deref() {
                Some([Some(q), Some(name)]) if *q == refname => name.to_string(),
                Some([Some(name)]) if cols.iter().any(|(n, _)| n == name) => name.to_string(),
                _ => return Ok(()),
            };
            let mut hits = cols.iter().filter(|(n, _)| *n == name);
            match (hits.next(), hits.next()) {
                (Some((_, Some(constant))), None) => {
                    *x = constant.clone();
                    changed = true;
                }
                _ => ok = false,
            }
            Ok(())
        })
        .ok()?;
        ok.then_some(changed)
    };
    let mut on = j.quals.as_deref()?.clone();
    substitute(&mut on)?;
    if !folds_true(&on) {
        return None;
    }
    let mut targets = Vec::new();
    // The output columns that read it, by position and name.
    let mut read: Vec<(usize, String)> = Vec::new();
    for t in &s.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_ref() else {
            return None;
        };
        let val = rt.val.as_deref()?;
        // `s.*` is its columns.
        if from_columns::star_of(val) == Some(Some(refname)) {
            for (name, constant) in cols {
                read.push((targets.len() + 1, name.clone()));
                targets.push(target(name, constant.clone()?));
            }
            continue;
        }
        let mut val = val.clone();
        let name = output_name(&rt.name, &val);
        if !substitute(&mut val)? {
            targets.push(t.clone());
            continue;
        }
        let ordered = val.node.as_ref()?.nodes().iter().any(|(n, _, _, _)| {
            matches!(n, pg_query::NodeRef::FuncCall(f)
                if f.over.is_some() || !f.agg_order.is_empty() || crate::srf_place::is_srf(f))
        });
        if ordered {
            return None;
        }
        read.push((targets.len() + 1, name.clone()));
        targets.push(target(&name, val));
    }
    // A star of another relation moves the positions after it.
    let moved = targets.iter().any(|t| {
        matches!(t.node.as_ref(), Some(N::ResTarget(rt))
            if rt.val.as_deref().and_then(from_columns::star_of).is_some())
    });
    for item in &s.sort_clause {
        let Some(N::SortBy(sb)) = item.node.as_ref() else {
            return None;
        };
        let key = sb.node.as_deref()?;
        let named = from_columns::bare_name(key);
        let position = match key.node.as_ref()? {
            N::AConst(c) => match c.val.as_ref()? {
                pg_query::protobuf::a_const::Val::Ival(i) => usize::try_from(i.ival).ok(),
                _ => return None,
            },
            _ => None,
        };
        if (moved && position.is_some())
            || read
                .iter()
                .any(|(at, name)| Some(*at) == position || named == Some(name))
        {
            return None;
        }
    }
    Some(targets)
}

/// A select-list item named `name`.
fn target(name: &str, val: Node) -> Node {
    Node {
        node: Some(N::ResTarget(Box::new(pg_query::protobuf::ResTarget {
            name: name.into(),
            val: Some(Box::new(val)),
            location: -1,
            ..Default::default()
        }))),
    }
}

/// What the ON of `j`, whose inner side is `refname`, reads of its outer
/// side: each a relation's name and a column of it, a whole row all of
/// them. A conjunct over the outer side alone counts too: it is evaluated
/// at the join, so its columns are carried there
/// (`distribute_qual_to_rels`). A bare name inside a subquery may be the
/// subquery's own and is not taken.
fn outer_reads(
    j: &JoinExpr,
    using: &[String],
    refname: &str,
    def: &TableDef,
    outer: &[Rel],
    outer_complete: bool,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut add = |rel: &str, col: &str| {
        if !out.iter().any(|(r, c)| r == rel && c == col) {
            out.push((rel.to_string(), col.to_string()));
        }
    };
    // The one outer relation a bare name is a column of.
    let owner = |name: &str| {
        let mut hits = outer.iter().filter(|r| has_column(&r.def, name));
        match (hits.next(), hits.next()) {
            (Some(r), None) if outer_complete => Some(r),
            _ => None,
        }
    };
    for u in using {
        if let Some(r) = owner(u) {
            add(&r.refname, u);
        }
    }
    let Some(quals) = j.quals.as_deref().and_then(|q| q.node.as_ref()) else {
        return out;
    };
    let nodes = quals.nodes();
    let in_subquery: Vec<i32> = nodes
        .iter()
        .filter_map(|(n, _, _, _)| match n {
            pg_query::NodeRef::SubLink(s) => s.subselect.as_deref()?.node.as_ref(),
            _ => None,
        })
        .flat_map(|sub| sub.nodes())
        .filter_map(|(n, _, _, _)| match n {
            pg_query::NodeRef::ColumnRef(c) => Some(c.location),
            _ => None,
        })
        .collect();
    for (n, _, _, _) in &nodes {
        let pg_query::NodeRef::ColumnRef(c) = n else {
            continue;
        };
        let Some(parts) = parts(c) else {
            continue;
        };
        let whole = |add: &mut dyn FnMut(&str, &str), q: &str| {
            if let Some(r) = outer.iter().find(|r| r.refname == q) {
                for col in &r.def.columns {
                    add(&r.refname, &col.name);
                }
            }
        };
        match parts.as_slice() {
            [.., Some(q), Some(col)] if *q != refname => add(q, col),
            [.., Some(q), None] => whole(&mut add, q),
            [Some(name)] if !in_subquery.contains(&c.location) => match owner(name) {
                Some(r) => add(&r.refname, name),
                None if !has_column(def, name) => whole(&mut add, name),
                None => {}
            },
            _ => {}
        }
    }
    out
}

fn column<'a>(def: &'a TableDef, name: &str) -> Option<&'a Column> {
    def.columns.iter().find(|c| c.name == name)
}

fn has_column(def: &TableDef, name: &str) -> bool {
    column(def, name).is_some()
}

/// A column reference's name parts, `None` for a `*`; `None` overall for
/// a part of any other kind.
fn parts(c: &ColumnRef) -> Option<Vec<Option<&str>>> {
    c.fields
        .iter()
        .map(|f| match f.node.as_ref() {
            Some(N::String(s)) => Some(Some(s.sval.as_str())),
            Some(N::AStar(_)) => Some(None),
            _ => None,
        })
        .collect()
}

/// Whether a column reference may read the inner relation `refname`: a
/// `*`, its name (a whole-row reference), a name it qualifies, or a bare
/// name that is one of its columns -- other than a USING column of the
/// join, which is the outer side's.
fn may_read(c: &ColumnRef, refname: &str, def: &TableDef, using: &[String]) -> bool {
    let Some(parts) = parts(c) else {
        return true;
    };
    match parts.as_slice() {
        [None] => true,
        [Some(n)] => *n == refname || (has_column(def, n) && !using.iter().any(|u| u == n)),
        [.., q, _] => *q == Some(refname),
        [] => true,
    }
}

/// The column references in `root`'s subqueries (a sublink, a FROM
/// subquery, a CTE) that each resolve in that subquery's own FROM, by
/// address in `root`: `transformColumnRef` tries the innermost query level
/// first, so `e.a in (select a from s)` reads `s.a`, never the `a` of a
/// relation `root` joins (RP-1339). A reference in a subquery's own FROM
/// subquery or CTE, which cannot see that FROM, is left to its own, and
/// one this cannot resolve is left to the caller, which counts it as a
/// read: listing too few only ever keeps a join.
fn subquery_own_refs(
    root: &N,
    ctes: &[(&CommonTableExpr, usize)],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> std::collections::HashSet<*const ColumnRef> {
    let refs_in = |n: &N, out: &mut std::collections::HashSet<*const ColumnRef>| {
        for (r, _, _, _) in n.nodes() {
            if let pg_query::NodeRef::ColumnRef(c) = r {
                out.insert(std::ptr::from_ref(c));
            }
        }
    };
    let mut own = std::collections::HashSet::new();
    for (r, _, _, _) in root.nodes() {
        let Some(sub) = subquery(&r).and_then(|n| n.node.as_ref()) else {
            continue;
        };
        let N::SelectStmt(x) = sub else {
            continue;
        };
        let mut visible: Vec<&CommonTableExpr> = ctes.iter().map(|(c, _)| *c).collect();
        if let Some(with) = x.with_clause.as_ref() {
            visible.extend(with.ctes.iter().filter_map(|c| match c.node.as_ref() {
                Some(N::CommonTableExpr(c)) => Some(&**c),
                _ => None,
            }));
        }
        let mut names = Vec::new();
        let mut columns = Vec::new();
        for item in &x.from_clause {
            from_item_names(item, &mut names);
            if let Some(shown) = from_columns::of_item(&mut item.clone(), &visible, lookup) {
                columns.extend(shown.into_iter().map(|c| c.name));
            }
        }
        if names.is_empty() {
            continue;
        }
        let walked = sub.nodes();
        let mut hidden = std::collections::HashSet::new();
        for (r, _, _, _) in &walked {
            if let Some(inner) = subquery(r).and_then(|n| n.node.as_ref()) {
                if !matches!(r, pg_query::NodeRef::SubLink(_)) {
                    refs_in(inner, &mut hidden);
                }
            }
        }
        for (r, _, _, _) in walked {
            let pg_query::NodeRef::ColumnRef(c) = r else {
                continue;
            };
            let at = std::ptr::from_ref(c);
            if hidden.contains(&at) {
                continue;
            }
            let resolves = match parts(c).as_deref() {
                Some([None]) => !names.is_empty(),
                // A bare name that is no column of this level may be one
                // of a level outside, which is tried before any relation.
                Some([Some(n)]) => columns.iter().any(|c| c == n),
                Some([.., Some(q), _]) => names.iter().any(|m| m == q),
                _ => false,
            };
            if resolves {
                own.insert(at);
            }
        }
    }
    own
}

/// The query a sublink, a FROM subquery or a CTE holds.
fn subquery<'a>(r: &pg_query::NodeRef<'a>) -> Option<&'a Node> {
    match *r {
        pg_query::NodeRef::SubLink(l) => l.subselect.as_deref(),
        pg_query::NodeRef::RangeSubselect(rs) => rs.subquery.as_deref(),
        pg_query::NodeRef::CommonTableExpr(c) => c.ctequery.as_deref(),
        _ => None,
    }
}

/// The relation names a FROM item makes visible to its query's columns:
/// a table's or subquery's alias, a join's alias in place of its sides'.
fn from_item_names(n: &Node, out: &mut Vec<String>) {
    match n.node.as_ref() {
        Some(N::RangeVar(rv)) => out.push(shown_name(rv)),
        Some(N::RangeSubselect(rs)) => out.extend(rs.alias.iter().map(|a| a.aliasname.clone())),
        Some(N::RangeFunction(rf)) => out.extend(rf.alias.iter().map(|a| a.aliasname.clone())),
        Some(N::JoinExpr(j)) => match j.alias.as_ref() {
            Some(a) => out.push(a.aliasname.clone()),
            None => {
                for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                    from_item_names(side, out);
                }
            }
        },
        _ => {}
    }
}

fn and_conjuncts<'a>(n: &'a Node, out: &mut Vec<&'a Node>) {
    match n.node.as_ref() {
        Some(N::BoolExpr(b)) if b.boolop == pg_query::protobuf::BoolExprType::AndExpr as i32 => {
            for a in &b.args {
                and_conjuncts(a, out);
            }
        }
        _ => out.push(n),
    }
}

fn is_equals(names: &[Node]) -> bool {
    matches!(
        names,
        [n] if matches!(n.node.as_ref(), Some(N::String(s)) if s.sval == "=")
    )
}

/// The inner relation's column `n` is, when it is a bare reference to one.
fn inner_column<'a>(
    n: &Node,
    refname: &str,
    def: &'a TableDef,
    outer: &[Rel],
    outer_complete: bool,
) -> Option<&'a Column> {
    let Some(N::ColumnRef(c)) = n.node.as_ref() else {
        return None;
    };
    match parts(c)?.as_slice() {
        [Some(q), Some(col)] if *q == refname => column(def, col),
        [Some(col)] if outer_complete && !outer.iter().any(|r| has_column(&r.def, col)) => {
            column(def, col)
        }
        _ => None,
    }
}

/// What an equality's other operand is typed against: the inner relation
/// it must not read, and the join's outer side.
struct Side<'a> {
    refname: &'a str,
    def: &'a TableDef,
    outer: &'a [Rel],
    outer_complete: bool,
    larg: &'a Node,
    lookup: &'a dyn Fn(&str) -> Option<TableDef>,
}

/// The type of an equality's operand over the outer side or constants: a
/// column of the outer side, a literal (`unknown` for a quoted one, which
/// takes the other operand's type), or an expression over those, typed in
/// the outer side's scope. `None` for an operand that may read the inner
/// relation, holds a subquery or a volatile function (not mergejoinable,
/// `check_mergejoinable`), or is not typed here.
fn other_type(n: &Node, side: &Side<'_>) -> Option<String> {
    let (refname, def, outer, outer_complete) =
        (side.refname, side.def, side.outer, side.outer_complete);
    match n.node.as_ref()? {
        N::AConst(c) if !c.isnull => literal_type(c),
        N::TypeCast(tc)
            if matches!(
                tc.arg.as_deref().and_then(|a| a.node.as_ref()),
                Some(N::ColumnRef(_) | N::AConst(_))
            ) =>
        {
            other_type(tc.arg.as_deref()?, side)?;
            let t = type_name_of(tc.type_name.as_ref()?);
            (!t.ends_with("[]")).then_some(t)
        }
        N::ColumnRef(c) => {
            if may_read(c, refname, def, &[]) {
                return None;
            }
            match parts(c)?.as_slice() {
                [Some(q), Some(col)] => {
                    let rel = outer.iter().find(|r| r.refname == *q)?;
                    Some(column(&rel.def, col)?.pg_type.clone())
                }
                [Some(col)] if outer_complete => {
                    let mut hits = outer.iter().filter_map(|r| column(&r.def, col));
                    match (hits.next(), hits.next()) {
                        (Some(c), None) => Some(c.pg_type.clone()),
                        _ => None,
                    }
                }
                _ => None,
            }
        }
        N::AConst(_) => None,
        e => {
            let readable = e.nodes().into_iter().all(|(r, _, _, _)| match r {
                pg_query::NodeRef::ColumnRef(c) => !may_read(c, refname, def, &[]),
                pg_query::NodeRef::SubLink(_) => false,
                pg_query::NodeRef::FuncCall(f) => crate::func_name(f).is_some_and(|name| {
                    !crate::correlated::volatile_builtin(&name, f.args.len())
                        && !crate::correlated::user_function_named(&name)
                }),
                _ => true,
            });
            if !readable {
                return None;
            }
            let scope = SelectStmt {
                from_clause: vec![side.larg.clone()],
                ..Default::default()
            };
            crate::optype::type_in_select(&scope, n, side.lookup)
        }
    }
}

/// Whether an equality of a `other` operand with an inner column of type
/// `inner` is one of the inner column's B-tree operator family: the same
/// type, an untyped literal, a type of the same cross-type family, or one
/// the operator chosen (`oper`) coerces to the inner column's, which is
/// then compared as it is: an integer to `numeric`, and an integer or a
/// `numeric` to `float8`. (An inner `real` is compared as `float8` then,
/// by an operator of its own family, but that is `float84eq`.)
fn compatible(other: &str, inner: &str) -> bool {
    let family = |t: &str| match t {
        "int2" | "int4" | "int8" => 1,
        "float4" | "float8" => 2,
        "text" | "varchar" => 3,
        _ => 0,
    };
    let coerced = match inner {
        "numeric" => family(other) == 1,
        "float8" | "float4" => family(other) == 1 || other == "numeric",
        _ => false,
    };
    other == "unknown"
        || other == inner
        || (family(other) != 0 && family(other) == family(inner))
        || coerced
}

#[cfg(test)]
mod rp1060_join_removal {
    use super::*;

    /// Each candidate's inner table and fixed columns, and the query
    /// without it.
    fn removals(sql: &str) -> Vec<(String, Vec<String>, String)> {
        let lookup = |name: &str| -> Option<TableDef> {
            let cols: &[(&str, &str)] = match name {
                "e" => &[("a", "int4"), ("b", "text")],
                "k" => &[("a", "int4"), ("b", "text")],
                "h" => &[("a", "int8"), ("b", "text")],
                "n" => &[("a", "numeric"), ("b", "text")],
                "s" => &[("a", "int4"), ("c", "text")],
                _ => return None,
            };
            Some(TableDef::new(
                name,
                cols.iter()
                    .map(|(c, t)| secantus_pgcatalog::Column::new(c, t, false))
                    .collect(),
            ))
        };
        let tree = pg_query::parse(sql).unwrap();
        let q = tree.protobuf.stmts[0]
            .stmt
            .as_ref()
            .unwrap()
            .node
            .clone()
            .unwrap();
        candidates(&q, &lookup)
            .into_iter()
            .map(|c| {
                let text = Node {
                    node: Some(c.query),
                }
                .deparse()
                .unwrap();
                (c.table, c.fixed, text)
            })
            .collect()
    }

    fn one(table: &str, fixed: &[&str], sql: &str) -> Vec<(String, Vec<String>, String)> {
        vec![(
            table.to_string(),
            fixed.iter().map(|f| f.to_string()).collect(),
            sql.to_string(),
        )]
    }

    /// A LEFT JOIN read only in its own ON is a candidate, fixed on the
    /// columns that ON equates to the outer side or to a constant
    /// (`join_is_removable`, RP-1060).
    #[test]
    fn a_left_join_read_only_in_its_on_is_a_candidate() {
        let removed = "SELECT e.b FROM e";
        assert_eq!(
            removals("select e.b from e left join k on e.a = k.a"),
            one("k", &["a"], removed)
        );
        assert_eq!(
            removals("select e.b from e left join k on k.a = 3 and k.b = 'x'"),
            one("k", &["a", "b"], removed)
        );
        // Across integer widths, and over an outer expression.
        assert_eq!(
            removals("select e.b from e left join h on e.a = h.a"),
            one("h", &["a"], removed)
        );
        assert_eq!(
            removals("select e.b from e left join k on e.a + 1 = k.a"),
            one("k", &["a"], removed)
        );
        // An integer is cast to the inner numeric, whose index then serves
        // (PostgreSQL 15.20, RP-1106).
        assert_eq!(
            removals("select e.b from e left join n on e.a = n.a"),
            one("n", &["a"], removed)
        );
        // Its ON may read a system column of it.
        assert_eq!(
            removals("select e.b from e left join k on e.a = k.a and k.ctid is not null"),
            one("k", &["a"], removed)
        );
        assert_eq!(
            removals("select a from e left join k using (a)"),
            one("k", &["a"], "SELECT a FROM e")
        );
        assert_eq!(
            removals("select e.b from e left join k on e.a = k.a left join h on h.a = e.a").len(),
            2
        );
    }

    /// A join something above it reads, or whose equality is no use to a
    /// unique index, is not.
    #[test]
    fn a_left_join_read_above_or_unprovable_is_not() {
        for sql in [
            "select * from e left join k on e.a = k.a",
            "select e.b, k.b from e left join k on e.a = k.a",
            "select e.b from e left join k on e.a = k.a where k.b is null",
            "select e.b from e left join k on e.a = k.a order by k.b",
            "select count(k) from e left join k on e.a = k.a",
            "select e.b from e join k on e.a = k.a",
            "select e.b from e left join k on e.a < k.a",
            "select e.b from e left join k on k.a = e.a + k.a",
            "select e.b from e left join k on (random() * 10)::int = k.a",
            // A float8 equality casts the inner numeric.
            "select e.b from e left join n on e.a::float8 = n.a",
            "select e.b from e left join k on k.a = 3.5",
            "select e.b from e left join k on e.a = k.a for update",
        ] {
            assert_eq!(removals(sql), Vec::new(), "{sql}");
        }
    }

    /// The query's candidates with each one's `always`.
    fn always(sql: &str) -> Vec<bool> {
        let tree = pg_query::parse(sql).unwrap();
        let q = tree.protobuf.stmts[0]
            .stmt
            .as_ref()
            .unwrap()
            .node
            .clone()
            .unwrap();
        let lookup = |name: &str| -> Option<TableDef> {
            matches!(name, "e" | "k").then(|| {
                TableDef::new(
                    name,
                    vec![
                        secantus_pgcatalog::Column::new("a", "int4", false),
                        secantus_pgcatalog::Column::new("b", "text", false),
                    ],
                )
            })
        };
        candidates(&q, &lookup)
            .into_iter()
            .map(|c| c.proof == Proof::OneRow)
            .collect()
    }

    /// A view, an inlined CTE and a FROM subquery over one table are that
    /// table once pulled up, each column mapped to the table's own, and a
    /// WHERE's equality to a constant fixes its column (RP-1106).
    #[test]
    fn a_pulled_up_subquery_is_its_table() {
        crate::set_views(vec![
            ("kv".into(), "SELECT * FROM k".into()),
            ("kw".into(), "SELECT a AS x, b FROM k WHERE b = 'v1'".into()),
            ("kb".into(), "SELECT * FROM k WHERE a = 3".into()),
            ("kv2".into(), "SELECT a AS z FROM kv".into()),
            ("ks".into(), "SELECT * FROM k".into()),
        ]);
        crate::set_security_barrier_views(vec!["ks".into()]);
        let removed = "SELECT e.b FROM e";
        for sql in [
            "select e.b from e left join kv on kv.a = e.a",
            "select e.b from e left join kv2 on kv2.z = e.a",
            "select e.b from e left join (select * from k) s on s.a = e.a",
            "select e.b from e left join (select * from k) s(x, y) on s.x = e.a",
            "with c as (select * from k) select e.b from e left join c on c.a = e.a",
        ] {
            assert_eq!(removals(sql), one("k", &["a"], removed), "{sql}");
        }
        // The WHERE's equality fixes its column before the ON's do.
        for sql in [
            "select e.b from e left join kw on kw.x = e.a",
            "select e.b from e left join (select b, a from k where b = 'x') s on e.a = s.a",
        ] {
            assert_eq!(removals(sql), one("k", &["b", "a"], removed), "{sql}");
        }
        assert_eq!(
            removals("select e.b from e left join kb on kb.b = e.b"),
            one("k", &["a", "b"], removed)
        );
        assert_eq!(
            removals("select e.b from e left join (select * from k where 3 = a) s on s.b = e.b"),
            one("k", &["a", "b"], removed)
        );
        // A numeric constant casts the integer column: it fixes nothing.
        assert_eq!(
            removals("select e.b from e left join (select * from k where a = 3.5) s on s.b = e.b"),
            one("k", &["b"], removed)
        );
        for sql in [
            // A security barrier view stays a subquery.
            "select e.b from e left join ks on ks.a = e.a",
            // A column that is an expression fixes nothing.
            "select e.b from e left join (select a + 1 as a from k) s on s.a = e.a",
            "select e.b from e left join (select * from k limit 5) s on s.a = e.a",
            "select e.b from e left join (select * from k order by a) s on s.a = e.a",
            "select e.b from e left join (select random() as a) s on s.a = e.a",
            "select e.b from e left join (select generate_series(1, 2) as a) s on s.a = e.a",
            "select e.b from e left join (select 1 as a where false) s on s.a = e.a",
            "select e.b from e left join lateral (select e.a as a) s on true",
            "select e.b from e left join (select k.a from k join e on e.a = k.a) s on s.a = e.a",
            // MATERIALIZED, or read twice, a CTE is not inlined.
            "with c as materialized (select * from k) select e.b from e left join c on c.a = e.a",
            "with c as (select * from k) select e.b from e left join c on c.a = e.a \
             left join c c2 on c2.a = e.a",
            // What the subquery shows is read above it.
            "select s.b from e left join (select * from k) s on s.a = e.a",
            "select b from e left join (select a as b from k) s on s.b = e.a",
        ] {
            assert_eq!(removals(sql), Vec::new(), "{sql}");
        }
        crate::set_views(Vec::new());
        crate::set_security_barrier_views(Vec::new());
    }

    /// A subquery's column resolves in its own FROM first
    /// (`transformColumnRef`), so a sublink's `a` over a table with an `a`
    /// does not read the inner relation, nor does a `k` its own FROM
    /// names (RP-1339; PostgreSQL 15.20).
    #[test]
    fn a_subquerys_own_column_does_not_read_the_inner_relation() {
        let join = "select e.b from e left join k on e.a = k.a where ";
        for (cond, kept) in [
            ("e.a in (select a from s)", "e.a IN (SELECT a FROM s)"),
            (
                "exists (select * from s where c = e.b)",
                "EXISTS (SELECT * FROM s WHERE c = e.b)",
            ),
            (
                "exists (select 1 from s k where k.a = e.a)",
                "EXISTS (SELECT 1 FROM s k WHERE k.a = e.a)",
            ),
            (
                "e.a in (select a from (select a from s) x)",
                "e.a IN (SELECT a FROM (SELECT a FROM s) x)",
            ),
        ] {
            assert_eq!(
                removals(&format!("{join}{cond}")),
                one("k", &["a"], &format!("SELECT e.b FROM e WHERE {kept}")),
                "{cond}"
            );
        }
        for cond in [
            // Correlated: it reads the inner relation's row.
            "exists (select 1 from s where s.a = k.a)",
            "e.a in (select a from s where c = k.b)",
            // `b` is no column of `s`: a level outside has it (here
            // both `e` and `k`, so PostgreSQL raises 42702).
            "exists (select 1 from s where c = b)",
            // A FROM subquery sees none of its own level's FROM.
            "exists (select 1 from s, (select k.a) x)",
            // A join's alias hides the names of its sides.
            "exists (select 1 from (s join s s2 using (a)) j where k.a = 1)",
        ] {
            assert_eq!(removals(&format!("{join}{cond}")), Vec::new(), "{cond}");
        }
    }

    /// A subquery with no FROM and no WHERE is one row: its join is removed
    /// whatever its ON, with no index to ask (`remove_useless_result_rtes`,
    /// RP-1106).
    #[test]
    fn a_left_join_to_one_row_is_always_removable() {
        for sql in [
            "with k as (select 1 as a) select e.b from e left join k on k.a = e.a",
            "select e.b from e left join (select 1 as a) s on s.a = e.a",
            "select e.b from e left join (select 1 as a) s on random() > 0.5",
            "select e.b from e left join (select * from (select 1 as a) x) s on s.a = e.a",
        ] {
            assert_eq!(always(sql), vec![true], "{sql}");
        }
        for sql in [
            "select e.b, s.a from e left join (select 1 as a) s on s.a = e.a",
            "select e.b from e left join (select 1 as a) s on s.a = e.a where s.a is null",
            "select e.b from e left join (select 1 as a) s on s.a = e.a left join k on k.a = s.a",
        ] {
            assert_eq!(always(sql), Vec::<bool>::new(), "{sql}");
        }
    }

    /// A RIGHT join is the LEFT join of its sides swapped
    /// (`reduce_outer_joins_pass2`), so its inner side is `larg` and the
    /// query keeps `rarg`: a written one, or a FULL join the WHERE reduces
    /// to one (RP-1166).
    #[test]
    fn a_right_join_is_the_left_join_of_its_sides_swapped() {
        assert_eq!(
            removals("select e.b from k right join e on e.a = k.a"),
            one("k", &["a"], "SELECT e.b FROM e")
        );
        assert_eq!(
            removals("select e.b from k full join e on e.a = k.a where e.a > 0"),
            one("k", &["a"], "SELECT e.b FROM e WHERE e.a > 0")
        );
        assert_eq!(
            removals("select e.b from k right join e on e.a = k.a join h on h.a = e.a"),
            one("k", &["a"], "SELECT e.b FROM e JOIN h ON h.a = e.a")
        );
        for sql in [
            "select k.b from k right join e on e.a = k.a",
            "select e.b from k right join e on e.a = k.a where k.b is null",
            "select e.b from k full join e on e.a = k.a",
        ] {
            assert_eq!(removals(sql), Vec::new(), "{sql}");
        }
    }

    /// A FULL USING join the WHERE reduces to a LEFT or RIGHT one is
    /// removable as an ON join is, unless the query reads its merged
    /// column, which is `COALESCE` of both sides and so reads the inner
    /// one (RP-1168; PostgreSQL 15.20).
    #[test]
    fn a_reduced_full_using_join_is_removable_unless_its_merged_column_is_read() {
        assert_eq!(
            removals("select e.b from e full join k using (a) where e.a > 0"),
            one("k", &["a"], "SELECT e.b FROM e WHERE e.a > 0")
        );
        assert_eq!(
            removals("select e.b from k full join e using (a) where e.a > 0"),
            one("k", &["a"], "SELECT e.b FROM e WHERE e.a > 0")
        );
        for sql in [
            "select a from e full join k using (a) where e.a > 0",
            "select e.b from e full join k using (a) where e.a > 0 and a > 1",
            "select e.b from e full join k using (a)",
        ] {
            assert_eq!(removals(sql), Vec::new(), "{sql}");
        }
    }

    /// Each candidate's proof and the query without it.
    fn proved(sql: &str) -> Vec<(Proof, String)> {
        let lookup = |name: &str| -> Option<TableDef> {
            let cols: &[(&str, &str)] = match name {
                "e" | "k" => &[("a", "int4"), ("b", "text")],
                "c1" => &[("a", "int4"), ("b", "text"), ("c", "text")],
                "kc" => &[("a", "int4"), ("c", "text")],
                "h" => &[("a", "int8"), ("b", "text")],
                _ => return None,
            };
            let column = |(c, t): &(&str, &str)| secantus_pgcatalog::Column::new(c, t, false);
            Some(TableDef::new(name, cols.iter().map(column).collect()))
        };
        let tree = pg_query::parse(sql).unwrap();
        let stmt = tree.protobuf.stmts[0].stmt.as_ref().unwrap();
        candidates(stmt.node.as_ref().unwrap(), &lookup)
            .into_iter()
            .map(|c| {
                let query = Node {
                    node: Some(c.query),
                };
                (c.proof, query.deparse().unwrap())
            })
            .collect()
    }

    /// A subquery distinct on the columns its ON equates to the outer
    /// side's needs no index (`query_is_distinct_for`, RP-1106;
    /// PostgreSQL 15.20).
    #[test]
    fn a_subquery_distinct_on_its_on_is_removed() {
        for sub in [
            "(select distinct a from k) s on s.a = e.a",
            "(select distinct a from k limit 5) s on s.a = e.a",
            "(select distinct a, b from k) s on s.a = e.a and s.b = e.b",
            "(select distinct * from k) s on s.a = e.a and s.b = e.b",
            "(select distinct on (a) a, b from k) s on s.a = e.a",
            "(select distinct on (1) a, b from k) s on s.a = e.a",
            // DISTINCT ON reads an output name first.
            "(select distinct on (b) a as b, b as c from k) s on s.b = e.a",
            "(select k.a from k group by a) s on s.a = e.a",
            "(select a, b from k group by (a, b)) s on s.a = e.a and s.b = e.b",
            "(select a % 3 as m from k group by m) s on s.m = e.a",
            "(select max(a) as n from k) s on s.n > e.a",
            "(select count(*) as n from k group by (), ()) s on true",
            "(select 1 as n from k having true) s on s.n = e.a",
            "(select a from k union select a from h) s on s.a = e.a",
            "(select a from (select distinct a from k) d where a > 5) s on s.a = e.a",
        ] {
            assert_eq!(
                proved(&format!("select e.b from e left join {sub}")),
                vec![(Proof::Distinct, "SELECT e.b FROM e".to_string())],
                "{sub}"
            );
        }
        for sub in [
            "(select distinct a, b from k) s on s.a = e.a",
            // A restriction to a constant is not a join clause.
            "(select distinct a, b from k) s on s.a = e.a and s.b = 'v1'",
            "(select distinct a from k) s on s.a + 0 = e.a",
            "(select distinct a from k) s on s.a > e.a",
            "(select distinct a from k) s on s.nosuch = e.a",
            "(select distinct on (a) a, generate_series(1, 2) as g from k) s on s.a = e.a",
            "(select distinct on (a, b) a from k) s on s.a = e.a",
            // GROUP BY reads a FROM column first.
            "(select a as b from k group by b, a) s on s.b = e.a",
            "(select b, generate_series(1, 2) from k group by b) s on s.b = e.b",
            "(select a from k group by rollup (a)) s on s.a = e.a",
            "(select count(*) as n from k group by grouping sets (())) s on s.n = e.a",
            "(select a from k union all select a from h) s on s.a = e.a",
            "(select a from k union select a from k union all select a from h) s on s.a = e.a",
        ] {
            let sql = format!("select e.b from e left join {sub}");
            assert_eq!(proved(&sql), Vec::new(), "{sql}");
        }
    }

    /// A NATURAL join is the USING join of the columns both sides show,
    /// and a `*` reads the inner side's only when it lists one of them
    /// (RP-1106).
    #[test]
    fn a_natural_join_is_judged_as_the_using_join_it_is() {
        for (sql, removed) in [
            ("select e.b from e natural left join k", "SELECT e.b FROM e"),
            (
                "select * from c1 natural left join kc",
                "SELECT c1.a, c1.c, c1.b FROM c1",
            ),
            (
                "select e.b from e natural join k natural left join kc",
                "SELECT e.b FROM e JOIN k USING (a, b)",
            ),
            (
                "select e.b from e natural left join kc as k2(a, r)",
                "SELECT e.b FROM e",
            ),
        ] {
            let last = proved(sql).pop();
            assert_eq!(last, Some((Proof::Index, removed.to_string())), "{sql}");
        }
        for sql in [
            "select * from e natural left join kc",
            "select k.b from e natural left join k",
            // No column in common: no equality, so nothing is proved.
            "select e.b from e natural left join kc as k2(q, r)",
            // No type in common is PostgreSQL's 42804.
            "select e.b from e natural left join (select 'x' as a) s",
        ] {
            assert_eq!(proved(sql), Vec::new(), "{sql}");
        }
    }

    /// Under an ON that folds to TRUE a one-row subquery's columns are
    /// their expressions, where only the select list reads them
    /// (`remove_useless_results_recurse`, RP-1106).
    #[test]
    fn a_one_row_subquery_on_true_is_its_expressions() {
        for (sql, removed) in [
            (
                "select e.b, s.a from e left join (select 1 as a) s on true",
                "SELECT e.b, 1 AS a FROM e",
            ),
            (
                "select e.b, s.a + 1 from e left join (select 1 as a) s on s.a = 1",
                "SELECT e.b, 1 + 1 AS \"?column?\" FROM e",
            ),
            (
                "select * from e left join (values (1)) s(x) on true",
                "SELECT e.a, e.b, 1 AS x FROM e",
            ),
            (
                "select s.*, e.b from (select 'q' as a) s right join e on true order by e.b",
                "SELECT 'q'::text AS a, e.b FROM e ORDER BY e.b",
            ),
        ] {
            assert_eq!(
                proved(sql),
                vec![(Proof::OneRow, removed.to_string())],
                "{sql}"
            );
        }
        for sql in [
            "select e.b, s.a from e left join (select 1 as a) s on s.a = e.a",
            "select e.b, s.a from e left join (select 1 as a) s on false",
            "select e.b, s.a from e left join (select random() as a) s on true",
            "select e.b, s from e left join (select 1 as a) s on true",
            "select e.b, s.a from e left join (select 1 as a) s on true order by 2",
            "select e.b, s.a as x from e left join (select 1 as a) s on true order by x",
            "select distinct s.a from e left join (select 1 as a) s on true",
            "select s.a, count(*) from e left join (select 1 as a) s on true group by e.b",
            "select e.b, (select s.a) from e left join (select 1 as a) s on true",
            "select e.b, s.a from e left join (select 1 as a) s on true join k on k.a = e.a",
        ] {
            assert_eq!(proved(sql), Vec::new(), "{sql}");
        }
    }

    /// `remove_useless_result_rtes` runs before `remove_useless_joins`:
    /// once that has removed a join, one to a single row stays.
    #[test]
    fn no_join_to_one_row_goes_after_another_join() {
        let sql = "select e.b from e left join (select 1 as x) o on o.x = e.a";
        assert_eq!(proved(sql).len(), 1);
        assert_eq!(after(Proof::OneRow, || proved(sql)).len(), 1);
        assert_eq!(after(Proof::Distinct, || proved(sql)), Vec::new());
        assert_eq!(after(Proof::Index, || proved(sql)), Vec::new());
    }

    /// What each candidate's ON reads of its outer side.
    fn reads(sql: &str) -> Vec<Vec<(String, String)>> {
        let lookup = |name: &str| -> Option<TableDef> {
            let cols: &[&str] = match name {
                "e" => &["a", "b", "c"],
                "k" => &["a", "d"],
                "h" => &["a", "f"],
                _ => return None,
            };
            let cols = cols.iter();
            Some(TableDef::new(
                name,
                cols.map(|c| secantus_pgcatalog::Column::new(c, "int4", false))
                    .collect(),
            ))
        };
        let tree = pg_query::parse(sql).unwrap();
        let stmt = tree.protobuf.stmts[0].stmt.as_ref().unwrap();
        candidates(stmt.node.as_ref().unwrap(), &lookup)
            .into_iter()
            .map(|c| c.reads)
            .collect()
    }

    /// A removed join's ON leaves what it read of its outer side in that
    /// side's target list (RP-1486): a conjunct over the outer side alone
    /// and a USING column too, never the inner side's columns, and nothing
    /// for a join to one row.
    #[test]
    fn a_removed_join_leaves_what_its_on_read_of_its_outer_side() {
        let on = |cols: &[(&str, &str)]| {
            vec![cols
                .iter()
                .map(|(r, c)| (r.to_string(), c.to_string()))
                .collect::<Vec<_>>()]
        };
        for (sql, want) in [
            (
                "select x.a from e x left join k on k.a = x.b",
                on(&[("x", "b")]),
            ),
            (
                "select x.a from e x left join k on k.a = b",
                on(&[("x", "b")]),
            ),
            (
                "select x.a from e x left join k on k.a = x.b and x.c = 1 and k.d = 2",
                on(&[("x", "b"), ("x", "c")]),
            ),
            (
                "select x.b from e x left join k using (a)",
                on(&[("x", "a")]),
            ),
            (
                "select x.a from k right join e x on k.a = x.b",
                on(&[("x", "b")]),
            ),
            (
                "select x.a from e x join h on h.a = x.a left join k on k.a = x.b + h.f",
                on(&[("x", "b"), ("h", "f")]),
            ),
            (
                "select x.a from e x left join k on k.a = x.a and x is not null",
                on(&[("x", "a"), ("x", "b"), ("x", "c")]),
            ),
            (
                "select x.a from e x left join k on k.a = x.a and exists \
                 (select from h where f = 1 and h.a = x.c)",
                on(&[("x", "a"), ("h", "a"), ("x", "c")]),
            ),
            (
                "select x.a from e x left join (select 1 q) k on x.b = 1",
                on(&[]),
            ),
        ] {
            let mut got = reads(sql);
            let mut want = want;
            got.iter_mut().chain(want.iter_mut()).for_each(|r| r.sort());
            assert_eq!(got, want, "{sql}");
        }
    }
    /// The inner relation of each join removable once the first candidate
    /// of `sql` is removed, and that candidate's `ojscope` less its inner
    /// relation.
    fn after_first(sql: &str) -> (Vec<String>, Vec<Vec<(String, String)>>) {
        let lookup = |name: &str| -> Option<TableDef> {
            let cols: &[&str] = match name {
                "e" => &["a", "b", "c"],
                "k" => &["a", "d"],
                _ => return None,
            };
            Some(TableDef::new(
                name,
                cols.iter()
                    .map(|c| secantus_pgcatalog::Column::new(c, "int4", false))
                    .collect(),
            ))
        };
        let tree = pg_query::parse(sql).unwrap();
        let stmt = tree.protobuf.stmts[0].stmt.as_ref().unwrap();
        let first = candidates(stmt.node.as_ref().unwrap(), &lookup)
            .into_iter()
            .next()
            .unwrap();
        let mut scope = first.scope.clone();
        scope.sort();
        let then = with_joins_removed(&first.reads, &first.scope, || {
            candidates(&first.query, &lookup)
                .into_iter()
                .map(|c| c.reads)
                .collect()
        });
        (scope, then)
    }

    /// A column a removed join's ON read stays needed at that ON's other
    /// relations (`attr_needed`, less the removed one): its relation's
    /// join is removable only when they lie inside its own minimum sides
    /// (`join_is_removable`, RP-1540). The minimum outer side is what the
    /// ON reads of it, and a lower outer join whose nullable side it reads
    /// not strictly besides (`make_outerjoininfo`).
    #[test]
    fn a_removed_joins_on_keeps_a_join_it_ties_to_a_third_table() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let x_d = vec![vec![("y".to_string(), "a".to_string())]];
        for (sql, scope, then) in [
            (
                "select y.c from e y left join k x on x.a = y.a join e w on w.a = y.b \
                 left join k z on z.a = w.b and z.d = x.d",
                names(&["w", "x"]),
                vec![],
            ),
            (
                "select y.c from e y left join k x on x.a = y.a join e w on w.a = y.b \
                 left join k z on z.a = x.d",
                names(&["x"]),
                x_d.clone(),
            ),
            (
                "select y.c from e y left join k x on x.a = y.a \
                 left join k z on z.a = y.b and z.d = x.d",
                names(&["x", "y"]),
                x_d.clone(),
            ),
            (
                "select y.c from e y join e w on w.a = y.b left join k x on x.a = y.a \
                 left join k z on z.a = coalesce(x.d, 0)",
                names(&["w", "x", "y"]),
                vec![],
            ),
            (
                "select y.c from e y join e w on w.a = y.b left join k x on x.a = y.a \
                 left join k z on z.a = x.d",
                names(&["x"]),
                x_d,
            ),
        ] {
            assert_eq!(after_first(sql), (scope, then), "{sql}");
        }
    }
}
