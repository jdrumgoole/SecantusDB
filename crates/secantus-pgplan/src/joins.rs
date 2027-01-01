//! General JOINs: a FROM list holding a `JoinExpr`, or more than one item.
//!
//! A join is planned as a SOURCE -- a tree of materialised leaves combined by
//! the executor -- and everything after that is the ordinary single-source
//! planner: WHERE, GROUP BY, HAVING, windows, DISTINCT, ORDER BY and LIMIT all
//! work on documents and never learn the rows came from two tables. That is
//! the same move that gave FROM-subqueries and set-returning functions every
//! clause for free.
//!
//! The one thing a join adds is NAMES. Two sides may both have an `id`, and
//! this planner's column lowering resolves a reference by its LAST name part,
//! ignoring the qualifier -- so `j.id` and `k.id` would be one column. The
//! joined rows are therefore keyed `alias<SEP>column`, and every column
//! reference in the query is rewritten to that key before planning. The
//! source exposes ONLY those keys: a reference the rewrite did not reach
//! resolves by its bare name, finds nothing, and is a 42703 -- never a silent
//! binding to the wrong side.

use super::*;
use crate::nonnullable::strict_aliases;

/// The separator inside a joined row's keys. A unit separator: no identifier
/// carries one, and unlike `.` an MQL filter does not read it as a path.
pub const SEP: char = '\u{1f}';

/// The key a side's column is stored under in a joined row.
pub fn join_key(alias: &str, col: &str) -> String {
    format!("{alias}{SEP}{col}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
}

/// A planned join tree. Every leaf is a planned SELECT (a table is `SELECT *
/// FROM t`), so values arrive decoded exactly as any query's do.
#[derive(Debug, Clone, PartialEq)]
pub enum JoinNode {
    Leaf {
        plan: Box<Statement>,
        /// The leaf's output def, whose fields the materialised rows carry.
        def: TableDef,
        /// `(joined-row key, field in the leaf's rows)`.
        columns: Vec<(String, String)>,
    },
    /// A LATERAL item: SQL re-run for every row of the join's LEFT side, its
    /// references to that side bound as `$N` parameters past the statement's
    /// own. Only ever the right side of a `Join`.
    Lateral {
        sql: String,
        /// The statement's own parameters, which the SQL's `$1..$n` still are.
        params: Vec<Bson>,
        /// The left side's keys whose values fill `$n+1..`, in order.
        keys: Vec<String>,
        /// `(joined-row key, position in the SQL's select list)`.
        columns: Vec<(String, usize)>,
        /// When the item is one built-in set-returning function (`FROM
        /// unnest(p.a) WITH ORDINALITY`): the function scan planned once, so
        /// each left row only re-runs the function over its own values
        /// (`ExecReScanFunctionScan`) rather than planning `sql` again.
        scan: Option<Box<FunctionScan>>,
    },
    Join {
        kind: JoinKind,
        left: Box<JoinNode>,
        right: Box<JoinNode>,
        /// The ON predicate over the combined row; `None` is a cross join.
        on: Option<ColumnExpr>,
        /// The table aliases the ON reads, in no particular order.
        on_aliases: Vec<String>,
        /// Whether the ON holds a conjunct that is not one of its
        /// equalities (`equi`, `expr_keys`): a FULL join's merge or hash
        /// then checks it as a join filter, which is not modelled.
        on_other: bool,
        /// The ON's conjuncts that are not one of its equalities (`equi`,
        /// `expr_keys`), each with how it is estimated: the join filter a
        /// hash or merge join checks on each matched pair (RP-375).
        on_filters: Vec<JoinFilter>,
        /// `(left key, right key)` column equalities that are conjuncts of
        /// the ON: candidates are found by hashing on them, and `on` still
        /// decides each pair.
        equi: Vec<(String, String)>,
        /// For each `equi` pair, whether the ON wrote it right key first
        /// (`r.x = l.y`): the order PostgreSQL's `process_equivalence` adds
        /// the two columns to an equivalence class, which decides the
        /// members a derived join clause takes.
        equi_reversed: Vec<bool>,
        /// USING / NATURAL columns: `(merged key, left key, right key)`.
        merged: Vec<(String, String, String)>,
        /// ON conjuncts equating an expression over one side with one over
        /// the other (`a.x = b.y + 3`), which are a merge or hash join's
        /// keys as `equi`'s columns are; `on` still decides each pair.
        expr_keys: Vec<ExprEquality>,
        /// What PostgreSQL's equivalence classes make of the ON's and the
        /// WHERE's equalities, for a join of two tables (`JoinEc`); `None`
        /// when they were not derived.
        ec: Option<JoinEc>,
        /// Every key each side produces, so an outer join can NULL-extend.
        left_keys: Vec<String>,
        right_keys: Vec<String>,
    },
}

/// One `left expression = right expression` conjunct of an ON
/// (`JoinNode::Join::expr_keys`), at least one side not a bare column.
/// Each side's expression reads only that side's keys; `*_ops` is how many
/// operators it evaluates, which the join clause's cost charges
/// (`cost_qual_eval`): each operator, and each cast of a key or of an
/// expression its `pg_cast` function or I/O conversion (`e.a::bigint` is
/// `int48`, RP-1032; `(e.a + 1)::bigint`, RP-1241). `None`
/// where a cast is one [`cast_cost`] does not price.
#[derive(Debug, Clone, PartialEq)]
pub struct ExprEquality {
    pub left: ColumnExpr,
    pub right: ColumnExpr,
    pub left_ops: Option<u32>,
    pub right_ops: Option<u32>,
    /// The joined-row key a side's operand is, when it is a bare column.
    pub left_column: Option<String>,
    pub right_column: Option<String>,
    /// Its place among the ON's AND conjuncts that are equalities (a join
    /// filter beside them is not counted, RP-1171), and whether the ON wrote
    /// the right side's operand first (`k.a - 1 = e.a`): the order
    /// `process_equivalence` adds members to an equivalence class, which
    /// decides the restriction and the join clause a class shared with
    /// another clause leaves (RP-1117).
    pub position: usize,
    pub reversed: bool,
    /// Whether each side's operand is NULL whenever its column is
    /// (`find_nonnullable_vars`): a COALESCE, a CASE or a NULLIF key is
    /// not, so an ON over one does not make `IS NULL` above a LEFT join an
    /// anti join (RP-1393).
    pub left_strict: bool,
    pub right_strict: bool,
}

/// The equalities of a two-table join's ON and WHERE as PostgreSQL's
/// equivalence classes leave them (`generate_base_implied_equalities`,
/// `generate_join_implied_equalities`), as joined-row keys. A class with a
/// constant becomes `column = constant` on every member, pushed into each
/// side's scan, and joins nothing; one without becomes a chain of
/// equalities between each side's own members, and one join clause, its
/// first member on each side.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct JoinEc {
    /// Equalities between two columns of one side.
    pub left_restrict: Vec<(String, String)>,
    pub right_restrict: Vec<(String, String)>,
    /// The join clauses kept, `(left key, right key)`: none when every
    /// class has a constant, and the join is a nested loop over all pairs.
    pub join_keys: Vec<(String, String)>,
}

/// `JoinEc` before the join is built: by table alias and column.
#[derive(Debug, Clone, Default)]
struct EcPlan {
    aliases: Vec<String>,
    restrict: Vec<(String, String, String)>,
    join_keys: Vec<((String, String), (String, String))>,
}

impl EcPlan {
    /// The `JoinEc` for a join of `left` (its keys) and `right`, when they
    /// are this plan's two tables.
    fn for_join(&self, left: &[String], right: &[String]) -> Option<JoinEc> {
        let side_of = |alias: &str| -> Option<bool> {
            let probe = |keys: &[String]| keys.iter().any(|k| k.split(SEP).next() == Some(alias));
            match (probe(left), probe(right)) {
                (true, false) => Some(true),
                (false, true) => Some(false),
                _ => None,
            }
        };
        let mut sides = Vec::new();
        for a in &self.aliases {
            sides.push(side_of(a)?);
        }
        if sides.iter().all(|s| *s) || sides.iter().all(|s| !*s) {
            return None;
        }
        let mut ec = JoinEc::default();
        for (alias, a, b) in &self.restrict {
            let pair = (join_key(alias, a), join_key(alias, b));
            if side_of(alias)? {
                ec.left_restrict.push(pair);
            } else {
                ec.right_restrict.push(pair);
            }
        }
        for ((xa, xc), (ya, yc)) in &self.join_keys {
            let (x, y) = (join_key(xa, xc), join_key(ya, yc));
            ec.join_keys
                .push(if side_of(xa)? { (x, y) } else { (y, x) });
        }
        Some(ec)
    }
}

/// A join as a statement the executor materialises: its tree and the def of
/// the rows it produces.
#[derive(Debug, Clone, PartialEq)]
pub struct JoinRows {
    pub tree: JoinNode,
    pub def: TableDef,
    /// One of the query's WHERE conjuncts over more than one table is an
    /// equality, which PostgreSQL would put in an equivalence class and so
    /// join on; the others it applies as join filters, which leave the join
    /// order's choices alone where they are first evaluated at the top join.
    pub where_spans_equality: bool,
    /// The tables (aliases) each of those conjuncts reads.
    pub where_span_aliases: Vec<Vec<String>>,
    /// Those conjuncts as row expressions over the joined keys, for the
    /// ones the search can place.
    pub where_filters: Vec<JoinFilter>,
    /// Those that are an equality of two tables' columns, as joined-key
    /// pairs: each a join clause between its two tables.
    pub where_equalities: Vec<(String, String)>,
    /// The joined-row keys of the integer columns a WHERE conjunct equates
    /// to an integer constant: each in an equivalence class with that
    /// constant (`process_equivalence`), as [`const_key`] reads one.
    pub where_const_keys: Vec<String>,
    /// Every WHERE conjunct is evaluated at or below the join: pushed into
    /// the scan of the one table it reads, folded into an equivalence
    /// class, or reading two or more tables (whose join filters and
    /// clauses the search places). Only then do the join's rows, and its
    /// planner's estimate of them, number what the WHERE keeps, as a LIMIT
    /// over the join counts them (`grouping_planner`'s `tuple_fraction`).
    pub where_modelled: bool,
    /// The joined-row keys the query reads above the join -- its select
    /// list, GROUP BY, HAVING, ORDER BY and the rest, not its WHERE, whose
    /// conjuncts each read one table and run at its scan. They make the
    /// width of the rows a join passes up (`build_joinrel_tlist`).
    pub needed: Vec<String>,
    /// Every joined-row key anything reads -- the query above the join, its
    /// WHERE, and the join's own clauses, filters and LATERAL items: the
    /// columns a join's rows carry, as PostgreSQL's target lists carry only
    /// what is needed (`build_joinrel_tlist`, `attr_needed`). `None` when
    /// that cannot be told (a `*`, a whole-row reference): every key.
    pub project: Option<std::sync::Arc<std::collections::HashSet<String>>>,
    /// The joined-row keys of an outer join's nullable side that an ON
    /// conjunct run in that side's scan (RP-395) is strict in
    /// (`find_nonnullable_vars` over the join's quals, which
    /// `reduce_outer_joins` reads; RP-1237): a WHERE testing one `IS
    /// NULL` keeps only the NULL-extended rows, an anti join. A view's or
    /// a subquery's own WHERE is no ON conjunct, so is never here.
    pub nullable_strict: Vec<String>,
}

impl JoinRows {
    /// Does a join row carry `key`? A timestamp's hidden sub-millisecond
    /// companion goes with its column.
    pub fn carries(project: Option<&std::collections::HashSet<String>>, key: &str) -> bool {
        match project {
            None => true,
            Some(p) => {
                p.contains(key)
                    || key
                        .strip_prefix(SUBMS_PREFIX)
                        .is_some_and(|base| p.contains(base))
            }
        }
    }
}

/// The keys a row expression reads, or `false` when it may read the row some
/// other way (a column reference or subquery left in it, another variant).
pub fn expr_reads(e: &ColumnExpr, keys: &mut std::collections::HashSet<String>) -> bool {
    let ColumnExpr::Row { expr, fields, .. } = e else {
        return false;
    };
    if expr_any(expr, &|n| {
        matches!(n.node.as_ref(), Some(N::ColumnRef(_) | N::SubLink(_)))
    }) {
        return false;
    }
    keys.extend(fields.iter().map(|(_, f, _)| f.clone()));
    true
}

/// The keys the LATERAL items inside `node` read that nothing inside it
/// makes: `a, (b join lateral (select a.x) l on true)`'s join reads `a.x`.
/// PostgreSQL's `lateral_relids` of the join: a relation so parameterised is
/// the inner side of a nested loop over the one it reads.
pub fn outer_keys(node: &JoinNode) -> Vec<String> {
    match node {
        JoinNode::Leaf { .. } => Vec::new(),
        JoinNode::Lateral { keys, .. } => keys.clone(),
        JoinNode::Join { left, right, .. } => {
            let mut out = outer_keys(left);
            let needed = outer_keys(right);
            if !needed.is_empty() {
                let made = keys_of(left);
                out.extend(needed.into_iter().filter(|k| !made.contains(k)));
            }
            out
        }
    }
}

/// The keys the join tree itself reads: its ON clauses, equalities, USING
/// columns and LATERAL items' bound keys.
fn tree_reads(node: &JoinNode, keys: &mut std::collections::HashSet<String>) -> bool {
    match node {
        JoinNode::Leaf { .. } => true,
        JoinNode::Lateral { keys: bound, .. } => {
            keys.extend(bound.iter().cloned());
            true
        }
        JoinNode::Join {
            left,
            right,
            on,
            equi,
            merged,
            expr_keys,
            ec,
            ..
        } => {
            if let Some(on) = on {
                if !expr_reads(on, keys) {
                    return false;
                }
            }
            for (l, r) in equi {
                keys.insert(l.clone());
                keys.insert(r.clone());
            }
            for (m, l, r) in merged {
                keys.insert(m.clone());
                keys.insert(l.clone());
                keys.insert(r.clone());
            }
            for e in expr_keys {
                if !expr_reads(&e.left, keys) || !expr_reads(&e.right, keys) {
                    return false;
                }
                keys.extend(e.left_column.iter().cloned());
                keys.extend(e.right_column.iter().cloned());
            }
            if let Some(ec) = ec {
                for (a, b) in ec
                    .left_restrict
                    .iter()
                    .chain(&ec.right_restrict)
                    .chain(&ec.join_keys)
                {
                    keys.insert(a.clone());
                    keys.insert(b.clone());
                }
            }
            tree_reads(left, keys) && tree_reads(right, keys)
        }
    }
}

/// [`JoinRows::project`]: what the query `out` (the join's FROM aside) and
/// the join read.
fn projection(
    out: &pg_query::protobuf::SelectStmt,
    scope: &Scope,
    tree: &JoinNode,
    filters: &[JoinFilter],
    equalities: &[(String, String)],
) -> Option<std::sync::Arc<std::collections::HashSet<String>>> {
    use crate::query_reads::{Reads, Use};
    let aliases: std::collections::HashSet<&str> = scope
        .cols
        .iter()
        .flat_map(|c| [c.alias.as_str(), c.qual.as_str()])
        .chain(scope.aliases.iter().map(String::as_str))
        .collect();
    let classify = |parts: &[Option<&str>]| match parts {
        [Some(k)] if k.contains(SEP) => Use::Name((*k).to_string()),
        // A FROM item's name alone is its whole row.
        [Some(k)] if aliases.contains(k) => Use::All,
        // An output column's name, or the enclosing query's: no join key.
        [Some(_)] => Use::Ignore,
        _ => Use::All,
    };
    let mut above = out.clone();
    above.from_clause.clear();
    let mut reads = Reads::new(&classify);
    reads.select(&above, 0);
    if reads.all {
        return None;
    }
    let mut keys = reads.names;
    if !tree_reads(tree, &mut keys) {
        return None;
    }
    for f in filters {
        if !expr_reads(&f.expr, &mut keys) {
            return None;
        }
    }
    for (l, r) in equalities {
        keys.insert(l.clone());
        keys.insert(r.clone());
    }
    Some(std::sync::Arc::new(keys))
}

/// One column visible in a join's scope.
#[derive(Debug, Clone)]
struct ScopeCol {
    alias: String,
    name: String,
    key: String,
    pg_type: String,
    /// Reachable by its bare name. False for a side's copy of a USING
    /// column, which only the merged column answers to unqualified.
    bare: bool,
    /// Part of `SELECT *`.
    star: bool,
    /// The base column it reads, for the RowDescription (RP-087).
    source: Option<(i64, i16)>,
    /// Its type modifier (`atttypmod`, -1 for none): a `Var`'s
    /// `vartypmod`, which a join passes through (RP-493).
    typmod: i32,
    /// The qualifier a reference names it by: its FROM item's alias, the
    /// alias of an aliased JOIN above it, a USING join's alias for a merged
    /// column, or empty when no qualifier reaches it (a merged column of a
    /// join with no alias, a column an aliased JOIN does not list). `alias`
    /// stays the leaf's, which its key is built from.
    qual: String,
}

#[derive(Debug, Clone, Default)]
struct Scope {
    cols: Vec<ScopeCol>,
    aliases: Vec<String>,
    /// The names of FROM items an aliased JOIN hides (`(a join b) as j`
    /// hides `a` and `b`): PostgreSQL's "invalid reference to FROM-clause
    /// entry", as the range table still has them (`errorMissingRTE`).
    hidden: Vec<String>,
    /// Which of `aliases` are a USING join's alias (`join b using (x) as
    /// u`), which is no range table entry: an aliased JOIN above it drops
    /// it rather than hiding it.
    using_aliases: Vec<String>,
    /// The FROM items a whole-row reference (`t`, `t.*` inside an
    /// expression) may name, with the composite type of that row: a table's
    /// own ROWTYPE, or `None` for an anonymous record (a subquery, an
    /// aliased JOIN). PostgreSQL builds the row as a whole-row Var of the
    /// entry (`transformWholeRowRef`); a function's entry is not listed.
    rows: Vec<(String, WholeRow)>,
}

/// How a FROM item's whole row is read.
#[derive(Debug, Clone)]
enum WholeRow {
    /// From the leaf's row column, under this key (a table, a subquery).
    Column(String),
    /// As `ROW(...)` of the entry's columns, of this composite type or an
    /// anonymous record (an aliased JOIN, whose whole row PostgreSQL
    /// expands to its columns: `flatten_join_alias_vars`).
    Expand(Option<String>),
}

impl Scope {
    /// The columns and row type of `alias`'s whole row, when it is a visible
    /// entry with one: a FROM item's own columns in its order, or an aliased
    /// JOIN's listed ones (`expandNSItemVars`).
    fn whole_row(&self, alias: &str) -> Option<(Vec<&ScopeCol>, &WholeRow)> {
        if !self.aliases.iter().any(|a| a == alias) {
            return None;
        }
        let (_, rowtype) = self.rows.iter().rev().find(|(a, _)| a == alias)?;
        let cols: Vec<&ScopeCol> = self
            .cols
            .iter()
            .filter(|c| c.qual == alias && (c.alias == alias || c.star))
            .collect();
        (!cols.is_empty()).then_some((cols, rowtype))
    }

    /// `alias`'s whole row as `ROW(keys...)`, cast to its row type, the
    /// field names kept in `colnames` (as `whole_row_rewrite` builds it for
    /// a lone FROM item).
    fn whole_row_node(&self, alias: &str, location: i32) -> Option<pg_query::protobuf::Node> {
        let (cols, how) = self.whole_row(alias)?;
        let rowtype = match how {
            WholeRow::Column(key) => {
                return Some(pg_query::protobuf::Node {
                    node: Some(key_ref(key.clone(), location)),
                });
            }
            WholeRow::Expand(rowtype) => rowtype,
        };
        let row = pg_query::protobuf::Node {
            node: Some(N::RowExpr(Box::new(pg_query::protobuf::RowExpr {
                xpr: None,
                args: cols
                    .iter()
                    .map(|c| pg_query::protobuf::Node {
                        node: Some(key_ref(c.key.clone(), -1)),
                    })
                    .collect(),
                row_typeid: 0,
                row_format: pg_query::protobuf::CoercionForm::CoerceImplicitCast as i32,
                colnames: cols
                    .iter()
                    .map(|c| pg_query::protobuf::Node {
                        node: Some(N::String(pg_query::protobuf::String {
                            sval: c.name.clone(),
                        })),
                    })
                    .collect(),
                location,
            }))),
        };
        Some(match rowtype {
            None => row,
            Some(t) => pg_query::protobuf::Node {
                node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                    arg: Some(Box::new(row)),
                    type_name: Some(type_name_node(t)),
                    location: -1,
                }))),
            },
        })
    }

    fn fields(&self) -> Vec<RowField> {
        self.cols
            .iter()
            .map(|c| (c.key.clone(), c.key.clone(), c.pg_type.clone()))
            .collect()
    }

    /// Resolve name parts to a key: `Ok(None)` when this scope does not know
    /// the name at all (it may belong to an output alias).
    fn resolve(&self, parts: &[String]) -> Result<Option<String>> {
        let (alias, name) = match parts {
            [name] => (None, name),
            [alias, name] => (Some(alias), name),
            [schema, alias, name] => {
                // `schema.t.col` names the unaliased item that IS that
                // relation, where two items share the name `t`.
                let base = relation_key_base(&crate::schemas::relation_key(schema, alias));
                let hits: Vec<&ScopeCol> = self
                    .cols
                    .iter()
                    .filter(|c| c.alias == base && &c.qual == alias && &c.name == name)
                    .collect();
                if let [one] = hits.as_slice() {
                    return Ok(Some(one.key.clone()));
                }
                (Some(alias), name)
            }
            _ => return Ok(None),
        };
        match alias {
            None => {
                let hits: Vec<&ScopeCol> = self
                    .cols
                    .iter()
                    .filter(|c| c.bare && &c.name == name)
                    .collect();
                match hits.as_slice() {
                    [] => Ok(None),
                    [one] => Ok(Some(one.key.clone())),
                    _ => Err(Error::Sqlstate(
                        "42702",
                        format!("column reference \"{name}\" is ambiguous"),
                    )),
                }
            }
            Some(alias) => {
                if !self.aliases.contains(alias) {
                    return Err(self.missing_entry(alias));
                }
                if self.aliases.iter().filter(|a| *a == alias).count() > 1 {
                    return Err(Error::Sqlstate(
                        "42P09",
                        format!("table reference \"{alias}\" is ambiguous"),
                    ));
                }
                let hits: Vec<&ScopeCol> = self
                    .cols
                    .iter()
                    .filter(|c| &c.qual == alias && &c.name == name)
                    .collect();
                match hits.as_slice() {
                    [] => Err(Error::Sqlstate(
                        "42703",
                        format!("column {alias}.{name} does not exist"),
                    )),
                    [one] => Ok(Some(one.key.clone())),
                    // An aliased JOIN lists a name each side has twice
                    // (`scanNSItemForColumn`).
                    _ => Err(Error::Sqlstate(
                        "42702",
                        format!("column reference \"{name}\" is ambiguous"),
                    )),
                }
            }
        }
    }

    /// The 42P01 for a qualifier this scope has no visible entry for: an
    /// entry an aliased JOIN hides is PostgreSQL's "invalid reference"
    /// (`errorMissingRTE` finds it in the range table), any other a missing
    /// one.
    fn missing_entry(&self, alias: &str) -> Error {
        if self.hidden.iter().any(|h| h == alias) {
            return Error::Sqlstate(
                "42P01",
                format!(
                    "invalid reference to FROM-clause entry for table \"{alias}\"\nHint: There is an entry for table \"{alias}\", but it cannot be referenced from this part of the query."
                ),
            );
        }
        Error::Sqlstate(
            "42P01",
            format!("missing FROM-clause entry for table \"{alias}\""),
        )
    }
}

thread_local! {
    /// Set while `build` plans a FROM function the query gave a bare alias
    /// (`f(...) AS x`), which names a ONE-column function's column; without
    /// an alias the column keeps its own name (`pg_partition_ancestors`'s
    /// `relid`), and a wider function's columns always do.
    static BARE_FUNCTION_ALIAS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// WHERE conjuncts pushed into a table leaf, by the leaf's alias, while
    /// its join is built (see `pushdown_filters`).
    static PUSHDOWN: std::cell::RefCell<Vec<(String, pg_query::protobuf::Node)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The aliases the WHERE of the join being built proves non-NULL (see
    /// `pushdown_filters`): a LEFT join whose nullable side holds one is an
    /// inner join (`reduce_outer_joins`).
    static NONNULLABLE: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The equivalence classes of the two-table join being built (see
    /// `equivalence_classes`).
    static EC_PLAN: std::cell::RefCell<Option<EcPlan>> = const { std::cell::RefCell::new(None) };
    /// The system columns the join being built names (`t.ctid`), which a
    /// table's leaf then reads beside its own.
    static SYSTEM_REFS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The names the join being built refers to as a whole row (`t`, or
    /// `t.*` inside an expression; see `whole_row_names`): a table or
    /// subquery leaf of one of these names carries its row as a column.
    static WHOLE_ROW_REFS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The names two or more unaliased FROM items of different relations
    /// share in the join being built (see `shared_names`), whose leaves are
    /// keyed by their relation rather than by the name.
    static SHARED_NAMES: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The table names an aliased JOIN hides that another FROM item of the
    /// join being built reuses (see `hidden_reused_names`): each leaf of
    /// such a name is keyed apart, by `REKEYED`'s count.
    static HIDDEN_REUSED: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static REKEYED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Join sources planned for the statement in flight, by placeholder name.
    static PLANNED_JOINS: std::cell::RefCell<Vec<(String, SubSource)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The planned join a placeholder FROM item names, if it is one.
pub(crate) fn planned_join(name: &str) -> Option<SubSource> {
    if !name.starts_with(SEP) {
        return None;
    }
    PLANNED_JOINS.with(|j| {
        j.borrow()
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, s)| s.clone())
    })
}

/// Does this SELECT's FROM need the general join planner?
pub(crate) fn is_join(s: &pg_query::protobuf::SelectStmt) -> bool {
    s.from_clause.len() > 1
        || matches!(
            s.from_clause.first().and_then(|f| f.node.as_ref()),
            Some(N::JoinExpr(_))
        )
}

/// Plan the join in `s`'s FROM as a source, and return `s` rewritten to read
/// from it: its FROM a single placeholder, every column reference a key.
pub(crate) fn plan_join_source(
    s: &pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Result<pg_query::protobuf::SelectStmt> {
    // A WHERE on a USING join's merged column is on the side's column it
    // is, as parse analysis binds it (RP-1337).
    let on_sides = crate::using_on::where_on_sides(s, lookup);
    let s = on_sides.as_ref().unwrap_or(s);
    // A constant TRUE ON conjunct is folded away (RP-394), and an inner
    // join's ON conjunct over one table is that table's restriction, as a
    // WHERE conjunct is (RP-391).
    // A table read as `(SELECT * FROM k WHERE ...) k`, as the pull-up
    // leaves an outer join's nullable side filtered below it, is that
    // table, its quals run in its scan as a pulled-up subquery's are
    // (RP-1358): restrictions of a base relation, which `deconstruct_jointree`
    // distributes before the join's own, and no qual of the join's. Not
    // where a name is read twice, whose scans take no pushed conjunct.
    let filtered = crate::subquery_pullup::filtered_relations(s, lookup).filter(|(plain, _)| {
        shared_names(plain).is_empty() && hidden_reused_names(plain).is_empty()
    });
    let (s, below) = match &filtered {
        Some((plain, pushed)) => (plain, pushed.as_slice()),
        None => (s, &[][..]),
    };
    let hoisted = prepare_on_quals(s, lookup);
    let s = hoisted.as_ref().unwrap_or(s);
    // An outer join's ON conjunct over its nullable side alone runs in
    // that side's scan (RP-395).
    let nullable_side = nullable_side_on_conjuncts(s);
    let (s, nullable_pushed) = match &nullable_side {
        Some((rewritten, pushed)) => (rewritten, pushed.as_slice()),
        None => (s, &[][..]),
    };
    // A nested join (one inside a FROM subquery) plans with its own.
    let (mut pushdown, mut nonnullable, mut ec, placed, moved) = pushdown_filters(s, lookup);
    for (alias, _, c) in below {
        let mut c = c.clone();
        strip_qualifier(&mut c);
        pushdown.push((alias.clone(), c));
    }
    let mut nullable_strict: Vec<String> = Vec::new();
    for (alias, _, c) in nullable_pushed {
        for col in on_strict_columns(c, alias) {
            let key = format!("{alias}{SEP}{col}");
            if !nullable_strict.contains(&key) {
                nullable_strict.push(key);
            }
        }
        let mut c = c.clone();
        strip_qualifier(&mut c);
        pushdown.push((alias.clone(), c));
    }
    // The pushdown, NULL-proof and equivalence analyses key a conjunct by
    // its qualifier's name, which here names more than one leaf: the join
    // runs without them, its WHERE over the joined rows.
    let shared = shared_names(s);
    let hidden_reused = hidden_reused_names(s);
    let (pushdown, moved, placed) = if shared.is_empty() && hidden_reused.is_empty() {
        (pushdown, moved, placed)
    } else {
        nonnullable.clear();
        ec = None;
        nullable_strict.clear();
        (Vec::new(), Vec::new(), vec![false; placed.len()])
    };
    let outer_shared = SHARED_NAMES.with(|p| p.replace(shared));
    let outer_hidden = HIDDEN_REUSED.with(|p| p.replace(hidden_reused));
    let outer_pushdown = PUSHDOWN.with(|p| p.replace(pushdown));
    let outer_nonnullable = NONNULLABLE.with(|p| p.replace(nonnullable));
    let outer_ec = EC_PLAN.with(|p| p.replace(ec));
    let outer_whole = WHOLE_ROW_REFS.with(|p| p.replace(whole_row_names(s)));
    let outer_system = SYSTEM_REFS.with(|p| p.replace(system_column_names(s)));
    let outer_empty = EMPTY_JOIN.with(|e| e.replace(keeps_no_row(s, params)));
    let built = build_tree(s, lookup, params);
    EMPTY_JOIN.with(|e| e.set(outer_empty));
    SHARED_NAMES.with(|p| *p.borrow_mut() = outer_shared);
    HIDDEN_REUSED.with(|p| *p.borrow_mut() = outer_hidden);
    PUSHDOWN.with(|p| *p.borrow_mut() = outer_pushdown);
    NONNULLABLE.with(|p| *p.borrow_mut() = outer_nonnullable);
    EC_PLAN.with(|p| *p.borrow_mut() = outer_ec);
    WHOLE_ROW_REFS.with(|p| *p.borrow_mut() = outer_whole);
    SYSTEM_REFS.with(|p| *p.borrow_mut() = outer_system);
    let (tree, scope) = built?;
    if moved.is_empty() {
        return finish_join_source(s, tree, scope, lookup, params, &placed, nullable_strict);
    }
    // The moved conjuncts ran in their leaves; the WHERE keeps the rest,
    // and `placed` the rest's marks, in the same order. `moved` is in WHERE
    // order, so a binary search finds each (RP-388).
    let mut rest = s.clone();
    rest.where_clause = s.where_clause.as_deref().and_then(|w| {
        let mut conjuncts = Vec::new();
        split_and(w, &mut conjuncts);
        let kept: Vec<pg_query::protobuf::Node> = conjuncts
            .into_iter()
            .enumerate()
            .filter(|(i, _)| moved.binary_search(i).is_err())
            .map(|(_, c)| c.clone())
            .collect();
        match kept.len() {
            0 => None,
            1 => kept.into_iter().next().map(Box::new),
            _ => Some(Box::new(pg_query::protobuf::Node {
                node: Some(N::BoolExpr(Box::new(pg_query::protobuf::BoolExpr {
                    boolop: pg_query::protobuf::BoolExprType::AndExpr as i32,
                    args: kept,
                    location: -1,
                    ..Default::default()
                }))),
            })),
        }
    });
    let placed: Vec<bool> = placed
        .iter()
        .enumerate()
        .filter(|(i, _)| moved.binary_search(i).is_err())
        .map(|(_, p)| *p)
        .collect();
    finish_join_source(&rest, tree, scope, lookup, params, &placed, nullable_strict)
}

thread_local! {
    /// Whether the join being planned is one [`keeps_no_row`] tells of: its
    /// leaves are read `WHERE false`.
    static EMPTY_JOIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn false_const() -> pg_query::protobuf::Node {
    pg_query::protobuf::Node {
        node: Some(N::AConst(pg_query::protobuf::AConst {
            isnull: false,
            location: -1,
            val: Some(pg_query::protobuf::a_const::Val::Boolval(
                pg_query::protobuf::Boolean { boolval: false },
            )),
        })),
    }
}

/// Whether a WHERE conjunct that is false or NULL by itself drops every row
/// of `s`, which PostgreSQL then plans as a `Result` with `One-Time Filter:
/// false` (`relation_excluded_by_constraints`): no relation of it is read.
fn keeps_no_row(s: &pg_query::protobuf::SelectStmt, params: &[Bson]) -> bool {
    let Some(w) = s.where_clause.as_deref() else {
        return false;
    };
    let mut conjuncts = Vec::new();
    split_and(w, &mut conjuncts);
    conjuncts.iter().any(|c| {
        !crate::initplan::reads_init_plan(c)
            && crate::folds_to_constant(c)
            && matches!(crate::constant_where(c, params), Ok(false))
    })
}

/// The names of `s`'s FROM that `checkNameSpaceConflicts` lets two items
/// share: every item of the name an unaliased relation, no two the same
/// relation (`select 1 from s1.t join s2.t on true`). Any other repeat is
/// left to the 42712 the leaves raise.
fn shared_names(s: &pg_query::protobuf::SelectStmt) -> Vec<String> {
    // (name, the relation of an unaliased table; None for any other item)
    fn walk(n: &pg_query::protobuf::Node, out: &mut Vec<(String, Option<String>)>) {
        match n.node.as_ref() {
            Some(N::RangeVar(r)) => match r.alias.as_ref() {
                Some(a) if crate::schemas::alias_written(r) => {
                    out.push((a.aliasname.clone(), None))
                }
                Some(a) => out.push((a.aliasname.clone(), Some(r.relname.clone()))),
                None => out.push((r.relname.clone(), Some(r.relname.clone()))),
            },
            Some(N::JoinExpr(j)) => {
                if let Some(l) = j.larg.as_deref() {
                    walk(l, out);
                }
                if let Some(r) = j.rarg.as_deref() {
                    walk(r, out);
                }
                for a in j.alias.iter().chain(j.join_using_alias.iter()) {
                    out.push((a.aliasname.clone(), None));
                }
            }
            Some(N::RangeSubselect(rs)) => {
                if let Some(a) = rs.alias.as_ref() {
                    out.push((a.aliasname.clone(), None));
                }
            }
            Some(N::RangeFunction(rf)) => {
                if let Some(name) = rf
                    .alias
                    .as_ref()
                    .map(|a| a.aliasname.clone())
                    .or_else(|| range_function_name(rf))
                {
                    out.push((name, None));
                }
            }
            _ => {}
        }
    }
    let mut items = Vec::new();
    for f in &s.from_clause {
        walk(f, &mut items);
    }
    let mut shared: Vec<String> = Vec::new();
    for (name, _) in &items {
        if shared.contains(name) {
            continue;
        }
        let same: Vec<&Option<String>> = items
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, r)| r)
            .collect();
        let relations: Vec<&String> = same.iter().filter_map(|r| r.as_ref()).collect();
        let distinct = relations
            .iter()
            .enumerate()
            .all(|(i, r)| !relations[..i].contains(r));
        if same.len() > 1 && relations.len() == same.len() && distinct {
            shared.push(name.clone());
        }
    }
    shared
}

/// The names of `s`'s FROM that an aliased JOIN hides and another FROM
/// item reuses (`(fs join fe) as j, fs`), which PostgreSQL allows: the
/// alias hides the sides' names, so the two never meet in one namespace.
/// Only names every item of which is a leaf (a table, a subquery, a
/// function): their leaves are keyed apart (a joined row is keyed by its
/// leaf's base, which would otherwise be the name for both); a JOIN's own
/// alias is still refused by name.
fn hidden_reused_names(s: &pg_query::protobuf::SelectStmt) -> Vec<String> {
    // (name, is a leaf, inside an aliased JOIN)
    fn walk(n: &pg_query::protobuf::Node, inside: bool, out: &mut Vec<(String, bool, bool)>) {
        match n.node.as_ref() {
            Some(N::RangeVar(r)) => {
                let name = r
                    .alias
                    .as_ref()
                    .map(|a| a.aliasname.clone())
                    .filter(|a| !a.is_empty())
                    .unwrap_or_else(|| r.relname.clone());
                out.push((name, true, inside));
            }
            Some(N::JoinExpr(j)) => {
                let side_inside = inside || j.alias.is_some();
                for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                    walk(side, side_inside, out);
                }
                for a in j.join_using_alias.iter() {
                    out.push((a.aliasname.clone(), false, side_inside));
                }
                if let Some(a) = j.alias.as_ref() {
                    out.push((a.aliasname.clone(), false, inside));
                }
            }
            Some(N::RangeSubselect(rs)) => {
                if let Some(a) = rs.alias.as_ref() {
                    out.push((a.aliasname.clone(), true, inside));
                }
            }
            Some(N::RangeFunction(rf)) => {
                if let Some(name) = rf
                    .alias
                    .as_ref()
                    .map(|a| a.aliasname.clone())
                    .or_else(|| range_function_name(rf))
                {
                    out.push((name, true, inside));
                }
            }
            _ => {}
        }
    }
    let mut items = Vec::new();
    for f in &s.from_clause {
        walk(f, false, &mut items);
    }
    let mut out: Vec<String> = Vec::new();
    for (name, _, _) in &items {
        let same: Vec<_> = items.iter().filter(|(n, _, _)| n == name).collect();
        if !out.contains(name)
            && same.len() > 1
            && same.iter().all(|(_, leaf, _)| *leaf)
            && same.iter().any(|(_, _, inside)| *inside)
        {
            out.push(name.clone());
        }
    }
    out
}

fn hidden_reused(name: &str) -> bool {
    HIDDEN_REUSED.with(|n| n.borrow().iter().any(|n| n == name))
}

/// `checkNameSpaceConflicts` over `s`'s FROM, for a statement whose SELECT
/// is stored rather than planned (a view): two items of one name are 42712
/// unless both are unaliased and different relations. An aliased JOIN
/// shows only its alias above it; inside, its items are checked as a level
/// of their own.
pub(crate) fn check_namespace_conflicts(s: &pg_query::protobuf::SelectStmt) -> Result<()> {
    fn level(n: &pg_query::protobuf::Node, out: &mut Vec<(String, Option<String>)>) -> Result<()> {
        match n.node.as_ref() {
            Some(N::RangeVar(r)) => out.push(match r.alias.as_ref() {
                Some(a) if crate::schemas::alias_written(r) => (a.aliasname.clone(), None),
                Some(a) => (a.aliasname.clone(), Some(r.relname.clone())),
                None => (r.relname.clone(), Some(r.relname.clone())),
            }),
            Some(N::JoinExpr(j)) => {
                let mut inner = Vec::new();
                for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                    level(side, &mut inner)?;
                }
                if let Some(u) = j.join_using_alias.as_ref() {
                    inner.push((u.aliasname.clone(), None));
                }
                match j.alias.as_ref() {
                    Some(a) => {
                        conflicts(&inner)?;
                        out.push((a.aliasname.clone(), None));
                    }
                    None => out.extend(inner),
                }
            }
            Some(N::RangeSubselect(rs)) => {
                if let Some(a) = rs.alias.as_ref() {
                    out.push((a.aliasname.clone(), None));
                }
            }
            Some(N::RangeFunction(rf)) => {
                if let Some(name) = rf
                    .alias
                    .as_ref()
                    .map(|a| a.aliasname.clone())
                    .or_else(|| range_function_name(rf))
                {
                    out.push((name, None));
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn conflicts(items: &[(String, Option<String>)]) -> Result<()> {
        for (i, (name, rel)) in items.iter().enumerate() {
            for (other, other_rel) in &items[..i] {
                let exempt = matches!((rel, other_rel), (Some(a), Some(b)) if a != b);
                if other == name && !exempt {
                    return Err(Error::Sqlstate(
                        "42712",
                        format!("table name \"{name}\" specified more than once"),
                    ));
                }
            }
        }
        Ok(())
    }
    let mut items = Vec::new();
    for f in &s.from_clause {
        level(f, &mut items)?;
    }
    conflicts(&items)
}

/// The key base of an unaliased leaf of a shared name: its relation's
/// stored key, its schema separated by a character no key splits on.
fn relation_key_base(relation: &str) -> String {
    relation.replace('.', "\u{1e}")
}

/// The names `s` may refer to as a whole row: a one-part column reference,
/// or `name.*` anywhere but as a select-list item of its own (which is the
/// columns, not the row). A name that turns out to be a column costs only
/// the unread row column of a leaf of that name.
fn whole_row_names(s: &pg_query::protobuf::SelectStmt) -> Vec<String> {
    let out: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
    // The same nodes `rewrite_expr` walks (`walk_expr`), so that every
    // reference it rewrites was seen here.
    let note = |n: &pg_query::protobuf::Node| {
        if let Some(N::ColumnRef(c)) = n.node.as_ref() {
            let name = match c.fields.as_slice() {
                [f] => f.node.as_ref(),
                [f, star] if matches!(star.node.as_ref(), Some(N::AStar(_))) => f.node.as_ref(),
                _ => None,
            };
            if let Some(N::String(sv)) = name {
                let mut out = out.borrow_mut();
                if !out.contains(&sv.sval) {
                    out.push(sv.sval.clone());
                }
            }
        }
        false
    };
    for t in &s.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_ref() else {
            continue;
        };
        let Some(v) = rt.val.as_deref() else {
            continue;
        };
        let lone_star = matches!(v.node.as_ref(), Some(N::ColumnRef(c))
            if matches!(c.fields.last().and_then(|f| f.node.as_ref()), Some(N::AStar(_))));
        if !lone_star {
            expr_any(v, &note);
        }
    }
    for n in s
        .where_clause
        .as_deref()
        .into_iter()
        .chain(s.having_clause.as_deref())
        .chain(&s.group_clause)
        .chain(&s.sort_clause)
        .chain(&s.distinct_clause)
        .chain(&s.window_clause)
    {
        expr_any(n, &note);
    }
    // The ON clauses of the FROM's joins.
    fn on_quals(item: &pg_query::protobuf::Node, note: &dyn Fn(&pg_query::protobuf::Node) -> bool) {
        if let Some(N::JoinExpr(j)) = item.node.as_ref() {
            if let Some(q) = j.quals.as_deref() {
                expr_any(q, note);
            }
            for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                on_quals(side, note);
            }
        }
    }
    for item in &s.from_clause {
        on_quals(item, &note);
    }
    // The arguments of a FROM function, which reads the items to its left
    // (`from jsonb_array_elements(t.a) e, jsonb_array_elements(e) f`), and
    // the body of a LATERAL subquery.
    fn from_args(
        item: &pg_query::protobuf::Node,
        note: &dyn Fn(&pg_query::protobuf::Node) -> bool,
        out: &mut Vec<String>,
    ) {
        match item.node.as_ref() {
            Some(N::JoinExpr(j)) => {
                for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                    from_args(side, note, out);
                }
            }
            Some(N::RangeFunction(rf)) => {
                for f in &rf.functions {
                    if let Some(N::List(l)) = f.node.as_ref() {
                        if let Some(call) = l.items.first() {
                            expr_any(call, note);
                        }
                    }
                }
            }
            Some(N::RangeSubselect(rs)) if rs.lateral => {
                if let Some(N::SelectStmt(inner)) =
                    rs.subquery.as_deref().and_then(|q| q.node.as_ref())
                {
                    out.extend(whole_row_names(inner));
                }
            }
            _ => {}
        }
    }
    let mut nested = Vec::new();
    for item in &s.from_clause {
        from_args(item, &note, &mut nested);
    }
    let mut out = out.into_inner();
    for n in nested {
        if !out.contains(&n) {
            out.push(n);
        }
    }
    out
}

/// The system columns (`ctid`, `xmin`, ...) `s` names anywhere.
/// `tableoid` is an expression by now (`partitions::rewrite_tableoid`).
fn system_column_names(s: &pg_query::protobuf::SelectStmt) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (n, _, _, _) in N::SelectStmt(Box::new(s.clone())).nodes() {
        let pg_query::NodeRef::ColumnRef(c) = n else {
            continue;
        };
        if let Some(N::String(name)) = c.fields.last().and_then(|f| f.node.as_ref()) {
            if TableDef::is_system_column_name(&name.sval)
                && name.sval != "tableoid"
                && !out.contains(&name.sval)
            {
                out.push(name.sval.clone());
            }
        }
    }
    out
}

/// Is `alias` named as a whole row by the join being built?
fn whole_row_named(alias: &str) -> bool {
    // A leaf keyed apart (`hidden_reused_names`) is named by its name.
    let alias = alias.split_once('\u{1d}').map_or(alias, |(n, _)| n);
    WHOLE_ROW_REFS.with(|w| w.borrow().iter().any(|n| n == alias))
}

/// The name of a leaf's whole-row column: no reference can name it, and
/// `*`, NATURAL and USING skip it (`bare` and `star` are false).
const WHOLE_ROW_COLUMN: &str = "\u{1f}row";

/// `SELECT *, <name> AS <row column>` over `item`: the leaf's rows with its
/// whole row beside them, built at the scan as PostgreSQL builds a
/// whole-row Var there, so that an outer join NULL-extends it to NULL
/// rather than to a row of NULLs.
fn with_whole_row_target(select: &mut pg_query::protobuf::SelectStmt, name: &str) {
    select.target_list.push(pg_query::protobuf::Node {
        node: Some(N::ResTarget(Box::new(pg_query::protobuf::ResTarget {
            name: WHOLE_ROW_COLUMN.to_string(),
            val: Some(Box::new(pg_query::protobuf::Node {
                node: Some(key_ref(name.to_string(), -1)),
            })),
            location: -1,
            ..Default::default()
        }))),
    });
}

fn build_tree(
    s: &pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Result<(JoinNode, Scope)> {
    let mut scope = Scope::default();
    let mut items: Vec<(JoinNode, Vec<ScopeCol>)> = Vec::new();
    for item in &s.from_clause {
        let left = (!items.is_empty()).then(|| scope.clone());
        let (node, item_scope) = build(item, lookup, params, &mut scope.aliases, left.as_ref())?;
        scope.cols.extend(item_scope.cols.iter().cloned());
        scope.hidden.extend(item_scope.hidden.iter().cloned());
        scope
            .using_aliases
            .extend(item_scope.using_aliases.iter().cloned());
        scope.rows.extend(item_scope.rows.iter().cloned());
        items.push((node, item_scope.cols));
    }
    if items.is_empty() {
        return Err(Error::Parse("empty FROM".into()));
    }
    // `FROM a, b, c`: cross joins, combined in the order that lets each
    // join hash on a WHERE equality to what is already joined (see
    // `join_order`); left to right when nothing connects them.
    let lateral = items.iter().any(|(n, _)| !outer_keys(n).is_empty());
    let equalities = if lateral {
        Vec::new()
    } else {
        let cols: Vec<Vec<(String, String, String, String)>> = items
            .iter()
            .map(|(_, cols)| {
                cols.iter()
                    .map(|c| {
                        (
                            c.alias.clone(),
                            c.name.clone(),
                            c.key.clone(),
                            if c.bare {
                                c.pg_type.clone()
                            } else {
                                String::new()
                            },
                        )
                    })
                    .collect()
            })
            .collect();
        crate::join_order::where_equalities(s.where_clause.as_deref(), &cols)
    };
    let order = crate::join_order::order(items.len(), &equalities);
    let mut slots: Vec<Option<JoinNode>> = items.into_iter().map(|(n, _)| Some(n)).collect();
    let mut joined: Vec<usize> = Vec::new();
    let mut tree: Option<JoinNode> = None;
    for i in order {
        let node = slots[i].take().expect("each item joined once");
        tree = Some(match tree {
            None => node,
            Some(left) => JoinNode::Join {
                ec: EC_PLAN.with(|p| {
                    p.borrow()
                        .as_ref()
                        .and_then(|plan| plan.for_join(&keys_of(&left), &keys_of(&node)))
                }),
                kind: JoinKind::Inner,
                left_keys: keys_of(&left),
                right_keys: keys_of(&node),
                left: Box::new(left),
                right: Box::new(node),
                on: None,
                on_aliases: Vec::new(),
                on_other: false,
                on_filters: Vec::new(),
                // The WHERE still decides every row; these only narrow the
                // candidates a left row is paired with.
                equi: crate::join_order::pairs_between(&equalities, &joined, i),
                equi_reversed: crate::join_order::pairs_reversed(&equalities, &joined, i),
                merged: Vec::new(),
                expr_keys: Vec::new(),
            },
        });
        joined.push(i);
    }
    let tree = tree.expect("a non-empty FROM");
    Ok((tree, scope))
}

/// The joined-row key of the integer column the WHERE conjunct `c`, its
/// columns rewritten to keys, equates to an integer constant: the
/// `column = constant` PostgreSQL makes an equivalence class of. `None` for
/// any other.
///
/// The operator decides, not the rows it keeps: `IN (2)` of one member is a
/// plain `=` (`transformAExprIn`) and `NOT (b <> 2)` is its negator
/// (`negate_clause`), while `IS NOT DISTINCT FROM 2` and `= ANY ('{2}')`
/// are no equality operator's, though all lower to the same filters. A
/// numeric or float constant compares the column's cast, another
/// expression's class.
fn const_key(c: &pg_query::protobuf::Node, scope: &Scope, params: &[Bson]) -> Option<String> {
    use pg_query::protobuf::{AExprKind, BoolExprType, Node};
    fn is_const(n: &Node) -> bool {
        match n.node.as_ref() {
            Some(N::ParamRef(_)) => true,
            Some(N::TypeCast(t)) => t.arg.as_deref().is_some_and(is_const),
            _ => folds_to_constant(n),
        }
    }
    let int = |t: &str| matches!(t, "int2" | "int4" | "int8");
    let fixed = |column: &Node, value: &Node| -> Option<String> {
        let Some(N::ColumnRef(r)) = column.node.as_ref() else {
            return None;
        };
        let key = column_ref_name(r).filter(|_| r.fields.len() == 1)?;
        if !int(&scope.cols.iter().find(|c| c.key == key)?.pg_type) || !is_const(value) {
            return None;
        }
        let v = const_value(value, params).ok()?;
        let typed = unknown_operand(Some(value)) || int(&static_type(value, &v));
        (v != Bson::Null && typed).then_some(key)
    };
    let pair = |e: &pg_query::protobuf::AExpr| {
        let (l, r) = (e.lexpr.as_deref()?, e.rexpr.as_deref()?);
        fixed(l, r).or_else(|| fixed(r, l))
    };
    let is = |e: &pg_query::protobuf::AExpr, kind: AExprKind, names: &[&str]| {
        e.kind == kind as i32
            && operator_name(e).is_ok_and(|op| names.contains(&op) && !user_ops::defines(op))
    };
    match c.node.as_ref()? {
        N::AExpr(e) if is(e, AExprKind::AexprOp, &["="]) => pair(e),
        N::AExpr(e) if is(e, AExprKind::AexprIn, &["="]) => {
            match e.rexpr.as_deref()?.node.as_ref()? {
                N::List(l) => match l.items.as_slice() {
                    [one] => fixed(e.lexpr.as_deref()?, one),
                    _ => None,
                },
                _ => None,
            }
        }
        N::BoolExpr(b) if b.boolop == BoolExprType::NotExpr as i32 => {
            match b.args.first()?.node.as_ref()? {
                N::AExpr(e) if is(e, AExprKind::AexprOp, &["<>", "!="]) => pair(e),
                _ => None,
            }
        }
        _ => None,
    }
}

fn finish_join_source(
    s: &pg_query::protobuf::SelectStmt,
    tree: JoinNode,
    scope: Scope,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
    placed: &[bool],
    nullable_strict: Vec<String>,
) -> Result<pg_query::protobuf::SelectStmt> {
    let spanning: Vec<&pg_query::protobuf::Node> = match s.where_clause.as_deref() {
        Some(w) => {
            let mut conjuncts = Vec::new();
            split_and(w, &mut conjuncts);
            conjuncts
                .into_iter()
                .filter(|c| single_alias(c, &|_| None).is_none())
                .collect()
        }
        None => Vec::new(),
    };
    // Each spanning conjunct's tables (by qualified column reference).
    let where_span_aliases: Vec<Vec<String>> = spanning
        .iter()
        .map(|c| {
            let mut out: Vec<String> = Vec::new();
            let mut node = (*c).clone();
            let _ = walk_expr(&mut node, &mut |x| {
                if let Some(N::ColumnRef(cr)) = x.node.as_ref() {
                    if let [q, _] = cr.fields.as_slice() {
                        if let Some(N::String(q)) = q.node.as_ref() {
                            if !out.contains(&q.sval) {
                                out.push(q.sval.clone());
                            }
                        }
                    }
                }
                Ok(())
            });
            out
        })
        .collect();
    // An `=` with an operand reading no table is no join clause: its
    // equivalence class has a constant, whose member over both tables
    // `generate_base_implied_equalities_const` makes a join filter
    // (`e.a + k.a = 10`, RP-1946).
    let where_spans_equality = spanning.iter().any(|c| {
        matches!(c.node.as_ref(), Some(N::AExpr(e))
            if e.kind == pg_query::protobuf::AExprKind::AexprOp as i32
                && operator_name(e) == Ok("=")
                && e.lexpr.as_deref().is_some_and(reads_column)
                && e.rexpr.as_deref().is_some_and(reads_column))
    });
    // A USING column merged as one side's own (`buildMergedJoinVar`) has that
    // side's key: one field, whichever name reads it.
    let mut listed = std::collections::HashSet::new();
    let def = TableDef::new(
        "",
        scope
            .cols
            .iter()
            .filter(|c| listed.insert(&c.key))
            .map(|c| {
                let mut col = Column::new(&c.key, &c.pg_type, false);
                col.source = c.source;
                col.typmod = c.typmod;
                col
            })
            .collect(),
    );
    let mut out = s.clone();
    rewrite_query(&mut out, &scope)?;
    // The WHERE's conjuncts over more than one table, as row expressions over
    // the joined keys, for the join order search to apply where PostgreSQL
    // evaluates each: as a join filter of the first join holding its tables.
    // Its equalities between two tables' columns, as joined-key pairs: each
    // an equivalence class PostgreSQL joins on, a clause between them.
    let where_equalities: Vec<(String, String)> = match out.where_clause.as_deref() {
        Some(w) => {
            let mut conjuncts = Vec::new();
            split_and(w, &mut conjuncts);
            conjuncts
                .into_iter()
                .filter_map(|c| {
                    let Some(N::AExpr(e)) = c.node.as_ref() else {
                        return None;
                    };
                    if e.kind != pg_query::protobuf::AExprKind::AexprOp as i32
                        || operator_name(e) != Ok("=")
                    {
                        return None;
                    }
                    let key = |x: Option<&pg_query::protobuf::Node>| match x?.node.as_ref()? {
                        N::ColumnRef(c) if c.fields.len() == 1 => column_ref_name(c),
                        _ => None,
                    };
                    let (l, r) = (key(e.lexpr.as_deref())?, key(e.rexpr.as_deref())?);
                    let alias = |k: &str| k.split_once(SEP).map(|(a, _)| a.to_string());
                    (alias(&l)? != alias(&r)?).then_some((l, r))
                })
                .collect()
        }
        None => Vec::new(),
    };
    let where_const_keys: Vec<String> = match out.where_clause.as_deref() {
        Some(w) => {
            let mut conjuncts = Vec::new();
            split_and(w, &mut conjuncts);
            conjuncts
                .into_iter()
                .filter_map(|c| const_key(c, &scope, params))
                .collect()
        }
        None => Vec::new(),
    };
    let mut tree_leaves = Vec::new();
    leaf_nodes(&tree, &mut tree_leaves);
    let where_filters: Vec<JoinFilter> = match out.where_clause.as_deref() {
        Some(w) => {
            let mut conjuncts = Vec::new();
            split_and(w, &mut conjuncts);
            conjuncts
                .into_iter()
                .filter_map(|c| {
                    let aliases = key_aliases(c);
                    if aliases.len() < 2 {
                        return None;
                    }
                    let (kind, ops) = filter_kind_and_ops(c, &scope, params);
                    let expr = on_expr(c, &scope, params).ok()?;
                    Some(JoinFilter {
                        aliases,
                        expr,
                        kind,
                        ops,
                        startup_ops: qual_startup_operators(c),
                        bounds: key_bounds(c, &scope, params),
                        inequality_keys: inequality_keys(c, &scope, params),
                        operands: op_operands(c, &scope, params),
                        restrict: None,
                        or_arms: or_restrictions(c, &tree_leaves, lookup, params),
                    })
                })
                .collect()
        }
        None => Vec::new(),
    };
    // Each conjunct pushed or folded (`placed`, in WHERE order), or over
    // two or more tables.
    let where_modelled = match out.where_clause.as_deref() {
        Some(w) => {
            let mut conjuncts = Vec::new();
            split_and(w, &mut conjuncts);
            conjuncts.len() == placed.len()
                && conjuncts
                    .iter()
                    .zip(placed)
                    .all(|(c, p)| *p || key_aliases(c).len() >= 2)
        }
        None => true,
    };
    let needed = {
        let mut above = out.clone();
        above.where_clause = None;
        above.from_clause.clear();
        let node = N::SelectStmt(Box::new(above));
        // In the order the query's text first reads each, as
        // `build_base_rel_tlists` adds them to a table's target list
        // (`pull_var_clause` over the target list, depth first), which
        // lays out the tuples a hash join stores (`hash_grown_order`);
        // `nodes()` walks breadth first.
        let mut refs: Vec<(i32, String)> = Vec::new();
        for (n, _, _, _) in node.nodes() {
            if let pg_query::NodeRef::ColumnRef(c) = n {
                if let [f] = c.fields.as_slice() {
                    if let Some(N::String(k)) = f.node.as_ref() {
                        if k.sval.contains(SEP) {
                            refs.push((c.location, k.sval.clone()));
                        }
                    }
                }
            }
        }
        refs.sort_by_key(|(at, _)| *at);
        let mut keys: Vec<String> = Vec::new();
        for (_, k) in refs {
            if !keys.contains(&k) {
                keys.push(k);
            }
        }
        keys
    };
    let read: Vec<(&str, &str, i32)> = needed
        .iter()
        .filter_map(|k| {
            let c = scope.cols.iter().find(|c| c.key == *k)?;
            Some((k.as_str(), c.pg_type.as_str(), c.typmod))
        })
        .collect();
    let tree = crate::func_join::reorder(tree, s, params, &read);
    let project = projection(&out, &scope, &tree, &where_filters, &where_equalities);
    let name = PLANNED_JOINS.with(|j| {
        let mut j = j.borrow_mut();
        let name = format!("{SEP}join{SEP}{}", j.len());
        j.push((
            name.clone(),
            SubSource {
                alias: String::new(),
                plan: Box::new(Statement::JoinRows(Box::new(JoinRows {
                    tree,
                    def: def.clone(),
                    where_spans_equality,
                    where_span_aliases,
                    where_filters,
                    where_equalities,
                    where_const_keys,
                    where_modelled,
                    needed,
                    project,
                    nullable_strict: nullable_strict
                        .into_iter()
                        .filter(|k| scope.cols.iter().any(|c| c.key == *k))
                        .collect(),
                }))),
                def,
                unread: Vec::new(),
            },
        ));
        name
    });
    out.from_clause = vec![pg_query::protobuf::Node {
        node: Some(N::RangeVar(pg_query::protobuf::RangeVar {
            relname: name,
            inh: true,
            relpersistence: "p".into(),
            ..Default::default()
        })),
    }];
    Ok(out)
}

/// Register an already-planned source under a placeholder FROM name, for a
/// rewrite that has to hand the planner a source it cannot express as SQL.
pub(crate) fn register_source(src: SubSource) -> String {
    PLANNED_JOINS.with(|j| {
        let mut j = j.borrow_mut();
        let name = format!("{SEP}source{SEP}{}", j.len());
        j.push((name.clone(), src));
        name
    })
}

/// A FROM item naming a registered source, known in its level as `alias`.
pub(crate) fn placeholder_from(name: String, alias: String) -> pg_query::protobuf::Node {
    pg_query::protobuf::Node {
        node: Some(N::RangeVar(pg_query::protobuf::RangeVar {
            relname: name,
            alias: Some(pg_query::protobuf::Alias {
                aliasname: alias,
                colnames: Vec::new(),
            }),
            inh: true,
            relpersistence: "p".into(),
            ..Default::default()
        })),
    }
}

/// How many join sources are planned so far (see [`truncate_planned_joins`]).
pub(crate) fn planned_joins_len() -> usize {
    PLANNED_JOINS.with(|j| j.borrow().len())
}

/// Forget the join sources planned after the first `n`: a trial plan's.
pub(crate) fn truncate_planned_joins(n: usize) {
    PLANNED_JOINS.with(|j| j.borrow_mut().truncate(n));
}

/// One statement's planning: the join sources it plans are forgotten when it
/// ends, and those of a statement whose planning this one runs inside are kept.
pub(crate) struct PlannedJoins(usize);

impl PlannedJoins {
    pub(crate) fn of_a_statement() -> Self {
        Self(planned_joins_len())
    }
}

impl Drop for PlannedJoins {
    fn drop(&mut self) {
        truncate_planned_joins(self.0);
    }
}

/// A message naming a joined column by its key reads `j.id`, as PostgreSQL
/// would print it, rather than carrying the separator to the client.
pub(crate) fn unmangle(e: Error) -> Error {
    let text = e.to_string();
    if !text.contains(SEP) {
        return e;
    }
    Error::Sqlstate(e.sqlstate(), text.replace(SEP, "."))
}

/// Every joined-row key `node`'s rows carry.
pub fn node_keys(node: &JoinNode) -> Vec<String> {
    keys_of(node)
}

/// A USING join's merged column `key` of `tree` as EXPLAIN prints the Var
/// `buildMergedJoinVar` made of it: the `COALESCE` of both sides' columns
/// under a FULL join, the preserved side's column otherwise, each side's
/// column qualified by its relation (RP-1338). `None` when no join of the
/// tree merges it.
pub fn merged_column_text(key: &str, tree: &JoinNode) -> Option<String> {
    let JoinNode::Join {
        kind,
        left,
        right,
        merged,
        ..
    } = tree
    else {
        return None;
    };
    let side = |field: &str, below: &JoinNode| {
        merged_column_text(field, below).unwrap_or_else(|| {
            field
                .split(SEP)
                .map(crate::scalar::quote_identifier)
                .collect::<Vec<_>>()
                .join(".")
        })
    };
    match merged.iter().find(|(m, _, _)| m == key) {
        Some((_, l, r)) if *kind == JoinKind::Full => {
            Some(format!("COALESCE({}, {})", side(l, left), side(r, right)))
        }
        Some((_, l, _)) => Some(side(l, left)),
        None => merged_column_text(key, left).or_else(|| merged_column_text(key, right)),
    }
}

/// Each merged column of `tree`, with its [`merged_column_text`].
pub fn merged_column_texts(tree: &JoinNode) -> Vec<(String, String)> {
    fn walk(node: &JoinNode, root: &JoinNode, out: &mut Vec<(String, String)>) {
        if let JoinNode::Join {
            left,
            right,
            merged,
            ..
        } = node
        {
            for (m, _, _) in merged {
                if let Some(text) = merged_column_text(m, root) {
                    out.push((m.clone(), text));
                }
            }
            walk(left, root, out);
            walk(right, root, out);
        }
    }
    let mut out = Vec::new();
    walk(tree, tree, &mut out);
    out
}

fn keys_of(node: &JoinNode) -> Vec<String> {
    match node {
        JoinNode::Leaf { columns, .. } => columns.iter().map(|(k, _)| k.clone()).collect(),
        JoinNode::Lateral { columns, .. } => columns.iter().map(|(k, _)| k.clone()).collect(),
        JoinNode::Join {
            left_keys,
            right_keys,
            merged,
            ..
        } => merged
            .iter()
            .map(|(k, _, _)| k.clone())
            .chain(left_keys.iter().cloned())
            .chain(right_keys.iter().cloned())
            .collect(),
    }
}

/// Plan one FROM item: a leaf, or a JOIN of two.
fn build(
    item: &pg_query::protobuf::Node,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
    aliases: &mut Vec<String>,
    left: Option<&Scope>,
) -> Result<(JoinNode, Scope)> {
    let (node, mut scope) = build_item(item, lookup, params, aliases, left)?;
    // `f(...) AS g (i)` of a scalar function: `g` is no row but that one
    // value (`transformWholeRowRef`, a function returning a base type).
    if let Some(N::RangeFunction(rf)) = item.node.as_ref() {
        let scalar = rf.functions.len() == 1
            && !rf.ordinality
            && range_function_call(rf).is_some_and(|c| crate::function_column_name(c).is_none());
        let alias = rf.alias.as_ref().map(|a| a.aliasname.as_str());
        if let (true, Some(alias), [col], []) =
            (scalar, alias, scope.cols.as_slice(), scope.rows.as_slice())
        {
            if col.name != alias && crate::user_composite(&col.pg_type).is_none() {
                let row = (alias.to_string(), WholeRow::Column(col.key.clone()));
                scope.rows.push(row);
            }
        }
    }
    Ok((node, scope))
}

/// [`build`], before a scalar function's alias is given its value.
fn build_item(
    item: &pg_query::protobuf::Node,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
    aliases: &mut Vec<String>,
    left: Option<&Scope>,
) -> Result<(JoinNode, Scope)> {
    if let Some(left) = left {
        if let Some(lateral) = lateral_leaf(item, left, lookup, params, aliases)? {
            return Ok(lateral);
        }
    }
    match item.node.as_ref() {
        Some(N::JoinExpr(j)) => build_join(j, lookup, params, aliases, left),
        Some(N::RangeVar(r)) => {
            let alias = r
                .alias
                .as_ref()
                .map(|a| a.aliasname.clone())
                .filter(|a| !a.is_empty())
                .unwrap_or_else(|| r.relname.clone());
            let table = relation_name(r);
            if lookup(&table).is_none() {
                return Err(Error::UndefinedTable(table));
            }
            let mut rv = r.clone();
            rv.alias = None;
            let colnames = r
                .alias
                .as_ref()
                .map(|a| a.colnames.clone())
                .unwrap_or_default();
            // Only a leaf whose columns keep their names takes a filter:
            // the pushed conjunct names the table's own columns.
            let filter = if colnames.is_empty() {
                pushed_filter(&alias)
            } else {
                None
            };
            // One of several unaliased items of this name: keyed by its
            // relation, still named by the name (`checkNameSpaceConflicts`).
            let shared = SHARED_NAMES.with(|n| n.borrow().contains(&alias));
            // A name an aliased JOIN hides and another item reuses: each
            // leaf of it keyed apart, still named by the name.
            let rekeyed = !shared && hidden_reused(&alias);
            let base = if shared {
                relation_key_base(&r.relname)
            } else if rekeyed {
                let n = REKEYED.with(|c| {
                    let n = c.get();
                    c.set(n + 1);
                    n
                });
                format!("{alias}\u{1d}{n}")
            } else {
                alias.clone()
            };
            let (node, mut scope) = leaf_filtered(
                pg_query::protobuf::Node {
                    node: Some(N::RangeVar(rv)),
                },
                &base,
                &colnames,
                lookup,
                params,
                aliases,
                filter,
            )?;
            if shared || rekeyed {
                // The namespace holds the name, as each such item's entry.
                if let Some(a) = aliases.iter_mut().rev().find(|a| **a == base) {
                    *a = alias.clone();
                }
                scope.aliases = vec![alias.clone()];
                for c in &mut scope.cols {
                    if c.qual == base {
                        c.qual = alias.clone();
                    }
                }
                for (a, _) in &mut scope.rows {
                    if *a == base {
                        *a = alias.clone();
                    }
                }
            }
            Ok((node, scope))
        }
        Some(N::RangeSubselect(rs)) => {
            // LATERAL with nothing to its left is an ordinary subquery.
            let mut rs = rs.clone();
            rs.lateral = false;
            // A subquery of a join that keeps no row is read `WHERE false`.
            if EMPTY_JOIN.with(std::cell::Cell::get) {
                let mut body = (*rs).clone();
                body.alias = Some(pg_query::protobuf::Alias {
                    aliasname: "__empty".into(),
                    colnames: Vec::new(),
                });
                rs.subquery = Some(Box::new(pg_query::protobuf::Node {
                    node: Some(N::SelectStmt(Box::new(pg_query::protobuf::SelectStmt {
                        target_list: vec![star_target()],
                        from_clause: vec![pg_query::protobuf::Node {
                            node: Some(N::RangeSubselect(Box::new(body))),
                        }],
                        where_clause: Some(Box::new(false_const())),
                        limit_option: pg_query::protobuf::LimitOption::Default as i32,
                        op: pg_query::protobuf::SetOperation::SetopNone as i32,
                        ..Default::default()
                    }))),
                }));
            }
            // Named as a whole row: planned as `SELECT *, s FROM (...) s`,
            // its row (a record, a view's row type) a column of its own.
            let alias = rs.alias.as_ref().map(|a| a.aliasname.clone());
            let whole_row = alias.as_deref().is_some_and(whole_row_named);
            let rs = match alias {
                Some(alias) if whole_row => {
                    let mut select = pg_query::protobuf::SelectStmt {
                        target_list: vec![star_target()],
                        from_clause: vec![pg_query::protobuf::Node {
                            node: Some(N::RangeSubselect(rs)),
                        }],
                        limit_option: pg_query::protobuf::LimitOption::Default as i32,
                        op: pg_query::protobuf::SetOperation::SetopNone as i32,
                        ..Default::default()
                    };
                    with_whole_row_target(&mut select, &alias);
                    Box::new(pg_query::protobuf::RangeSubselect {
                        lateral: false,
                        subquery: Some(Box::new(pg_query::protobuf::Node {
                            node: Some(N::SelectStmt(Box::new(select))),
                        })),
                        alias: Some(pg_query::protobuf::Alias {
                            aliasname: alias,
                            colnames: Vec::new(),
                        }),
                    })
                }
                _ => rs,
            };
            let src = plan_from_subquery(&rs, lookup, params)?;
            leaf_from_source(src.plan, src.def, &src.alias, aliases, whole_row)
        }
        Some(N::RangeFunction(rf)) => {
            // A function call's own alias names the source; without one,
            // PostgreSQL names it after the function.
            let alias = rf
                .alias
                .as_ref()
                .map(|a| a.aliasname.clone())
                .filter(|a| !a.is_empty())
                .or_else(|| range_function_name(rf))
                .ok_or_else(|| Error::Unsupported("this FROM function".into()))?;
            let mut rf = rf.clone();
            rf.lateral = false;
            let colnames = function_colnames(&rf);
            let bare = alias_names_the_column(&rf);
            rf.alias = keep_column_names(&rf, &alias);
            let prev = BARE_FUNCTION_ALIAS.with(|b| b.replace(bare));
            let built = leaf(
                pg_query::protobuf::Node {
                    node: Some(N::RangeFunction(rf)),
                },
                &alias,
                &colnames,
                lookup,
                params,
                aliases,
            );
            BARE_FUNCTION_ALIAS.with(|b| b.set(prev));
            built
        }
        _ => Err(Error::Unsupported("this JOIN side".into())),
    }
}

/// The alias a function keeps when planned as `SELECT * FROM f(...)`: its
/// column names, if it gave any. Without them a `ROWS FROM` of two functions
/// of one name (`unnest`, `unnest`) would answer `*` with that name twice,
/// and the second column would overwrite the first.
fn keep_column_names(
    rf: &pg_query::protobuf::RangeFunction,
    alias: &str,
) -> Option<pg_query::protobuf::Alias> {
    rf.alias
        .as_ref()
        .filter(|a| !a.colnames.is_empty())
        .map(|a| pg_query::protobuf::Alias {
            aliasname: alias.to_string(),
            colnames: a.colnames.clone(),
        })
}

/// A function's output column names from its alias: `AS t(a, b)` names them.
/// A bare `AS x` names the column only of a function returning ONE -- the
/// rule for a scalar function in FROM -- which is applied once the width is
/// known (`scalar_alias`); naming a WIDER function's first column `x` hid
/// `jsonb_each`'s `key` in a join.
fn function_colnames(rf: &pg_query::protobuf::RangeFunction) -> Vec<pg_query::protobuf::Node> {
    match rf.alias.as_ref() {
        Some(a) if !a.colnames.is_empty() => a.colnames.clone(),
        _ => Vec::new(),
    }
}

/// The names a function's columns take: the alias list, else -- for a
/// one-column function -- the bare alias.
fn scalar_alias(names: Vec<String>, function: bool, alias: &str, width: usize) -> Vec<String> {
    if names.is_empty() && function && width == 1 {
        vec![alias.to_string()]
    } else {
        names
    }
}

/// A LATERAL subquery's select list as `transformTargetList` reads it
/// before its references to the left become parameters (RP-701): a star
/// over a left FROM item is that item's columns (`ExpandColumnRefStar`
/// finds the item in the level's range table), and a column reference is
/// named by its column (`FigureColname`), not by the parameter's type.
fn left_targets_as_written(inner: &mut pg_query::protobuf::SelectStmt, left: &Scope) {
    // A set operation's arms are levels of their own, and its columns are
    // named by its first arm's.
    if inner.larg.is_some() || inner.rarg.is_some() {
        for arm in [inner.larg.as_deref_mut(), inner.rarg.as_deref_mut()]
            .into_iter()
            .flatten()
        {
            left_targets_as_written(arm, left);
        }
        return;
    }
    let own = crate::correlated::level_names(inner);
    let string = |v: &str| pg_query::protobuf::Node {
        node: Some(N::String(pg_query::protobuf::String {
            sval: v.to_string(),
        })),
    };
    let mut out = Vec::with_capacity(inner.target_list.len());
    for mut t in std::mem::take(&mut inner.target_list) {
        if let Some(N::ResTarget(rt)) = t.node.as_mut() {
            if let Some(N::ColumnRef(c)) = rt.val.as_deref().and_then(|v| v.node.as_ref()) {
                let parts: Vec<Option<&str>> = c
                    .fields
                    .iter()
                    .map(|f| match f.node.as_ref() {
                        Some(N::String(s)) => Some(s.sval.as_str()),
                        _ => None,
                    })
                    .collect();
                let star = c
                    .fields
                    .last()
                    .is_some_and(|f| matches!(f.node, Some(N::AStar(_))));
                match parts.as_slice() {
                    [Some(q), None] if star && !own.iter().any(|o| o == q) => {
                        // A side of a USING join keeps its own copy of the
                        // merged column, which its star expands to.
                        let columns: Vec<&ScopeCol> = left
                            .cols
                            .iter()
                            .filter(|col| col.alias == *q && (col.star || !col.bare))
                            .collect();
                        if !columns.is_empty() {
                            let at = c.location;
                            let q = q.to_string();
                            for col in columns {
                                out.push(pg_query::protobuf::Node {
                                    node: Some(N::ResTarget(Box::new(
                                        pg_query::protobuf::ResTarget {
                                            name: col.name.clone(),
                                            val: Some(Box::new(pg_query::protobuf::Node {
                                                node: Some(N::ColumnRef(
                                                    pg_query::protobuf::ColumnRef {
                                                        fields: vec![string(&q), string(&col.name)],
                                                        location: at,
                                                    },
                                                )),
                                            })),
                                            location: at,
                                            ..Default::default()
                                        },
                                    ))),
                                });
                            }
                            continue;
                        }
                    }
                    [.., Some(column)] if rt.name.is_empty() => {
                        rt.name = column.to_string();
                    }
                    _ => {}
                }
            }
        }
        out.push(t);
    }
    inner.target_list = out;
}

/// A FROM item that reads the row to its LEFT -- a `LATERAL` subquery, or a
/// function whose arguments name a column there (a function in FROM is
/// implicitly lateral, as in PostgreSQL) -- planned as SQL re-run per left
/// row. `None` for an item that reads nothing on the left, which is then an
/// ordinary leaf.
fn lateral_leaf(
    item: &pg_query::protobuf::Node,
    left: &Scope,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
    aliases: &mut Vec<String>,
) -> Result<Option<(JoinNode, Scope)>> {
    let (mut inner, alias, colnames, function) = match item.node.as_ref() {
        Some(N::RangeSubselect(rs)) if rs.lateral => {
            let Some(N::SelectStmt(sel)) = rs.subquery.as_deref().and_then(|q| q.node.as_ref())
            else {
                return Err(Error::Unsupported("this LATERAL subquery".into()));
            };
            let alias = rs
                .alias
                .as_ref()
                .map(|a| a.aliasname.clone())
                .unwrap_or_default();
            if alias.is_empty() {
                return Err(Error::Parse("subquery in FROM must have an alias".into()));
            }
            let colnames = rs
                .alias
                .as_ref()
                .map(|a| a.colnames.clone())
                .unwrap_or_default();
            ((**sel).clone(), alias, colnames, false)
        }
        Some(N::RangeFunction(rf)) => {
            let alias = rf
                .alias
                .as_ref()
                .map(|a| a.aliasname.clone())
                .filter(|a| !a.is_empty())
                .or_else(|| range_function_name(rf))
                .ok_or_else(|| Error::Unsupported("this FROM function".into()))?;
            let colnames = function_colnames(rf);
            let mut bare = rf.clone();
            bare.lateral = false;
            bare.alias = keep_column_names(rf, &alias);
            let select = pg_query::protobuf::SelectStmt {
                target_list: vec![star_target()],
                from_clause: vec![pg_query::protobuf::Node {
                    node: Some(N::RangeFunction(bare)),
                }],
                limit_option: pg_query::protobuf::LimitOption::Default as i32,
                op: pg_query::protobuf::SetOperation::SetopNone as i32,
                ..Default::default()
            };
            (select, alias, colnames, true)
        }
        _ => return Ok(None),
    };
    // A field of a left item's whole row is that item's column (RP-705).
    if !function {
        crate::correlated::lateral_field_selections(&mut inner, lookup, &|name, field| {
            left.aliases.iter().any(|a| a == name)
                && matches!(
                    left.resolve(&[name.to_string(), field.to_string()]),
                    Ok(Some(_))
                )
        })?;
        left_targets_as_written(&mut inner, left);
    }
    // The references to the left side, each bound to a parameter.
    let mut keys: Vec<String> = Vec::new();
    let mut types: Vec<LeftType> = Vec::new();
    let base = params.len() + 1;
    let mut failure: Option<Error> = None;
    // A bare FROM-function argument the left side does not have either.
    let mut unresolved: Option<String> = None;
    let from_args = if function {
        Vec::new()
    } else {
        crate::correlated::left_function_args(&inner, lookup)
    };
    crate::correlated::walk_select_scoped(&mut inner, &[], &mut |n, bound| {
        let Some(N::ColumnRef(c)) = n.node.as_ref() else {
            return Ok(());
        };
        let Some(parts) = names_of(c) else {
            return Ok(());
        };
        let points_left = match parts.as_slice() {
            // A name a level of the subquery binds is that level's own.
            [_, qualifier, _] | [qualifier, _] => {
                left.aliases.contains(qualifier) && (function || !bound.contains(qualifier))
            }
            // A function has no columns of its own, so a bare name in its
            // arguments can only be the left side's.
            [name] => function || from_args.contains(name),
            _ => false,
        };
        if !points_left {
            return Ok(());
        }
        let key = match left.resolve(&parts) {
            Ok(Some(k)) => k,
            Ok(None) => {
                if let [name] = parts.as_slice() {
                    // A left item's whole row, built at its scan
                    // (`jsonb_array_elements(e)` over `... e`): a column
                    // of the name would have been found above.
                    if let Some((_, WholeRow::Column(row))) = left.whole_row(name) {
                        let row = row.clone();
                        let i = left_slot(left, &mut keys, &mut types, row);
                        n.node = bound_left_ref(base + i, c.location, &types[i]).node;
                        return Ok(());
                    }
                    unresolved.get_or_insert_with(|| name.clone());
                }
                return Ok(());
            }
            Err(e) => {
                failure.get_or_insert(e);
                return Ok(());
            }
        };
        let i = left_slot(left, &mut keys, &mut types, key);
        n.node = bound_left_ref(base + i, c.location, &types[i]).node;
        Ok(())
    })?;
    if let Some(e) = failure {
        return Err(e);
    }
    // A bare name in a LATERAL subquery is the subquery's own column when a
    // FROM item at its level (or a level inside it) has one, and the left
    // side's only when none does: PostgreSQL's `colNameToVar` searches the
    // namespaces innermost first, and a LATERAL item's left siblings are
    // the next one out. Found as `correlate` finds an unqualified outer
    // name: by planning the body and catching its 42703.
    if !function && names_a_left_column(&inner, left) {
        let mut bound: Vec<String> = Vec::new();
        loop {
            let mut probe_params = params.to_vec();
            probe_params.extend(types.iter().map(|(t, _)| sample_value_for_type(t)));
            // Planned only to find the names, never to run anything: a
            // FROM-less body's targets are evaluated as it is planned.
            let planned = crate::correlated::probing(|| {
                crate::correlated::without_calls(|| plan_select(&inner, lookup, &probe_params))
            });
            let Err(Error::UndefinedColumn(name)) = planned else {
                break;
            };
            if bound.contains(&name) {
                break;
            }
            let Some(key) = left.resolve(std::slice::from_ref(&name))? else {
                break;
            };
            bound.push(name.clone());
            let i = left_slot(left, &mut keys, &mut types, key);
            BareName {
                name: &name,
                unread_has_it: true,
                bound: &|location| bound_left_ref(base + i, location, &types[i]),
                lookup,
                params: &probe_params,
            }
            .bind(&mut inner);
        }
    }
    if keys.is_empty() {
        // A bare FROM-function argument that is no column anywhere is
        // PostgreSQL's 42703 (the planner could only call it unsupported).
        if let Some(name) = unresolved {
            return Err(Error::UndefinedColumn(name));
        }
        // It reads nothing on its left after all.
        return Ok(None);
    }
    // The item named as a whole row (`select t.id, e from t, lateral
    // f(t.j) as e`): built at its scan as a leaf's is (`leaf_filtered`),
    // and beside its columns as a column of its own, so a LEFT JOIN
    // NULL-extends it to NULL.
    let row_name = lateral_row_name(item, &alias, function);
    if let Some(name) = &row_name {
        inner = match item.node.as_ref() {
            // A function's own name for its one column: `SELECT *, <the
            // function> FROM f(...)`, read by `whole_row_rewrite`.
            Some(N::RangeFunction(_)) => {
                with_whole_row_target(&mut inner, name);
                inner
            }
            // A subquery: `SELECT *, s FROM (...) s`, its row a record.
            _ => {
                let mut select = pg_query::protobuf::SelectStmt {
                    target_list: vec![star_target()],
                    from_clause: vec![pg_query::protobuf::Node {
                        node: Some(N::RangeSubselect(Box::new(
                            pg_query::protobuf::RangeSubselect {
                                lateral: false,
                                subquery: Some(Box::new(pg_query::protobuf::Node {
                                    node: Some(N::SelectStmt(Box::new(inner))),
                                })),
                                alias: Some(pg_query::protobuf::Alias {
                                    aliasname: name.clone(),
                                    colnames: colnames.clone(),
                                }),
                            },
                        ))),
                    }],
                    limit_option: pg_query::protobuf::LimitOption::Default as i32,
                    op: pg_query::protobuf::SetOperation::SetopNone as i32,
                    ..Default::default()
                };
                with_whole_row_target(&mut select, name);
                select
            }
        };
    }
    // Planned once over typed sample values, for the output's shape; each left
    // row re-plans it with its own. Only the shape is wanted, so no user
    // function is called and no sequence drawn: planning a FROM-less body
    // evaluates its targets, and a call here would run once more than the
    // left side has rows. A correlated subquery there is a NULL of its type
    // too (`probing`): run over the sample values it read no real row, and
    // a prepared statement's Describe has no executor to run it, so
    // `lateral (select (select v.a) k)` failed to prepare (RP-856).
    let mut sample_params = params.to_vec();
    sample_params.extend(types.iter().map(|(t, _)| sample_value_for_type(t)));
    let planned = crate::correlated::probing(|| {
        crate::correlated::without_calls(|| plan_select(&inner, lookup, &sample_params))
    });
    let plan = match planned {
        // It names a column nothing has: PostgreSQL's 42703, where the
        // planner could only say it cannot read the reference.
        Err(Error::Unsupported(_)) if unresolved.is_some() => {
            return Err(Error::UndefinedColumn(unresolved.unwrap_or_default()));
        }
        p => p?,
    };
    let mut def = sub_plan_def(&plan, lookup)?;
    // The whole row is the select list's last column.
    let row_column = if row_name.is_some() {
        def.columns.pop()
    } else {
        None
    };
    let scan = if row_column.is_some() {
        None
    } else {
        function_scan(&inner, function, &def).map(Box::new)
    };
    let names: Vec<String> = colnames.iter().filter_map(alias_colname).collect();
    let bare_alias = matches!(
        item.node.as_ref(),
        Some(N::RangeFunction(rf)) if alias_names_the_column(rf)
    );
    let names = scalar_alias(names, function && bare_alias, &alias, def.columns.len());
    if names.len() > def.columns.len() {
        return Err(Error::Sqlstate(
            "42P10",
            format!(
                "table \"{alias}\" has {} columns available but {} columns specified",
                def.columns.len(),
                names.len()
            ),
        ));
    }
    if aliases.contains(&alias) {
        return Err(Error::Sqlstate(
            "42712",
            format!("table name \"{alias}\" specified more than once"),
        ));
    }
    hidden_reuse(aliases, &alias)?;
    aliases.push(alias.clone());
    let sql = pg_query::protobuf::Node {
        node: Some(N::SelectStmt(Box::new(inner))),
    }
    .deparse()
    .map_err(|e| Error::Parse(e.to_string()))?;
    let mut scope = Scope {
        cols: Vec::new(),
        aliases: vec![alias.clone()],
        ..Default::default()
    };
    let mut columns = Vec::new();
    for (i, c) in def.columns.iter().enumerate() {
        let name = names.get(i).cloned().unwrap_or_else(|| c.name.clone());
        let key = join_key(&alias, &name);
        columns.push((key.clone(), i));
        scope.cols.push(ScopeCol {
            alias: alias.clone(),
            name,
            key,
            pg_type: c.pg_type.clone(),
            bare: true,
            star: true,
            source: c.source,
            typmod: c.typmod,
            qual: alias.clone(),
        });
    }
    if let Some(row_column) = row_column {
        let key = join_key(&alias, WHOLE_ROW_COLUMN);
        columns.push((key.clone(), def.columns.len()));
        scope.cols.push(ScopeCol {
            alias: alias.clone(),
            name: WHOLE_ROW_COLUMN.to_string(),
            key: key.clone(),
            pg_type: row_column.pg_type.clone(),
            bare: false,
            star: false,
            source: None,
            typmod: -1,
            qual: String::new(),
        });
        scope.rows.push((alias.clone(), WholeRow::Column(key)));
    }
    Ok(Some((
        JoinNode::Lateral {
            sql,
            params: params.to_vec(),
            keys,
            columns,
            scan,
        },
        scope,
    )))
}

/// The type and modifier of a left side's column a LATERAL item reads.
type LeftType = (String, i32);

/// The parameter slot a LATERAL item binds the left side's column `key` to,
/// added (typed by the column) the first time it is read.
fn left_slot(
    left: &Scope,
    keys: &mut Vec<String>,
    types: &mut Vec<LeftType>,
    key: String,
) -> usize {
    if let Some(i) = keys.iter().position(|k| *k == key) {
        return i;
    }
    let ty = left
        .cols
        .iter()
        .find(|c| c.key == key)
        .map(|c| (c.pg_type.clone(), c.typmod))
        .unwrap_or_else(|| ("text".into(), -1));
    keys.push(key);
    types.push(ty);
    keys.len() - 1
}

/// A reference to the left side's column, bound as `$N::<the column's
/// type>`, so an operator that depends on the type (`j -> 'a'` on a jsonb)
/// resolves the same with a value as it would over the column, and at the
/// column's modifier, which is the Var's own (`exprTypmod`) and pads a
/// `char(n)`.
fn bound_left_ref(
    number: usize,
    location: i32,
    (ty, typmod): &LeftType,
) -> pg_query::protobuf::Node {
    let param = pg_query::protobuf::Node {
        node: Some(N::ParamRef(pg_query::protobuf::ParamRef {
            number: i32::try_from(number).unwrap_or(i32::MAX),
            location,
        })),
    };
    pg_query::protobuf::Node {
        node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
            arg: Some(Box::new(param)),
            type_name: Some(crate::type_name_with_typmod(ty, *typmod)),
            location: -1,
        }))),
    }
}

/// Whether a LATERAL subquery writes, anywhere, a bare name a column of
/// the left side goes by: only then can one be the left side's.
fn names_a_left_column(inner: &pg_query::protobuf::SelectStmt, left: &Scope) -> bool {
    let mut found = false;
    let mut probe = inner.clone();
    let _ = crate::correlated::walk_select(&mut probe, &mut |n| {
        if let Some(N::ColumnRef(c)) = n.node.as_ref() {
            if let Some([name]) = names_of(c).as_deref() {
                found |= left.cols.iter().any(|col| col.bare && col.name == *name);
            }
        }
        Ok(())
    });
    found
}

/// A bare name that is a column outside a subquery, bound in it wherever no
/// nearer level has one of the name (`colNameToVar`).
pub(crate) struct BareName<'a> {
    pub name: &'a str,
    /// Whether an item whose columns cannot be read is taken to have it.
    pub unread_has_it: bool,
    /// What a reference written at a location becomes.
    pub bound: &'a dyn Fn(i32) -> pg_query::protobuf::Node,
    pub lookup: &'a dyn Fn(&str) -> Option<TableDef>,
    pub params: &'a [Bson],
}

impl BareName<'_> {
    /// Binds the name at every query level of `s` that does not resolve it
    /// itself: one whose FROM has the column keeps the reference, in its
    /// expressions and in the subqueries those hold. A derived table without
    /// LATERAL, a CTE and a set operation's arm do not see that FROM.
    pub(crate) fn bind(&self, s: &mut pg_query::protobuf::SelectStmt) {
        let own = s
            .from_clause
            .iter()
            .any(|item| self.exposed_by(item, s.with_clause.as_ref()));
        if !own {
            // An output column of the name is what a bare ORDER BY, GROUP BY
            // or DISTINCT ON item names (`findTargetlistEntrySQL92`).
            let output = s
                .target_list
                .iter()
                .any(|t| matches!(t.node.as_ref(), Some(N::ResTarget(rt)) if rt.name == self.name));
            let names_output = |n: &pg_query::protobuf::Node| {
                let n = match n.node.as_ref() {
                    Some(N::SortBy(sb)) => sb.node.as_deref(),
                    _ => Some(n),
                };
                output && n.is_some_and(|n| self.is_written(n))
            };
            for n in s
                .group_clause
                .iter_mut()
                .chain(s.sort_clause.iter_mut())
                .chain(s.distinct_clause.iter_mut())
                .filter(|n| !names_output(n))
                .chain(s.target_list.iter_mut())
                .chain(s.window_clause.iter_mut())
                .chain(s.where_clause.as_deref_mut())
                .chain(s.having_clause.as_deref_mut())
                .chain(s.limit_count.as_deref_mut())
                .chain(s.limit_offset.as_deref_mut())
                .chain(s.values_lists.iter_mut())
            {
                self.bind_expr(n);
            }
        }
        for item in &mut s.from_clause {
            self.bind_from(item, own);
        }
        for side in [s.larg.as_deref_mut(), s.rarg.as_deref_mut()]
            .into_iter()
            .flatten()
        {
            self.bind(side);
        }
        for cte in s.with_clause.iter_mut().flat_map(|w| &mut w.ctes) {
            if let Some(N::CommonTableExpr(c)) = cte.node.as_mut() {
                if let Some(N::SelectStmt(body)) =
                    c.ctequery.as_deref_mut().and_then(|q| q.node.as_mut())
                {
                    self.bind(body);
                }
            }
        }
    }

    fn is_written(&self, n: &pg_query::protobuf::Node) -> bool {
        matches!(n.node.as_ref(), Some(N::ColumnRef(c))
            if names_of(c).is_some_and(|p| p == [self.name]))
    }

    fn bind_expr(&self, n: &mut pg_query::protobuf::Node) {
        let _ = walk_expr(n, &mut |n| {
            if self.is_written(n) {
                if let Some(N::ColumnRef(c)) = n.node.as_ref() {
                    *n = (self.bound)(c.location);
                }
            } else if let Some(N::SubLink(sl)) = n.node.as_mut() {
                if let Some(N::SelectStmt(body)) =
                    sl.subselect.as_deref_mut().and_then(|q| q.node.as_mut())
                {
                    self.bind(body);
                }
            }
            Ok(())
        });
    }

    /// `own`: the level the item stands at has a column of the name.
    fn bind_from(&self, item: &mut pg_query::protobuf::Node, own: bool) {
        match item.node.as_mut() {
            Some(N::JoinExpr(j)) => {
                for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
                    .into_iter()
                    .flatten()
                {
                    self.bind_from(side, own);
                }
                if let Some(q) = j.quals.as_deref_mut().filter(|_| !own) {
                    self.bind_expr(q);
                }
            }
            Some(N::RangeSubselect(rs)) if !(own && rs.lateral) => {
                if let Some(N::SelectStmt(body)) =
                    rs.subquery.as_deref_mut().and_then(|q| q.node.as_mut())
                {
                    self.bind(body);
                }
            }
            Some(N::RangeFunction(rf)) if !own => {
                for f in &mut rf.functions {
                    if let Some(N::List(l)) = f.node.as_mut() {
                        for arg in &mut l.items {
                            self.bind_expr(arg);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Whether a FROM item exposes the column to a bare reference at its
    /// level; `with` is that level's WITH.
    fn exposed_by(
        &self,
        item: &pg_query::protobuf::Node,
        with: Option<&pg_query::protobuf::WithClause>,
    ) -> bool {
        from_item_has_column(item, self.name, with, self.lookup, self.params)
            .unwrap_or(self.unread_has_it)
    }
}

/// The column names of the query `body`, read off it or, where it lists a
/// `*`, by planning it with nothing run; `with` is the WITH of the level it
/// stands in, whose items it may read.
fn output_names(
    body: &pg_query::protobuf::SelectStmt,
    with: Option<&pg_query::protobuf::WithClause>,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<Vec<String>> {
    if let Some(names) = select_output_names(body) {
        return Some(names);
    }
    let mut body = body.clone();
    if body.with_clause.is_none() {
        body.with_clause = with.cloned();
    }
    let def = crate::correlated::probing(|| {
        crate::correlated::without_calls(|| plan_select(&body, lookup, params))
            .and_then(|plan| sub_plan_def(&plan, lookup))
    })
    .ok()?;
    Some(def.columns.into_iter().map(|c| c.name).collect())
}

/// Whether a FROM item exposes a column `name` to a bare reference at its
/// level. `None` where the item's columns cannot be read (a function that
/// does not plan on its own).
fn from_item_has_column(
    item: &pg_query::protobuf::Node,
    name: &str,
    with: Option<&pg_query::protobuf::WithClause>,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<bool> {
    let renamed = |alias: Option<&pg_query::protobuf::Alias>, base: Vec<String>| -> Vec<String> {
        let given: Vec<String> = alias
            .map(|a| a.colnames.iter().filter_map(alias_colname).collect())
            .unwrap_or_default();
        let mut out = base;
        for (i, g) in given.iter().enumerate() {
            match out.get_mut(i) {
                Some(slot) => *slot = g.clone(),
                None => out.push(g.clone()),
            }
        }
        out
    };
    match item.node.as_ref() {
        Some(N::RangeVar(r)) => {
            let cte = with.and_then(|w| {
                w.ctes.iter().find_map(|c| match c.node.as_ref() {
                    Some(N::CommonTableExpr(c))
                        if r.schemaname.is_empty() && c.ctename == r.relname =>
                    {
                        Some(c)
                    }
                    _ => None,
                })
            });
            let base = match cte {
                Some(c) => {
                    let body = match c.ctequery.as_deref().and_then(|q| q.node.as_ref()) {
                        Some(N::SelectStmt(body)) => output_names(body, with, lookup, params),
                        _ => None,
                    };
                    let body = body?;
                    let given: Vec<String> =
                        c.aliascolnames.iter().filter_map(alias_colname).collect();
                    let mut out = body;
                    for (i, g) in given.iter().enumerate() {
                        if let Some(slot) = out.get_mut(i) {
                            *slot = g.clone();
                        }
                    }
                    out
                }
                None => match lookup(&relation_name(r)) {
                    Some(d) => d.columns.iter().map(|c| c.name.clone()).collect(),
                    // A view: its query's own names.
                    None => {
                        let mut bare = r.clone();
                        bare.alias = None;
                        let body = pg_query::protobuf::SelectStmt {
                            target_list: vec![star_target()],
                            from_clause: vec![pg_query::protobuf::Node {
                                node: Some(N::RangeVar(bare)),
                            }],
                            limit_option: pg_query::protobuf::LimitOption::Default as i32,
                            op: pg_query::protobuf::SetOperation::SetopNone as i32,
                            ..Default::default()
                        };
                        output_names(&body, None, lookup, params)?
                    }
                },
            };
            Some(renamed(r.alias.as_ref(), base).iter().any(|c| c == name))
        }
        Some(N::RangeSubselect(rs)) => {
            let body = match rs.subquery.as_deref().and_then(|q| q.node.as_ref()) {
                Some(N::SelectStmt(body)) => output_names(body, with, lookup, params),
                _ => None,
            };
            Some(renamed(rs.alias.as_ref(), body?).iter().any(|c| c == name))
        }
        Some(N::JoinExpr(j)) => {
            let sides = [j.larg.as_deref(), j.rarg.as_deref()]
                .map(|side| from_item_has_column(side?, name, with, lookup, params));
            match sides {
                [Some(true), _] | [_, Some(true)] => Some(true),
                [Some(false), Some(false)] => Some(false),
                _ => None,
            }
        }
        Some(N::RangeFunction(rf)) => {
            function_columns(rf, lookup, params).map(|cols| cols.iter().any(|c| c == name))
        }
        _ => None,
    }
}

/// A FROM function's column names -- its OUT parameters, its result
/// type's, or the function's own name, as renamed by its alias -- read by
/// planning `SELECT * FROM` it with nothing run. A column its arguments
/// read is planned as a NULL, as the names do not depend on the values.
/// `None` when it does not plan so (a polymorphic argument needs its type).
pub(crate) fn function_columns(
    rf: &pg_query::protobuf::RangeFunction,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<Vec<String>> {
    function_def(rf, lookup, params).map(|d| d.columns.into_iter().map(|c| c.name).collect())
}

/// A FROM function's columns with their types, named as `function_columns`
/// names them: what an outer reference to one of them is typed by in a
/// correlated subquery (RP-699).
pub(crate) fn function_def(
    rf: &pg_query::protobuf::RangeFunction,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<TableDef> {
    let alias = rf
        .alias
        .as_ref()
        .map(|a| a.aliasname.clone())
        .filter(|a| !a.is_empty())
        .or_else(|| range_function_name(rf))?;
    let mut bare = rf.clone();
    bare.lateral = false;
    bare.alias = keep_column_names(rf, &alias);
    for f in &mut bare.functions {
        if let Some(N::List(l)) = f.node.as_mut() {
            for arg in &mut l.items {
                let _ = walk_expr(arg, &mut |n| {
                    if matches!(n.node.as_ref(), Some(N::ColumnRef(_))) {
                        n.node = Some(N::AConst(pg_query::protobuf::AConst {
                            isnull: true,
                            location: -1,
                            val: None,
                        }));
                    }
                    Ok(())
                });
            }
        }
    }
    let select = pg_query::protobuf::SelectStmt {
        target_list: vec![star_target()],
        from_clause: vec![pg_query::protobuf::Node {
            node: Some(N::RangeFunction(bare)),
        }],
        limit_option: pg_query::protobuf::LimitOption::Default as i32,
        op: pg_query::protobuf::SetOperation::SetopNone as i32,
        ..Default::default()
    };
    let plan = crate::correlated::probing(|| {
        crate::correlated::without_calls(|| plan_select(&select, lookup, params))
    })
    .ok()?;
    let def = sub_plan_def(&plan, lookup).ok()?;
    let names: Vec<String> = function_colnames(rf)
        .iter()
        .filter_map(alias_colname)
        .collect();
    let named_alias = rf.alias.as_ref().is_some_and(|a| !a.aliasname.is_empty());
    let names = scalar_alias(names, named_alias, &alias, def.columns.len());
    let mut def = def;
    for (i, c) in def.columns.iter_mut().enumerate() {
        if let Some(n) = names.get(i) {
            c.name = n.clone();
        }
    }
    Some(def)
}

/// The names of a SELECT's output columns as PostgreSQL derives them
/// (`FigureColname` for the common shapes), `None` where the tree alone
/// cannot say (a `*`, an unusual expression).
fn select_output_names(s: &pg_query::protobuf::SelectStmt) -> Option<Vec<String>> {
    if let Some(l) = s.larg.as_deref() {
        return select_output_names(l);
    }
    if !s.values_lists.is_empty() {
        let width = match s.values_lists.first().and_then(|r| r.node.as_ref()) {
            Some(N::List(l)) => l.items.len(),
            _ => return None,
        };
        return Some((1..=width).map(|i| format!("column{i}")).collect());
    }
    s.target_list
        .iter()
        .map(|t| {
            let Some(N::ResTarget(rt)) = t.node.as_ref() else {
                return None;
            };
            if !rt.name.is_empty() {
                return Some(rt.name.clone());
            }
            match rt.val.as_deref().and_then(|v| v.node.as_ref()) {
                Some(N::ColumnRef(c)) => match c.fields.last().and_then(|f| f.node.as_ref()) {
                    Some(N::String(s)) => Some(s.sval.clone()),
                    _ => None,
                },
                Some(N::FuncCall(f)) => f.funcname.last().and_then(alias_colname),
                Some(N::AConst(_) | N::AExpr(_)) => Some("?column?".into()),
                _ => None,
            }
        })
        .collect()
}

/// A LATERAL item that is one built-in set-returning function in FROM,
/// planned once: PostgreSQL's FunctionScan, whose rescan re-evaluates the
/// function's arguments over the new outer values and calls it again
/// (`ExecReScanFunctionScan`), where the item's SQL would be planned anew
/// for every left row.
#[derive(Debug, Clone, PartialEq)]
pub struct FunctionScan {
    /// The `RangeFunction`, its references to the left side `$n` parameters,
    /// with neither an alias nor ORDINALITY.
    from: pg_query::protobuf::Node,
    /// `WITH ORDINALITY`: a `bigint` column numbering the rows from 1.
    ordinality: bool,
    /// The item's column count, which every row must have.
    width: usize,
}

/// The function scan `inner` (a lateral item's SELECT) is, when it is
/// exactly one: `SELECT * FROM f(...)` for a FROM function, or the
/// `SELECT s.*, row_number() OVER () AS ordinality FROM (SELECT * FROM
/// f(...)) s` that `rowsfrom` makes of `f(...) WITH ORDINALITY`. Only a
/// built-in whose output columns are carried as the SQL path returns them
/// (`passes_through`) qualifies; anything else keeps planning its SQL.
fn function_scan(
    inner: &pg_query::protobuf::SelectStmt,
    function: bool,
    def: &TableDef,
) -> Option<FunctionScan> {
    let (rf, ordinality) = lone_from_function(inner, function)?;
    // The columns come back from the SQL path as the function made them
    // only for types its output conversion leaves alone (`resolve_cell`
    // rewrites a timestamp, a text-search value).
    let passes_through = |t: &str| {
        matches!(
            t,
            "int2" | "int4" | "int8" | "oid" | "text" | "name" | "bool" | "varchar"
        )
    };
    if !def.columns.iter().all(|c| passes_through(&c.pg_type)) {
        return None;
    }
    let mut bare = rf.clone();
    bare.alias = None;
    bare.ordinality = false;
    bare.lateral = false;
    Some(FunctionScan {
        from: pg_query::protobuf::Node {
            node: Some(N::RangeFunction(bare)),
        },
        ordinality,
        width: def.columns.len(),
    })
}

/// The one function `inner` selects every column of, and whether WITH
/// ORDINALITY: `SELECT * FROM f(...)` where `function`, else the shape
/// `rowsfrom` makes of `f(...) WITH ORDINALITY` (see [`function_scan`]).
pub(crate) fn lone_from_function(
    inner: &pg_query::protobuf::SelectStmt,
    function: bool,
) -> Option<(&pg_query::protobuf::RangeFunction, bool)> {
    fn star_only(s: &pg_query::protobuf::SelectStmt) -> bool {
        matches!(s.target_list.as_slice(), [t] if matches!(t.node.as_ref(),
            Some(N::ResTarget(rt)) if rt.name.is_empty() && matches!(
                rt.val.as_deref().and_then(|v| v.node.as_ref()),
                Some(N::ColumnRef(c)) if matches!(c.fields.as_slice(),
                    [f] if matches!(f.node, Some(N::AStar(_)))))))
    }
    fn plain(s: &pg_query::protobuf::SelectStmt) -> bool {
        s.where_clause.is_none()
            && s.group_clause.is_empty()
            && s.having_clause.is_none()
            && s.sort_clause.is_empty()
            && s.distinct_clause.is_empty()
            && s.window_clause.is_empty()
            && s.limit_count.is_none()
            && s.limit_offset.is_none()
            && s.with_clause.is_none()
            && s.locking_clause.is_empty()
            && s.values_lists.is_empty()
            && s.op == pg_query::protobuf::SetOperation::SetopNone as i32
    }
    /// `SELECT * FROM f(...)`: the function, when it is a lone built-in.
    fn lone_function(
        s: &pg_query::protobuf::SelectStmt,
    ) -> Option<&pg_query::protobuf::RangeFunction> {
        if !plain(s) || !star_only(s) {
            return None;
        }
        let [item] = s.from_clause.as_slice() else {
            return None;
        };
        let Some(N::RangeFunction(rf)) = item.node.as_ref() else {
            return None;
        };
        let [entry] = rf.functions.as_slice() else {
            return None;
        };
        let Some(N::List(l)) = entry.node.as_ref() else {
            return None;
        };
        let call = match l.items.as_slice() {
            [call] => call,
            [call, defs] if matches!(defs.node.as_ref(), Some(N::List(d)) if d.items.is_empty()) => {
                call
            }
            [call, defs] if defs.node.is_none() => call,
            _ => return None,
        };
        let Some(N::FuncCall(f)) = call.node.as_ref() else {
            return None;
        };
        let name = func_name(f)?;
        if rf.is_rowsfrom
            || !rf.coldeflist.is_empty()
            || f.over.is_some()
            || f.agg_star
            || crate::correlated::user_function_named(&name)
        {
            return None;
        }
        Some(rf)
    }
    if function {
        let rf = lone_function(inner)?;
        Some((rf, rf.ordinality))
    } else {
        // The rowsfrom shape: `s.*` and `row_number() OVER () AS ordinality`
        // over `(SELECT * FROM f(...)) s`.
        if !plain(inner) {
            return None;
        }
        let [star, ord] = inner.target_list.as_slice() else {
            return None;
        };
        let s_star = matches!(star.node.as_ref(), Some(N::ResTarget(rt)) if rt.name.is_empty()
            && matches!(rt.val.as_deref().and_then(|v| v.node.as_ref()),
                Some(N::ColumnRef(c)) if matches!(c.fields.as_slice(),
                    [a, b] if matches!(a.node.as_ref(), Some(N::String(s)) if s.sval == "s")
                        && matches!(b.node, Some(N::AStar(_))))));
        let row_number = matches!(ord.node.as_ref(), Some(N::ResTarget(rt)) if rt.name == "ordinality"
            && matches!(rt.val.as_deref().and_then(|v| v.node.as_ref()),
                Some(N::FuncCall(f)) if f.args.is_empty()
                    && func_name(f).as_deref() == Some("row_number")
                    && f.over.as_deref().is_some_and(|w| w.partition_clause.is_empty()
                        && w.order_clause.is_empty()
                        && w.name.is_empty()
                        && w.refname.is_empty()
                        && w.start_offset.is_none()
                        && w.end_offset.is_none())));
        let [item] = inner.from_clause.as_slice() else {
            return None;
        };
        let Some(N::RangeSubselect(rs)) = item.node.as_ref() else {
            return None;
        };
        let alias_s = rs
            .alias
            .as_ref()
            .is_some_and(|a| a.aliasname == "s" && a.colnames.is_empty());
        let Some(N::SelectStmt(body)) = rs.subquery.as_deref().and_then(|q| q.node.as_ref()) else {
            return None;
        };
        if !s_star || !row_number || !alias_s || rs.lateral {
            return None;
        }
        let rf = lone_function(body)?;
        if rf.ordinality {
            return None;
        }
        Some((rf, true))
    }
}

/// The rows a [`FunctionScan`] produces for one left row's values (`params`,
/// the statement's own followed by the left row's), each in the item's
/// select-list order: the function's columns, then the ordinality. `None`
/// when the function is not one a FROM item materialises
/// (`srf_from_clause`), and the caller plans the item's SQL instead.
pub fn function_scan_rows(scan: &FunctionScan, params: &[Bson]) -> Result<Option<Vec<Vec<Bson>>>> {
    // The integer `generate_series` is a range source of its own, planned
    // ahead of the materialised functions.
    if crate::series_from_clause(&scan.from, params)?.is_some() {
        return Ok(None);
    }
    let Some(src) = crate::srf_from_clause(&scan.from, params)? else {
        return Ok(None);
    };
    let Statement::ValuesConstant(v) = *src.plan else {
        return Ok(None);
    };
    let mut rows = v.rows;
    if scan.ordinality {
        for (i, row) in rows.iter_mut().enumerate() {
            row.push(Bson::Int64(i64::try_from(i).unwrap_or(i64::MAX) + 1));
        }
    }
    if rows.iter().any(|r| r.len() != scan.width) {
        return Ok(None);
    }
    Ok(Some(rows))
}

pub(crate) fn star_target() -> pg_query::protobuf::Node {
    pg_query::protobuf::Node {
        node: Some(N::ResTarget(Box::new(pg_query::protobuf::ResTarget {
            val: Some(Box::new(pg_query::protobuf::Node {
                node: Some(N::ColumnRef(pg_query::protobuf::ColumnRef {
                    fields: vec![pg_query::protobuf::Node {
                        node: Some(N::AStar(pg_query::protobuf::AStar {})),
                    }],
                    location: -1,
                })),
            })),
            ..Default::default()
        }))),
    }
}

pub(crate) fn range_function_name(rf: &pg_query::protobuf::RangeFunction) -> Option<String> {
    func_name(range_function_call(rf)?)
}

/// A FROM function item's (first) call.
pub(crate) fn range_function_call(
    rf: &pg_query::protobuf::RangeFunction,
) -> Option<&pg_query::protobuf::FuncCall> {
    let first = rf.functions.first()?;
    let N::List(l) = first.node.as_ref()? else {
        return None;
    };
    let N::FuncCall(f) = l.items.first()?.node.as_ref()? else {
        return None;
    };
    Some(f)
}

/// A bare alias (`f(...) AS x`) names the function's one column only when
/// the result is a scalar the function does not name itself
/// (`crate::function_column_name`), and only for one function: a ROWS FROM
/// of several keeps each function's names.
fn alias_names_the_column(rf: &pg_query::protobuf::RangeFunction) -> bool {
    rf.alias
        .as_ref()
        .is_some_and(|a| !a.aliasname.is_empty() && a.colnames.is_empty())
        && rf.functions.len() == 1
        && range_function_call(rf).is_none_or(|c| crate::function_column_name(c).is_none())
}

/// The name a FROM function's whole row is read under, when the function
/// names its own one column and the query names the item as a whole row:
/// `leaf_filtered` and `lateral_leaf` both build it at the scan
/// (`whole_row_rewrite`). A scalar function the alias names is read as that
/// column, which wins over the row, as in PostgreSQL.
fn function_row_name(
    rf: &pg_query::protobuf::RangeFunction,
    alias: &str,
    bare_alias: bool,
) -> Option<String> {
    if !whole_row_named(alias)
        || bare_alias
        || rf.functions.len() != 1
        || rf.ordinality
        || !range_function_call(rf)
            .is_some_and(|c| crate::function_column_name(c).is_some_and(|own| own != alias))
    {
        return None;
    }
    rf.alias
        .as_ref()
        .map(|a| a.aliasname.clone())
        .filter(|a| !a.is_empty())
        .or_else(|| range_function_name(rf))
}

/// The name a LATERAL item's whole row is built under, if the query names
/// it as one: a function that names its own one column, or a subquery.
fn lateral_row_name(
    item: &pg_query::protobuf::Node,
    alias: &str,
    function: bool,
) -> Option<String> {
    match item.node.as_ref() {
        // The alias is dropped from the planned `SELECT * FROM f(...)`
        // unless it lists column names (`keep_column_names`).
        Some(N::RangeFunction(rf)) if function => {
            let mut planned = rf.clone();
            planned.alias = keep_column_names(rf, alias);
            function_row_name(&planned, alias, alias_names_the_column(rf))
        }
        Some(N::RangeSubselect(_)) if whole_row_named(alias) => Some(alias.to_string()),
        _ => None,
    }
}

/// A leaf planned as `SELECT * FROM <item>`, so its rows are decoded by the
/// same path every other query's are.
fn leaf(
    item: pg_query::protobuf::Node,
    alias: &str,
    colnames: &[pg_query::protobuf::Node],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
    aliases: &mut Vec<String>,
) -> Result<(JoinNode, Scope)> {
    leaf_filtered(item, alias, colnames, lookup, params, aliases, None)
}

/// `leaf`, with a WHERE the query's own WHERE implies for this leaf's rows.
fn leaf_filtered(
    item: pg_query::protobuf::Node,
    alias: &str,
    colnames: &[pg_query::protobuf::Node],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
    aliases: &mut Vec<String>,
    filter: Option<pg_query::protobuf::Node>,
) -> Result<(JoinNode, Scope)> {
    let filter = if EMPTY_JOIN.with(std::cell::Cell::get) {
        Some(false_const())
    } else {
        filter
    };
    // Taken before anything nested plans, which may build leaves of its own.
    let bare_alias = BARE_FUNCTION_ALIAS.with(|b| b.replace(false));
    // A table's whole row, when the query names it as one and no column of
    // the table has that name (a column wins).
    let row_name = match item.node.as_ref() {
        Some(N::RangeVar(r))
            if whole_row_named(alias)
                && !lookup(&relation_name(r))
                    .is_some_and(|d| d.columns.iter().any(|c| c.name == alias)) =>
        {
            Some(r.relname.clone())
        }
        // A function that names its own one column: its whole row is
        // built at its scan as a table's is, under the name the leaf's
        // `SELECT *` gives it (`whole_row_rewrite`). A scalar one the alias
        // names is read as that column.
        Some(N::RangeFunction(rf)) => function_row_name(rf, alias, bare_alias),
        _ => None,
    };
    let mut select = pg_query::protobuf::SelectStmt {
        where_clause: filter.map(Box::new),
        target_list: vec![pg_query::protobuf::Node {
            node: Some(N::ResTarget(Box::new(pg_query::protobuf::ResTarget {
                val: Some(Box::new(pg_query::protobuf::Node {
                    node: Some(N::ColumnRef(pg_query::protobuf::ColumnRef {
                        fields: vec![pg_query::protobuf::Node {
                            node: Some(N::AStar(pg_query::protobuf::AStar {})),
                        }],
                        location: -1,
                    })),
                })),
                ..Default::default()
            }))),
        }],
        from_clause: vec![item],
        limit_option: pg_query::protobuf::LimitOption::Default as i32,
        op: pg_query::protobuf::SetOperation::SetopNone as i32,
        ..Default::default()
    };
    if let Some(name) = &row_name {
        with_whole_row_target(&mut select, name);
    }
    // The system columns the join reads, which `*` does not list.
    let system: Vec<String> = match select.from_clause[0].node.as_ref() {
        Some(N::RangeVar(r)) => lookup(&relation_name(r))
            .map(|d| {
                SYSTEM_REFS.with(|w| {
                    w.borrow()
                        .iter()
                        .filter(|n| {
                            d.user_column(n).is_none()
                                && d.system_columns.iter().any(|c| c.name == **n)
                        })
                        .cloned()
                        .collect()
                })
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    for name in &system {
        select.target_list.push(pg_query::protobuf::Node {
            node: Some(N::ResTarget(Box::new(pg_query::protobuf::ResTarget {
                val: Some(Box::new(pg_query::protobuf::Node {
                    node: Some(key_ref(name.clone(), -1)),
                })),
                location: -1,
                ..Default::default()
            }))),
        });
    }
    let plan = plan_select(&select, lookup, params)?;
    let mut def = sub_plan_def(&plan, lookup)?;
    let system = def
        .columns
        .split_off(def.columns.len().saturating_sub(system.len()));
    let row_column = if row_name.is_some() {
        def.columns.pop()
    } else {
        None
    };
    let names: Vec<String> = colnames.iter().filter_map(alias_colname).collect();
    let names = scalar_alias(names, bare_alias, alias, def.columns.len());
    if names.len() > def.columns.len() {
        return Err(Error::Sqlstate(
            "42P10",
            format!(
                "table \"{alias}\" has {} columns available but {} columns specified",
                def.columns.len(),
                names.len()
            ),
        ));
    }
    // A rename changes the name the query uses, not the field the rows carry.
    let renamed: Vec<String> = def
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| names.get(i).cloned().unwrap_or_else(|| c.name.clone()))
        .collect();
    let fields: Vec<String> = def.columns.iter().map(|c| c.field()).collect();
    def.name = alias.to_string();
    let mut node_def = def.clone();
    for (c, n) in node_def.columns.iter_mut().zip(&renamed) {
        c.name = n.clone();
    }
    def.columns.extend(row_column.clone());
    def.columns.extend(system.iter().cloned());
    let (mut node, mut scope) =
        leaf_with_names(plan, def, alias, &renamed, &fields, &node_def, aliases)?;
    if let Some(row_column) = &row_column {
        add_whole_row(&mut node, &mut scope, alias, row_column);
    }
    for column in &system {
        add_system_column(&mut node, &mut scope, alias, column);
    }
    Ok((node, scope))
}

/// A leaf's system column, named by a reference but by no `*`.
fn add_system_column(node: &mut JoinNode, scope: &mut Scope, alias: &str, column: &Column) {
    let JoinNode::Leaf { columns, .. } = node else {
        return;
    };
    let key = join_key(alias, &column.name);
    columns.push((key.clone(), column.field()));
    scope.cols.push(ScopeCol {
        alias: alias.to_string(),
        name: column.name.clone(),
        key,
        pg_type: column.pg_type.clone(),
        bare: true,
        star: false,
        source: None,
        typmod: -1,
        qual: alias.to_string(),
    });
}

/// Give a leaf the whole-row column its plan's last output holds (see
/// `with_whole_row_target`): a key no reference names, and the way its
/// alias's whole row is read.
fn add_whole_row(node: &mut JoinNode, scope: &mut Scope, alias: &str, column: &Column) {
    let JoinNode::Leaf { columns, .. } = node else {
        return;
    };
    let key = join_key(alias, WHOLE_ROW_COLUMN);
    columns.push((key.clone(), column.field()));
    scope.cols.push(ScopeCol {
        alias: alias.to_string(),
        name: WHOLE_ROW_COLUMN.to_string(),
        key: key.clone(),
        pg_type: column.pg_type.clone(),
        bare: false,
        star: false,
        source: None,
        typmod: -1,
        qual: String::new(),
    });
    scope.rows.push((alias.to_string(), WholeRow::Column(key)));
}

fn leaf_from_source(
    plan: Box<Statement>,
    def: TableDef,
    alias: &str,
    aliases: &mut Vec<String>,
    whole_row: bool,
) -> Result<(JoinNode, Scope)> {
    // A FROM-subquery's def already carries its `s(a, b)` renames, and its
    // rows are materialised POSITIONALLY into those same fields. Its last
    // column is its whole row when `whole_row` asked for one.
    let width = def.columns.len() - usize::from(whole_row && !def.columns.is_empty());
    let names: Vec<String> = def.columns[..width]
        .iter()
        .map(|c| c.name.clone())
        .collect();
    let fields: Vec<String> = def.columns[..width].iter().map(|c| c.field()).collect();
    let row_column = def.columns.get(width).cloned();
    let node_def = def.clone();
    let (mut node, mut scope) =
        leaf_with_names(*plan, def, alias, &names, &fields, &node_def, aliases)?;
    if let Some(row_column) = row_column {
        add_whole_row(&mut node, &mut scope, alias, &row_column);
    }
    Ok((node, scope))
}

fn leaf_with_names(
    plan: impl Into<Box<Statement>>,
    def: TableDef,
    alias: &str,
    names: &[String],
    fields: &[String],
    typed: &TableDef,
    aliases: &mut Vec<String>,
) -> Result<(JoinNode, Scope)> {
    if aliases.iter().any(|a| a == alias) {
        return Err(Error::Sqlstate(
            "42712",
            format!("table name \"{alias}\" specified more than once"),
        ));
    }
    // A subquery or function of a name an aliased JOIN hides and another
    // item reuses is keyed apart, still named by the name, as a table leaf
    // of such a name is (`build`'s RangeVar arm).
    let base = if hidden_reused(alias) {
        let n = REKEYED.with(|c| {
            let n = c.get();
            c.set(n + 1);
            n
        });
        format!("{alias}\u{1d}{n}")
    } else {
        hidden_reuse(aliases, alias)?;
        alias.to_string()
    };
    aliases.push(alias.to_string());
    let mut scope = Scope {
        cols: Vec::new(),
        aliases: vec![alias.to_string()],
        ..Default::default()
    };
    let mut columns = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let key = join_key(&base, name);
        columns.push((key.clone(), fields[i].clone()));
        scope.cols.push(ScopeCol {
            alias: base.clone(),
            name: name.clone(),
            key,
            pg_type: typed.columns[i].pg_type.clone(),
            bare: true,
            star: true,
            source: typed.columns[i].source,
            typmod: typed.columns[i].typmod,
            qual: alias.to_string(),
        });
    }
    Ok((
        JoinNode::Leaf {
            plan: plan.into(),
            def,
            columns,
        },
        scope,
    ))
}

fn build_join(
    j: &pg_query::protobuf::JoinExpr,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
    aliases: &mut Vec<String>,
    outer_left: Option<&Scope>,
) -> Result<(JoinNode, Scope)> {
    use pg_query::protobuf::JoinType;
    // An aliased join's sides register their names apart: the alias hides
    // them (`transformFromClauseItem` gives the join's namespace only its
    // own item), so they conflict with nothing outside it.
    let mut outer_registry = j.alias.is_some().then(|| std::mem::take(aliases));
    let kind = match JoinType::try_from(j.jointype) {
        Ok(JoinType::JoinInner) => JoinKind::Inner,
        Ok(JoinType::JoinLeft) => JoinKind::Left,
        Ok(JoinType::JoinRight) => JoinKind::Right,
        Ok(JoinType::JoinFull) => JoinKind::Full,
        _ => return Err(Error::Unsupported("this JOIN kind".into())),
    };
    let larg = j
        .larg
        .as_deref()
        .ok_or_else(|| Error::Parse("JOIN without a left side".into()))?;
    let rarg = j
        .rarg
        .as_deref()
        .ok_or_else(|| Error::Parse("JOIN without a right side".into()))?;
    // `reduce_outer_joins` passes down what this join's ON proves non-NULL
    // (a qualified column a strict conjunct reads): an inner join's to both
    // its sides, a LEFT join's to its nullable side and a RIGHT join's to
    // its own, a FULL join's to neither. A NULL-extended row there never
    // passes the ON, so an outer join below with that table on its
    // nullable side is reduced too.
    // The kind this join is reduced to by what is proven above it, which
    // decides what it passes down (as `reduce_outer_joins_pass2` decides
    // before it recurses).
    let saved = NONNULLABLE.with(|n| n.borrow().clone());
    let proven = |side: &pg_query::protobuf::Node| {
        let mut names = Vec::new();
        subtree_aliases(side, &mut names);
        names.iter().any(|a| saved.contains(a))
    };
    let reduced = match kind {
        JoinKind::Left if proven(rarg) => JoinKind::Inner,
        JoinKind::Right if proven(larg) => JoinKind::Inner,
        JoinKind::Full => match (proven(larg), proven(rarg)) {
            (true, true) => JoinKind::Inner,
            (true, false) => JoinKind::Left,
            (false, true) => JoinKind::Right,
            (false, false) => JoinKind::Full,
        },
        k => k,
    };
    let local: Vec<String> = match (&reduced, j.quals.as_deref()) {
        (JoinKind::Full, _) | (_, None) => Vec::new(),
        (_, Some(q)) => {
            let mut conjuncts = Vec::new();
            split_and(q, &mut conjuncts);
            let type_of = |n: &pg_query::protobuf::Node| {
                let item = pg_query::protobuf::Node {
                    node: Some(N::JoinExpr(Box::new(j.clone()))),
                };
                optype::type_in_from(std::slice::from_ref(&item), n, lookup)
            };
            let reach = on_sublink_reach(j);
            conjuncts
                .iter()
                .flat_map(|c| strict_aliases(c, &|_| None, &type_of, lookup, reach.as_deref()))
                .collect()
        }
    };
    let with_local = |on_side: bool| {
        NONNULLABLE.with(|n| {
            let mut n = n.borrow_mut();
            *n = saved.clone();
            if on_side {
                n.extend(local.iter().cloned());
            }
        })
    };
    with_local(matches!(reduced, JoinKind::Inner | JoinKind::Right));
    let left = build(larg, lookup, params, aliases, outer_left);
    let (left, lscope) = match left {
        Ok(l) => l,
        Err(e) => {
            NONNULLABLE.with(|n| *n.borrow_mut() = saved);
            return Err(e);
        }
    };
    // The right side may be LATERAL over everything to its left.
    let mut visible = outer_left.cloned().unwrap_or_default();
    visible.cols.extend(lscope.cols.iter().cloned());
    visible.aliases.extend(lscope.aliases.iter().cloned());
    visible.rows.extend(lscope.rows.iter().cloned());
    with_local(matches!(reduced, JoinKind::Inner | JoinKind::Left));
    let right = build(rarg, lookup, params, aliases, Some(&visible));
    NONNULLABLE.with(|n| *n.borrow_mut() = saved);
    let (right, rscope) = right?;
    // `reduce_outer_joins`: a WHERE that cannot hold for a NULL-extended row
    // makes a LEFT join an inner one, which PostgreSQL then plans as such.
    // A RIGHT join likewise, by its left side; a FULL join is a LEFT join
    // when only its left side cannot be NULL-extended, a RIGHT one when
    // only its right, and inner when both.
    let nonnullable = |scope: &Scope| {
        NONNULLABLE.with(|n| {
            let n = n.borrow();
            scope
                .cols
                .iter()
                .any(|c| n.contains(&c.alias) || (!c.qual.is_empty() && n.contains(&c.qual)))
        })
    };
    let kind = match kind {
        JoinKind::Left if nonnullable(&rscope) => JoinKind::Inner,
        JoinKind::Right if nonnullable(&lscope) => JoinKind::Inner,
        JoinKind::Full => match (nonnullable(&lscope), nonnullable(&rscope)) {
            (true, true) => JoinKind::Inner,
            (true, false) => JoinKind::Left,
            (false, true) => JoinKind::Right,
            (false, false) => JoinKind::Full,
        },
        kind => kind,
    };
    let left_keys = keys_of(&left);
    let right_keys = keys_of(&right);
    // A reference past this join, to an item left of it, is no matter of its
    // type (`transformFromClauseItem` sets `p_lateral_ok` for its own sides).
    if matches!(kind, JoinKind::Right | JoinKind::Full) {
        let read = outer_keys(&right);
        if let Some(c) = lscope.cols.iter().find(|c| read.contains(&c.key)) {
            let name = if c.qual.is_empty() { &c.alias } else { &c.qual };
            return Err(Error::Sqlstate(
                "42P10",
                format!(
                    "invalid reference to FROM-clause entry for table \"{name}\"\nDetail: The combining JOIN type must be INNER or LEFT for a LATERAL reference."
                ),
            ));
        }
    }

    // USING (a, b) / NATURAL: each named column once, merged from both sides.
    let using: Vec<String> = if j.is_natural {
        lscope
            .cols
            .iter()
            .filter(|c| c.bare && c.star)
            .filter(|c| {
                rscope
                    .cols
                    .iter()
                    .any(|r| r.bare && r.star && r.name == c.name)
            })
            .map(|c| c.name.clone())
            .collect()
    } else {
        j.using_clause
            .iter()
            .filter_map(|n| match n.node.as_ref()? {
                N::String(s) => Some(s.sval.clone()),
                _ => None,
            })
            .collect()
    };
    let mut merged = Vec::new();
    // Each USING column's `(left key, right key)`: the join's equalities.
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut merged_cols = Vec::new();
    let mut hidden: Vec<String> = Vec::new();
    for (i, name) in using.iter().enumerate() {
        // `transformFromClauseItem` refuses a repeated USING name before it
        // looks the name up in either side (PostgreSQL 15.19, RP-857).
        if !j.using_clause.is_empty() && using[..i].contains(name) {
            return Err(Error::Sqlstate(
                "42701",
                format!("column name \"{name}\" appears more than once in USING clause"),
            ));
        }
        let side = |scope: &Scope, which: &str| -> Result<ScopeCol> {
            let hits: Vec<&ScopeCol> = scope
                .cols
                .iter()
                .filter(|c| c.bare && &c.name == name)
                .collect();
            match hits.as_slice() {
                [one] => Ok((*one).clone()),
                [] => Err(Error::Sqlstate(
                    "42703",
                    format!("column \"{name}\" specified in USING clause does not exist in {which} table"),
                )),
                _ => Err(Error::Sqlstate(
                    "42702",
                    format!("common column name \"{name}\" appears more than once in {which} table"),
                )),
            }
        };
        let l = side(&lscope, "left")?;
        let r = side(&rscope, "right")?;
        pairs.push((l.key.clone(), r.key.clone()));
        hidden.push(l.key.clone());
        hidden.push(r.key.clone());
        // The merged column is the left side's (the right's under a RIGHT
        // join); a FULL join's is a COALESCE of both, read from neither.
        let written = pg_query::protobuf::JoinType::try_from(j.jointype);
        let source = match written {
            Ok(pg_query::protobuf::JoinType::JoinFull) => None,
            Ok(pg_query::protobuf::JoinType::JoinRight) => r.source,
            _ => l.source,
        };
        // `buildMergedJoinVar`: outside a FULL join, a merged column of
        // two sides of one type is the Var of the side it reads, so the
        // planner sees the join as its ON form (RP-1337): its key is that
        // side's, and nothing is computed for it. A FULL join's COALESCE,
        // and a column whose sides differ in type, is a value of its own.
        let key = if l.pg_type == r.pg_type
            && l.typmod == r.typmod
            && !matches!(written, Ok(pg_query::protobuf::JoinType::JoinFull))
        {
            if matches!(written, Ok(pg_query::protobuf::JoinType::JoinRight)) {
                r.key.clone()
            } else {
                l.key.clone()
            }
        } else {
            // Named by the two columns it merges, so it is unique in the
            // statement: numbered per join, a merged column of a join over
            // another USING join (`x1 full join x2 using (a) full join x3
            // using (a)`) took the inner one's key, and the row held one
            // of the two values (RP-1995).
            let merges = format!("{}\u{1d}{}", l.key, r.key).replace(SEP, "\u{1e}");
            let key = join_key(&format!("{SEP}{merges}"), name);
            merged.push((key.clone(), l.key.clone(), r.key.clone()));
            key
        };
        // `buildMergedJoinVar`: whichever side the merged column reads, it
        // is relabelled to the two sides' common modifier
        // (`select_common_typmod`), so it keeps one only when both share
        // it, under every join type. A side of another type is coerced,
        // which drops it.
        let typmod = if l.pg_type == r.pg_type && l.typmod == r.typmod {
            l.typmod
        } else {
            -1
        };
        merged_cols.push(ScopeCol {
            alias: String::new(),
            name: name.clone(),
            key,
            pg_type: l.pg_type.clone(),
            bare: true,
            star: true,
            source,
            typmod,
            // `join ... using (a) as u` names its merged columns `u.a`
            // (PostgreSQL 14's `join_using_alias`); nothing else does.
            qual: j
                .join_using_alias
                .as_ref()
                .map(|a| a.aliasname.clone())
                .unwrap_or_default(),
        });
    }
    let mut scope = Scope {
        cols: merged_cols,
        aliases: lscope
            .aliases
            .iter()
            .chain(&rscope.aliases)
            .cloned()
            .collect(),
        hidden: lscope
            .hidden
            .iter()
            .chain(&rscope.hidden)
            .cloned()
            .collect(),
        using_aliases: lscope
            .using_aliases
            .iter()
            .chain(&rscope.using_aliases)
            .cloned()
            .collect(),
        rows: lscope.rows.iter().chain(&rscope.rows).cloned().collect(),
    };
    if let Some(u) = j.join_using_alias.as_ref() {
        // The USING alias is an entry of the join's namespace beside its
        // sides' (`checkNameSpaceConflicts`).
        if aliases.contains(&u.aliasname) {
            return Err(Error::Sqlstate(
                "42712",
                format!("table name \"{}\" specified more than once", u.aliasname),
            ));
        }
        aliases.push(u.aliasname.clone());
        scope.aliases.push(u.aliasname.clone());
        scope.using_aliases.push(u.aliasname.clone());
        // Its whole row is a record of the merged columns.
        scope
            .rows
            .push((u.aliasname.clone(), WholeRow::Expand(None)));
    }
    for c in lscope.cols.iter().chain(&rscope.cols) {
        let mut c = c.clone();
        if hidden.contains(&c.key) {
            c.bare = false;
            c.star = false;
        }
        scope.cols.push(c);
    }

    // The ON clause, over this join's own two sides; USING is its column
    // equalities. A merged column is not visible inside ON, as in PostgreSQL.
    let mut equi: Vec<(String, String)> = pairs.clone();
    let mut equi_reversed = vec![false; equi.len()];
    let mut expr_keys = Vec::new();
    let mut on_aliases = Vec::new();
    let mut on_other = false;
    let mut on_filters = Vec::new();
    let on = match j.quals.as_deref() {
        None if pairs.is_empty() => None,
        None => {
            let parts: Vec<String> = pairs
                .iter()
                .map(|(l, r)| format!("\"{l}\" = \"{r}\""))
                .collect();
            let N::SelectStmt(sel) = parse_one(&format!("SELECT {}", parts.join(" AND ")))? else {
                return Err(Error::Internal("USING did not parse".into()));
            };
            let expr = sel
                .target_list
                .first()
                .and_then(|t| match t.node.as_ref() {
                    Some(N::ResTarget(r)) => r.val.as_deref().cloned(),
                    _ => None,
                })
                .ok_or_else(|| Error::Internal("USING did not parse".into()))?;
            // The tables its equalities read, as an ON's (RP-1337).
            on_aliases = key_aliases(&expr);
            on_aliases.retain(|a| !a.is_empty());
            Some(on_expr(&expr, &scope, params)?)
        }
        Some(quals) => {
            let mut q = quals.clone();
            // A join with an ON has no merged columns of its own; a nested
            // USING join's are visible in it, as any column of its sides is
            // (`transformJoinOnClause`): `(a join b using (x)) as j join c on
            // j.x = c.x`, and `a join b using (x) join c on x = c.x` is
            // 42702.
            let side_scope = Scope {
                cols: scope.cols.clone(),
                aliases: scope.aliases.clone(),
                // An entry the range table already holds that this join's
                // sides do not (a sibling FROM item, the other side of an
                // enclosing JOIN) is PostgreSQL's "invalid reference", with
                // its HINT (`errorMissingRTE`, RP-1636).
                hidden: scope
                    .hidden
                    .iter()
                    .chain(aliases.iter().filter(|a| !scope.aliases.contains(a)))
                    .cloned()
                    .collect(),
                using_aliases: scope.using_aliases.clone(),
                rows: scope.rows.clone(),
            };
            rewrite_expr(&mut q, &side_scope, &[])?;
            on_aliases = key_aliases(&q);
            for (l, r, reversed) in equalities(&q, &left_keys, &right_keys) {
                equi.push((l, r));
                equi_reversed.push(reversed);
            }
            let mut on_conjuncts = Vec::new();
            split_and(&q, &mut on_conjuncts);
            // Each conjunct's place among the ON's equalities: a join
            // filter beside them (`e.b < k.b`) makes no class member
            // (RP-1171).
            let mut place = 0;
            let places: Vec<usize> = on_conjuncts
                .iter()
                .map(|c| {
                    let at = place;
                    if !equalities(c, &left_keys, &right_keys).is_empty()
                        || !expr_equalities(c, &left_keys, &right_keys).is_empty()
                    {
                        place += 1;
                    }
                    at
                })
                .collect();
            expr_keys = on_conjuncts
                .iter()
                .zip(places)
                .flat_map(|(c, i)| {
                    expr_equalities(c, &left_keys, &right_keys)
                        .into_iter()
                        .map(move |(l, r)| (i, c, l, r))
                })
                .map(|(position, c, l, r)| {
                    let written_first = match c.node.as_ref() {
                        Some(N::AExpr(e)) => e.lexpr.as_deref(),
                        _ => None,
                    };
                    Ok(ExprEquality {
                        left: on_expr(l, &side_scope, params)?,
                        right: on_expr(r, &side_scope, params)?,
                        left_ops: key_expr_ops(l, &side_scope, params),
                        right_ops: key_expr_ops(r, &side_scope, params),
                        left_column: bare_key(l),
                        right_column: bare_key(r),
                        position,
                        reversed: written_first.is_some_and(|w| std::ptr::eq(w, r)),
                        left_strict: crate::nonnullable::strict_operand(l),
                        right_strict: crate::nonnullable::strict_operand(r),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let conjuncts = match q.node.as_ref() {
                Some(N::BoolExpr(b))
                    if b.boolop == pg_query::protobuf::BoolExprType::AndExpr as i32 =>
                {
                    b.args.len()
                }
                _ => 1,
            };
            on_other = conjuncts > equi.len() - pairs.len() + expr_keys.len();
            if on_other {
                let mut parts = Vec::new();
                split_and(&q, &mut parts);
                for c in parts {
                    if !equalities(c, &left_keys, &right_keys).is_empty()
                        || !expr_equalities(c, &left_keys, &right_keys).is_empty()
                    {
                        continue;
                    }
                    let (kind, ops) = filter_kind_and_ops(c, &side_scope, params);
                    on_filters.push(JoinFilter {
                        aliases: key_aliases(c),
                        expr: on_expr(c, &side_scope, params)?,
                        kind,
                        ops,
                        startup_ops: qual_startup_operators(c),
                        bounds: key_bounds(c, &side_scope, params),
                        inequality_keys: inequality_keys(c, &side_scope, params),
                        operands: op_operands(c, &side_scope, params),
                        restrict: restriction_filter(c, &[&left, &right], lookup, params),
                        or_arms: or_restrictions(c, &[&left, &right], lookup, params),
                    });
                }
            }
            Some(on_expr(&q, &side_scope, params)?)
        }
    };
    // `reduce_outer_joins` flips a RIGHT join into the LEFT join of its
    // sides swapped, which is what PostgreSQL then plans: every planner
    // routine after it sees only LEFT. The columns keep their written order
    // (the scope); a USING column still takes the preserved side's value.
    let (kind, left, right, left_keys, right_keys) = if kind == JoinKind::Right {
        equi = equi.into_iter().map(|(l, r)| (r, l)).collect();
        equi_reversed = equi_reversed.into_iter().map(|r| !r).collect();
        merged = merged.into_iter().map(|(k, l, r)| (k, r, l)).collect();
        expr_keys = expr_keys
            .into_iter()
            .map(|e| ExprEquality {
                left: e.right,
                right: e.left,
                left_ops: e.right_ops,
                right_ops: e.left_ops,
                left_column: e.right_column,
                right_column: e.left_column,
                position: e.position,
                reversed: !e.reversed,
                left_strict: e.right_strict,
                right_strict: e.left_strict,
            })
            .collect();
        (JoinKind::Left, right, left, right_keys, left_keys)
    } else {
        (kind, left, right, left_keys, right_keys)
    };
    if let (Some(alias), Some(outer)) = (j.alias.as_ref(), outer_registry.as_mut()) {
        apply_join_alias(alias, &mut scope, aliases, outer)?;
        *aliases = std::mem::take(outer);
    }
    Ok((
        JoinNode::Join {
            kind,
            left: Box::new(left),
            right: Box::new(right),
            on,
            ec: (kind == JoinKind::Inner && merged.is_empty())
                .then(|| {
                    EC_PLAN.with(|p| {
                        p.borrow()
                            .as_ref()
                            .and_then(|plan| plan.for_join(&left_keys, &right_keys))
                    })
                })
                .flatten(),
            equi,
            equi_reversed,
            merged,
            expr_keys,
            on_aliases,
            on_other,
            on_filters,
            left_keys,
            right_keys,
        },
        scope,
    ))
}

/// `(a join b) as j(x, ...)`: the join becomes one entry named `j`, its
/// columns those `*` lists (the merged ones, then each side's others),
/// renamed in order by the column aliases given (`transformFromClauseItem`).
/// The sides' own names are hidden from everything outside the join; a
/// column `*` does not list (a side's copy of a USING column) is reached
/// by no name at all. Keys are untouched: the join reads its rows as before.
fn apply_join_alias(
    alias: &pg_query::protobuf::Alias,
    scope: &mut Scope,
    own: &[String],
    registry: &mut Vec<String>,
) -> Result<()> {
    let name = &alias.aliasname;
    let renames: Vec<String> = alias
        .colnames
        .iter()
        .filter_map(|n| match n.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.clone()),
            _ => None,
        })
        .collect();
    let available = scope.cols.iter().filter(|c| c.star).count();
    if renames.len() > available {
        return Err(Error::Sqlstate(
            "42P10",
            format!(
                "join expression \"{name}\" has {available} columns available but {} columns specified",
                renames.len()
            ),
        ));
    }
    // The sides' entries leave the namespace: a table's is marked, not
    // dropped, so that another FROM item of its name is caught (see
    // `hidden_reuse`); a USING alias, no table, simply goes.
    for entry in own {
        if scope.using_aliases.contains(entry) {
            continue;
        }
        let name = entry.strip_prefix(SEP).unwrap_or(entry);
        // Two items sharing a name are one name to hide.
        let marked = format!("{SEP}{name}");
        if registry.contains(&marked) && SHARED_NAMES.with(|n| n.borrow().iter().any(|n| n == name))
        {
            continue;
        }
        if hidden_reused(name) {
            // Its leaf is keyed apart: the name simply leaves.
            continue;
        }
        if registry
            .iter()
            .any(|e| e.strip_prefix(SEP).unwrap_or(e) == name)
        {
            return Err(hidden_reuse_error(name));
        }
        registry.push(format!("{SEP}{name}"));
    }
    if registry.contains(name) {
        return Err(Error::Sqlstate(
            "42712",
            format!("table name \"{name}\" specified more than once"),
        ));
    }
    registry.push(name.clone());
    let mut renames = renames.into_iter();
    for c in &mut scope.cols {
        if c.star {
            if let Some(r) = renames.next() {
                c.name = r;
            }
            c.qual = name.clone();
            c.bare = true;
        } else {
            c.qual = String::new();
            c.bare = false;
        }
    }
    let using = std::mem::take(&mut scope.using_aliases);
    let mut hidden: Vec<String> = std::mem::take(&mut scope.aliases)
        .into_iter()
        .filter(|a| !using.contains(a))
        .collect();
    hidden.append(&mut scope.hidden);
    scope.hidden = hidden;
    scope.aliases = vec![name.clone()];
    // An aliased JOIN's whole row is a record of its listed columns.
    scope.rows.push((name.clone(), WholeRow::Expand(None)));
    Ok(())
}

/// A FROM item's name that an aliased JOIN beside it hides: the two leaves'
/// keys would be one, so it is refused by name rather than read from the
/// wrong rows (PostgreSQL allows it: `(a join b) as j, a`).
fn hidden_reuse(registry: &[String], alias: &str) -> Result<()> {
    if registry.iter().any(|e| e.strip_prefix(SEP) == Some(alias)) {
        return Err(hidden_reuse_error(alias));
    }
    Ok(())
}

fn hidden_reuse_error(name: &str) -> Error {
    Error::Unsupported(format!(
        "a FROM item named \"{name}\" beside an aliased JOIN that hides that name"
    ))
}

/// The table aliases of the joined-row keys `n` reads.
fn key_aliases(n: &pg_query::protobuf::Node) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut n = n.clone();
    let _ = walk_expr(&mut n, &mut |x| {
        if let Some(N::ColumnRef(c)) = x.node.as_ref() {
            if let Some(alias) = column_ref_name(c)
                .as_deref()
                .and_then(|k| k.split_once(SEP))
                .map(|(a, _)| a.to_string())
            {
                if !out.contains(&alias) {
                    out.push(alias);
                }
            }
        }
        Ok(())
    });
    out
}

/// A WHERE conjunct over two or more tables, as a join filter.
#[derive(Debug, Clone, PartialEq)]
pub struct JoinFilter {
    /// The tables it reads.
    pub aliases: Vec<String>,
    /// It, over the joined keys.
    pub expr: ColumnExpr,
    pub kind: FilterKind,
    /// The operator costs it evaluates a row (`cost_qual_eval`), an IN
    /// list's operator over half its elements ([`qual_operators`]).
    pub ops: f64,
    /// The operator costs it evaluates once, at startup: a hashed IN
    /// list's table ([`qual_startup_operators`]).
    pub startup_ops: f64,
    /// A `<`, `<=`, `>` or `>=`'s operands that a B-tree on their column
    /// can take as a parameterized index qual (`match_clause_to_indexcol`,
    /// RP-354): a bare joined key whose other operand reads only other
    /// tables (`e.a < k.a` bounds both keys, `e.a + 1 < k.a` only `k.a`).
    /// Empty for anything else.
    pub bounds: Vec<KeyBound>,
    /// A `<`, `<=`, `>` or `>=`'s operands that are a joined key, bare or
    /// cast, whose other operand reads no column of the key's table: the
    /// keys an index on their column could take the clause for
    /// (`match_clause_to_indexcol` matches an operand to the index key,
    /// the other side's operand any expression of the outer row, RP-354).
    /// Empty for anything else, and where neither operand is one.
    pub inequality_keys: Vec<String>,
    /// A two-operand operator's operands (an `OpExpr`), as
    /// `paraminfo_get_equal_hashops` reads a clause moved into a
    /// parameterized scan for a Memoize's cache key (RP-916). `None` for
    /// any other conjunct: IS DISTINCT FROM is a `DistinctExpr`, an IN list
    /// a `ScalarArrayOpExpr`.
    pub operands: Option<[Operand; 2]>,
    /// A conjunct over one stored table's columns alone, as the clause
    /// `clause_selectivity` estimates as a restriction, from the table's
    /// statistics (an ON conjunct over a LEFT join's preserved side stays
    /// the join's filter, RP-354). `None` for anything else.
    pub restrict: Option<Restriction>,
    /// An OR over two or more tables each of whose arms reads one stored
    /// table's columns alone (RP-1432) or is a join clause between two of
    /// them (RP-1374), each arm as [`OrArm`] says, which
    /// `clauselist_selectivity_or` combines `s1 + s2 - s1 * s2`. Empty for
    /// anything else.
    pub or_arms: Vec<OrArm>,
}

/// One arm of [`JoinFilter::or_arms`], as `clause_selectivity` estimates
/// it.
#[derive(Debug, Clone, PartialEq)]
pub enum OrArm {
    /// A restriction of one stored table: its alias and the restriction,
    /// estimated from that table's statistics (RP-1432).
    Restrict(String, Restriction),
    /// A clause between two of the tables (`treat_as_join_clause`), as the
    /// join filter it would be alone: [`FilterKind::Inequality`]
    /// (`scalarineqsel`'s `DEFAULT_INEQ_SEL`) or [`FilterKind::NotEqual`]
    /// (`neqjoinsel`) (RP-1374).
    Join(FilterKind),
}

/// One operand of [`JoinFilter::operands`]: its type's oid (`exprType`),
/// `None` where it is not known, the joined keys it reads
/// (`pull_var_clause`), in order, each once, and whether it is one bare
/// key (a `Var`).
#[derive(Debug, Clone, PartialEq)]
pub struct Operand {
    pub type_oid: Option<i64>,
    pub keys: Vec<String>,
    pub bare: bool,
}

/// [`JoinFilter::operands`] of `n`.
fn op_operands(
    n: &pg_query::protobuf::Node,
    scope: &Scope,
    params: &[Bson],
) -> Option<[Operand; 2]> {
    let Some(N::AExpr(e)) = n.node.as_ref() else {
        return None;
    };
    if e.kind != pg_query::protobuf::AExprKind::AexprOp as i32 {
        return None;
    }
    let operand = |x: &pg_query::protobuf::Node| {
        let mut keys: Vec<String> = Vec::new();
        let mut node = x.clone();
        let _ = walk_expr(&mut node, &mut |y| {
            if let Some(N::ColumnRef(c)) = y.node.as_ref() {
                if let Some(k) = column_ref_name(c) {
                    if !keys.contains(&k) {
                        keys.push(k);
                    }
                }
            }
            Ok(())
        });
        let bare = bare_key(x).is_some();
        let pg_type = match bare_key(x) {
            Some(k) => scope
                .cols
                .iter()
                .find(|c| c.key == k)
                .map(|c| c.pg_type.clone()),
            None => on_expr(x, scope, params)
                .ok()
                .map(|ce| crate::column_expr_type(&ce).to_string()),
        };
        Operand {
            type_oid: pg_type.and_then(|t| crate::pgtypes::oid_of_name(&t)),
            keys,
            bare,
        }
    };
    Some([operand(e.lexpr.as_deref()?), operand(e.rexpr.as_deref()?)])
}

/// [`JoinFilter::restrict`]: the conjunct lowered as its table's WHERE
/// over its stored fields, and the LIKE / ILIKE conjuncts behind that
/// WHERE's `$regex` clauses, which `patternsel` estimates from the
/// pattern, not the regex (as a single relation's scan reads them,
/// `ExplainOptions::scan_patterns`). A comparison of an expression with
/// a constant (a cast of a column, `e.a::text <> '5'`) is instead its
/// [`crate::ExprQual`], estimated as an expression with no statistics,
/// its `filter` empty (RP-354).
#[derive(Debug, Clone, PartialEq)]
pub struct Restriction {
    pub filter: Document,
    pub patterns: Vec<ScanPattern>,
    pub exprs: Vec<crate::ExprQual>,
}

/// [`JoinFilter::or_arms`] of `c`: empty unless it is an OR over two or
/// more tables each of whose arms is a restriction of one stored table
/// among `sides`' leaves ([`restriction_filter`]) or an inequality or a
/// `<>` between two of them ([`OrArm::Join`]).
fn or_restrictions(
    c: &pg_query::protobuf::Node,
    sides: &[&JoinNode],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Vec<OrArm> {
    let Some(N::BoolExpr(b)) = c.node.as_ref() else {
        return Vec::new();
    };
    if b.boolop != pg_query::protobuf::BoolExprType::OrExpr as i32 {
        return Vec::new();
    }
    b.args
        .iter()
        .map(|a| match <[String; 1]>::try_from(key_aliases(a)) {
            Ok([alias]) => Some(OrArm::Restrict(
                alias,
                restriction_filter(a, sides, lookup, params)?,
            )),
            Err(aliases) if aliases.len() == 2 && !crate::correlated::has_volatile_call(a) => {
                match filter_kind(a) {
                    kind @ (FilterKind::Inequality | FilterKind::NotEqual(..)) => {
                        Some(OrArm::Join(kind))
                    }
                    _ => None,
                }
            }
            Err(_) => None,
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

/// The leaves of `n`, left to right.
fn leaf_nodes<'a>(n: &'a JoinNode, out: &mut Vec<&'a JoinNode>) {
    match n {
        JoinNode::Leaf { .. } => out.push(n),
        JoinNode::Join { left, right, .. } => {
            leaf_nodes(left, out);
            leaf_nodes(right, out);
        }
        _ => {}
    }
}

/// `c`, a conjunct over joined keys, as the WHERE of the one stored
/// table among `sides`' leaves whose keys it reads: each key renamed to
/// the table's column, then lowered over the table's stored fields
/// ([`JoinFilter::restrict`]). `None` when it reads more than one leaf, a
/// leaf that is not a plain scan of a stored table, or is neither priced
/// by its operators ([`priced_by_operator_count`]) and lowered to a
/// filter, nor a clause [`crate::expr_quals`] estimates.
fn restriction_filter(
    c: &pg_query::protobuf::Node,
    sides: &[&JoinNode],
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    params: &[Bson],
) -> Option<Restriction> {
    let [alias] = key_aliases(c).try_into().ok()?;
    let (plan, def, columns) = sides.iter().find_map(|n| match n {
        JoinNode::Leaf { plan, def, columns } if def.name == alias => Some((plan, def, columns)),
        _ => None,
    })?;
    let Statement::Select(leaf) = plan.as_ref() else {
        return None;
    };
    if leaf.sub.is_some() || leaf.series.is_some() || leaf.join.is_some() {
        return None;
    }
    let table = lookup(&leaf.table)?;
    if crate::correlated::has_volatile_call(c) {
        return None;
    }
    let mut node = c.clone();
    let mut renamed = true;
    let _ = walk_expr(&mut node, &mut |x| {
        if let Some(N::ColumnRef(r)) = x.node.as_mut() {
            // The leaf's def keeps the table's column names (a rename is
            // the scope's), each under the field the leaf's rows carry.
            let name = column_ref_name(r)
                .and_then(|k| columns.iter().find(|(key, _)| *key == k).cloned())
                .and_then(|(_, f)| def.columns.iter().find(|c| c.field() == f))
                .filter(|c| table.columns.iter().any(|t| t.name == c.name))
                .map(|c| c.name.clone());
            match name {
                Some(name) => {
                    r.fields = vec![pg_query::protobuf::Node {
                        node: Some(N::String(pg_query::protobuf::String { sval: name })),
                    }];
                }
                None => renamed = false,
            }
        }
        Ok(())
    });
    if !renamed {
        return None;
    }
    if !priced_by_operator_count(c) {
        return Some(Restriction {
            filter: Document::new(),
            patterns: Vec::new(),
            exprs: crate::expr_quals(&node, &table)?,
        });
    }
    Some(Restriction {
        filter: crate::lower_where(&node, &table, params).ok()?,
        patterns: crate::where_patterns(&node, &table),
        exprs: Vec::new(),
    })
}

/// What a join filter's selectivity is estimated as with no statistics.
#[derive(Debug, Clone, PartialEq)]
pub enum FilterKind {
    /// `<`, `<=`, `>`, `>=` between two columns: `DEFAULT_INEQ_SEL`
    /// (`scalarineqsel` with no constant to compare against).
    Inequality,
    /// `<>` or `IS DISTINCT FROM` between two columns (joined keys):
    /// `neqjoinsel`, one minus `eqjoinsel`'s `1 / max(nd1, nd2)`
    /// (`clause_selectivity` takes a DistinctExpr as its `=`, negated).
    NotEqual(String, String),
    /// `<>` between two joined keys of which one or both is cast
    /// ([`CastKey`]): `neqjoinsel` as for [`FilterKind::NotEqual`], a cast
    /// key an expression with no statistics (`examine_variable`).
    NotEqualCast(CastKey, CastKey),
    /// A column equal to a constant: `var_eq_const`, with no statistics
    /// `1 / nd`, with them its MCV list's frequency of the constant (or
    /// the share of the values outside it). The constant as written, where
    /// it folds to a value with no parameter (RP-1671).
    EqualsConst(String, Option<Bson>),
    /// An expression over two or more tables `=` (`negate`: `<>`) a
    /// constant that is not NULL, a join clause (`treat_as_join_clause`):
    /// `eqjoinsel` (`neqjoinsel` one minus it) between two operands
    /// `examine_variable` finds no statistics for, each
    /// `DEFAULT_NUM_DISTINCT` distinct values, `1 / 200` (RP-1946).
    ExprConst { negate: bool },
    /// An OR of the above: `s1 + s2 - s1 * s2`, arm by arm
    /// (`clauselist_selectivity_or`).
    Or(Vec<FilterKind>),
    /// Anything else, which is not estimated here.
    Other,
}

/// An operand of [`FilterKind::NotEqualCast`]: a joined key, cast to the
/// built-in type `cast` (its oid) where it is cast.
#[derive(Debug, Clone, PartialEq)]
pub struct CastKey {
    pub key: String,
    pub cast: Option<i64>,
}

/// `cost_qual_eval`'s charge, in `cpu_operator_cost` units, for the casts
/// in `n`, a conjunct over joined keys: a cast of a constant nothing
/// (`eval_const_expressions` has folded it), a cast of a key or of an
/// expression over keys (`(e.a + 1)::bigint`, RP-1241) what
/// [`crate::pg_casts::explicit_cast_cost`] charges from its operand's type,
/// and the coercions an expression's operators add to their operands
/// ([`operand_coercions`]). `None` where a cast's operand is not typed or
/// its coercions are not priced, where a cast carries a type modifier or an
/// array bound, or where it is one that function does not price.
fn cast_cost(n: &pg_query::protobuf::Node, scope: &Scope, params: &[Bson]) -> Option<usize> {
    let mut total = Some(0usize);
    let mut node = n.clone();
    let _ = walk_expr(&mut node, &mut |x| {
        let Some(N::TypeCast(tc)) = x.node.as_ref() else {
            return Ok(());
        };
        let Some(arg) = tc.arg.as_deref() else {
            total = None;
            return Ok(());
        };
        if !reads_column(arg) {
            return Ok(());
        }
        let cost = operand_type(arg, scope, params)
            .zip(cast_target_typmod(tc))
            .and_then(|(source, (target, typmod))| {
                // A binary-coercible cast is a RelabelType, which costs
                // nothing (`b::varchar` over a text column, RP-1933).
                let cast = crate::pg_casts::coercion_cost(source, target)?;
                // A type modifier adds the type's length-coercion function
                // (`coerce_type_typmod`), unless the value already has it:
                // a column's own modifier is not known here.
                let length = match typmod {
                    m if m < 0 => 0,
                    _ if source == target && bare_key(arg).is_some() => return None,
                    _ => crate::pg_casts::length_coercion_cost(target),
                };
                Some(cast + length)
            })
            .and_then(|c| Some(c + operand_coercions(arg, scope, params)?));
        total = match (total, cost) {
            (Some(t), Some(c)) => Some(t + c),
            _ => None,
        };
        Ok(())
    });
    total
}

/// Does `n` read a column? One that reads none is folded to a constant
/// (`eval_const_expressions`).
fn reads_column(n: &pg_query::protobuf::Node) -> bool {
    let mut found = false;
    let mut node = n.clone();
    let _ = walk_expr(&mut node, &mut |x| {
        found |= matches!(x.node.as_ref(), Some(N::ColumnRef(_)));
        Ok(())
    });
    found
}

/// The type of `n`, an operand over joined keys, as a built-in oid: a bare
/// key's column's, or an expression's result type. `None` for one that is
/// not built in, or an expression that does not lower.
fn operand_type(n: &pg_query::protobuf::Node, scope: &Scope, params: &[Bson]) -> Option<i64> {
    match bare_key(n) {
        Some(key) => {
            let col = scope.cols.iter().find(|c| c.key == key)?;
            crate::pgtypes::oid_of_name(&col.pg_type)
        }
        None => crate::pgtypes::oid_of_name(column_expr_type(&on_expr(n, scope, params).ok()?)),
    }
}

/// `cost_qual_eval`'s charge, in `cpu_operator_cost` units, for the
/// implicit casts the operators in `n` add to the operands that read a
/// column (`make_op`'s `make_fn_arguments`): `e.a + 1.5` adds `1.5` to
/// `(e.a)::numeric`, one `numeric(int4)` a row. An untyped literal is taken
/// as the other operand's type (`binary_oper_exact`). A cast within `n` charges
/// for its own operand ([`cast_cost`] visits each cast). `None` where `n`
/// holds anything but operators, casts, keys, constants and parameters, or
/// an operator or coercion that is not resolved.
fn operand_coercions(
    n: &pg_query::protobuf::Node,
    scope: &Scope,
    params: &[Bson],
) -> Option<usize> {
    if !reads_column(n) {
        return Some(0);
    }
    let untyped = |x: &pg_query::protobuf::Node| {
        use pg_query::protobuf::a_const::Val;
        matches!(x.node.as_ref(), Some(N::AConst(c))
            if c.isnull || matches!(c.val, Some(Val::Sval(_))))
    };
    // Each of `xs`' own coercions, and the one that makes an operand
    // reading a column `target` (a COALESCE's or a CASE's result type,
    // `select_common_type`).
    let to_common = |xs: &[&pg_query::protobuf::Node]| -> Option<usize> {
        let target = operand_type(n, scope, params)?;
        let mut total = 0;
        for x in xs {
            total += operand_coercions(x, scope, params)?;
            if reads_column(x) {
                total += crate::pg_casts::coercion_cost(operand_type(x, scope, params)?, target)?;
            }
        }
        Some(total)
    };
    match n.node.as_ref()? {
        N::ColumnRef(_) | N::TypeCast(_) => Some(0),
        // A call's arguments are coerced to the parameter types of the
        // overload they select (`make_fn_arguments`).
        N::FuncCall(f) => {
            let name = crate::func_name(f)?;
            let types = f
                .args
                .iter()
                .map(|a| {
                    if untyped(a) {
                        Some("unknown".to_string())
                    } else {
                        crate::pgtypes::name_of_oid(operand_type(a, scope, params)?)
                            .map(str::to_string)
                    }
                })
                .collect::<Option<Vec<_>>>()?;
            let (inputs, _) = crate::funcsig::call_overload(&name, &types)?;
            let mut total = 0;
            for (a, p) in f.args.iter().zip(&inputs) {
                total += operand_coercions(a, scope, params)?;
                if reads_column(a) {
                    total += crate::pg_casts::coercion_cost(
                        operand_type(a, scope, params)?,
                        crate::pgtypes::oid_of_name(p)?,
                    )?;
                }
            }
            Some(total)
        }
        N::CoalesceExpr(c) => to_common(&c.args.iter().collect::<Vec<_>>()),
        N::MinMaxExpr(m) => to_common(&m.args.iter().collect::<Vec<_>>()),
        // A CASE: its conditions' own coercions, and its results made its
        // result type. `CASE x WHEN v` compares x with each v by `=`
        // (`make_op`), which coerces nothing where v is untyped or of x's
        // type (RP-1946); any other pair is not modelled.
        N::CaseExpr(c) => {
            let mut results = Vec::new();
            let mut total = 0;
            let arg = match c.arg.as_deref() {
                Some(a) => {
                    total += operand_coercions(a, scope, params)?;
                    Some(operand_type(a, scope, params)?)
                }
                None => None,
            };
            for w in &c.args {
                let Some(N::CaseWhen(w)) = w.node.as_ref() else {
                    return None;
                };
                let cond = w.expr.as_deref()?;
                total += operand_coercions(cond, scope, params)?;
                if let Some(t) = arg {
                    if !untyped(cond) && operand_type(cond, scope, params)? != t {
                        return None;
                    }
                }
                results.push(w.result.as_deref()?);
            }
            results.extend(c.defresult.as_deref());
            Some(total + to_common(&results)?)
        }
        N::NullTest(t) => operand_coercions(t.arg.as_deref()?, scope, params),
        N::BoolExpr(b) => b
            .args
            .iter()
            .map(|a| operand_coercions(a, scope, params))
            .sum(),
        // NULLIF is its `=` operator's (`make_op`).
        N::AExpr(e)
            if e.kind == pg_query::protobuf::AExprKind::AexprOp as i32
                || e.kind == pg_query::protobuf::AExprKind::AexprNullif as i32 =>
        {
            let r = e.rexpr.as_deref()?;
            let Some(l) = e.lexpr.as_deref() else {
                return operand_coercions(r, scope, params);
            };
            let below = operand_coercions(l, scope, params)? + operand_coercions(r, scope, params)?;
            if operator_name(e).ok()? == "||" {
                return concat_coercions(l, r, &untyped, scope, params).map(|c| below + c);
            }
            let (lt, rt) = match (untyped(l), untyped(r)) {
                (true, _) => {
                    let t = operand_type(r, scope, params)?;
                    (t, t)
                }
                (_, true) => {
                    let t = operand_type(l, scope, params)?;
                    (t, t)
                }
                _ => (
                    operand_type(l, scope, params)?,
                    operand_type(r, scope, params)?,
                ),
            };
            let (li, ri) = crate::funcsig::operator_inputs(
                operator_name(e).ok()?,
                crate::pgtypes::name_of_oid(lt)?,
                crate::pgtypes::name_of_oid(rt)?,
            )?;
            let mut total = below;
            for (x, from, to) in [(l, lt, li), (r, rt, ri)] {
                if reads_column(x) {
                    total +=
                        crate::pg_casts::coercion_cost(from, crate::pgtypes::oid_of_name(&to)?)?;
                }
            }
            Some(total)
        }
        _ => None,
    }
}

/// [`operand_coercions`]' charge for `l || r` over scalars: `textcat` with
/// a string operand coerced to text (`text(bpchar)` is a function,
/// `varchar` a relabel), or `anytextcat` / `textanycat`, SQL functions
/// (`select $1::text || $2`) that `eval_const_expressions` inlines, so the
/// non-string operand is cast to text explicitly: `e.a || 'x'` is
/// `(e.a)::text || 'x'::text`, an int4out and a textin a row (RP-1390).
/// An untyped literal is text. `None` for arrays, or two operands neither
/// of which is a string.
fn concat_coercions(
    l: &pg_query::protobuf::Node,
    r: &pg_query::protobuf::Node,
    untyped: &dyn Fn(&pg_query::protobuf::Node) -> bool,
    scope: &Scope,
    params: &[Bson],
) -> Option<usize> {
    const TEXT: i64 = 25;
    let typed = |x: &pg_query::protobuf::Node| -> Option<Option<(i64, char)>> {
        if untyped(x) {
            return Some(None);
        }
        let t = operand_type(x, scope, params)?;
        Some(Some((t, crate::funcsig::category_of_oid(t)?)))
    };
    let (lt, rt) = (typed(l)?, typed(r)?);
    let stringy = |t: &Option<(i64, char)>| t.is_none_or(|(_, c)| c == 'S');
    if !stringy(&lt) && !stringy(&rt) {
        return None;
    }
    // An untyped literal beside a type with a `||` of its own takes that
    // type (`bytea || 'x'` is `byteacat`), which is not priced here.
    let own = |t: &Option<(i64, char)>| {
        t.is_some_and(|(t, _)| {
            crate::pgtypes::name_of_oid(t).is_some_and(crate::funcsig::has_own_concat)
        })
    };
    if (lt.is_none() && own(&rt)) || (rt.is_none() && own(&lt)) {
        return None;
    }
    let mut total = 0;
    for (x, t) in [(l, lt), (r, rt)] {
        let Some((t, category)) = t else {
            continue;
        };
        if category == 'A' {
            return None;
        }
        if !reads_column(x) {
            continue;
        }
        total += if category == 'S' {
            crate::pg_casts::coercion_cost(t, TEXT)?
        } else {
            crate::pg_casts::explicit_cast_cost(t, TEXT)?
        };
    }
    Some(total)
}

/// A cast of a bare joined key: its column's type and the cast's target
/// type, both built-in oids. `None` for a cast of anything else, or one
/// [`cast_target`] does not read.
fn cast_key_target(tc: &pg_query::protobuf::TypeCast, scope: &Scope) -> Option<(i64, i64)> {
    let arg = tc.arg.as_deref()?;
    bare_key(arg)?;
    Some((operand_type(arg, scope, &[])?, cast_target(tc)?))
}

/// A cast's target type, a built-in oid. `None` for one with a type
/// modifier, an array bound or SETOF.
/// [`cast_target`], a type modifier allowed: the target and the modifier
/// the grammar reads (`varchar(3)` is 7, -1 for none).
fn cast_target_typmod(tc: &pg_query::protobuf::TypeCast) -> Option<(i64, i32)> {
    let tn = tc.type_name.as_ref()?;
    if tn.typmods.is_empty() {
        return cast_target(tc).map(|t| (t, -1));
    }
    let mut bare = tc.clone();
    bare.type_name.as_mut()?.typmods.clear();
    let typmod = crate::declared_typmod_public(tn);
    (typmod >= 0).then_some(())?;
    cast_target(&bare).map(|t| (t, typmod))
}

fn cast_target(tc: &pg_query::protobuf::TypeCast) -> Option<i64> {
    let tn = tc.type_name.as_ref()?;
    if !tn.typmods.is_empty() || !tn.array_bounds.is_empty() || tn.setof || tn.pct_type {
        return None;
    }
    let name = match tn.names.last()?.node.as_ref()? {
        N::String(s) => s.sval.clone(),
        _ => return None,
    };
    crate::pgtypes::oid_of_name(&name)
}

/// `c`'s estimate and its `cost_qual_eval` charge in operator costs: a
/// conjunct whose casts [`cast_cost`] cannot price is not estimated
/// ([`FilterKind::Other`]); a `<>` over a cast key, or one whose operator
/// coerces an operand, is [`FilterKind::NotEqualCast`].
fn filter_kind_and_ops(
    c: &pg_query::protobuf::Node,
    scope: &Scope,
    params: &[Bson],
) -> (FilterKind, f64) {
    let ops = qual_operators(c);
    let Some(casts) = cast_cost(c, scope, params) else {
        return (FilterKind::Other, ops);
    };
    let Some(calls) = call_cost(c) else {
        return (FilterKind::Other, ops);
    };
    let ops = ops + calls;
    // The coercions the conjunct's operators add (`e.a + 1.5 < e2.a` makes
    // both columns numeric). `not_equal_cast` counts its own operator's, so
    // only its operands' are added to them. One not resolved is not charged.
    let coerced = |n: &pg_query::protobuf::Node| operand_coercions(n, scope, params).unwrap_or(0);
    match not_equal_cast(c, scope) {
        Some((kind, own)) => {
            let below = match c.node.as_ref() {
                Some(N::AExpr(e)) => [e.lexpr.as_deref(), e.rexpr.as_deref()]
                    .into_iter()
                    .flatten()
                    .map(coerced)
                    .sum(),
                _ => 0,
            };
            (kind, ops + (casts + own + below) as f64)
        }
        None => {
            let kind = match filter_kind(c) {
                FilterKind::Other => expr_const_kind(c, scope, params).unwrap_or(FilterKind::Other),
                kind => kind,
            };
            (kind, ops + (casts + coerced(c)) as f64)
        }
    }
}

/// `c` as [`FilterKind::ExprConst`]: an `=` or `<>` between an expression
/// reading two or more tables and an operand reading none that folds to a
/// value other than NULL. `None` for anything else, and where the
/// expression is a boolean, whose `= true` `eval_const_expressions`
/// simplifies away (`simplify_boolean_equality`).
fn expr_const_kind(
    c: &pg_query::protobuf::Node,
    scope: &Scope,
    params: &[Bson],
) -> Option<FilterKind> {
    let Some(N::AExpr(e)) = c.node.as_ref() else {
        return None;
    };
    if e.kind != pg_query::protobuf::AExprKind::AexprOp as i32 {
        return None;
    }
    let negate = match operator_name(e).ok()? {
        "=" => false,
        "<>" | "!=" => true,
        _ => return None,
    };
    let (l, r) = (e.lexpr.as_deref()?, e.rexpr.as_deref()?);
    let (expr, constant) = match (reads_column(l), reads_column(r)) {
        (true, false) => (l, r),
        (false, true) => (r, l),
        _ => return None,
    };
    if key_aliases(expr).len() < 2 {
        return None;
    }
    if matches!(crate::const_value(constant, &[]).ok()?, Bson::Null) {
        return None;
    }
    if operand_type(expr, scope, params)? == crate::pgtypes::oid_of_name("bool")? {
        return None;
    }
    Some(FilterKind::ExprConst { negate })
}

/// [`FilterKind::ExprConst`]'s selectivity: `eqjoinsel_inner` with no
/// statistics on either side, `1 / max(nd1, nd2)`, both
/// `DEFAULT_NUM_DISTINCT`; `neqjoinsel` one minus that.
pub fn expr_const_selectivity(negate: bool) -> f64 {
    let s = 1.0 / crate::colstats::DEFAULT_NUM_DISTINCT;
    if negate {
        1.0 - s
    } else {
        s
    }
}

/// What `cost_qual_eval` charges a row for the calls in `n`: each call
/// reading a column its function's `procost` (`cost_qual_eval_walker`'s
/// FuncExpr). A call reading none is folded to a constant by
/// `eval_const_expressions` and costs nothing. `None` where a call's
/// `procost` is not known whatever overload it resolves to, or it is not
/// one [`plain_call_procost`] prices.
fn call_cost(n: &pg_query::protobuf::Node) -> Option<f64> {
    fn has_column(n: &pg_query::protobuf::Node) -> bool {
        let mut found = false;
        let mut node = n.clone();
        let _ = walk_expr(&mut node, &mut |x| {
            found |= matches!(x.node.as_ref(), Some(N::ColumnRef(_)));
            Ok(())
        });
        found
    }
    let mut total = Some(0.0);
    let mut node = n.clone();
    let _ = walk_expr(&mut node, &mut |x| {
        let Some(N::FuncCall(f)) = x.node.as_ref() else {
            return Ok(());
        };
        let cost = plain_call_procost(f);
        let reads = f.args.iter().any(has_column);
        total = match (total, cost) {
            (Some(t), Some(c)) => Some(if reads { t + c } else { t }),
            _ => None,
        };
        Ok(())
    });
    total
}

/// `c` as a `<>` (or IS DISTINCT FROM) between two operands that are each
/// a joined key or a cast of one, at least one cast or coerced: its
/// [`FilterKind::NotEqualCast`] and the operator costs of the coercions
/// its operator adds. `oper_select_candidate` picks the operator over the
/// operands' types (`=` for IS DISTINCT FROM, `make_distinct_op`), and an
/// operand of another type than its input is coerced to it by the implicit
/// cast's function, one call a row (`e.a <> k.a::numeric` is `(e.a)::numeric
/// <> (a)::numeric`), which leaves it an expression with no statistics.
/// [`FilterKind::Other`] where that coercion is not priced (a
/// binary-coercible one is a `RelabelType`, not modelled here) or no one
/// operator resolves. `None` for any other conjunct.
fn not_equal_cast(c: &pg_query::protobuf::Node, scope: &Scope) -> Option<(FilterKind, usize)> {
    use pg_query::protobuf::AExprKind;
    let Some(N::AExpr(e)) = c.node.as_ref() else {
        return None;
    };
    let distinct = e.kind == AExprKind::AexprDistinct as i32;
    if !distinct && !(e.kind == AExprKind::AexprOp as i32 && operator_name(e) == Ok("<>")) {
        return None;
    }
    let operand = |n: Option<&pg_query::protobuf::Node>| -> Option<CastKey> {
        let n = n?;
        match n.node.as_ref()? {
            N::TypeCast(tc) if bare_key(tc.arg.as_deref()?).is_some() => Some(CastKey {
                key: bare_key(tc.arg.as_deref()?)?,
                cast: Some(cast_key_target(tc, scope)?.1),
            }),
            _ => match bare_key(n) {
                Some(key) => Some(CastKey { key, cast: None }),
                None => expression_operand(n, scope),
            },
        }
    };
    let (mut l, mut r) = (operand(e.lexpr.as_deref())?, operand(e.rexpr.as_deref())?);
    let cast = l.cast.is_some() || r.cast.is_some();
    let type_of = |o: &CastKey| {
        o.cast.or_else(|| {
            let col = scope.cols.iter().find(|c| c.key == o.key)?;
            crate::pgtypes::oid_of_name(&col.pg_type)
        })
    };
    let names = type_of(&l).zip(type_of(&r)).and_then(|(lt, rt)| {
        Some((
            lt,
            rt,
            crate::pgtypes::name_of_oid(lt)?,
            crate::pgtypes::name_of_oid(rt)?,
        ))
    });
    let Some((lt, rt, ln, rn)) = names else {
        return cast.then_some((FilterKind::NotEqualCast(l, r), 0));
    };
    let op = if distinct { "=" } else { "<>" };
    let Some((li, ri)) = crate::funcsig::operator_inputs(op, ln, rn) else {
        return cast.then_some((FilterKind::Other, 0));
    };
    let mut coercions = 0;
    for (o, from, to) in [(&mut l, lt, li), (&mut r, rt, ri)] {
        let Some(to) = crate::pgtypes::oid_of_name(&to) else {
            return Some((FilterKind::Other, 0));
        };
        if to == from {
            continue;
        }
        let Some(cost) = crate::pg_casts::explicit_cast_cost(from, to) else {
            return Some((FilterKind::Other, 0));
        };
        coercions += cost;
        o.cast = Some(to);
    }
    (cast || coercions > 0).then_some((FilterKind::NotEqualCast(l, r), coercions))
}

/// A `<>` operand that is an expression over one relation's columns
/// (`length(k.b)`, `k.a + 1`): an expression with no statistics
/// (`examine_variable`), as a cast key is, of its result type (RP-1039).
/// Keyed by the first column it reads, for its relation's rows. `None`
/// where it reads no column or more than one relation's, or its type is
/// not a built-in one.
fn expression_operand(n: &pg_query::protobuf::Node, scope: &Scope) -> Option<CastKey> {
    let aliases = key_aliases(n);
    if aliases.len() != 1 {
        return None;
    }
    let mut key = None;
    let mut node = n.clone();
    let _ = walk_expr(&mut node, &mut |x| {
        if let (None, Some(N::ColumnRef(c))) = (&key, x.node.as_ref()) {
            key = column_ref_name(c);
        }
        Ok(())
    });
    let ty = column_expr_type(&on_expr(n, scope, &[]).ok()?).to_string();
    let oid = crate::pgtypes::oid_of_name(&ty).filter(|o| *o < 10000)?;
    Some(CastKey {
        key: key?,
        cast: Some(oid),
    })
}

/// The operators `n` evaluates: each operator and IS DISTINCT FROM, a
/// pattern match (`~~`, `!~~`, `~~*`, `!~~*`, each one `OpExpr` whose
/// function's `procost` is 1), and a BETWEEN's two comparisons (four when
/// SYMMETRIC), as `transformAExprBetween` expands it.
fn operator_count(n: &pg_query::protobuf::Node) -> usize {
    use pg_query::protobuf::AExprKind;
    let mut count = 0;
    let mut node = n.clone();
    let _ = walk_expr(&mut node, &mut |x| {
        // A constant subtree `eval_const_expressions` folds costs nothing
        // (RP-1391).
        crate::int_fold::replace_folded(x);
        if let Some(N::AExpr(e)) = x.node.as_ref() {
            count += match AExprKind::try_from(e.kind) {
                // A RowCompareExpr: an operator a column.
                Ok(AExprKind::AexprOp) if crate::ordered_rows(e).is_some() => {
                    crate::ordered_rows(e).map_or(1, |(l, ..)| l.len())
                }
                Ok(
                    AExprKind::AexprOp
                    | AExprKind::AexprDistinct
                    | AExprKind::AexprLike
                    | AExprKind::AexprIlike,
                ) => 1,
                Ok(AExprKind::AexprBetween | AExprKind::AexprNotBetween) => 2,
                Ok(AExprKind::AexprBetweenSym | AExprKind::AexprNotBetweenSym) => 4,
                _ => 0,
            };
        }
        Ok(())
    });
    count
}

/// From this many elements an IN list of constants is a hashed
/// ScalarArrayOpExpr (`MIN_ARRAY_SIZE_FOR_HASHED_SAOP`,
/// `convert_saop_to_hashed_saop`).
const HASHED_SAOP: usize = 9;

/// [`operator_count`], and each IN list of constants ([`in_list_of_constants`])
/// as `cost_qual_eval` charges its ScalarArrayOpExpr a row: the operator,
/// of `procost` 1, over half the array's elements, as it expects the
/// answer settled halfway (`estimate_array_length`), or, for a hashed list,
/// one hash and one comparison. A list of one element is the plain
/// operator (`transformAExprIn`).
pub(crate) fn qual_operators(n: &pg_query::protobuf::Node) -> f64 {
    let mut halves = 0.0;
    let mut node = n.clone();
    let _ = walk_expr(&mut node, &mut |x| {
        if let Some(N::AExpr(e)) = x.node.as_ref() {
            match in_list_of_constants(e) {
                Some(1) => halves += 1.0,
                Some(items) if items >= HASHED_SAOP => halves += 2.0,
                Some(items) => halves += items as f64 * 0.5,
                None => {}
            }
            match array_of_constants(e) {
                Some((items, true)) if items >= HASHED_SAOP => halves += 2.0,
                Some((items, _)) => halves += items as f64 * 0.5,
                None => {}
            }
        }
        Ok(())
    });
    operator_count(n) as f64 + halves
}

/// The operators `cost_qual_eval` charges `n` once, at startup: a hashed
/// IN list's table, one hash an element, NULLs included
/// (`estimate_array_length`).
fn qual_startup_operators(n: &pg_query::protobuf::Node) -> f64 {
    let mut ops = 0.0;
    let mut node = n.clone();
    let _ = walk_expr(&mut node, &mut |x| {
        if let Some(N::AExpr(e)) = x.node.as_ref() {
            if let Some(items) = in_list_of_constants(e).filter(|i| *i >= HASHED_SAOP) {
                ops += items as f64;
            }
            if let Some((items, true)) = array_of_constants(e).filter(|(i, _)| *i >= HASHED_SAOP) {
                ops += items as f64;
            }
        }
        Ok(())
    });
    ops
}

/// `e`'s elements when it is `x op ANY (array)` or `x op ALL (array)` over
/// an array constant (`ARRAY[...]` of literals, or an array literal), and
/// whether it may be hashed (`= ANY`, `<> ALL`) from [`HASHED_SAOP`]
/// elements (`convert_saop_to_hashed_saop`).
fn array_of_constants(e: &pg_query::protobuf::AExpr) -> Option<(usize, bool)> {
    use pg_query::protobuf::AExprKind;
    let any = match AExprKind::try_from(e.kind).ok()? {
        AExprKind::AexprOpAny => true,
        AExprKind::AexprOpAll => false,
        _ => return None,
    };
    let rexpr = e.rexpr.as_deref()?;
    let literal = |x: &pg_query::protobuf::Node| match x.node.as_ref() {
        Some(N::AConst(_)) => true,
        Some(N::TypeCast(t)) => matches!(
            t.arg.as_deref().and_then(|a| a.node.as_ref()),
            Some(N::AConst(_))
        ),
        _ => false,
    };
    let items = match rexpr.node.as_ref()? {
        N::AArrayExpr(a) if a.elements.iter().all(literal) => a.elements.len(),
        _ if literal(rexpr) => match crate::const_value(rexpr, &[]).ok()? {
            bson::Bson::Array(items) => items.len(),
            _ => return None,
        },
        _ => return None,
    };
    let op = crate::operator_name(e).ok()?;
    Some((items, (any && op == "=") || (!any && op == "<>")))
}

/// `e`'s elements when it is `x IN (...)` or `x NOT IN (...)` over
/// constants, which PostgreSQL folds to one array constant.
fn in_list_of_constants(e: &pg_query::protobuf::AExpr) -> Option<usize> {
    if e.kind != pg_query::protobuf::AExprKind::AexprIn as i32 {
        return None;
    }
    let Some(N::List(l)) = e.rexpr.as_deref().and_then(|r| r.node.as_ref()) else {
        return None;
    };
    let constant = |x: &pg_query::protobuf::Node| match x.node.as_ref() {
        Some(N::AConst(_)) => true,
        Some(N::TypeCast(t)) => matches!(
            t.arg.as_deref().and_then(|a| a.node.as_ref()),
            Some(N::AConst(_))
        ),
        _ => false,
    };
    (!l.items.is_empty() && l.items.iter().all(constant)).then_some(l.items.len())
}

/// `n` is built only of what [`qual_operators`] prices as
/// `cost_qual_eval` does: comparisons, LIKE and ILIKE, BETWEEN, an IN
/// list of constants ([`qual_startup_operators`] its hash table's build),
/// AND / OR / NOT, columns and constants. A null test, a call (a LIKE's
/// ESCAPE is `like_escape`) or a cast of a column costs otherwise.
pub(crate) fn priced_by_operator_count(n: &pg_query::protobuf::Node) -> bool {
    priced_by(n, false)
}

/// [`priced_by_operator_count`], and where `calls`, a call of a built-in
/// [`plain_call_procost`] prices too.
fn priced_by(n: &pg_query::protobuf::Node, calls: bool) -> bool {
    priced_by_calls(n, calls, false)
}

/// [`priced_by`], a VOLATILE built-in's call priced too where `volatile`.
fn priced_by_calls(n: &pg_query::protobuf::Node, calls: bool, volatile: bool) -> bool {
    use pg_query::protobuf::AExprKind;
    let priced_by_operator_count =
        |x: &pg_query::protobuf::Node| priced_by_calls(x, calls, volatile);
    match n.node.as_ref() {
        Some(N::ColumnRef(_) | N::AConst(_)) => true,
        Some(N::FuncCall(f)) if calls => {
            call_procost(f, volatile).is_some() && f.args.iter().all(priced_by_operator_count)
        }
        Some(N::TypeCast(t)) => match t.arg.as_deref().and_then(|a| a.node.as_ref()) {
            Some(N::AConst(_)) => true,
            // A row cast to `record`, the type it has, is the row
            // (RP-1961).
            Some(N::RowExpr(_)) => {
                t.type_name.as_ref().is_some_and(|tn| {
                    matches!(tn.names.as_slice(), [n] if matches!(n.node.as_ref(),
                        Some(N::String(s)) if s.sval == "record"))
                }) && t.arg.as_deref().is_some_and(priced_by_operator_count)
            }
            _ => false,
        },
        // A row costs nothing of its own, only its fields
        // (`cost_qual_eval_walker`, RP-1961).
        Some(N::RowExpr(r)) => r.args.iter().all(priced_by_operator_count),
        Some(N::BoolExpr(b)) => b.args.iter().all(priced_by_operator_count),
        Some(N::AExpr(e))
            if in_list_of_constants(e).is_some() || array_of_constants(e).is_some() =>
        {
            e.lexpr.as_deref().is_some_and(priced_by_operator_count)
        }
        // An ordering of rows, its columns and constants.
        Some(N::AExpr(e)) if crate::ordered_rows(e).is_some() => crate::ordered_rows(e)
            .is_some_and(|(l, r, _)| l.iter().chain(r).all(priced_by_operator_count)),
        Some(N::AExpr(e)) => {
            matches!(
                AExprKind::try_from(e.kind),
                Ok(AExprKind::AexprOp
                    | AExprKind::AexprDistinct
                    | AExprKind::AexprLike
                    | AExprKind::AexprIlike
                    | AExprKind::AexprBetween
                    | AExprKind::AexprNotBetween
                    | AExprKind::AexprBetweenSym
                    | AExprKind::AexprNotBetweenSym)
            ) && [e.lexpr.as_deref(), e.rexpr.as_deref()]
                .into_iter()
                .flatten()
                .all(priced_by_operator_count)
        }
        // A BETWEEN's bounds.
        Some(N::List(l)) => l.items.iter().all(priced_by_operator_count),
        // `ARRAY[...]` of literals is folded to one constant (RP-1611); one
        // reading the row is an ArrayExpr, which `cost_qual_eval_walker`
        // charges nothing over its elements (RP-1818). Where an element
        // could be coerced to the others' type (a second expression of the
        // row, a fraction beside an integer) the coercion is not modelled.
        Some(N::AArrayExpr(a)) => {
            use pg_query::protobuf::a_const::Val;
            let constant = |x: &pg_query::protobuf::Node| {
                matches!(x.node.as_ref(), Some(N::AConst(c))
                    if matches!(c.val, Some(Val::Ival(_) | Val::Sval(_))))
            };
            let mut reads: Vec<String> = a
                .elements
                .iter()
                .filter(|x| !constant(x))
                .map(|x| crate::ruleutils::without_locations(&format!("{x:?}")))
                .collect();
            reads.dedup();
            if reads.is_empty() {
                a.elements
                    .iter()
                    .all(|x| matches!(x.node.as_ref(), Some(N::AConst(_))))
            } else {
                reads.len() == 1 && a.elements.iter().all(priced_by_operator_count)
            }
        }
        // A COLLATE, a RelabelType or a constant's collation, costing
        // nothing of its own (RP-1971).
        Some(N::CollateClause(c)) => c.arg.as_deref().is_some_and(priced_by_operator_count),
        // A field of a composite (a FieldSelect, RP-1970) or an array's
        // subscript (a SubscriptingRef, RP-1611), costing nothing of its
        // own: its argument and its bounds.
        Some(N::AIndirection(ind)) => {
            ind.arg.as_deref().is_some_and(priced_by_operator_count)
                && ind.indirection.iter().all(|i| match i.node.as_ref() {
                    Some(N::String(_)) => true,
                    Some(N::AIndices(x)) => {
                        x.lidx.as_deref().is_none_or(priced_by_operator_count)
                            && x.uidx.as_deref().is_some_and(priced_by_operator_count)
                    }
                    _ => false,
                })
        }
        // A CASE: its tests, results and ELSE (RP-1946); a CaseExpr
        // costs nothing of its own.
        Some(N::CaseExpr(c)) => {
            c.arg.as_deref().is_none_or(priced_by_operator_count)
                && c.defresult.as_deref().is_none_or(priced_by_operator_count)
                && c.args.iter().all(|w| match w.node.as_ref() {
                    Some(N::CaseWhen(cw)) => {
                        cw.expr.as_deref().is_some_and(priced_by_operator_count)
                            && cw.result.as_deref().is_some_and(priced_by_operator_count)
                    }
                    _ => false,
                })
        }
        _ => false,
    }
}

/// One operand of a join inequality an index on its column can serve
/// ([`JoinFilter::bounds`]).
#[derive(Debug, Clone, PartialEq)]
pub struct KeyBound {
    /// The joined key, the operand as written.
    pub key: String,
    /// The operator, written with the key first (`e.a + 1 < k.a` bounds
    /// `k.a` by `>`).
    pub op: String,
    /// The operators the other operand evaluates once per scan:
    /// `index_other_operands_eval_cost`, which `genericcostestimate`
    /// charges as the scan's startup.
    pub arg_ops: f64,
}

/// The `procost` of a call of the built-in `f` that a cost can be read
/// for whatever overload it resolves to (every overload's is the same)
/// and that may be an index qual's operand: not VOLATILE
/// (`match_clause_to_indexcol`), not a user's function, and a plain call
/// -- no aggregate or window decoration, no VARIADIC, no named argument.
pub fn plain_call_procost(f: &pg_query::protobuf::FuncCall) -> Option<f64> {
    call_procost(f, false)
}

/// [`plain_call_procost`], a VOLATILE built-in's too where `volatile`:
/// `cost_qual_eval` charges a call its `procost` whatever its volatility.
fn call_procost(f: &pg_query::protobuf::FuncCall, volatile: bool) -> Option<f64> {
    if f.agg_star
        || f.agg_distinct
        || f.func_variadic
        || f.over.is_some()
        || f.agg_filter.is_some()
        || !f.agg_order.is_empty()
        || f.args
            .iter()
            .any(|a| matches!(a.node.as_ref(), Some(N::NamedArgExpr(_))))
    {
        return None;
    }
    let name = crate::func_name(f)?;
    // pgvector's functions have no COST of their own.
    if crate::vector::in_use()
        && crate::vector::signatures(&name).is_some()
        && crate::correlated::user_function_for(&name, &f.args).is_none()
    {
        return Some(1.0);
    }
    // A user function's call costs its `procost` (RP-1970), unless it
    // returns a set or OUT columns, or `inline_function` replaces it by
    // its body first.
    if let Some(u) = crate::correlated::user_function_for(&name, &f.args) {
        let inlined =
            u.inline_body.is_some() && crate::nonnullable::inline_call(&u.name, f, &[]).is_some();
        if u.returns_set
            || !u.columns.is_empty()
            || u.variadic
            || inlined
            || (!volatile && u.volatile)
            || u.cost.fract() != 0.0
        {
            return None;
        }
        return Some(u.cost);
    }
    if !crate::funcsig::is_builtin_function_name(&name)
        || (!volatile && crate::correlated::volatile_builtin(&name, f.args.len()))
    {
        return None;
    }
    crate::sort_input::builtin_uniform_procost(&name)
}

/// What `cost_qual_eval` charges `n`, a scan's filter qual, a row, in
/// `cpu_operator_cost` units: [`bound_operand_cost`], a VOLATILE call's
/// `procost` charged too (`random() < 2`, RP-2113).
pub(crate) fn filter_qual_cost(n: &pg_query::protobuf::Node) -> Option<f64> {
    if !priced_by_calls(n, true, true) {
        return None;
    }
    let mut procost = 0.0;
    let mut node = n.clone();
    let _ = walk_expr(&mut node, &mut |x| {
        match x.node.as_ref() {
            Some(N::FuncCall(f)) => procost += call_procost(f, true).unwrap_or(0.0),
            // `CASE x WHEN v`: each WHEN an `=` of x and v, which the
            // parse tree does not hold as an operator (RP-1946).
            Some(N::CaseExpr(c)) if c.arg.is_some() => procost += c.args.len() as f64,
            _ => {}
        }
        Ok(())
    });
    Some(qual_operators(n) + procost)
}

/// [`plain_call_procost`] of a planned column call (`ColumnExpr::Call`):
/// `name` over `nargs` arguments, the column one of them (RP-1036). `None`
/// for a name that is not a non-volatile built-in of one `procost`.
pub fn column_call_procost(name: &str, nargs: usize) -> Option<f64> {
    if !crate::funcsig::is_builtin_function_name(name)
        || crate::correlated::volatile_builtin(name, nargs)
    {
        return None;
    }
    crate::sort_input::builtin_uniform_procost(name)
}

/// What `cost_qual_eval` charges `n`, an index qual's other operand, once
/// a scan (`index_other_operands_eval_cost`), in `cpu_operator_cost`
/// units: [`qual_operators`]' operators and each call's `procost`. `None`
/// where `n` is not built only of what [`priced_by`] prices with calls.
pub(crate) fn bound_operand_cost(n: &pg_query::protobuf::Node) -> Option<f64> {
    if !priced_by(n, true) {
        return None;
    }
    let mut procost = 0.0;
    let mut node = n.clone();
    let _ = walk_expr(&mut node, &mut |x| {
        if let Some(N::FuncCall(f)) = x.node.as_ref() {
            procost += plain_call_procost(f).unwrap_or(0.0);
        }
        Ok(())
    });
    Some(qual_operators(n) + procost)
}

/// [`bound_operand_cost`] of `n`, where `n` may cast a column of the
/// other side (`(e.a)::bigint + 1`): the cast's function and the
/// coercions `n`'s operators add are charged as [`cast_cost`] and
/// [`operand_coercions`] charge them, over the operators and calls of `n`
/// with those casts taken off (RP-1392). `None` where any of them is not
/// priced.
fn cast_bound_operand_cost(
    n: &pg_query::protobuf::Node,
    scope: &Scope,
    params: &[Bson],
) -> Option<f64> {
    let mut bare = n.clone();
    let mut casts = false;
    let _ = walk_expr(&mut bare, &mut |x| {
        if let Some(N::TypeCast(tc)) = x.node.as_ref() {
            if let Some(arg) = tc.arg.as_deref().filter(|a| reads_column(a)) {
                *x = arg.clone();
                casts = true;
            }
        }
        Ok(())
    });
    let ops = bound_operand_cost(&bare)?;
    if !casts {
        return Some(ops);
    }
    Some(ops + (cast_cost(n, scope, params)? + operand_coercions(n, scope, params)?) as f64)
}

/// [`JoinFilter::bounds`] of `n`. The other operand must read no column
/// of the key's table (`match_clause_to_indexcol` refuses one that does)
/// and be built only of what [`bound_operand_cost`] prices: a VOLATILE
/// call is never an index qual, and other calls cost their `procost`. Nor
/// is a key the operator coerces ([`operator_coerces`]).
fn key_bounds(n: &pg_query::protobuf::Node, scope: &Scope, params: &[Bson]) -> Vec<KeyBound> {
    use pg_query::protobuf::AExprKind;
    let Some(N::AExpr(e)) = n.node.as_ref() else {
        return Vec::new();
    };
    if e.kind != AExprKind::AexprOp as i32 {
        return Vec::new();
    }
    let Ok(op @ ("<" | "<=" | ">" | ">=")) = operator_name(e) else {
        return Vec::new();
    };
    let commuted = match op {
        "<" => ">",
        "<=" => ">=",
        ">" => "<",
        _ => "<=",
    };
    let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) else {
        return Vec::new();
    };
    let bare = |x: &pg_query::protobuf::Node| match x.node.as_ref()? {
        N::ColumnRef(c) if c.fields.len() == 1 => column_ref_name(c),
        _ => None,
    };
    let mut out = Vec::new();
    for (own, other, op, own_left) in [(l, r, op, true), (r, l, commuted, false)] {
        let Some(key) = bare(own) else {
            continue;
        };
        let Some((alias, _)) = key.split_once(SEP) else {
            continue;
        };
        if key_aliases(other).iter().any(|a| a == alias)
            || operator_coerces(e, own_left, scope, params)
        {
            continue;
        }
        let Some(arg_ops) = cast_bound_operand_cost(other, scope, params) else {
            continue;
        };
        out.push(KeyBound {
            key,
            op: op.to_string(),
            arg_ops,
        });
    }
    out
}

/// Does the operator `e` coerce its operand `own` (its left one where
/// `own_left`) to an input type that is neither its own nor binary
/// coercible from it, as `make_op` resolves it (`oper_select_candidate`)?
/// Such an operand is a FuncExpr or CoerceViaIO over the key, which
/// `match_index_to_operand` does not match to an index on it (it strips
/// only a RelabelType): `e.a + 1.5 < k.a` is `numeric < numeric`, and no
/// index on the integer `k.a` serves `(k.a)::numeric` (RP-1392). `false`
/// where a type or the operator is not resolved, as before.
fn operator_coerces(
    e: &pg_query::protobuf::AExpr,
    own_left: bool,
    scope: &Scope,
    params: &[Bson],
) -> bool {
    use pg_query::protobuf::a_const::Val;
    let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) else {
        return false;
    };
    let other = if own_left { r } else { l };
    if matches!(other.node.as_ref(), Some(N::AConst(c))
        if c.isnull || matches!(c.val, Some(Val::Sval(_))))
    {
        return false;
    }
    let (Ok(op), Some(lt), Some(rt)) = (
        operator_name(e),
        operand_type(l, scope, params),
        operand_type(r, scope, params),
    ) else {
        return false;
    };
    let (Some(ln), Some(rn)) = (
        crate::pgtypes::name_of_oid(lt),
        crate::pgtypes::name_of_oid(rt),
    ) else {
        return false;
    };
    let Some((li, ri)) = crate::funcsig::operator_inputs(op, ln, rn) else {
        return false;
    };
    let (from, input) = if own_left { (lt, li) } else { (rt, ri) };
    let Some(to) = crate::pgtypes::oid_of_name(&input) else {
        return false;
    };
    crate::pg_casts::coercion_cost(from, to) != Some(0)
}

/// [`JoinFilter::inequality_keys`] of `n`: not a key the operator coerces
/// ([`operator_coerces`]).
fn inequality_keys(n: &pg_query::protobuf::Node, scope: &Scope, params: &[Bson]) -> Vec<String> {
    use pg_query::protobuf::AExprKind;
    let Some(N::AExpr(e)) = n.node.as_ref() else {
        return Vec::new();
    };
    if e.kind != AExprKind::AexprOp as i32
        || !matches!(operator_name(e), Ok("<" | "<=" | ">" | ">="))
    {
        return Vec::new();
    }
    // A cast of a key counts as the key where it is binary coercible: a
    // `RelabelType` the index still matches. A cast that is a function
    // (`(e.a)::bigint`, `int8(int4)`) or an I/O conversion is an
    // expression no index on the key matches, so the key is not one.
    let key = |mut x: Option<&pg_query::protobuf::Node>| -> Option<String> {
        while let Some(N::TypeCast(tc)) = x?.node.as_ref() {
            if cast_key_target(tc, scope)
                .is_some_and(|(from, to)| crate::pg_casts::coercion_cost(from, to) != Some(0))
            {
                return None;
            }
            x = tc.arg.as_deref();
        }
        match x?.node.as_ref()? {
            N::ColumnRef(c) if c.fields.len() == 1 => column_ref_name(c),
            _ => None,
        }
    };
    // Nor one whose other operand reads its own table, which no index on
    // it can take (`match_clause_to_indexcol`): `e.a + k.a < k.a` is the
    // join's filter whatever indexes `k` has.
    let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) else {
        return Vec::new();
    };
    [(l, r, true), (r, l, false)]
        .into_iter()
        .filter_map(|(own, other, own_left)| {
            let k = key(Some(own))?;
            let (alias, _) = k.split_once(SEP)?;
            (!key_aliases(other).iter().any(|a| a == alias)
                && !operator_coerces(e, own_left, scope, params))
            .then_some(k)
        })
        .collect()
}

/// How `n`, a WHERE conjunct over joined keys, is estimated.
fn filter_kind(n: &pg_query::protobuf::Node) -> FilterKind {
    use pg_query::protobuf::{AExprKind, BoolExprType};
    let key = |x: Option<&pg_query::protobuf::Node>| match x?.node.as_ref()? {
        N::ColumnRef(c) if c.fields.len() == 1 => column_ref_name(c),
        _ => None,
    };
    let constant = |x: Option<&pg_query::protobuf::Node>| {
        matches!(x.and_then(|n| n.node.as_ref()), Some(N::AConst(_)))
    };
    let value = |x: Option<&pg_query::protobuf::Node>| crate::const_value(x?, &[]).ok();
    match n.node.as_ref() {
        Some(N::BoolExpr(b)) if b.boolop == BoolExprType::OrExpr as i32 => {
            let arms: Vec<FilterKind> = b.args.iter().map(filter_kind).collect();
            if arms.contains(&FilterKind::Other) {
                FilterKind::Other
            } else {
                FilterKind::Or(arms)
            }
        }
        Some(N::AExpr(e)) if e.kind == AExprKind::AexprDistinct as i32 => {
            match (key(e.lexpr.as_deref()), key(e.rexpr.as_deref())) {
                (Some(l), Some(r)) => FilterKind::NotEqual(l, r),
                _ => FilterKind::Other,
            }
        }
        Some(N::AExpr(e)) if e.kind == AExprKind::AexprOp as i32 => {
            let (l, r) = (e.lexpr.as_deref(), e.rexpr.as_deref());
            match operator_name(e) {
                // No statistics to compare by, an expression's or a
                // column's: `DEFAULT_INEQ_SEL`.
                Ok("<" | "<=" | ">" | ">=") => FilterKind::Inequality,
                Ok("<>") => match (key(l), key(r)) {
                    (Some(a), Some(b)) => FilterKind::NotEqual(a, b),
                    _ => FilterKind::Other,
                },
                Ok("=") => match (key(l), key(r)) {
                    (Some(a), None) if constant(r) => FilterKind::EqualsConst(a, value(r)),
                    (None, Some(b)) if constant(l) => FilterKind::EqualsConst(b, value(l)),
                    _ => FilterKind::Other,
                },
                _ => FilterKind::Other,
            }
        }
        _ => FilterKind::Other,
    }
}

/// The ON predicate as a row expression over the joined keys.
fn on_expr(node: &pg_query::protobuf::Node, scope: &Scope, params: &[Bson]) -> Result<ColumnExpr> {
    let fields = scope.fields();
    let mut sample = Document::new();
    for c in &scope.cols {
        sample.insert(c.key.clone(), sample_value_for_type(&c.pg_type));
    }
    row_column_expr(node, &fields, params, &sample)
}

/// `left.x = right.y` conjuncts of an ON, as `(left key, right key,
/// written right key first)`.
fn equalities(
    node: &pg_query::protobuf::Node,
    left: &[String],
    right: &[String],
) -> Vec<(String, String, bool)> {
    use pg_query::protobuf::BoolExprType;
    match node.node.as_ref() {
        Some(N::BoolExpr(b)) if b.boolop == BoolExprType::AndExpr as i32 => b
            .args
            .iter()
            .flat_map(|a| equalities(a, left, right))
            .collect(),
        Some(N::AExpr(e))
            if e.kind == pg_query::protobuf::AExprKind::AexprOp as i32
                && operator_name(e) == Ok("=") =>
        {
            let key = |n: Option<&pg_query::protobuf::Node>| -> Option<String> {
                match n?.node.as_ref()? {
                    N::ColumnRef(c) if c.fields.len() == 1 => column_ref_name(c),
                    _ => None,
                }
            };
            // A COLLATE whose equality compares bytes is the column's own
            // equality: its class's key (RP-1971).
            let collated = |n: Option<&pg_query::protobuf::Node>| -> Option<String> {
                match n?.node.as_ref()? {
                    N::CollateClause(c)
                        if crate::collation::equality_is_bytewise(
                            &crate::collation::clause_name(c),
                        ) =>
                    {
                        key(c.arg.as_deref())
                    }
                    _ => key(n),
                }
            };
            let (l, r) = match (key(e.lexpr.as_deref()), key(e.rexpr.as_deref())) {
                (Some(a), None) => (Some(a), collated(e.rexpr.as_deref())),
                (None, Some(b)) => (collated(e.lexpr.as_deref()), Some(b)),
                other => other,
            };
            match (l, r) {
                (Some(a), Some(b)) if left.contains(&a) && right.contains(&b) => {
                    vec![(a, b, false)]
                }
                (Some(a), Some(b)) if left.contains(&b) && right.contains(&a) => vec![(b, a, true)],
                _ => Vec::new(),
            }
        }
        _ => Vec::new(),
    }
}

/// `left expr = right expr` conjuncts of an ON that `equalities` does not
/// take (one side or both an expression), each operand reading only one
/// side's keys, as `(left operand, right operand)`. Operators, casts,
/// constants and columns, and what `check_hashjoinable` takes beside them
/// as long as no function in it is VOLATILE (`contain_volatile_functions`):
/// a call of a built-in ([`hashable_call`]), COALESCE, CASE, NULLIF,
/// GREATEST / LEAST, a null test and AND / OR / NOT (RP-1393). Anything
/// else is left to `on`.
fn expr_equalities<'a>(
    node: &'a pg_query::protobuf::Node,
    left: &[String],
    right: &[String],
) -> Vec<(&'a pg_query::protobuf::Node, &'a pg_query::protobuf::Node)> {
    use pg_query::protobuf::{AExprKind, BoolExprType};
    fn refs(n: &pg_query::protobuf::Node, out: &mut Vec<String>) -> bool {
        let all = |xs: &[pg_query::protobuf::Node], out: &mut Vec<String>| {
            xs.iter().all(|x| refs(x, out))
        };
        match n.node.as_ref() {
            Some(N::ColumnRef(c)) if c.fields.len() == 1 => match column_ref_name(c) {
                Some(k) => {
                    out.push(k);
                    true
                }
                None => false,
            },
            Some(N::AConst(_)) | Some(N::ParamRef(_)) => true,
            Some(N::TypeCast(t)) => t.arg.as_deref().is_some_and(|a| refs(a, out)),
            Some(N::AExpr(e))
                if e.kind == AExprKind::AexprOp as i32
                    || e.kind == AExprKind::AexprNullif as i32 =>
            {
                e.lexpr.as_deref().is_none_or(|x| refs(x, out))
                    && e.rexpr.as_deref().is_none_or(|x| refs(x, out))
            }
            Some(N::FuncCall(f)) => hashable_call(f) && all(&f.args, out),
            Some(N::CoalesceExpr(c)) => all(&c.args, out),
            Some(N::MinMaxExpr(m)) => all(&m.args, out),
            Some(N::NullTest(t)) => t.arg.as_deref().is_some_and(|a| refs(a, out)),
            Some(N::BoolExpr(b)) => all(&b.args, out),
            Some(N::CaseExpr(c)) => {
                c.arg.as_deref().is_none_or(|x| refs(x, out))
                    && c.defresult.as_deref().is_none_or(|x| refs(x, out))
                    && c.args.iter().all(|w| match w.node.as_ref() {
                        Some(N::CaseWhen(w)) => {
                            w.expr.as_deref().is_some_and(|x| refs(x, out))
                                && w.result.as_deref().is_some_and(|x| refs(x, out))
                        }
                        _ => false,
                    })
            }
            _ => false,
        }
    }
    let side = |n: &pg_query::protobuf::Node| -> Option<bool> {
        let mut keys = Vec::new();
        if !refs(n, &mut keys) || keys.is_empty() {
            return None;
        }
        if keys.iter().all(|k| left.contains(k)) {
            Some(true)
        } else if keys.iter().all(|k| right.contains(k)) {
            Some(false)
        } else {
            None
        }
    };
    let bare = |n: &pg_query::protobuf::Node| matches!(n.node.as_ref(), Some(N::ColumnRef(c)) if c.fields.len() == 1);
    match node.node.as_ref() {
        Some(N::BoolExpr(b)) if b.boolop == BoolExprType::AndExpr as i32 => b
            .args
            .iter()
            .flat_map(|a| expr_equalities(a, left, right))
            .collect(),
        Some(N::AExpr(e))
            if e.kind == pg_query::protobuf::AExprKind::AexprOp as i32
                && operator_name(e) == Ok("=") =>
        {
            let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) else {
                return Vec::new();
            };
            if bare(l) && bare(r) {
                return Vec::new();
            }
            match (side(l), side(r)) {
                (Some(true), Some(false)) => vec![(l, r)],
                (Some(false), Some(true)) => vec![(r, l)],
                _ => Vec::new(),
            }
        }
        _ => Vec::new(),
    }
}

/// The joined-row key `n` names, when it is a bare column.
fn bare_key(n: &pg_query::protobuf::Node) -> Option<String> {
    match n.node.as_ref() {
        Some(N::ColumnRef(c)) if c.fields.len() == 1 => column_ref_name(c),
        _ => None,
    }
}

/// What a select-list entry or a sort key over one relation's row costs
/// `cost_qual_eval` per row, in `cpu_operator_cost` units, as
/// [`key_expr_ops`] prices a join key: its operators, its casts, its
/// calls' `procost` and the coercions its operators and calls add to the
/// operands that read a column (`a || 'x'` is the inlined `anytextcat`,
/// `(a)::text || 'x'::text`: `int4out` and `textin` beside `textcat`,
/// RP-1933). `expr` is a `ColumnExpr::Row`'s, each column a parameter past
/// the statement's `params` naming one of `fields`. `None` where a part
/// is not typed or not priced.
pub fn row_entry_ops(
    expr: &pg_query::protobuf::Node,
    fields: &[crate::RowField],
    params: &[Bson],
) -> Option<u32> {
    let nparams = params.len();
    let key = |i: usize| format!("__row_field_{i}");
    let mut node = expr.clone();
    let mut known = true;
    let _ = walk_expr(&mut node, &mut |x| {
        if let Some(N::ParamRef(p)) = x.node.as_ref() {
            let i = usize::try_from(p.number).unwrap_or(0);
            if i > nparams {
                if i - nparams > fields.len() {
                    known = false;
                } else {
                    *x = pg_query::protobuf::Node {
                        node: Some(N::ColumnRef(pg_query::protobuf::ColumnRef {
                            fields: vec![pg_query::protobuf::Node {
                                node: Some(N::String(pg_query::protobuf::String { sval: key(i) })),
                            }],
                            location: -1,
                        })),
                    };
                }
            }
        }
        Ok(())
    });
    if !known {
        return None;
    }
    let scope = Scope {
        cols: fields
            .iter()
            .enumerate()
            .map(|(i, (_, _, ty))| ScopeCol {
                alias: String::new(),
                name: key(nparams + i + 1),
                key: key(nparams + i + 1),
                pg_type: ty.clone(),
                bare: true,
                star: false,
                source: None,
                typmod: -1,
                qual: String::new(),
            })
            .collect(),
        ..Scope::default()
    };
    key_expr_ops(&node, &scope, params)
}

/// What a join key's expression costs `cost_qual_eval`, in
/// `cpu_operator_cost` units: its operators, its casts ([`cast_cost`]),
/// its calls' `procost` ([`call_cost`]) and the coercions its operators and
/// calls add ([`operand_coercions`]; one not resolved is not charged, as in
/// a join filter). `None` where a cast or a call is not priced.
fn key_expr_ops(n: &pg_query::protobuf::Node, scope: &Scope, params: &[Bson]) -> Option<u32> {
    let casts = u32::try_from(cast_cost(n, scope, params)?).ok()?;
    // Each call's `procost` (`length(e.b)` is one, RP-1393).
    let calls = call_cost(n)?;
    if calls.fract() != 0.0 {
        return None;
    }
    // The coercions its own operators add (`e.a + 1.5` is `(e.a)::numeric
    // + 1.5`, `e.a || 'x'` the inlined `(e.a)::text || 'x'::text`).
    let coerced = u32::try_from(operand_coercions(n, scope, params).unwrap_or(0)).ok()?;
    Some(expr_ops(n) + casts + calls as u32 + coerced)
}

/// The operators an expression evaluates, each a `cpu_operator_cost`: none
/// for a part that reads no column, folded to a constant (`e.a + 2 * 3` is
/// one). `cost_qual_eval_walker` charges an OpExpr or a NullIfExpr its
/// function's `procost` (1 for the operators a key takes) and a
/// MinMaxExpr one; a CoalesceExpr, a CaseExpr, a NullTest and a BoolExpr
/// nothing of their own, only what they hold. A call's `procost` is
/// [`call_cost`]'s, its arguments' operators counted here.
fn expr_ops(n: &pg_query::protobuf::Node) -> u32 {
    if !reads_column(n) {
        return 0;
    }
    let sum = |xs: &[pg_query::protobuf::Node]| xs.iter().map(expr_ops).sum::<u32>();
    let opt = |x: Option<&pg_query::protobuf::Node>| x.map_or(0, expr_ops);
    match n.node.as_ref() {
        Some(N::TypeCast(t)) => opt(t.arg.as_deref()),
        Some(N::AExpr(e)) => 1 + opt(e.lexpr.as_deref()) + opt(e.rexpr.as_deref()),
        Some(N::FuncCall(f)) => sum(&f.args),
        Some(N::CoalesceExpr(c)) => sum(&c.args),
        Some(N::MinMaxExpr(m)) => 1 + sum(&m.args),
        Some(N::NullTest(t)) => opt(t.arg.as_deref()),
        Some(N::BoolExpr(b)) => sum(&b.args),
        Some(N::CaseExpr(c)) => {
            // `CASE x WHEN v ...` compares `x` with each `v` by `=`, one
            // operator a WHEN.
            let compares = if c.arg.as_deref().is_some_and(reads_column) {
                c.args.len() as u32
            } else {
                0
            };
            compares
                + opt(c.arg.as_deref())
                + opt(c.defresult.as_deref())
                + c.args
                    .iter()
                    .map(|w| match w.node.as_ref() {
                        Some(N::CaseWhen(w)) => opt(w.expr.as_deref()) + opt(w.result.as_deref()),
                        _ => 0,
                    })
                    .sum::<u32>()
        }
        _ => 0,
    }
}

/// A call `check_hashjoinable` lets a join key hold: a plain call of a
/// built-in that is not VOLATILE (`contain_volatile_functions`), and not
/// one the executor answers itself or a correlated subquery's per-row
/// call. A user's function's volatility is not read here, so a call of
/// one stays in the join's `on`.
fn hashable_call(f: &pg_query::protobuf::FuncCall) -> bool {
    if f.agg_star
        || f.agg_distinct
        || f.func_variadic
        || f.over.is_some()
        || f.agg_filter.is_some()
        || !f.agg_order.is_empty()
        || f.args
            .iter()
            .any(|a| matches!(a.node.as_ref(), Some(N::NamedArgExpr(_))))
        || crate::correlated::is_correlated(f)
    {
        return false;
    }
    let Some(name) = crate::func_name(f) else {
        return false;
    };
    crate::funcsig::is_builtin_function_name(&name)
        && !crate::funcsig::always_returns_set(&name)
        && crate::correlated::user_function_for(&name, &f.args).is_none()
        && !crate::correlated::volatile_builtin(&name, f.args.len())
        && !crate::correlated::executor_answers(name.as_str())
}

fn names_of(c: &pg_query::protobuf::ColumnRef) -> Option<Vec<String>> {
    c.fields
        .iter()
        .map(|f| match f.node.as_ref()? {
            N::String(s) => Some(s.sval.clone()),
            _ => None,
        })
        .collect()
}

fn key_ref(key: String, location: i32) -> N {
    N::ColumnRef(pg_query::protobuf::ColumnRef {
        fields: vec![pg_query::protobuf::Node {
            node: Some(N::String(pg_query::protobuf::String { sval: key })),
        }],
        location,
    })
}

/// Rewrite every column reference under `node` to its key. `keep` holds bare
/// names left alone (output aliases an ORDER BY may name).
fn rewrite_expr(node: &mut pg_query::protobuf::Node, scope: &Scope, keep: &[String]) -> Result<()> {
    rewrite_star_rows(node, scope)?;
    walk_expr(node, &mut |n| {
        let Some(N::ColumnRef(c)) = n.node.as_ref() else {
            return Ok(());
        };
        let Some(parts) = names_of(c) else {
            return Ok(());
        };
        if parts.len() == 1 && keep.contains(&parts[0]) {
            return Ok(());
        }
        let resolved = scope.resolve(&parts).inspect_err(|_| {
            if c.location >= 0 {
                set_error_location(c.location);
            }
        })?;
        if let Some(key) = resolved {
            n.node = Some(key_ref(key, c.location));
        } else if let [name] = parts.as_slice() {
            // A name no column has, naming a FROM item: its whole row (a
            // column of that name wins, as in PostgreSQL).
            if let Some(row) = scope.whole_row_node(name, c.location) {
                *n = row;
            }
        }
        Ok(())
    })
}

/// `alias.*` inside an expression: the FROM item's whole row
/// (`transformWholeRowRef`); inside a row constructor its COLUMNS, as
/// PostgreSQL expands a star there. A select-list `alias.*` is expanded to
/// the columns before this (`rewrite_query`).
fn rewrite_star_rows(node: &mut pg_query::protobuf::Node, scope: &Scope) -> Result<()> {
    let star_alias = |n: &pg_query::protobuf::Node| -> Option<String> {
        let Some(N::ColumnRef(c)) = n.node.as_ref() else {
            return None;
        };
        match c.fields.as_slice() {
            [q, star] if matches!(star.node.as_ref(), Some(N::AStar(_))) => match q.node.as_ref() {
                Some(N::String(sv)) => Some(sv.sval.clone()),
                _ => None,
            },
            _ => None,
        }
    };
    walk_expr(node, &mut |n| {
        if let Some(N::RowExpr(r)) = n.node.as_mut() {
            let expandable = |a: &pg_query::protobuf::Node| {
                star_alias(a).is_some_and(|q| scope.whole_row(&q).is_some())
            };
            if r.args.iter().any(expandable) {
                for a in std::mem::take(&mut r.args) {
                    match star_alias(&a).and_then(|q| scope.whole_row(&q).map(|w| w.0)) {
                        Some(cols) => {
                            r.args.extend(cols.iter().map(|c| pg_query::protobuf::Node {
                                node: Some(key_ref(c.key.clone(), -1)),
                            }))
                        }
                        None => r.args.push(a),
                    }
                }
            }
            return Ok(());
        }
        let location = match n.node.as_ref() {
            Some(N::ColumnRef(c)) => c.location,
            _ => return Ok(()),
        };
        if let Some(row) = star_alias(n).and_then(|q| scope.whole_row_node(&q, location)) {
            *n = row;
        }
        Ok(())
    })
}

/// Rewrite the query's own clauses to read the join's keys, expanding `*`.
fn rewrite_query(s: &mut pg_query::protobuf::SelectStmt, scope: &Scope) -> Result<()> {
    let mut targets = Vec::new();
    for t in std::mem::take(&mut s.target_list) {
        let Some(N::ResTarget(rt)) = t.node.as_ref() else {
            targets.push(t);
            continue;
        };
        let star = match rt.val.as_deref().and_then(|v| v.node.as_ref()) {
            Some(N::ColumnRef(c))
                if matches!(
                    c.fields.last().and_then(|f| f.node.as_ref()),
                    Some(N::AStar(_))
                ) =>
            {
                Some(names_of(&pg_query::protobuf::ColumnRef {
                    fields: c.fields[..c.fields.len() - 1].to_vec(),
                    location: c.location,
                }))
            }
            // `(alias).*` over a FROM item's whole row is `alias.*`, its
            // columns (`ExpandRowReference` expands a whole-row Var as
            // `ExpandSingleTable`), so an ORDER BY or GROUP BY position counts
            // them (RP-479). A column of that name is not a whole row.
            Some(N::AIndirection(ind)) => match (ind.arg.as_deref(), ind.indirection.as_slice()) {
                (Some(arg), [star]) if matches!(star.node.as_ref(), Some(N::AStar(_))) => {
                    match arg.node.as_ref() {
                        Some(N::ColumnRef(c)) => match names_of(c).as_deref() {
                            Some([name])
                                if scope.resolve(std::slice::from_ref(name))?.is_none()
                                    && scope.whole_row(name).is_some() =>
                            {
                                Some(Some(vec![name.clone()]))
                            }
                            _ => None,
                        },
                        _ => None,
                    }
                }
                _ => None,
            },
            _ => None,
        };
        if let Some(prefix) = star {
            let prefix = prefix.unwrap_or_default();
            let alias = match prefix.as_slice() {
                [] => None,
                [.., a] => Some(a.clone()),
            };
            if let Some(a) = &alias {
                if !scope.aliases.contains(a) {
                    return Err(scope.missing_entry(a));
                }
            }
            for c in &scope.cols {
                let take = match &alias {
                    None => c.star,
                    Some(a) => &c.qual == a,
                };
                if take {
                    targets.push(pg_query::protobuf::Node {
                        node: Some(N::ResTarget(Box::new(pg_query::protobuf::ResTarget {
                            name: c.name.clone(),
                            val: Some(Box::new(pg_query::protobuf::Node {
                                node: Some(key_ref(c.key.clone(), -1)),
                            })),
                            location: -1,
                            ..Default::default()
                        }))),
                    });
                }
            }
            continue;
        }
        let mut t = t;
        if let Some(N::ResTarget(rt)) = t.node.as_mut() {
            // An unnamed column target keeps the COLUMN's name as its output
            // name, which the key it is rewritten to would otherwise replace.
            if rt.name.is_empty() {
                if let Some(N::ColumnRef(c)) = rt.val.as_deref().and_then(|v| v.node.as_ref()) {
                    if let Some(last) = names_of(c).and_then(|p| p.last().cloned()) {
                        rt.name = last;
                    }
                } else if let Some(v) = rt.val.as_deref() {
                    // So does any expression named after a column inside
                    // it (`a.x::text` is `x`), which the rewrite would
                    // otherwise name after the key.
                    let name = expression_column_name(v);
                    if name != "?column?" {
                        rt.name = name;
                    }
                }
            }
            if let Some(v) = rt.val.as_deref_mut() {
                rewrite_expr(v, scope, &[])?;
            }
        }
        targets.push(t);
    }
    s.target_list = targets;
    // ORDER BY a bare name prefers an OUTPUT column, as in PostgreSQL.
    let outputs: Vec<String> = s
        .target_list
        .iter()
        .filter_map(|t| match t.node.as_ref() {
            Some(N::ResTarget(r)) if !r.name.is_empty() => Some(r.name.clone()),
            _ => None,
        })
        .collect();
    if let Some(w) = s.where_clause.as_deref_mut() {
        rewrite_expr(w, scope, &[])?;
    }
    if let Some(h) = s.having_clause.as_deref_mut() {
        rewrite_expr(h, scope, &[])?;
    }
    for g in &mut s.group_clause {
        rewrite_expr(g, scope, &[])?;
    }
    for d in &mut s.distinct_clause {
        rewrite_expr(d, scope, &outputs)?;
    }
    // Only a key that IS a bare name may name an output: inside an
    // expression (`grouping(name)`, `name || 'x'`) a name is an input
    // column, as in PostgreSQL (batch 68).
    for o in &mut s.sort_clause {
        let bare = matches!(o.node.as_ref(), Some(N::SortBy(sb))
            if matches!(sb.node.as_deref().and_then(|n| n.node.as_ref()),
                Some(N::ColumnRef(c)) if names_of(c).is_some_and(|p| p.len() == 1)));
        if !bare {
            // An output name inside an expression that no FROM item has is
            // PostgreSQL's 42703 (it reached the aggregate planner as a
            // hidden column and came back as a grouping error).
            walk_expr(o, &mut |n| {
                if let Some(N::ColumnRef(c)) = n.node.as_ref() {
                    if let Some([name]) = names_of(c).as_deref() {
                        if outputs.contains(name)
                            && scope.resolve(std::slice::from_ref(name))?.is_none()
                            && scope.whole_row(name).is_none()
                        {
                            if c.location >= 0 {
                                set_error_location(c.location);
                            }
                            return Err(Error::Sqlstate(
                                "42703",
                                format!("column \"{name}\" does not exist"),
                            ));
                        }
                    }
                }
                Ok(())
            })?;
        }
        rewrite_expr(o, scope, if bare { &outputs } else { &[] })?;
    }
    for w in &mut s.window_clause {
        rewrite_expr(w, scope, &[])?;
    }
    Ok(())
}

/// The set-returning functions a select list may call over a column.
pub(crate) const SELECT_LIST_SRFS: &[&str] = &[
    "unnest",
    "generate_series",
    "generate_subscripts",
    "regexp_split_to_table",
    "string_to_table",
    "jsonb_array_elements",
    "json_array_elements",
    "jsonb_array_elements_text",
    "json_array_elements_text",
    "jsonb_object_keys",
    "json_object_keys",
    "regexp_matches",
    "jsonb_path_query",
    "jsonb_path_query_tz",
    "pg_snapshot_xip",
    "txid_snapshot_xip",
];

/// The WHERE conjuncts a table leaf can apply to its own rows, by alias.
///
/// A conjunct qualifies when every column it reads belongs to ONE alias
/// (qualified, or unqualified and in only one table), and it is built only
/// of operators, casts, constants, parameters and calls of IMMUTABLE
/// built-ins (no other function call, which may be volatile and would run
/// twice, and no subquery). Its leaf must
/// be on the PRESERVED side of every outer join above it: filtering the
/// nullable side before the join would keep the NULL-extended rows
/// PostgreSQL's WHERE drops. The conjunct also stays in the outer WHERE, so
/// the answer is the same whether or not the leaf applied it -- the leaf
/// just reads fewer rows, and can reach an index. One that calls a volatile
/// or stable function, or a user function, is MOVED instead (its positions
/// among the WHERE's conjuncts are the last value): it runs once a row of
/// its table, as in PostgreSQL's scan, not again per joined row (RP-019).
#[allow(clippy::type_complexity)]
fn pushdown_filters(
    s: &pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> (
    Vec<(String, pg_query::protobuf::Node)>,
    Vec<String>,
    Option<EcPlan>,
    Vec<bool>,
    Vec<usize>,
) {
    let empty = pg_query::protobuf::Node::default();
    let w = s.where_clause.as_deref();
    // An unqualified column belongs to the one table in the FROM that has
    // it (`colNameToVar`); one two tables have is PostgreSQL's 42702, left
    // to the planner of the rewritten query. Known only when every item is
    // a stored table: a subquery's or a function's columns, or a CTE that
    // shadows a table's name, are not looked up here.
    let mut tables = Vec::new();
    let bare_known = s.with_clause.is_none()
        && s.from_clause
            .iter()
            .all(|item| stored_tables(item, lookup, &mut tables));
    let owner = |col: &str| -> Option<String> {
        if !bare_known {
            return None;
        }
        let mut owners = tables
            .iter()
            .filter(|(_, def): &&(String, TableDef)| def.column(col).is_some());
        let (alias, _) = owners.next()?;
        owners.next().is_none().then(|| alias.clone())
    };
    let mut conjuncts = Vec::new();
    split_and(w.unwrap_or(&empty), &mut conjuncts);
    if w.is_none() {
        conjuncts.clear();
    }
    let nonnullable: Vec<String> = conjuncts
        .iter()
        .flat_map(|c| {
            let type_of = |n: &pg_query::protobuf::Node| optype::type_in_statement(s, n, lookup);
            strict_aliases(c, &owner, &type_of, lookup, None)
        })
        .collect();
    let mut preserved = Vec::new();
    for item in &s.from_clause {
        preserved_aliases(item, false, &nonnullable, &mut preserved);
    }
    let ec = if bare_known {
        equivalence_classes(s, &tables, &conjuncts, &nonnullable, &owner)
    } else {
        None
    };
    let mut filterable = Vec::new();
    for item in &s.from_clause {
        filtered_leaves(item, &mut filterable);
    }
    // Which conjuncts the scans or the classes take (in WHERE order), and
    // which of them are moved rather than copied.
    let mut placed = vec![false; conjuncts.len()];
    let mut moved = Vec::new();
    let mut pushed: Vec<(String, pg_query::protobuf::Node)> = Vec::new();
    // The conjuncts the classes absorbed, as a mark per conjunct: asked
    // once per conjunct, a search of the list made planning quadratic in
    // their number (RP-388).
    let mut absorbed = vec![false; conjuncts.len()];
    if let Some((_, list, _)) = ec.as_ref() {
        for i in list {
            if let Some(mark) = absorbed.get_mut(*i) {
                *mark = true;
            }
        }
    }
    for (i, c) in conjuncts.iter().enumerate() {
        if absorbed[i] {
            placed[i] = true;
            continue;
        }
        let Some((alias, move_it)) = movable_alias(c, &owner) else {
            continue;
        };
        // Only a stored table's leaf applies a pushed filter (`build`): a
        // conjunct that is moved, not copied, goes nowhere else.
        if move_it && !filterable.contains(&alias) {
            continue;
        }
        if preserved.contains(&alias) {
            placed[i] = true;
            if move_it {
                moved.push(i);
            }
            let mut c = (*c).clone();
            strip_qualifier(&mut c);
            pushed.push((alias, c));
        }
    }
    let ec = ec.map(|(plan, _, consts)| {
        pushed.extend(consts);
        plan
    });
    (pushed, nonnullable, ec, placed, moved)
}

/// `s` with its joins' ON clauses as the planner sees them, or `None` when
/// that changes nothing: constant TRUE conjuncts folded away
/// (`fold_constant_on_quals`, RP-394), an outer join the WHERE proves
/// inner made one (`reduce_outer_joins`, RP-902), a repeated equality
/// dropped (`drop_redundant_equalities`, RP-402), then an inner join's
/// one-table conjuncts moved into the WHERE (`hoist_inner_on_conjuncts`,
/// RP-391),
/// and a two-relation join's WHERE equalities between them moved into its
/// ON (`sink_where_join_equalities`, RP-1127).
pub(crate) fn prepare_on_quals(
    s: &pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<pg_query::protobuf::SelectStmt> {
    let folded = fold_constant_on_quals(s);
    let base = folded.as_ref().unwrap_or(s);
    let reduced = reduce_outer_joins(base, lookup).or(folded);
    let base = reduced.as_ref().unwrap_or(s);
    // After the reduction: an outer join's ON keeps its repeats.
    let deduped = drop_redundant_equalities(base, lookup).or(reduced);
    let base = deduped.as_ref().unwrap_or(s);
    let hoisted = hoist_inner_on_conjuncts(base).or(deduped);
    let base = hoisted.as_ref().unwrap_or(s);
    sink_where_join_equalities(base).or(hoisted)
}

/// `s` with the WHERE's equalities between the two relations of an inner
/// join made conjuncts of its ON, or `None` when that changes nothing
/// (RP-1127).
///
/// PostgreSQL's `deconstruct_jointree` makes an inner join's ON and its
/// WHERE one list of quals, so `from e, e e2 where e.b = e2.b || 'x'` is
/// the Merge Join `from e join e e2 on e.b = e2.b || 'x'` is: an equality
/// between an expression over one relation and one over the other is a
/// merge or hash clause wherever it was written. The ON is where this
/// planner collects such a clause (`expr_equalities`), so the WHERE's are
/// moved there -- with the column equalities beside them, which make one
/// join with them (`e.a = k.a and e.b = k.b || 'x'`), after the ON's own
/// conjuncts, the order `deconstruct_recurse` distributes them in.
///
/// Taken only where the WHERE holds such an expression equality (a join
/// on columns alone already plans from the WHERE), for a FROM of two
/// tables (`from e, k`, or one plain inner `join` or `cross join` of them,
/// unaliased, with no USING), and for an equality of `expr_equalities`'
/// shape whose every column is qualified by one of the two: operators,
/// casts, constants and columns, one operand over each relation. An inner
/// join's rows are the same whichever list holds a qual.
fn sink_where_join_equalities(
    s: &pg_query::protobuf::SelectStmt,
) -> Option<pg_query::protobuf::SelectStmt> {
    use pg_query::protobuf::{AExprKind, JoinType};
    fn name(n: &pg_query::protobuf::Node) -> Option<String> {
        match n.node.as_ref()? {
            N::RangeVar(r) => Some(
                r.alias
                    .as_ref()
                    .map_or_else(|| r.relname.clone(), |a| a.aliasname.clone()),
            ),
            _ => None,
        }
    }
    // An operand `expr_equalities` keys on: every column qualified.
    fn key_shape(n: &pg_query::protobuf::Node) -> bool {
        match n.node.as_ref() {
            Some(N::ColumnRef(c)) => {
                c.fields.len() == 2
                    && c.fields
                        .iter()
                        .all(|f| matches!(f.node.as_ref(), Some(N::String(_))))
            }
            Some(N::AConst(_)) | Some(N::ParamRef(_)) => true,
            Some(N::TypeCast(t)) => t.arg.as_deref().is_some_and(key_shape),
            Some(N::AExpr(e)) if e.kind == AExprKind::AexprOp as i32 => {
                e.lexpr.as_deref().is_none_or(key_shape) && e.rexpr.as_deref().is_none_or(key_shape)
            }
            _ => false,
        }
    }
    let w = s.where_clause.as_deref()?;
    let (left, right) = match s.from_clause.as_slice() {
        [l, r] => (name(l)?, name(r)?),
        [item] => match item.node.as_ref()? {
            N::JoinExpr(j)
                if j.jointype == JoinType::JoinInner as i32
                    && !j.is_natural
                    && j.using_clause.is_empty()
                    && j.alias.is_none() =>
            {
                (name(j.larg.as_deref()?)?, name(j.rarg.as_deref()?)?)
            }
            _ => return None,
        },
        _ => return None,
    };
    if left == right {
        return None;
    }
    // `Some(expression)` for an equality between the two relations.
    let spanning = |c: &pg_query::protobuf::Node| -> Option<bool> {
        let N::AExpr(e) = c.node.as_ref()? else {
            return None;
        };
        if e.kind != AExprKind::AexprOp as i32 || operator_name(e) != Ok("=") {
            return None;
        }
        let (l, r) = (e.lexpr.as_deref()?, e.rexpr.as_deref()?);
        if !key_shape(l) || !key_shape(r) {
            return None;
        }
        let (a, b) = (single_alias(l, &|_| None)?, single_alias(r, &|_| None)?);
        let column =
            |n: &pg_query::protobuf::Node| matches!(n.node.as_ref(), Some(N::ColumnRef(_)));
        ((a == left && b == right) || (a == right && b == left)).then(|| !(column(l) && column(r)))
    };
    let mut conjuncts = Vec::new();
    split_and(w, &mut conjuncts);
    let marks: Vec<Option<bool>> = conjuncts.iter().map(|c| spanning(c)).collect();
    if !marks.contains(&Some(true)) {
        return None;
    }
    let (mut moved, mut kept) = (Vec::new(), Vec::new());
    for (c, m) in conjuncts.into_iter().zip(&marks) {
        if m.is_some() {
            moved.push(c.clone());
        } else {
            kept.push(c.clone());
        }
    }
    let mut out = s.clone();
    out.where_clause = and_of(kept).map(Box::new);
    match out.from_clause.as_mut_slice() {
        [item] => {
            let Some(N::JoinExpr(j)) = item.node.as_mut() else {
                return None;
            };
            let mut quals = Vec::new();
            if let Some(q) = j.quals.as_deref() {
                let mut on = Vec::new();
                split_and(q, &mut on);
                quals.extend(on.into_iter().cloned());
            }
            quals.extend(moved);
            j.quals = and_of(quals).map(Box::new);
        }
        _ => {
            let mut items = std::mem::take(&mut out.from_clause).into_iter();
            let (larg, rarg) = (items.next()?, items.next()?);
            out.from_clause = vec![pg_query::protobuf::Node {
                node: Some(N::JoinExpr(Box::new(pg_query::protobuf::JoinExpr {
                    jointype: JoinType::JoinInner as i32,
                    larg: Some(Box::new(larg)),
                    rarg: Some(Box::new(rarg)),
                    quals: and_of(moved).map(Box::new),
                    ..Default::default()
                }))),
            }];
        }
    }
    Some(out)
}

/// `s` with every equality of its inner joins' ONs and its WHERE that an
/// earlier one repeats dropped, or `None` when there is none (RP-402,
/// RP-1314).
///
/// PostgreSQL's `process_equivalence` finds such a clause redundant: `e.b
/// = k.b and e.b = k.b` is one join clause, `a = 5 and a = 5` one
/// restriction, wherever each is written -- `deconstruct_recurse` hands it
/// an inner join's ON after the ONs below it, and the WHERE last. Taken
/// only for an exact repeat (either way round) of an earlier `=` between
/// operands [`equality_member`] reads: a clause redundant only by
/// transitivity (`a = b and b = 5 and a = 5`) stays, as the classes here
/// do not regenerate what PostgreSQL's would. Kept, as PostgreSQL keeps
/// them: every conjunct of an outer join's ON (an outer-join clause makes
/// no class, so a LEFT join hashes on its repeat too), an `=` that is not
/// mergejoinable ([`never_mergejoinable`]), and `x = x`, which becomes `x
/// IS NOT NULL` each time it is written. Dropping a repeat is safe for the
/// rows: a NULL-extended side's ONs are read together, and apart from the
/// quals above them.
pub(crate) fn drop_redundant_equalities(
    s: &pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<pg_query::protobuf::SelectStmt> {
    let never_merges = |c: &pg_query::protobuf::Node| {
        let Some(N::AExpr(e)) = c.node.as_ref() else {
            return false;
        };
        [e.lexpr.as_deref(), e.rexpr.as_deref()]
            .into_iter()
            .flatten()
            .filter_map(|n| optype::type_in_statement(s, n, lookup))
            .any(|t| never_mergejoinable(&t))
    };
    // A bare column is matched as the column it names (RP-1638), as
    // `process_equivalence` compares resolved Vars: by its one owner among
    // the scope's stored tables (`colNameToVar`). With a CTE, which may
    // shadow a table's name, or anything but stored tables in scope, a bare
    // name stays as written; one two tables have is left for its 42702.
    let ctes = s.with_clause.is_some();
    let scope = |items: &[&pg_query::protobuf::Node]| -> Option<Vec<(String, TableDef)>> {
        let mut tables = Vec::new();
        (!ctes && items.iter().all(|i| stored_tables(i, lookup, &mut tables))).then_some(tables)
    };
    let mut from = Vec::new();
    let mut above = SeenEqualities::default();
    for (i, item) in s.from_clause.iter().enumerate() {
        let (folded, seen) = fold_on_repeats(item, &never_merges, &scope);
        if let Some(folded) = folded {
            from.push((i, folded));
        }
        above = above.beside(seen);
    }
    let kept = s.where_clause.as_deref().and_then(|w| {
        let tables = scope(&s.from_clause.iter().collect::<Vec<_>>());
        above.keep(w, &never_merges, &|c| bare_owner(tables.as_deref(), c))
    });
    if from.is_empty() && kept.is_none() {
        return None;
    }
    let mut out = s.clone();
    for (i, item) in from {
        out.from_clause[i] = item;
    }
    if let Some(kept) = kept {
        out.where_clause = and_of(kept).map(Box::new);
    }
    Some(out)
}

/// The equalities a FROM item's inner-join ONs hold that its rows all
/// satisfy and a qual above it may repeat, and the names its relations go
/// by there.
///
/// A qual above is matched by its written names, so an equality is here
/// only when each of its columns is qualified by one of those names: a
/// bare name can be ambiguous above, and a name that is none of the
/// item's is an outer query's. Nor does one cross to a sibling item or out
/// of an aliased join, whose relations are not visible there. Dropping
/// such a qual would hide its 42702 or 42P01.
#[derive(Default)]
struct SeenEqualities {
    pairs: std::collections::HashSet<(String, String)>,
    names: Vec<String>,
}

impl SeenEqualities {
    /// These and `other`'s, side by side. A name both have
    /// (`s1.t join s2.t`) is ambiguous above them, so nothing carries up.
    fn beside(mut self, other: Self) -> Self {
        if other.names.iter().any(|n| self.names.contains(n)) {
            self.pairs.clear();
        } else {
            self.pairs.extend(other.pairs);
        }
        self.names.extend(other.names);
        self
    }

    /// The conjuncts of `quals` left once those repeating an equality, one
    /// of these or an earlier one of its own, are dropped; `None` when none
    /// is. Its own equalities that carry up are added to these.
    /// `never_merges` says whether an equality is not mergejoinable.
    fn keep(
        &mut self,
        quals: &pg_query::protobuf::Node,
        never_merges: &dyn Fn(&pg_query::protobuf::Node) -> bool,
        owner: &dyn Fn(&str) -> Option<String>,
    ) -> Option<Vec<pg_query::protobuf::Node>> {
        let mut conjuncts = Vec::new();
        split_and(quals, &mut conjuncts);
        let mut own = std::collections::HashSet::new();
        let mut kept = Vec::with_capacity(conjuncts.len());
        let mut dropped = false;
        for c in conjuncts {
            if let Some((pair, qualifiers)) = equality_pair(c, owner) {
                if own.contains(&pair) || self.pairs.contains(&pair) {
                    if !never_merges(c) {
                        dropped = true;
                        continue;
                    }
                } else {
                    let carries = qualifiers
                        .iter()
                        .all(|q| q.as_ref().is_some_and(|q| self.names.contains(q)));
                    if carries {
                        self.pairs.insert(pair);
                    } else {
                        own.insert(pair);
                    }
                }
            }
            kept.push(c.clone());
        }
        dropped.then_some(kept)
    }
}

/// `item` with its inner joins' repeated ON equalities dropped (`None` when
/// there is none), and what it leaves for the quals above it: the steps of
/// [`drop_redundant_equalities`] below the WHERE.
fn fold_on_repeats(
    item: &pg_query::protobuf::Node,
    never_merges: &dyn Fn(&pg_query::protobuf::Node) -> bool,
    scope: &ScopeTables<'_>,
) -> (Option<pg_query::protobuf::Node>, SeenEqualities) {
    use pg_query::protobuf::JoinType;
    let j = match item.node.as_ref() {
        Some(N::JoinExpr(j)) => j,
        Some(N::RangeSubselect(r)) => {
            let names = r.alias.iter().map(|a| a.aliasname.clone()).collect();
            return (
                None,
                SeenEqualities {
                    names,
                    ..Default::default()
                },
            );
        }
        _ => {
            let mut seen = SeenEqualities::default();
            table_aliases(item, &mut seen.names);
            return (None, seen);
        }
    };
    let side = |n: Option<&pg_query::protobuf::Node>| {
        n.map_or_else(Default::default, |n| {
            fold_on_repeats(n, never_merges, scope)
        })
    };
    let (larg, mut left) = side(j.larg.as_deref());
    let (rarg, mut right) = side(j.rarg.as_deref());
    let kind = JoinType::try_from(j.jointype);
    // A NULL-extended side's equalities do not hold of the rows above.
    if !matches!(kind, Ok(JoinType::JoinInner | JoinType::JoinLeft)) {
        left.pairs.clear();
    }
    if !matches!(kind, Ok(JoinType::JoinInner | JoinType::JoinRight)) {
        right.pairs.clear();
    }
    let mut seen = left.beside(right);
    let quals = match j.quals.as_deref() {
        Some(q) if kind == Ok(JoinType::JoinInner) => {
            // An ON sees only its own join's relations.
            let tables = scope(&[item]);
            seen.keep(q, never_merges, &|c| bare_owner(tables.as_deref(), c))
        }
        _ => None,
    };
    if let Some(alias) = j.alias.as_ref() {
        seen = SeenEqualities {
            names: vec![alias.aliasname.clone()],
            ..Default::default()
        };
    }
    if larg.is_none() && rarg.is_none() && quals.is_none() {
        return (None, seen);
    }
    let mut out = (**j).clone();
    if let Some(larg) = larg {
        out.larg = Some(Box::new(larg));
    }
    if let Some(rarg) = rarg {
        out.rarg = Some(Box::new(rarg));
    }
    if let Some(kept) = quals {
        out.quals = and_of(kept).map(Box::new);
    }
    let node = pg_query::protobuf::Node {
        node: Some(N::JoinExpr(Box::new(out))),
    };
    (Some(node), seen)
}

/// The stored tables, by alias, that the FROM items given put in scope;
/// `None` when anything else is there.
type ScopeTables<'a> = dyn Fn(&[&pg_query::protobuf::Node]) -> Option<Vec<(String, TableDef)>> + 'a;

/// The one table among `tables` (by alias) that has the column `col`;
/// `None` when no table, or more than one, does, or the scope is unknown.
fn bare_owner(tables: Option<&[(String, TableDef)]>, col: &str) -> Option<String> {
    let mut owners = tables?.iter().filter(|(_, def)| def.column(col).is_some());
    let (alias, _) = owners.next()?;
    owners.next().is_none().then(|| alias.clone())
}

/// The two members an `=` conjunct puts in an equivalence class, in one
/// order whichever way round it is written, with each of their columns'
/// qualifier (`None` for a bare or schema-qualified one). `None` for any
/// other conjunct, for two operands that read no column (compared once, at
/// plan time) and for `x = x`.
#[allow(clippy::type_complexity)]
fn equality_pair(
    c: &pg_query::protobuf::Node,
    owner: &dyn Fn(&str) -> Option<String>,
) -> Option<((String, String), Vec<Option<String>>)> {
    let Some(N::AExpr(e)) = c.node.as_ref() else {
        return None;
    };
    let is_eq = e.kind == pg_query::protobuf::AExprKind::AexprOp as i32
        && matches!(e.name.as_slice(), [one]
            if matches!(one.node.as_ref(), Some(N::String(op)) if op.sval == "="));
    if !is_eq {
        return None;
    }
    let (mut l, mut r, mut qualifiers) = (String::new(), String::new(), Vec::new());
    equality_member(e.lexpr.as_deref()?, &mut l, &mut qualifiers, owner)?;
    equality_member(e.rexpr.as_deref()?, &mut r, &mut qualifiers, owner)?;
    if qualifiers.is_empty() || l == r {
        return None;
    }
    Some((if l <= r { (l, r) } else { (r, l) }, qualifiers))
}

/// Write to `out` what identifies an equality's operand whatever its place
/// in the query (`equal()` ignores locations), and to `qualifiers` each of
/// its columns': a column by its written names, a non-NULL literal, a
/// parameter, and an operator or a cast over those, the operands
/// `expr_equalities` keys a join on. `None` for anything else, which could
/// be volatile (`check_mergejoinable`).
fn equality_member(
    n: &pg_query::protobuf::Node,
    out: &mut String,
    qualifiers: &mut Vec<Option<String>>,
    owner: &dyn Fn(&str) -> Option<String>,
) -> Option<()> {
    use std::fmt::Write;
    match n.node.as_ref()? {
        N::ColumnRef(c) => {
            let parts: Vec<&str> = c
                .fields
                .iter()
                .map(|f| match f.node.as_ref() {
                    Some(N::String(s)) => Some(s.sval.as_str()),
                    _ => None,
                })
                .collect::<Option<_>>()?;
            let qualifier = match parts.as_slice() {
                [q, _] => Some((*q).to_string()),
                [col] => owner(col),
                _ => None,
            };
            match (parts.as_slice(), &qualifier) {
                ([col], Some(q)) => write!(out, "col:{:?}", [q.as_str(), col]).ok()?,
                _ => write!(out, "col:{parts:?}").ok()?,
            }
            qualifiers.push(qualifier);
        }
        N::AConst(c) if !c.isnull => write!(out, "const:{:?}", c.val).ok()?,
        N::ParamRef(p) => write!(out, "param:{}", p.number).ok()?,
        N::TypeCast(t) => {
            let mut ty = t.type_name.clone()?;
            ty.location = 0;
            // A modifier is a constant with a location of its own.
            let mut mods = String::new();
            for m in std::mem::take(&mut ty.typmods) {
                equality_member(&m, &mut mods, &mut Vec::new(), owner)?;
                mods.push(',');
            }
            write!(out, "cast:{ty:?}[{mods}](").ok()?;
            equality_member(t.arg.as_deref()?, out, qualifiers, owner)?;
            out.push(')');
        }
        N::AExpr(e) if e.kind == pg_query::protobuf::AExprKind::AexprOp as i32 => {
            write!(out, "op:{:?}(", e.name).ok()?;
            if let Some(l) = e.lexpr.as_deref() {
                equality_member(l, out, qualifiers, owner)?;
            }
            out.push(',');
            equality_member(e.rexpr.as_deref()?, out, qualifiers, owner)?;
            out.push(')');
        }
        _ => return None,
    }
    Some(())
}

/// Whether `=` over a type is not mergejoinable (PostgreSQL 15's
/// `pg_operator` rows named `=` with `oprcanmerge` false): no equivalence
/// class takes it, so each time it is written is a clause of its own.
fn never_mergejoinable(pg_type: &str) -> bool {
    let mut ty = pg_type.to_string();
    for _ in 0..16 {
        match crate::domains::domain_base(&ty) {
            Some(base) => ty = base,
            None => break,
        }
    }
    matches!(
        ty.as_str(),
        "xid" | "cid" | "aclitem" | "box" | "path" | "circle" | "lseg" | "line"
    )
}

/// `s` with every LEFT or RIGHT join whose nullable side the WHERE proves
/// non-NULL made an inner join, or `None` when there is none (RP-902).
///
/// PostgreSQL's `reduce_outer_joins` rewrites the join tree this way
/// before `deconstruct_jointree` distributes the quals, so the reduced
/// join's ON conjuncts over one side go to that side's scan as an inner
/// join's do. A WHERE conjunct proves a side non-NULL by
/// [`strict_aliases`]' terms, its columns qualified; an aliased JOIN,
/// which hides its leaves from the WHERE, and a FULL join are left alone.
pub(crate) fn reduce_outer_joins(
    s: &pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<pg_query::protobuf::SelectStmt> {
    use pg_query::protobuf::JoinType;
    let w = s.where_clause.as_deref()?;
    let mut conjuncts = Vec::new();
    split_and(w, &mut conjuncts);
    let type_of = |n: &pg_query::protobuf::Node| optype::type_in_statement(s, n, lookup);
    let nonnull: Vec<String> = conjuncts
        .iter()
        .flat_map(|c| strict_aliases(c, &|_| None, &type_of, lookup, None))
        .collect();
    if nonnull.is_empty() {
        return None;
    }
    fn walk(item: &mut pg_query::protobuf::Node, nonnull: &[String], changed: &mut bool) {
        let Some(N::JoinExpr(j)) = item.node.as_mut() else {
            return;
        };
        if j.alias.is_some() {
            return;
        }
        let proven = |side: Option<&pg_query::protobuf::Node>| {
            let mut below = Vec::new();
            if let Some(side) = side {
                table_aliases(side, &mut below);
            }
            below.iter().any(|a| nonnull.contains(a))
        };
        let reduce = match JoinType::try_from(j.jointype) {
            Ok(JoinType::JoinLeft) => proven(j.rarg.as_deref()),
            Ok(JoinType::JoinRight) => proven(j.larg.as_deref()),
            _ => false,
        };
        if reduce && !j.is_natural && j.using_clause.is_empty() {
            j.jointype = JoinType::JoinInner as i32;
            *changed = true;
        }
        for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
            .into_iter()
            .flatten()
        {
            walk(side, nonnull, changed);
        }
    }
    let mut out = s.clone();
    let mut changed = false;
    for item in &mut out.from_clause {
        walk(item, &nonnull, &mut changed);
    }
    changed.then_some(out)
}

/// `s` with every outer join's kind as `reduce_outer_joins_pass2` reduces
/// it (RP-1118): what the WHERE proves non-NULL goes down to every FROM
/// item, and a join passes down what it was given and what its own ON
/// proves as PostgreSQL does -- an inner join both to both sides, a LEFT
/// join the first to its preserved side and its ON to its nullable side, a
/// RIGHT join the mirror of that, a FULL join nothing. A LEFT join whose
/// nullable side is proven non-NULL becomes inner, a RIGHT join likewise,
/// and a FULL join becomes LEFT, RIGHT or inner by which sides are proven.
///
/// No sides are swapped (PostgreSQL flips the RIGHT joins it leaves into
/// LEFT ones), so the tree keeps its shape and each join its place: the
/// reduced kinds are read, never planned. An aliased or NATURAL join
/// keeps its kind, as in [`reduce_outer_joins`]. A USING join is reduced
/// as PostgreSQL reduces it (RP-1168): the parser has already resolved
/// its merged columns, so a FULL USING join's stays `COALESCE` of both
/// sides whatever kind the join is reduced to, which a reader of the
/// reduced kinds must take from the written one.
pub(crate) fn reduced_join_kinds(
    s: &pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> pg_query::protobuf::SelectStmt {
    use pg_query::protobuf::JoinType;
    let type_of = |n: &pg_query::protobuf::Node| optype::type_in_statement(s, n, lookup);
    type Proved<'a> =
        dyn Fn(Option<&pg_query::protobuf::Node>, Option<&[String]>) -> Vec<String> + 'a;
    let proved = |q: Option<&pg_query::protobuf::Node>, reach: Option<&[String]>| -> Vec<String> {
        let mut conjuncts = Vec::new();
        if let Some(q) = q {
            split_and(q, &mut conjuncts);
        }
        conjuncts
            .iter()
            .flat_map(|c| strict_aliases(c, &|_| None, &type_of, lookup, reach))
            .collect()
    };
    fn walk(item: &mut pg_query::protobuf::Node, nonnull: &[String], proved: &Proved<'_>) {
        let Some(N::JoinExpr(j)) = item.node.as_mut() else {
            return;
        };
        let proven = |side: Option<&pg_query::protobuf::Node>| {
            let mut below = Vec::new();
            if let Some(side) = side {
                subtree_aliases(side, &mut below);
            }
            below.iter().any(|a| nonnull.contains(a))
        };
        let fixed = j.alias.is_some() || j.is_natural;
        let (l, r) = (proven(j.larg.as_deref()), proven(j.rarg.as_deref()));
        let kind = match JoinType::try_from(j.jointype) {
            Ok(k) if fixed => k,
            Ok(JoinType::JoinLeft) if r => JoinType::JoinInner,
            Ok(JoinType::JoinRight) if l => JoinType::JoinInner,
            Ok(JoinType::JoinFull) => match (l, r) {
                (true, true) => JoinType::JoinInner,
                (true, false) => JoinType::JoinLeft,
                (false, true) => JoinType::JoinRight,
                (false, false) => JoinType::JoinFull,
            },
            Ok(k) => k,
            Err(_) => return,
        };
        let reach = on_sublink_reach(j);
        j.jointype = kind as i32;
        let local = match kind {
            JoinType::JoinFull => Vec::new(),
            _ => proved(j.quals.as_deref(), reach.as_deref()),
        };
        let upper = nonnull.to_vec();
        let (to_left, to_right) = match kind {
            JoinType::JoinInner => {
                let mut both = local;
                both.extend(upper);
                (both.clone(), both)
            }
            JoinType::JoinLeft => (upper, local),
            JoinType::JoinRight => (local, upper),
            _ => (Vec::new(), Vec::new()),
        };
        if let Some(larg) = j.larg.as_deref_mut() {
            walk(larg, &to_left, proved);
        }
        if let Some(rarg) = j.rarg.as_deref_mut() {
            walk(rarg, &to_right, proved);
        }
    }
    let nonnull = proved(s.where_clause.as_deref(), None);
    let mut out = s.clone();
    for item in &mut out.from_clause {
        walk(item, &nonnull, &proved);
    }
    out
}

/// `s` with every literal TRUE argument of a join's ON dropped, or `None`
/// when no ON has one (RP-394).
///
/// PostgreSQL's `eval_const_expressions` (`simplify_and_arguments`) drops a
/// constant TRUE argument of an AND, and an ON that folds to TRUE alone
/// leaves the join no qual at all: `s join e on true and s.a > 29` is a
/// plain Nested Loop, and `s left join e on true` prints no Join Filter.
/// Only the literal `true` is folded here; a constant expression PostgreSQL
/// would also reduce to TRUE (`1 = 1`, `'t'::bool`) keeps its place.
fn fold_constant_on_quals(
    s: &pg_query::protobuf::SelectStmt,
) -> Option<pg_query::protobuf::SelectStmt> {
    fn is_true(n: &pg_query::protobuf::Node) -> bool {
        matches!(
            n.node.as_ref(),
            Some(N::AConst(c)) if !c.isnull && matches!(
                c.val,
                Some(pg_query::protobuf::a_const::Val::Boolval(ref b)) if b.boolval
            )
        )
    }
    fn walk(item: &mut pg_query::protobuf::Node, changed: &mut bool) {
        let Some(N::JoinExpr(j)) = item.node.as_mut() else {
            return;
        };
        for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
            .into_iter()
            .flatten()
        {
            walk(side, changed);
        }
        let Some(quals) = j.quals.as_deref() else {
            return;
        };
        let mut conjuncts = Vec::new();
        split_and(quals, &mut conjuncts);
        if !conjuncts.iter().any(|c| is_true(c)) {
            return;
        }
        let kept: Vec<pg_query::protobuf::Node> = conjuncts
            .into_iter()
            .filter(|c| !is_true(c))
            .cloned()
            .collect();
        j.quals = and_of(kept).map(Box::new);
        *changed = true;
    }
    if !s
        .from_clause
        .iter()
        .any(|i| matches!(i.node.as_ref(), Some(N::JoinExpr(_))))
    {
        return None;
    }
    let mut out = s.clone();
    let mut changed = false;
    for item in &mut out.from_clause {
        walk(item, &mut changed);
    }
    changed.then_some(out)
}

/// `s` with every ON conjunct of an inner join that reads one table only
/// moved into its WHERE, or `None` when there is none (RP-391).
///
/// PostgreSQL's `distribute_qual_to_rels` treats an inner join's qual the
/// same wherever it was written: one over a single relation is that
/// relation's restriction, run in its scan, and not a join clause. Only
/// joins reached from the FROM through inner joins are taken: below an
/// outer join an ON conjunct over the preserved side is not a filter of
/// the joined rows. A conjunct qualifies on `single_alias`'s terms (every
/// column qualified by one alias, built of immutable parts, no subquery),
/// which is also the shape `pushdown_filters` copies into a scan. A join
/// whose every ON conjunct reads one table is left with no ON, the shape
/// of a CROSS JOIN: a plain Nested Loop with no Join Filter (RP-392).
pub(crate) fn hoist_inner_on_conjuncts(
    s: &pg_query::protobuf::SelectStmt,
) -> Option<pg_query::protobuf::SelectStmt> {
    fn walk(item: &mut pg_query::protobuf::Node, out: &mut Vec<pg_query::protobuf::Node>) {
        let Some(N::JoinExpr(j)) = item.node.as_mut() else {
            return;
        };
        // An aliased JOIN's leaves are hidden from the WHERE, so none of
        // its conjuncts (or those below it) can be written there.
        if j.jointype != pg_query::protobuf::JoinType::JoinInner as i32
            || j.is_natural
            || j.alias.is_some()
        {
            return;
        }
        for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
            .into_iter()
            .flatten()
        {
            walk(side, out);
        }
        let Some(quals) = j.quals.as_deref() else {
            return;
        };
        let mut conjuncts = Vec::new();
        split_and(quals, &mut conjuncts);
        let (one, kept): (Vec<_>, Vec<_>) = conjuncts
            .into_iter()
            .partition(|c| single_alias(c, &|_| None).is_some());
        if one.is_empty() {
            return;
        }
        out.extend(one.into_iter().cloned());
        let kept: Vec<pg_query::protobuf::Node> = kept.into_iter().cloned().collect();
        j.quals = and_of(kept).map(Box::new);
    }
    if s.from_clause.iter().all(|i| {
        !matches!(i.node.as_ref(), Some(N::JoinExpr(j))
            if j.jointype == pg_query::protobuf::JoinType::JoinInner as i32)
    }) {
        return None;
    }
    let mut out = s.clone();
    let mut hoisted = Vec::new();
    for item in &mut out.from_clause {
        walk(item, &mut hoisted);
    }
    if hoisted.is_empty() {
        return None;
    }
    // The WHERE's own conjuncts first, then the hoisted ones in FROM order.
    let mut all: Vec<pg_query::protobuf::Node> = Vec::new();
    if let Some(w) = out.where_clause.as_deref() {
        let mut c = Vec::new();
        split_and(w, &mut c);
        all.extend(c.into_iter().cloned());
    }
    all.extend(hoisted);
    out.where_clause = and_of(all).map(Box::new);
    Some(out)
}

/// The columns, by name, of `alias` that the ON conjunct `c` is strict in
/// as `find_nonnullable_vars` finds them (RP-1237): an operand, bare or
/// cast, of a built-in comparison (`=`, `<>`, `<`, `<=`, `>`, `>=`) or of
/// an `IN` list -- each strict, so a NULL there makes the conjunct NULL
/// and the row fails the ON -- or the column an `IS NOT NULL` tests. Any
/// other conjunct proves nothing here.
fn on_strict_columns(c: &pg_query::protobuf::Node, alias: &str) -> Vec<String> {
    use pg_query::protobuf::{AExprKind, NullTestType};
    let column = |n: Option<&pg_query::protobuf::Node>| -> Option<String> {
        let mut n = n?;
        while let Some(N::TypeCast(t)) = n.node.as_ref() {
            n = t.arg.as_deref()?;
        }
        let Some(N::ColumnRef(cr)) = n.node.as_ref() else {
            return None;
        };
        let name = |f: &pg_query::protobuf::Node| match f.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.clone()),
            _ => None,
        };
        match cr.fields.as_slice() {
            [q, col] if name(q).as_deref() == Some(alias) => name(col),
            _ => None,
        }
    };
    if let Some(N::NullTest(t)) = c.node.as_ref() {
        if t.nulltesttype == NullTestType::IsNotNull as i32 && !t.argisrow {
            return column(t.arg.as_deref()).into_iter().collect();
        }
        return Vec::new();
    }
    let Some(N::AExpr(e)) = c.node.as_ref() else {
        return Vec::new();
    };
    let builtin = match e.name.as_slice() {
        [_] => true,
        [schema, _] => {
            matches!(schema.node.as_ref(), Some(N::String(s)) if s.sval == "pg_catalog")
        }
        _ => false,
    };
    let strict = builtin
        && ((e.kind == AExprKind::AexprOp as i32
            && matches!(
                operator_name(e),
                Ok("=" | "<>" | "!=" | "<" | "<=" | ">" | ">=")
            ))
            || e.kind == AExprKind::AexprIn as i32);
    if !strict {
        return Vec::new();
    }
    // An operand that is an expression over the side's columns is strict
    // in each where its operators, casts and calls are (`length(e.b) >
    // 1`, RP-1549): `find_nonnullable_vars` descends through a strict
    // node to the Vars below it.
    let operand = |n: Option<&pg_query::protobuf::Node>| -> Vec<String> {
        if let Some(c) = column(n) {
            return vec![c];
        }
        let Some(n) = n else {
            return Vec::new();
        };
        let refs = crate::nonnullable::column_refs(n);
        let mut names = Vec::new();
        for r in &refs {
            let parts: Vec<&str> = r
                .fields
                .iter()
                .filter_map(|f| match f.node.as_ref() {
                    Some(N::String(s)) => Some(s.sval.as_str()),
                    _ => None,
                })
                .collect();
            match parts.as_slice() {
                [q, col] if *q == alias => {
                    if !names.iter().any(|x| x == col) {
                        names.push(col.to_string());
                    }
                }
                _ => return Vec::new(),
            }
        }
        let mut bare = n.clone();
        strip_qualifier(&mut bare);
        if names.is_empty() || !crate::nonnullable::strict_operand(&bare) {
            return Vec::new();
        }
        names
    };
    let mut out: Vec<String> = operand(e.lexpr.as_deref());
    if e.kind == AExprKind::AexprOp as i32 {
        out.extend(operand(e.rexpr.as_deref()));
    }
    out
}

/// An ON conjunct an outer join's nullable side runs in its scan: the
/// side's alias, its relation, and the conjunct as written (RP-395).
pub(crate) type NullableSideQual = (
    String,
    pg_query::protobuf::RangeVar,
    pg_query::protobuf::Node,
);

/// `s` with every ON conjunct of a LEFT or RIGHT join that reads only its
/// nullable side taken out of the ON, and those conjuncts, or `None` when
/// there is none (RP-395).
///
/// PostgreSQL's `distribute_qual_to_rels` evaluates an outer join's qual
/// that mentions only the nullable side below the join, in that side's
/// scan: `s left join e on s.a * 40 > e.a and e.b = 'v3'` is `Join Filter:
/// ((s.a * 40) > e.a)` over `Seq Scan on e` with `Filter: (b =
/// 'v3'::text)`. A row of that side the conjunct rejects pairs with no
/// outer row, so filtering it out first leaves the join's rows unchanged.
/// A conjunct over the preserved side stays in the Join Filter (it does
/// not remove preserved rows), and so does any conjunct a FULL join has.
/// Taken only where the nullable side is one stored table whose columns
/// keep their names (a leaf `build` gives a pushed filter), or a tree of
/// plain inner joins of them, whose own one-table ON conjuncts are taken
/// too (RP-393, RP-397), only for a
/// FROM of one join tree (the FROM whose quals EXPLAIN places), and only
/// for a conjunct of `single_alias`'s shape: every column qualified by the
/// side's alias, immutable parts, no subquery.
pub(crate) fn nullable_side_on_conjuncts(
    s: &pg_query::protobuf::SelectStmt,
) -> Option<(pg_query::protobuf::SelectStmt, Vec<NullableSideQual>)> {
    use pg_query::protobuf::JoinType;
    fn walk(item: &mut pg_query::protobuf::Node, out: &mut Vec<NullableSideQual>) {
        let Some(N::JoinExpr(j)) = item.node.as_mut() else {
            return;
        };
        for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
            .into_iter()
            .flatten()
        {
            walk(side, out);
        }
        if j.is_natural {
            return;
        }
        let nullable = match JoinType::try_from(j.jointype) {
            Ok(JoinType::JoinLeft) => j.rarg.as_deref(),
            Ok(JoinType::JoinRight) => j.larg.as_deref(),
            _ => None,
        };
        let Some(nullable) = nullable else {
            return;
        };
        let Some(leaves) = inner_tree_leaves(nullable) else {
            return;
        };
        let mine = |c: &pg_query::protobuf::Node| {
            single_alias(c, &|_| None)
                .and_then(|a| leaves.iter().find(|(alias, _)| *alias == a).cloned())
        };
        // An inner join on the nullable side places its own one-table ON
        // conjuncts in their tables' scans too (RP-393), on RP-391's terms:
        // a join left with no clause of its own is a cross join (RP-1596).
        let side = match JoinType::try_from(j.jointype) {
            Ok(JoinType::JoinLeft) => j.rarg.as_deref_mut(),
            _ => j.larg.as_deref_mut(),
        };
        if let Some(side) = side {
            inner_on(side, &mine, out);
        }
        let Some(quals) = j.quals.as_deref() else {
            return;
        };
        let mut conjuncts = Vec::new();
        split_and(quals, &mut conjuncts);
        let (taken, kept): (Vec<_>, Vec<_>) =
            conjuncts.into_iter().partition(|c| mine(c).is_some());
        if taken.is_empty() {
            return;
        }
        out.extend(taken.into_iter().map(|c| {
            let (alias, table) = mine(c).expect("partitioned");
            (alias, table, c.clone())
        }));
        let kept: Vec<pg_query::protobuf::Node> = kept.into_iter().cloned().collect();
        j.quals = and_of(kept).map(Box::new);
    }
    fn inner_on(
        item: &mut pg_query::protobuf::Node,
        mine: &dyn Fn(&pg_query::protobuf::Node) -> Option<(String, pg_query::protobuf::RangeVar)>,
        out: &mut Vec<NullableSideQual>,
    ) {
        let Some(N::JoinExpr(j)) = item.node.as_mut() else {
            return;
        };
        for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
            .into_iter()
            .flatten()
        {
            inner_on(side, mine, out);
        }
        let Some(quals) = j.quals.as_deref() else {
            return;
        };
        let mut conjuncts = Vec::new();
        split_and(quals, &mut conjuncts);
        let (taken, kept): (Vec<_>, Vec<_>) =
            conjuncts.into_iter().partition(|c| mine(c).is_some());
        if taken.is_empty() {
            return;
        }
        out.extend(taken.into_iter().map(|c| {
            let (alias, table) = mine(c).expect("partitioned");
            (alias, table, c.clone())
        }));
        let kept: Vec<pg_query::protobuf::Node> = kept.into_iter().cloned().collect();
        j.quals = and_of(kept).map(Box::new);
    }
    /// The table leaves of a nullable side that is one stored table, or a
    /// tree of plain inner joins of them (RP-397): `distribute_qual_to_rels`
    /// pushes a conjunct over one of them through the inner joins, but not
    /// through a lower outer join's nullable side.
    fn inner_tree_leaves(
        n: &pg_query::protobuf::Node,
    ) -> Option<Vec<(String, pg_query::protobuf::RangeVar)>> {
        fn walk(
            n: &pg_query::protobuf::Node,
            out: &mut Vec<(String, pg_query::protobuf::RangeVar)>,
        ) -> bool {
            match n.node.as_ref() {
                Some(N::RangeVar(r)) => {
                    let mut leaves = Vec::new();
                    filtered_leaves(n, &mut leaves);
                    let [alias] = leaves.as_slice() else {
                        return false;
                    };
                    out.push((alias.clone(), r.clone()));
                    true
                }
                Some(N::JoinExpr(j)) => {
                    j.alias.is_none()
                        && !j.is_natural
                        && j.using_clause.is_empty()
                        && j.jointype == JoinType::JoinInner as i32
                        && j.larg.as_deref().is_some_and(|l| walk(l, out))
                        && j.rarg.as_deref().is_some_and(|r| walk(r, out))
                }
                _ => false,
            }
        }
        let mut out = Vec::new();
        if !walk(n, &mut out) {
            return None;
        }
        // A name two leaves share is not one table's.
        let mut names: Vec<&str> = out.iter().map(|(a, _)| a.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        (names.len() == out.len()).then_some(out)
    }
    let [only] = s.from_clause.as_slice() else {
        return None;
    };
    if !matches!(only.node.as_ref(), Some(N::JoinExpr(_))) {
        return None;
    }
    let mut out = s.clone();
    let mut pushed = Vec::new();
    for item in &mut out.from_clause {
        walk(item, &mut pushed);
    }
    (!pushed.is_empty()).then_some((out, pushed))
}

/// The AND of `args`: `None` for none, the one itself for one.
fn and_of(args: Vec<pg_query::protobuf::Node>) -> Option<pg_query::protobuf::Node> {
    match args.len() {
        0 => None,
        1 => args.into_iter().next(),
        _ => Some(pg_query::protobuf::Node {
            node: Some(N::BoolExpr(Box::new(pg_query::protobuf::BoolExpr {
                boolop: pg_query::protobuf::BoolExprType::AndExpr as i32,
                args,
                location: -1,
                ..Default::default()
            }))),
        }),
    }
}

/// The aliases of the FROM's table leaves that take a pushed filter: a
/// table not renamed column by column (`build`'s `RangeVar` arm).
fn filtered_leaves(item: &pg_query::protobuf::Node, out: &mut Vec<String>) {
    match item.node.as_ref() {
        // An aliased JOIN hides its leaves' names: a conjunct naming one is
        // PostgreSQL's 42P01, which planning the WHERE reports, not a filter.
        Some(N::JoinExpr(j)) if j.alias.is_some() => {}
        Some(N::JoinExpr(j)) => {
            for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                filtered_leaves(side, out);
            }
        }
        Some(N::RangeVar(r)) if r.alias.as_ref().is_none_or(|a| a.colnames.is_empty()) => {
            out.push(
                r.alias
                    .as_ref()
                    .map(|a| a.aliasname.clone())
                    .filter(|a| !a.is_empty())
                    .unwrap_or_else(|| r.relname.clone()),
            );
        }
        _ => {}
    }
}

/// One side of an equality atom: a table's column, or a constant.
enum EcMember<'a> {
    Column(String, String),
    Const(&'a pg_query::protobuf::Node),
}

/// The equivalence classes of a join of two stored tables
/// (`process_equivalence`, `generate_base_implied_equalities`): the ON's
/// equalities (an inner join's, or a LEFT join's the WHERE makes inner)
/// and then the WHERE's, each `column = column` or `column = constant`,
/// merged where they share a column. Returns the plan, the WHERE
/// conjuncts the classes absorbed (their implied equalities replace
/// them), and the `column = constant` filters to push into each side.
/// `None` for any other FROM, or when a class mixes column types, holds
/// two constants or a NULL.
#[allow(clippy::type_complexity)]
fn equivalence_classes(
    s: &pg_query::protobuf::SelectStmt,
    tables: &[(String, TableDef)],
    conjuncts: &[&pg_query::protobuf::Node],
    nonnullable: &[String],
    owner: &dyn Fn(&str) -> Option<String>,
) -> Option<(EcPlan, Vec<usize>, Vec<(String, pg_query::protobuf::Node)>)> {
    use pg_query::protobuf::JoinType;
    let [(a1, _), (a2, _)] = tables else {
        return None;
    };
    if a1 == a2 {
        return None;
    }
    // The ON's conjuncts, ahead of the WHERE's (`deconstruct_jointree`).
    let mut on = Vec::new();
    match s.from_clause.as_slice() {
        [one] => {
            let Some(N::JoinExpr(j)) = one.node.as_ref() else {
                return None;
            };
            if j.is_natural || !j.using_clause.is_empty() || j.alias.is_some() {
                return None;
            }
            let inner = match JoinType::try_from(j.jointype) {
                Ok(JoinType::JoinInner) => true,
                Ok(JoinType::JoinLeft) => {
                    let mut right = Vec::new();
                    if let Some(r) = j.rarg.as_deref() {
                        table_aliases(r, &mut right);
                    }
                    right.iter().any(|a| nonnullable.contains(a))
                }
                Ok(JoinType::JoinRight) => {
                    let mut left = Vec::new();
                    if let Some(l) = j.larg.as_deref() {
                        table_aliases(l, &mut left);
                    }
                    left.iter().any(|a| nonnullable.contains(a))
                }
                _ => false,
            };
            if !inner {
                return None;
            }
            if let Some(q) = j.quals.as_deref() {
                split_and(q, &mut on);
            }
        }
        [_, _] => {}
        _ => return None,
    }
    let column = |n: &pg_query::protobuf::Node| -> Option<(String, String)> {
        let Some(N::ColumnRef(c)) = n.node.as_ref() else {
            return None;
        };
        let parts = names_of(c)?;
        match parts.as_slice() {
            [q, col] => Some((q.clone(), col.clone())),
            [col] => Some((owner(col)?, col.clone())),
            _ => None,
        }
    };
    fn member<'a>(
        n: &'a pg_query::protobuf::Node,
        column: &dyn Fn(&pg_query::protobuf::Node) -> Option<(String, String)>,
    ) -> Option<EcMember<'a>> {
        if let Some((alias, col)) = column(n) {
            return Some(EcMember::Column(alias, col));
        }
        let is_const = |n: &pg_query::protobuf::Node| match n.node.as_ref() {
            Some(N::AConst(c)) => !c.isnull,
            Some(N::ParamRef(_)) => true,
            _ => false,
        };
        match n.node.as_ref() {
            Some(N::TypeCast(t)) if t.arg.as_deref().is_some_and(is_const) => {
                Some(EcMember::Const(n))
            }
            _ if is_const(n) => Some(EcMember::Const(n)),
            _ => None,
        }
    }
    fn atom<'a>(
        n: &'a pg_query::protobuf::Node,
        column: &dyn Fn(&pg_query::protobuf::Node) -> Option<(String, String)>,
    ) -> Option<(EcMember<'a>, EcMember<'a>)> {
        let Some(N::AExpr(e)) = n.node.as_ref() else {
            return None;
        };
        if e.kind != pg_query::protobuf::AExprKind::AexprOp as i32 || operator_name(e) != Ok("=") {
            return None;
        }
        let (l, r) = (
            member(e.lexpr.as_deref()?, column)?,
            member(e.rexpr.as_deref()?, column)?,
        );
        match (&l, &r) {
            (EcMember::Const(_), EcMember::Const(_)) => None,
            _ => Some((l, r)),
        }
    }
    let type_of = |alias: &str, col: &str| -> Option<String> {
        let (_, def) = tables.iter().find(|(a, _)| a == alias)?;
        Some(def.column(col)?.pg_type.clone())
    };
    // Classes: their column members in order, and their constant.
    struct Class<'a> {
        members: Vec<(String, String)>,
        constant: Option<&'a pg_query::protobuf::Node>,
    }
    let mut classes: Vec<Class<'_>> = Vec::new();
    let mut absorbed = Vec::new();
    let atoms = on
        .iter()
        .map(|n| (None, *n))
        .chain(conjuncts.iter().enumerate().map(|(i, n)| (Some(i), *n)));
    for (where_index, n) in atoms {
        let Some((l, r)) = atom(n, &column) else {
            continue;
        };
        let find = |classes: &Vec<Class<'_>>, m: &(String, String)| {
            classes.iter().position(|c| c.members.contains(m))
        };
        match (l, r) {
            (EcMember::Column(xa, xc), EcMember::Column(ya, yc)) => {
                let (x, y) = ((xa, xc), (ya, yc));
                if type_of(&x.0, &x.1)? != type_of(&y.0, &y.1)? {
                    return None;
                }
                match (find(&classes, &x), find(&classes, &y)) {
                    (Some(i), Some(j)) if i == j => {}
                    (Some(i), Some(j)) => {
                        let (lo, hi) = (i.min(j), i.max(j));
                        let merged = classes.remove(hi);
                        if merged.constant.is_some() && classes[lo].constant.is_some() {
                            return None;
                        }
                        classes[lo].constant = classes[lo].constant.or(merged.constant);
                        for m in merged.members {
                            if !classes[lo].members.contains(&m) {
                                classes[lo].members.push(m);
                            }
                        }
                    }
                    (Some(i), None) => classes[i].members.push(y),
                    (None, Some(j)) => classes[j].members.push(x),
                    (None, None) => classes.push(Class {
                        members: vec![x, y],
                        constant: None,
                    }),
                }
            }
            (EcMember::Column(xa, xc), EcMember::Const(k))
            | (EcMember::Const(k), EcMember::Column(xa, xc)) => {
                let x = (xa, xc);
                type_of(&x.0, &x.1)?;
                match find(&classes, &x) {
                    Some(i) if classes[i].constant.is_some() => return None,
                    Some(i) => classes[i].constant = Some(k),
                    None => classes.push(Class {
                        members: vec![x],
                        constant: Some(k),
                    }),
                }
            }
            _ => continue,
        }
        if let Some(i) = where_index {
            absorbed.push(i);
        }
    }
    if classes.is_empty() {
        return None;
    }
    if classes.iter().any(|c| {
        let t: Vec<Option<String>> = c.members.iter().map(|(a, col)| type_of(a, col)).collect();
        t.windows(2).any(|w| w[0] != w[1])
    }) {
        return None;
    }
    let mut plan = EcPlan {
        aliases: vec![a1.clone(), a2.clone()],
        ..EcPlan::default()
    };
    let mut consts = Vec::new();
    for class in &classes {
        if let Some(k) = class.constant {
            for (alias, col) in &class.members {
                let mut eq = pg_query::protobuf::AExpr {
                    kind: pg_query::protobuf::AExprKind::AexprOp as i32,
                    name: vec![pg_query::protobuf::Node {
                        node: Some(N::String(pg_query::protobuf::String { sval: "=".into() })),
                    }],
                    lexpr: Some(Box::new(pg_query::protobuf::Node {
                        node: Some(N::ColumnRef(pg_query::protobuf::ColumnRef {
                            fields: vec![pg_query::protobuf::Node {
                                node: Some(N::String(pg_query::protobuf::String {
                                    sval: col.clone(),
                                })),
                            }],
                            location: -1,
                        })),
                    })),
                    rexpr: Some(Box::new(k.clone())),
                    location: -1,
                };
                eq.location = -1;
                consts.push((
                    alias.clone(),
                    pg_query::protobuf::Node {
                        node: Some(N::AExpr(Box::new(eq))),
                    },
                ));
            }
            continue;
        }
        // Each side's own members, chained; the first on each side join.
        for alias in [a1, a2] {
            let mine: Vec<&(String, String)> =
                class.members.iter().filter(|(a, _)| a == alias).collect();
            for w in mine.windows(2) {
                plan.restrict
                    .push((alias.clone(), w[0].1.clone(), w[1].1.clone()));
            }
        }
        let first = |alias: &str| class.members.iter().find(|(a, _)| a == alias).cloned();
        if let (Some(x), Some(y)) = (first(a1), first(a2)) {
            plan.join_keys.push((x, y));
        }
    }
    Some((plan, absorbed, consts))
}

/// What a sublink in `j`'s ON may read for `pull_up_sublinks` to make a
/// semijoin of it, by the join's written kind
/// (`pull_up_sublinks_jointree_recurse`): either side of an inner join
/// (`None`), the nullable side alone of an outer one, and nothing of a FULL
/// join.
pub(crate) fn on_sublink_reach(j: &pg_query::protobuf::JoinExpr) -> Option<Vec<String>> {
    use pg_query::protobuf::JoinType;
    let side = |n: Option<&pg_query::protobuf::Node>| {
        let mut names = Vec::new();
        if let Some(n) = n {
            subtree_aliases(n, &mut names);
        }
        names
    };
    match JoinType::try_from(j.jointype) {
        Ok(JoinType::JoinInner) => None,
        Ok(JoinType::JoinLeft) => Some(side(j.rarg.as_deref())),
        Ok(JoinType::JoinRight) => Some(side(j.larg.as_deref())),
        _ => Some(Vec::new()),
    }
}

/// The aliases of the FROM items below `item`: tables and subqueries, through
/// its joins.
pub(crate) fn subtree_aliases(item: &pg_query::protobuf::Node, out: &mut Vec<String>) {
    match item.node.as_ref() {
        Some(N::RangeVar(r)) => out.push(
            r.alias
                .as_ref()
                .map(|a| a.aliasname.clone())
                .filter(|a| !a.is_empty())
                .unwrap_or_else(|| r.relname.clone()),
        ),
        Some(N::RangeSubselect(r)) => {
            if let Some(a) = &r.alias {
                out.push(a.aliasname.clone());
            }
        }
        Some(N::RangeFunction(r)) => {
            if let Some(a) = &r.alias {
                out.push(a.aliasname.clone());
            }
        }
        Some(N::JoinExpr(j)) => {
            out.extend(j.alias.as_ref().map(|a| a.aliasname.clone()));
            for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                subtree_aliases(side, out);
            }
        }
        _ => {}
    }
}

/// Each stored table below `item`, by alias, with its definition; `false`
/// when anything else is there.
fn stored_tables(
    item: &pg_query::protobuf::Node,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
    out: &mut Vec<(String, TableDef)>,
) -> bool {
    match item.node.as_ref() {
        // Column aliases (`t AS x(a, b)`) rename the table's columns.
        Some(N::RangeVar(r))
            if r.schemaname.is_empty()
                && r.alias.as_ref().is_none_or(|a| a.colnames.is_empty()) =>
        {
            let Some(def) = lookup(&r.relname) else {
                return false;
            };
            let alias = r
                .alias
                .as_ref()
                .map(|a| a.aliasname.clone())
                .filter(|a| !a.is_empty())
                .unwrap_or_else(|| r.relname.clone());
            out.push((alias, def));
            true
        }
        // An aliased JOIN's columns are its own, perhaps renamed: a bare
        // name is not looked up through it here.
        Some(N::JoinExpr(j)) if j.alias.is_some() => false,
        Some(N::JoinExpr(j)) => {
            j.larg
                .as_deref()
                .is_some_and(|l| stored_tables(l, lookup, out))
                && j.rarg
                    .as_deref()
                    .is_some_and(|r| stored_tables(r, lookup, out))
        }
        _ => false,
    }
}

/// The table aliases below `item` that no outer join makes nullable.
/// Every table alias below `item`.
fn table_aliases(item: &pg_query::protobuf::Node, out: &mut Vec<String>) {
    match item.node.as_ref() {
        Some(N::RangeVar(r)) => out.push(
            r.alias
                .as_ref()
                .map(|a| a.aliasname.clone())
                .filter(|a| !a.is_empty())
                .unwrap_or_else(|| r.relname.clone()),
        ),
        Some(N::JoinExpr(j)) => {
            // An aliased JOIN answers to its alias too (`where j.b is not
            // null` proves its rows non-NULL).
            out.extend(j.alias.as_ref().map(|a| a.aliasname.clone()));
            for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                table_aliases(side, out);
            }
        }
        _ => {}
    }
}

/// A LEFT join whose nullable side holds a `nonnullable` alias counts as
/// an inner one (`reduce_outer_joins`).
fn preserved_aliases(
    item: &pg_query::protobuf::Node,
    nullable: bool,
    nonnullable: &[String],
    out: &mut Vec<String>,
) {
    use pg_query::protobuf::JoinType;
    match item.node.as_ref() {
        Some(N::RangeVar(r)) if !nullable => out.push(
            r.alias
                .as_ref()
                .map(|a| a.aliasname.clone())
                .filter(|a| !a.is_empty())
                .unwrap_or_else(|| r.relname.clone()),
        ),
        // A WHERE conjunct cannot name a leaf an aliased JOIN hides.
        Some(N::JoinExpr(j)) if j.alias.is_some() => {}
        Some(N::JoinExpr(j)) => {
            let (l, r) = match JoinType::try_from(j.jointype) {
                Ok(JoinType::JoinInner) => (false, false),
                Ok(JoinType::JoinLeft) => {
                    let mut below = Vec::new();
                    if let Some(rarg) = j.rarg.as_deref() {
                        table_aliases(rarg, &mut below);
                    }
                    (false, !below.iter().any(|a| nonnullable.contains(a)))
                }
                // A RIGHT join's nullable side is its left, which the WHERE
                // can make non-null as it does a LEFT join's right.
                Ok(JoinType::JoinRight) => {
                    let mut below = Vec::new();
                    if let Some(larg) = j.larg.as_deref() {
                        table_aliases(larg, &mut below);
                    }
                    (!below.iter().any(|a| nonnullable.contains(a)), false)
                }
                // A FULL join's side stays nullable unless the WHERE proves
                // it non-null (`reduce_outer_joins` leaves a LEFT, RIGHT or
                // inner join, whose preserved sides those are).
                Ok(JoinType::JoinFull) => {
                    let proven = |side: Option<&pg_query::protobuf::Node>| {
                        let mut below = Vec::new();
                        if let Some(side) = side {
                            table_aliases(side, &mut below);
                        }
                        below.iter().any(|a| nonnullable.contains(a))
                    };
                    let (l_proven, r_proven) =
                        (proven(j.larg.as_deref()), proven(j.rarg.as_deref()));
                    (!l_proven, !r_proven)
                }
                _ => (true, true),
            };
            if let Some(larg) = j.larg.as_deref() {
                preserved_aliases(larg, nullable || l, nonnullable, out);
            }
            if let Some(rarg) = j.rarg.as_deref() {
                preserved_aliases(rarg, nullable || r, nonnullable, out);
            }
        }
        _ => {}
    }
}

fn split_and<'a>(n: &'a pg_query::protobuf::Node, out: &mut Vec<&'a pg_query::protobuf::Node>) {
    match n.node.as_ref() {
        Some(N::BoolExpr(b)) if b.boolop == pg_query::protobuf::BoolExprType::AndExpr as i32 => {
            for a in &b.args {
                split_and(a, out);
            }
        }
        _ => out.push(n),
    }
}

/// The one alias every column of `n` is qualified by, or belongs to
/// (`owner`, for an unqualified one), when `n` is a shape that may be
/// pushed.
fn single_alias(
    n: &pg_query::protobuf::Node,
    owner: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    match alias_of(n, owner, false) {
        Some((alias, false)) => Some(alias),
        _ => None,
    }
}

/// `single_alias`, also taking a conjunct that calls a volatile or stable
/// built-in or a user function over its one table: `(alias, true)` for one,
/// which must be MOVED into the leaf rather than copied -- PostgreSQL runs
/// a base relation's quals in its scan, once a row of that table (RP-019),
/// and a copy left in the outer WHERE would run it again per joined row.
fn movable_alias(
    n: &pg_query::protobuf::Node,
    owner: &dyn Fn(&str) -> Option<String>,
) -> Option<(String, bool)> {
    alias_of(n, owner, true)
}

fn alias_of(
    n: &pg_query::protobuf::Node,
    owner: &dyn Fn(&str) -> Option<String>,
    movable: bool,
) -> Option<(String, bool)> {
    fn walk(
        n: &pg_query::protobuf::Node,
        alias: &mut Option<String>,
        moved: &std::cell::Cell<bool>,
        owner: &dyn Fn(&str) -> Option<String>,
        movable: bool,
    ) -> bool {
        let mut rec = |x: &pg_query::protobuf::Node| walk(x, alias, moved, owner, movable);
        match n.node.as_ref() {
            Some(N::ColumnRef(c)) => {
                let parts: Option<Vec<&str>> = c
                    .fields
                    .iter()
                    .map(|f| match f.node.as_ref() {
                        Some(N::String(s)) => Some(s.sval.as_str()),
                        _ => None,
                    })
                    .collect();
                let qualifier = match parts.as_deref() {
                    Some([q, _]) => Some(q.to_string()),
                    Some([name]) => owner(name),
                    _ => None,
                };
                match qualifier {
                    Some(q) => match alias {
                        Some(a) => *a == q,
                        None => {
                            *alias = Some(q);
                            true
                        }
                    },
                    _ => false,
                }
            }
            Some(N::AConst(_)) | Some(N::ParamRef(_)) => true,
            // An InitPlan's output is a parameter, fixed before the scan
            // (RP-440); set only while EXPLAIN places its quals.
            Some(N::SubLink(s)) if crate::ruleutils::is_init_plan(s) => true,
            Some(N::TypeCast(t)) => t.arg.as_deref().is_some_and(&mut rec),
            // A COLLATE reads what its argument reads (RP-1971).
            Some(N::CollateClause(c)) => c.arg.as_deref().is_some_and(&mut rec),
            Some(N::AExpr(e)) => {
                e.lexpr.as_deref().is_none_or(&mut rec) && e.rexpr.as_deref().is_none_or(&mut rec)
            }
            Some(N::BoolExpr(b)) => b.args.iter().all(&mut rec),
            Some(N::NullTest(t)) => t.arg.as_deref().is_some_and(&mut rec),
            Some(N::BooleanTest(t)) => t.arg.as_deref().is_some_and(&mut rec),
            // A field of a composite (`(tobox(s.b)).w`, a FieldSelect) or
            // an array's subscript reads what its argument and its bounds
            // read (RP-1970).
            Some(N::AIndirection(ind)) => {
                ind.arg.as_deref().is_some_and(&mut rec)
                    && ind.indirection.iter().all(|i| match i.node.as_ref() {
                        Some(N::String(_)) => true,
                        Some(N::AIndices(x)) => {
                            x.lidx.as_deref().is_none_or(&mut rec)
                                && x.uidx.as_deref().is_none_or(&mut rec)
                        }
                        _ => false,
                    })
            }
            // COALESCE is immutable, as its arguments here are (RP-1432).
            Some(N::CoalesceExpr(c)) => c.args.iter().all(&mut rec),
            // So is a CASE, its tests, results and ELSE (RP-1946).
            Some(N::CaseExpr(c)) => {
                c.arg.as_deref().is_none_or(&mut rec)
                    && c.defresult.as_deref().is_none_or(&mut rec)
                    && c.args.iter().all(|w| match w.node.as_ref() {
                        Some(N::CaseWhen(cw)) => {
                            cw.expr.as_deref().is_some_and(&mut rec)
                                && cw.result.as_deref().is_some_and(&mut rec)
                        }
                        _ => false,
                    })
            }
            Some(N::List(l)) => l.items.iter().all(&mut rec),
            Some(N::AArrayExpr(a)) => a.elements.iter().all(&mut rec),
            // An IMMUTABLE built-in: the pushed copy and the one left in the
            // outer WHERE give the same answer, so evaluating it twice is
            // harmless. A volatile or stable one, or a user function (which
            // may shadow the built-in), is only MOVED (`movable_alias`). An
            // aggregate or window call, a set-returning one, and a correlated
            // subquery's call stay in the outer WHERE only.
            Some(N::FuncCall(f)) => {
                let plain = f.over.is_none()
                    && f.agg_filter.is_none()
                    && f.agg_order.is_empty()
                    && !f.agg_star
                    && !f.agg_distinct;
                let Some(name) = func_name(f).filter(|_| plain) else {
                    return false;
                };
                let user = crate::correlated::user_function_for(&name, &f.args);
                let immutable =
                    user.is_none() && crate::correlated::immutable_builtin(&name, f.args.len());
                if !immutable {
                    let callable = match &user {
                        Some(u) => !u.returns_set,
                        None => {
                            crate::funcsig::is_builtin_function_name(&name)
                                && !crate::funcsig::always_returns_set(&name)
                                && aggregate_func(&name, false).is_none()
                                && !crate::correlated::is_correlated_name(&name)
                        }
                    };
                    if !(movable && callable) {
                        return false;
                    }
                    moved.set(true);
                }
                f.args.iter().all(&mut rec)
            }
            _ => false,
        }
    }
    let mut alias = None;
    let moved = std::cell::Cell::new(false);
    walk(n, &mut alias, &moved, owner, movable)
        .then_some(alias)
        .flatten()
        .map(|a| (a, moved.get()))
}

/// `a.x` -> `x`, for a conjunct moved into `a`'s own `SELECT * FROM t`.
pub(crate) fn strip_qualifier(n: &mut pg_query::protobuf::Node) {
    let _ = walk_expr(n, &mut |x| {
        if let Some(N::ColumnRef(c)) = x.node.as_mut() {
            if c.fields.len() == 2 {
                c.fields.remove(0);
            }
        }
        Ok(())
    });
}

/// The conjuncts pushed to `alias`, AND-ed.
fn pushed_filter(alias: &str) -> Option<pg_query::protobuf::Node> {
    let mine: Vec<pg_query::protobuf::Node> = PUSHDOWN.with(|p| {
        p.borrow()
            .iter()
            .filter(|(a, _)| a == alias)
            .map(|(_, c)| c.clone())
            .collect()
    });
    match mine.len() {
        0 => None,
        1 => mine.into_iter().next(),
        _ => Some(pg_query::protobuf::Node {
            node: Some(N::BoolExpr(Box::new(pg_query::protobuf::BoolExpr {
                boolop: pg_query::protobuf::BoolExprType::AndExpr as i32,
                args: mine,
                location: -1,
                ..Default::default()
            }))),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `sql`'s WHERE.
    fn where_of(sql: &str) -> pg_query::protobuf::Node {
        let parsed = pg_query::parse(sql).unwrap();
        let Some(N::SelectStmt(s)) = parsed.protobuf.stmts[0]
            .stmt
            .as_ref()
            .and_then(|n| n.node.as_ref())
        else {
            panic!("a SELECT");
        };
        *s.where_clause.clone().unwrap()
    }

    /// `sql`'s SELECT, with its relations' schemas folded into their names
    /// as `schemas` folds them (`s1.t` -> relname `s1.t`, alias `t` added).
    fn folded_select(sql: &str) -> pg_query::protobuf::SelectStmt {
        let mut parsed = pg_query::parse(sql).unwrap().protobuf;
        let Some(N::SelectStmt(s)) = parsed.stmts[0].stmt.as_mut().and_then(|n| n.node.as_mut())
        else {
            panic!("a SELECT");
        };
        for f in &mut s.from_clause {
            walk_from(f);
        }
        (**s).clone()
    }

    fn walk_from(n: &mut pg_query::protobuf::Node) {
        match n.node.as_mut() {
            Some(N::RangeVar(r)) if !r.schemaname.is_empty() => {
                let schema = std::mem::take(&mut r.schemaname);
                if r.alias.is_none() {
                    r.alias = Some(pg_query::protobuf::Alias {
                        aliasname: r.relname.clone(),
                        colnames: Vec::new(),
                    });
                    r.relpersistence = "a".into();
                }
                r.relname = format!("{schema}.{}", r.relname);
            }
            Some(N::JoinExpr(j)) => {
                for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
                    .into_iter()
                    .flatten()
                {
                    walk_from(side);
                }
            }
            _ => {}
        }
    }

    /// RP-526: two unaliased items of one name are allowed when they are
    /// different relations, and only then.
    #[test]
    fn unaliased_relations_of_one_name_share_it() {
        let ok = folded_select("select 1 from s1.t join s2.t on true");
        assert_eq!(shared_names(&ok), vec!["t".to_string()]);
        assert!(check_namespace_conflicts(&ok).is_ok());
        for sql in [
            "select 1 from s1.t t join s2.t on true",
            "select 1 from s1.t join s1.t on true",
            "select 1 from s1.t, (select 1) t",
        ] {
            let s = folded_select(sql);
            assert!(shared_names(&s).is_empty(), "{sql}");
            assert!(
                matches!(
                    check_namespace_conflicts(&s),
                    Err(Error::Sqlstate("42712", _))
                ),
                "{sql}"
            );
        }
        // An aliased JOIN shows only its alias.
        let hidden = folded_select("select 1 from (s1.t join s2.u on true) j, s3.t");
        assert!(check_namespace_conflicts(&hidden).is_ok());
    }

    #[test]
    fn an_or_arm_joining_two_tables_is_a_join_clause() {
        // RP-1374: `clauselist_selectivity_or` takes an arm over two
        // tables as the join clause it would be alone; any other arm over
        // two tables leaves the OR unpriced.
        let arms = |w: &str| {
            let w = w.replace('.', "\u{1f}");
            or_restrictions(
                &where_of(&format!("select 1 from t where {w}")),
                &[],
                &|_| None,
                &[],
            )
        };
        assert_eq!(
            arms(r#""e.a" < "e2.a" or "e.a" + "e2.a" >= 3 or "e.a" <> "e2.a""#),
            vec![
                OrArm::Join(FilterKind::Inequality),
                OrArm::Join(FilterKind::Inequality),
                OrArm::Join(FilterKind::NotEqual(
                    "e\u{1f}a".to_string(),
                    "e2\u{1f}a".to_string()
                )),
            ]
        );
        for w in [
            r#""e.a" = "e2.a" or "e.a" < "e2.a""#,
            r#""e.a" < "e2.a" or random() * "e.a" < "e2.a""#,
            r#""e.a" < "e2.a" and "e.a" <> "e2.a""#,
        ] {
            assert!(arms(w).is_empty(), "{w}");
        }
    }

    #[test]
    fn a_between_is_its_comparisons() {
        // `transformAExprBetween`: two comparisons, four when SYMMETRIC
        // (RP-354).
        let ops = |w: &str| operator_count(&where_of(&format!("select 1 from t where {w}")));
        assert_eq!(ops("a between 1 and 2"), 2);
        assert_eq!(ops("a not between 1 and 2"), 2);
        assert_eq!(ops("a between symmetric 1 and 2"), 4);
        assert_eq!(ops("a <> b and a between 1 and 2"), 3);
    }

    #[test]
    fn a_folded_constant_operand_costs_nothing() {
        // `eval_const_expressions` folds `2 * 3` to `6` (RP-1391):
        // PostgreSQL 15.20 prices `e.b = e2.b and e.a + 2 * 3 < e2.a` as two
        // operators of join filter.
        let ops = |w: &str| operator_count(&where_of(&format!("select 1 from t where {w}")));
        assert_eq!(ops("a + 2 * 3 < b"), 2);
        assert_eq!(ops("a + (2 * 3 - 1) < b"), 2);
        assert_eq!(ops("a + 2 < b * 3"), 3);
        // Not folded: an overflow is PostgreSQL's planning-time error.
        assert_eq!(ops("a < 2147483647 + 1"), 2);
    }

    #[test]
    fn a_pattern_match_is_one_operator() {
        // `~~`, `!~~`, `~~*` and `!~~*` are each one `OpExpr` (RP-354).
        let ops = |w: &str| operator_count(&where_of(&format!("select 1 from t where {w}")));
        assert_eq!(ops("b like 'x%'"), 1);
        assert_eq!(ops("a <> b and b not ilike 'x%'"), 2);
    }

    #[test]
    fn an_in_list_is_its_operator_over_half_the_array() {
        // `cost_qual_eval` of a ScalarArrayOpExpr (RP-354); one element is
        // the plain operator.
        let ops = |w: &str| qual_operators(&where_of(&format!("select 1 from t where {w}")));
        assert_eq!(ops("a in (1, 2, 3)"), 1.5);
        assert_eq!(ops("a <> b and a not in (1, 2)"), 2.0);
        assert_eq!(ops("a in (7)"), 1.0);
        assert_eq!(ops("a in (1, 2) or a < 3"), 2.0);
        // Nine or more are hashed: one hash and one comparison a row, and
        // the table's build, a hash an element (NULLs too), at startup.
        let nine = "a in (1, 2, 3, 4, 5, 6, 7, 8, 9)";
        assert_eq!(ops(nine), 2.0);
        assert_eq!(ops(&format!("a <> b and {nine}")), 3.0);
        let startup =
            |w: &str| qual_startup_operators(&where_of(&format!("select 1 from t where {w}")));
        assert_eq!(startup(nine), 9.0);
        assert_eq!(startup("a not in (1, 2, 3, 4, 5, 6, 7, 8, 9, null)"), 10.0);
        assert_eq!(startup("a in (1, 2, 3, 4, 5, 6, 7, 8)"), 0.0);
    }

    #[test]
    fn only_operators_price_a_restriction() {
        let priced =
            |w: &str| priced_by_operator_count(&where_of(&format!("select 1 from t where {w}")));
        assert!(priced("a > 990"));
        assert!(priced("a between 1 and 2 or b = 'x'::text"));
        assert!(priced("a in (1, 2, 3)"));
        assert!(priced("a not in (1, null, 3::int)"));
        // Nine or more constants are hashed, priced with the table's
        // build; a list of columns is no constant array.
        assert!(priced("a in (1, 2, 3, 4, 5, 6, 7, 8, 9)"));
        assert!(!priced("a in (1, b)"));
        assert!(priced("b like 'x%'"));
        assert!(priced("b not ilike 'X%'::text"));
        assert!(!priced("b like 'x!%' escape '!'"));
        assert!(!priced("a::numeric > 1"));
        assert!(!priced("a is null"));
        assert!(!priced("abs(a) > 1"));
    }

    /// The WHERE `hoist_inner_on_conjuncts` leaves `sql` with, deparsed.
    fn hoisted_where(sql: &str) -> Option<String> {
        let parsed = pg_query::parse(sql).unwrap();
        let Some(N::SelectStmt(s)) = parsed.protobuf.stmts[0]
            .stmt
            .as_ref()
            .and_then(|n| n.node.as_ref())
        else {
            panic!("a SELECT");
        };
        let out = hoist_inner_on_conjuncts(s)?;
        let w = out.where_clause?;
        let mut template = pg_query::parse("select 1 where true").unwrap().protobuf;
        if let Some(N::SelectStmt(t)) = template.stmts[0]
            .stmt
            .as_mut()
            .and_then(|n| n.node.as_mut())
        {
            t.where_clause = Some(w);
        }
        let text = template.deparse().unwrap();
        Some(text.trim_start_matches("SELECT 1 WHERE ").to_string())
    }

    #[test]
    fn an_inner_joins_one_table_on_conjunct_joins_the_where() {
        // RP-391: `distribute_qual_to_rels` makes it the table's restriction.
        assert_eq!(
            hoisted_where("select * from s join e on s.a < e.a and s.a > 25").as_deref(),
            Some("s.a > 25")
        );
        assert_eq!(
            hoisted_where("select * from s join e on s.a < e.a and e.b = 'x' where s.c = 1")
                .as_deref(),
            Some("s.c = 1 AND e.b = 'x'")
        );
        // RP-392: every conjunct over one table leaves the join no ON.
        assert_eq!(
            hoisted_where("select * from s join e on s.a > 25 and e.a > 1").as_deref(),
            Some("s.a > 25 AND e.a > 1")
        );
        // Below an outer join the ON stays as written.
        assert_eq!(
            hoisted_where("select * from s left join e on s.a < e.a and s.a > 25"),
            None
        );
        // A subquery is not a one-table shape.
        assert_eq!(
            hoisted_where("select * from s join e on s.a < e.a and s.a in (select 1)"),
            None
        );
    }

    /// `sql` as `prepare_on_quals` leaves it, deparsed, or `None`.
    fn prepared(sql: &str) -> Option<String> {
        let mut parsed = pg_query::parse(sql).unwrap().protobuf;
        let Some(N::SelectStmt(s)) = parsed.stmts[0].stmt.as_mut().and_then(|n| n.node.as_mut())
        else {
            panic!("a SELECT");
        };
        **s = prepare_on_quals(s, &|_| None)?;
        Some(parsed.deparse().unwrap())
    }

    #[test]
    fn a_repeated_equality_is_dropped() {
        // RP-1314: in an inner join's ON, either way round.
        assert_eq!(
            prepared("select 1 from e join k on e.a = k.a and k.a = e.a").as_deref(),
            Some("SELECT 1 FROM e JOIN k ON e.a = k.a")
        );
        // RP-1417: in the WHERE, or an ON above.
        assert_eq!(
            prepared("select 1 from e join k on e.a = k.a where e.a = k.a").as_deref(),
            Some("SELECT 1 FROM e JOIN k ON e.a = k.a")
        );
        assert_eq!(
            prepared(
                "select 1 from e join k on e.a = k.a join f on f.a = k.a and k.a = e.a \
                 where f.a = k.a and e.b < k.b"
            )
            .as_deref(),
            Some("SELECT 1 FROM e JOIN k ON e.a = k.a JOIN f ON f.a = k.a WHERE e.b < k.b")
        );
        // RP-1630: an expression, wherever it is written.
        assert_eq!(
            prepared("select 1 from e join k on e.a = k.a + 1 and k.a + 1 = e.a").as_deref(),
            Some("SELECT 1 FROM e JOIN k ON e.a = (k.a + 1)")
        );
        assert_eq!(
            prepared("select 1 from e join k on e.a = k.a + 1 and e.a = k.a + 2"),
            None
        );
        assert_eq!(
            prepared("select 1 from e join k on e.a = k.a::int8 and e.a = k.a::int2"),
            None
        );
        // Each level below an outer join, but not its own ON.
        assert_eq!(
            prepared(
                "select 1 from e left join (k join f on k.a = f.a and k.a = f.a) \
                 on e.a = k.a and e.a = k.a"
            )
            .as_deref(),
            Some("SELECT 1 FROM e LEFT JOIN (k JOIN f ON k.a = f.a) ON e.a = k.a AND e.a = k.a")
        );
    }

    #[test]
    fn a_repeat_that_means_something_else_is_kept() {
        for sql in [
            // An outer join's ON makes no class, and proves nothing above.
            "select 1 from e left join k on e.a = k.a and e.a = k.a",
            "select 1 from e full join k on e.a = k.a and e.a = k.a",
            "select 1 from (e join k on e.a = k.a) full join f on true where e.a = k.a",
            // Out of view: a sibling item, the other side, an aliased join.
            "select 1 from e join k on e.a = k.a, f join g on e.a = k.a",
            "select 1 from (e join k on e.a = k.a) join (f join g on e.a = k.a) on true",
            "select 1 from (e join k on e.a = k.a) j join f on e.a = k.a",
            // A bare name, or one that is none of the join's.
            "select 1 from e join k on x = y join f on x = y",
            "select 1 from (f join k on e.a = k.a) join (select 7 as a) e on e.a = k.a",
            // One name for two tables is ambiguous above them.
            "select 1 from (s1.e join k on e.a = k.a) join s2.e on e.a = k.a",
            // `x IS NOT NULL` each time, and a range is no class.
            "select 1 from e join k on e.a = k.a and e.b = e.b and e.b = e.b and e.a < k.a \
             and e.a < k.a",
        ] {
            let parsed = pg_query::parse(sql).unwrap().protobuf;
            let Some(N::SelectStmt(s)) =
                parsed.stmts[0].stmt.as_ref().and_then(|n| n.node.as_ref())
            else {
                panic!("a SELECT");
            };
            assert_eq!(drop_redundant_equalities(s, &|_| None), None, "{sql}");
        }
    }

    #[test]
    fn a_bare_name_is_matched_as_the_column_it_names() {
        // RP-1638: `g (x, y)`, `k (a, b)`, `h (x)`.
        let lookup = |name: &str| {
            let cols: &[&str] = match name {
                "g" => &["x", "y"],
                "k" => &["a", "b"],
                "h" => &["x"],
                _ => return None,
            };
            Some(TableDef::new(
                name,
                cols.iter()
                    .map(|c| secantus_pgcatalog::Column::new(c, "int4", false))
                    .collect(),
            ))
        };
        let folds = |sql: &str| {
            let parsed = pg_query::parse(sql).unwrap().protobuf;
            let Some(N::SelectStmt(s)) =
                parsed.stmts[0].stmt.as_ref().and_then(|n| n.node.as_ref())
            else {
                panic!("a SELECT");
            };
            drop_redundant_equalities(s, &lookup).is_some()
        };
        assert!(folds("select 1 from g join k on g.x = k.a and x = k.a"));
        assert!(folds("select 1 from g join k on x = k.a where g.x = k.a"));
        assert!(folds("select 1 from g join k on g.x = k.a where k.a = x"));
        // Two tables have `x`: PostgreSQL's 42702 stays.
        assert!(!folds(
            "select 1 from g join k on g.x = k.a, h where x = k.a"
        ));
        // A CTE may shadow a table's name.
        assert!(!folds(
            "with g as (select 1 as z) select 1 from g join k on g.x = k.a and x = k.a"
        ));
        // An ON sees only its own join, where `x` is `h`'s alone.
        assert!(!folds(
            "select 1 from (h join k on x = k.a) join g on g.x = k.a"
        ));
    }

    #[test]
    fn an_equality_that_is_not_mergejoinable_is_kept() {
        let lookup = |name: &str| {
            matches!(name, "x1" | "x2").then(|| {
                TableDef::new(
                    name,
                    ["xid", "box", "int4"]
                        .map(|t| secantus_pgcatalog::Column::new(t, t, false))
                        .to_vec(),
                )
            })
        };
        let folds = |col: &str| {
            let sql = format!(
                "select 1 from x1 join x2 on x1.{col} = x2.{col} and x2.{col} = x1.{col} \
                 where x1.{col} = x2.{col}"
            );
            let parsed = pg_query::parse(&sql).unwrap().protobuf;
            let Some(N::SelectStmt(s)) =
                parsed.stmts[0].stmt.as_ref().and_then(|n| n.node.as_ref())
            else {
                panic!("a SELECT");
            };
            drop_redundant_equalities(s, &lookup).is_some()
        };
        assert!(!folds("xid"));
        assert!(!folds("box"));
        assert!(folds("int4"));
    }

    #[test]
    fn a_constant_true_on_conjunct_is_folded_away() {
        // RP-394: `eval_const_expressions` drops a TRUE argument of an AND.
        assert_eq!(
            prepared("select s.a, e.a from s join e on true and s.a > 29").as_deref(),
            Some("SELECT s.a, e.a FROM s CROSS JOIN e WHERE s.a > 29")
        );
        assert_eq!(
            prepared("select * from s join e on s.a < e.a and true").as_deref(),
            Some("SELECT * FROM s JOIN e ON s.a < e.a")
        );
        // An outer join's ON folds too; its other conjuncts stay in it.
        assert_eq!(
            prepared("select * from s left join e on true and s.a < e.a").as_deref(),
            Some("SELECT * FROM s LEFT JOIN e ON s.a < e.a")
        );
        // Neither false nor a constant expression is folded here.
        assert_eq!(prepared("select * from s left join e on false"), None);
        assert_eq!(
            prepared("select * from s join e on 1 = 1 and s.a < e.a"),
            None
        );
    }

    #[test]
    fn a_where_expression_equality_between_two_relations_joins_them() {
        // RP-1127: `deconstruct_jointree` makes an inner join's WHERE and
        // ON one list of quals, so the WHERE's equality is a join clause.
        assert_eq!(
            prepared("select * from e, e e2 where e.b = e2.b || 'x'").as_deref(),
            Some("SELECT * FROM e JOIN e e2 ON e.b = (e2.b || 'x')")
        );
        assert_eq!(
            prepared("select * from e cross join k where e.a + 1 = k.a and e.b > 'v'").as_deref(),
            Some("SELECT * FROM e JOIN k ON (e.a + 1) = k.a WHERE e.b > 'v'")
        );
        // Column equalities beside it join with it, after an ON's own.
        assert_eq!(
            prepared("select * from e join k on e.b = k.b where k.a = e.a::bigint and e.a = k.a")
                .as_deref(),
            Some("SELECT * FROM e JOIN k ON e.b = k.b AND k.a = e.a::bigint AND e.a = k.a")
        );
        // A join on columns alone, an equality within one relation, an
        // unqualified column, a function, or a third relation: unchanged.
        assert_eq!(prepared("select * from e, k where e.a = k.a"), None);
        assert_eq!(prepared("select * from e, k where e.a = e.a + 1"), None);
        assert_eq!(prepared("select * from e, k where a + 1 = k.a"), None);
        assert_eq!(prepared("select * from e, k where e.b = upper(k.b)"), None);
        assert_eq!(prepared("select * from e, k, s where e.a + 1 = k.a"), None);
        // Below an outer join, or over an aliased join, it stays.
        assert_eq!(
            prepared("select * from e left join k on e.a = k.a where e.a + 1 = k.a or k.a is null"),
            None
        );
        assert_eq!(prepared("select * from e e, e where e.a + 1 = e.a"), None);
    }

    /// RP-1237: the nullable side's columns an ON conjunct pushed to its
    /// scan is strict in -- a comparison's or an IN list's bare or cast
    /// operand, an IS NOT NULL's column -- and none for a conjunct that
    /// lets a NULL through.
    #[test]
    fn on_conjuncts_strict_in_their_columns() {
        let strict = |sql: &str| -> Vec<String> {
            let mut parsed = pg_query::parse(sql).unwrap().protobuf;
            let Some(N::SelectStmt(s)) =
                parsed.stmts[0].stmt.as_mut().and_then(|n| n.node.as_mut())
            else {
                panic!("a SELECT");
            };
            let (_, pushed) =
                nullable_side_on_conjuncts(s).unwrap_or_else(|| panic!("nothing pushed: {sql}"));
            pushed
                .iter()
                .flat_map(|(alias, _, c)| on_strict_columns(c, alias))
                .collect()
        };
        let on = |c: &str| format!("select * from s left join e on s.a = e.a and {c}");
        assert_eq!(strict(&on("e.b = 'v3'")), ["b"]);
        assert_eq!(strict(&on("'v3' < e.b")), ["b"]);
        assert_eq!(strict(&on("e.b::text <> 'v3'")), ["b"]);
        assert_eq!(strict(&on("e.b in ('v1', 'v2')")), ["b"]);
        assert_eq!(strict(&on("e.b is not null")), ["b"]);
        assert_eq!(strict(&on("e.a = e.c")), ["a", "c"]);
        assert!(strict(&on("e.b is null")).is_empty());
        assert!(strict(&on("e.b is distinct from 'v3'")).is_empty());
    }

    /// The ON conjuncts `nullable_side_on_conjuncts` takes from `sql`, as
    /// `alias: conjunct`, and the statement it leaves, deparsed.
    fn nullable_pushed(sql: &str) -> Option<(Vec<String>, String)> {
        let mut parsed = pg_query::parse(sql).unwrap().protobuf;
        let Some(N::SelectStmt(s)) = parsed.stmts[0].stmt.as_mut().and_then(|n| n.node.as_mut())
        else {
            panic!("a SELECT");
        };
        let (rewritten, pushed) = nullable_side_on_conjuncts(s)?;
        let mut template = pg_query::parse("select 1 where true").unwrap().protobuf;
        let texts = pushed
            .into_iter()
            .map(|(alias, _, c)| {
                if let Some(N::SelectStmt(t)) = template.stmts[0]
                    .stmt
                    .as_mut()
                    .and_then(|n| n.node.as_mut())
                {
                    t.where_clause = Some(Box::new(c));
                }
                let text = template.deparse().unwrap();
                format!("{alias}: {}", text.trim_start_matches("SELECT 1 WHERE "))
            })
            .collect();
        // A LEFT join left with no ON deparses as a CROSS JOIN would not:
        // give it `ON true` to print.
        let mut rewritten = rewritten;
        fn on_true(n: &mut pg_query::protobuf::Node) {
            if let Some(N::JoinExpr(j)) = n.node.as_mut() {
                for side in [j.larg.as_deref_mut(), j.rarg.as_deref_mut()]
                    .into_iter()
                    .flatten()
                {
                    on_true(side);
                }
                if j.quals.is_none() && j.jointype != pg_query::protobuf::JoinType::JoinInner as i32
                {
                    j.quals = Some(Box::new(pg_query::protobuf::Node {
                        node: Some(N::AConst(pg_query::protobuf::AConst {
                            val: Some(pg_query::protobuf::a_const::Val::Boolval(
                                pg_query::protobuf::Boolean { boolval: true },
                            )),
                            ..Default::default()
                        })),
                    }));
                }
            }
        }
        for item in &mut rewritten.from_clause {
            on_true(item);
        }
        **s = rewritten;
        Some((texts, parsed.deparse().unwrap()))
    }

    #[test]
    fn an_outer_joins_nullable_side_on_conjunct_filters_its_scan() {
        // RP-395: `distribute_qual_to_rels` runs it below the join.
        let (pushed, rest) =
            nullable_pushed("select * from s left join e on s.a * 40 > e.a and e.b = 'v3'")
                .unwrap();
        assert_eq!(pushed, vec!["e: e.b = 'v3'"]);
        assert_eq!(rest, "SELECT * FROM s LEFT JOIN e ON (s.a * 40) > e.a");
        // Every conjunct over the nullable side leaves the join no ON.
        let (pushed, rest) = nullable_pushed("select * from s left join e on e.b = 'v3'").unwrap();
        assert_eq!(pushed, vec!["e: e.b = 'v3'"]);
        assert_eq!(rest, "SELECT * FROM s LEFT JOIN e ON true");
        // A RIGHT join's nullable side is its left; an alias names it.
        let (pushed, _) =
            nullable_pushed("select * from x e right join s on s.a = e.a and e.c > 1").unwrap();
        assert_eq!(pushed, vec!["e: e.c > 1"]);
        // A nested LEFT join's nullable leaf is taken too.
        let (pushed, _) = nullable_pushed(
            "select * from s left join e on s.a = e.a left join k on k.a = e.a and k.b = 'x'",
        )
        .unwrap();
        assert_eq!(pushed, vec!["k: k.b = 'x'"]);
        // A conjunct over the preserved side does not remove preserved rows,
        // and a FULL join null-extends both: those stay in the ON.
        assert_eq!(
            nullable_pushed("select * from s left join e on s.a < e.a and s.a > 5"),
            None
        );
        assert_eq!(
            nullable_pushed("select * from s full join e on s.a = e.a and e.b = 'v3'"),
            None
        );
        // RP-397: through an inner join on the nullable side, to its table.
        let (pushed, rest) =
            nullable_pushed("select * from s left join (e join k on e.a = k.a) on k.b = 'x'")
                .unwrap();
        assert_eq!(pushed, vec!["k: k.b = 'x'"]);
        assert_eq!(
            rest,
            "SELECT * FROM s LEFT JOIN (e JOIN k ON e.a = k.a) ON true"
        );
        // RP-393: that inner join's own one-table ON conjunct, too; one
        // whose ON is left empty is a cross join (RP-391's terms, RP-1596),
        // as PostgreSQL 15.20 runs `e left join (k join e e2 on e2.a >
        // 998) on true`, the Filter on `e2`'s scan.
        let (pushed, _) = nullable_pushed(
            "select * from s left join (e join k on e.a = k.a and e.a > 9) on true",
        )
        .unwrap();
        assert_eq!(pushed, vec!["e: e.a > 9"]);
        let (pushed, rest) =
            nullable_pushed("select * from s left join (e join k on e.a > 9) on true").unwrap();
        assert_eq!(pushed, vec!["e: e.a > 9"]);
        assert_eq!(rest, "SELECT * FROM s LEFT JOIN (e CROSS JOIN k) ON true");
        // Not through a lower outer join's nullable side.
        assert_eq!(
            nullable_pushed("select * from s left join (e left join k on e.a = k.a) on k.b = 'x'"),
            None
        );
        // Not modelled: a nullable side with renamed columns, an
        // unqualified column, a subquery, a volatile call.
        assert_eq!(
            nullable_pushed("select * from s left join e as e(x, y) on e.y = 'v3'"),
            None
        );
        assert_eq!(
            nullable_pushed("select * from s left join e on s.a = e.a and b = 'v3'"),
            None
        );
        assert_eq!(
            nullable_pushed("select * from s left join e on e.a in (select 1)"),
            None
        );
        assert_eq!(
            nullable_pushed("select * from s left join e on e.a > random()"),
            None
        );
    }

    /// The names `sql` may read as a whole row (RP-470).
    fn whole_rows(sql: &str) -> Vec<String> {
        let parsed = pg_query::parse(sql).unwrap();
        let stmt = parsed.protobuf.stmts[0].stmt.as_ref().unwrap();
        let Some(N::SelectStmt(s)) = stmt.node.as_ref() else {
            panic!("not a SELECT: {sql}");
        };
        whole_row_names(s)
    }

    #[test]
    fn a_whole_row_reference_is_found_wherever_the_join_rewrites_one() {
        // A select-list `t.*` is t's columns, not its row; one inside an
        // expression, or a bare name, may be the row.
        assert_eq!(
            whole_rows("select a.*, b.v, b from a join b on a.id = b.id"),
            ["b"]
        );
        assert_eq!(
            whole_rows("select (a).v, b.*::text from a, b where c is null order by d"),
            ["a", "b", "c", "d"]
        );
        // Under a field selection, and in an ON clause.
        assert_eq!(
            whole_rows("select 1 from a join b on (a.*).v = 1 and b = row(1)"),
            ["a", "b"]
        );
    }

    /// `sql` with the bare name `b` bound as a LATERAL subquery's left
    /// column (RP-478), deparsed.
    fn bound_b(sql: &str) -> String {
        let parsed = pg_query::parse(sql).unwrap();
        let stmt = parsed.protobuf.stmts[0].stmt.as_ref().unwrap();
        let Some(N::SelectStmt(s)) = stmt.node.as_ref() else {
            panic!("not a SELECT: {sql}");
        };
        let lookup = |name: &str| -> Option<TableDef> {
            let cols = match name {
                "fs" => vec![
                    Column::new("a", "int4", false),
                    Column::new("c", "text", false),
                ],
                "fb" => vec![Column::new("b", "text", false)],
                _ => return None,
            };
            Some(TableDef::new(name, cols))
        };
        let mut s = (**s).clone();
        BareName {
            name: "b",
            unread_has_it: true,
            bound: &|location| bound_left_ref(1, location, &("text".into(), -1)),
            lookup: &lookup,
            params: &[],
        }
        .bind(&mut s);
        pg_query::protobuf::Node {
            node: Some(N::SelectStmt(Box::new(s))),
        }
        .deparse()
        .unwrap()
    }

    #[test]
    fn a_lateral_bare_name_is_bound_where_no_nearer_level_has_it() {
        // RP-478: `colNameToVar` searches innermost first, so a level whose
        // FROM has `b` (a table's column, a derived table's output, an
        // alias's rename) keeps it, in itself and every level inside it.
        assert_eq!(
            bound_b("select b || c from fs"),
            "SELECT $1::text || c FROM fs"
        );
        assert_eq!(bound_b("select b from fb"), "SELECT b FROM fb");
        assert_eq!(
            bound_b("select (select b from fb), (select b), b from fs"),
            "SELECT (SELECT b FROM fb), (SELECT $1::text), $1::text FROM fs"
        );
        assert_eq!(
            bound_b("select (select b) from fb"),
            "SELECT (SELECT b) FROM fb"
        );
        assert_eq!(
            bound_b("select b from (select 1 as b) d"),
            "SELECT b FROM (SELECT 1 AS b) d"
        );
        assert_eq!(bound_b("select b from fs t(b)"), "SELECT b FROM fs t(b)");
        assert_eq!(
            bound_b("select c from fs where b = 'x' union all select b from fb"),
            "SELECT c FROM fs WHERE $1::text = 'x' UNION ALL SELECT b FROM fb"
        );
    }

    /// The aliases each WHERE conjunct of `sql` is pushed to.
    fn pushed_to(sql: &str) -> Vec<String> {
        let parsed = pg_query::parse(sql).unwrap();
        let stmt = parsed.protobuf.stmts[0].stmt.as_ref().unwrap();
        let Some(N::SelectStmt(s)) = stmt.node.as_ref() else {
            panic!("not a SELECT: {sql}");
        };
        let lookup = |name: &str| -> Option<TableDef> {
            let cols = match name {
                "a" => vec![
                    Column::new("id", "int4", true),
                    Column::new("v", "int4", false),
                ],
                "b" => vec![
                    Column::new("id", "int4", false),
                    Column::new("a_id", "int4", false),
                    Column::new("w", "text", false),
                ],
                _ => return None,
            };
            Some(TableDef::new(name, cols))
        };
        let (pushed, _, _, _, _) = pushdown_filters(s, &lookup);
        pushed.into_iter().map(|(alias, _)| alias).collect()
    }

    #[test]
    fn an_immutable_builtin_call_is_pushed_to_its_leaf() {
        // RP-019: a conjunct calling an IMMUTABLE built-in reads one alias,
        // so its leaf applies it (and can reach an index for it).
        assert_eq!(
            pushed_to("select 1 from a join b on b.a_id = a.id where lower(b.w) = 'w1'"),
            vec!["b"]
        );
        assert_eq!(
            pushed_to("select 1 from a join b on b.a_id = a.id where abs(a.v - 3) = 1"),
            vec!["a"]
        );
        // Unqualified, but only `b` has `w`.
        assert_eq!(
            pushed_to("select 1 from a join b on b.a_id = a.id where upper(w) like 'W1%'"),
            vec!["b"]
        );
    }

    #[test]
    fn a_right_joins_left_side_is_nullable_until_the_where_says_otherwise() {
        // `reduce_outer_joins`: a strict condition on a RIGHT join's left
        // side makes the join inner, and that side's scan applies it; the
        // preserved side's conjuncts are pushed either way.
        assert_eq!(
            pushed_to("select 1 from a right join b on b.a_id = a.id where a.v > 3"),
            vec!["a"]
        );
        assert_eq!(
            pushed_to("select 1 from a right join b on b.a_id = a.id where b.w = 'x'"),
            vec!["b"]
        );
        assert!(
            pushed_to("select 1 from a right join b on b.a_id = a.id where a.v is null").is_empty()
        );
    }

    /// The keys the join `sql`'s WHERE fixes (`JoinRows::where_const_keys`).
    fn const_keys(cond: &str) -> Vec<String> {
        let sql = format!("select 1 from a join b on b.a_id = a.id where {cond}");
        let parsed = pg_query::parse(&sql).unwrap();
        let stmt = parsed.protobuf.stmts[0].stmt.as_ref().unwrap();
        let Some(N::SelectStmt(s)) = stmt.node.as_ref() else {
            panic!("not a SELECT: {sql}");
        };
        let lookup = |name: &str| -> Option<TableDef> {
            let cols = match name {
                "a" => vec![
                    Column::new("id", "int4", true),
                    Column::new("v", "int4", false),
                ],
                "b" => vec![
                    Column::new("a_id", "int4", false),
                    Column::new("w", "text", false),
                ],
                _ => return None,
            };
            Some(TableDef::new(name, cols))
        };
        let out = plan_join_source(s, &lookup, &[]).unwrap();
        let Some(N::RangeVar(r)) = out.from_clause[0].node.as_ref() else {
            panic!("no join source: {sql}");
        };
        let source = planned_join(&r.relname).unwrap();
        let Statement::JoinRows(j) = source.plan.as_ref() else {
            panic!("no join source: {sql}");
        };
        j.where_const_keys.clone()
    }

    #[test]
    fn only_an_integer_equality_conjunct_fixes_a_key() {
        // RP-028: PostgreSQL 15.20 leaves `v` out of the Sort Key of each.
        for cond in [
            "a.v = 2",
            "2 = a.v",
            "a.v = 2::bigint",
            "a.v = '2'",
            "a.v = 1 + 1",
            "a.v in (2)",
            "not (a.v <> 2)",
            "b.w = 'x' and a.v = 2",
        ] {
            assert_eq!(const_keys(cond), vec![join_key("a", "v")], "{cond}");
        }
        // And keeps it in each of these.
        for cond in [
            "a.v = 2.0",
            "a.v = 2::numeric",
            "a.v in (2, 3)",
            "a.v = any ('{2}')",
            "a.v is not distinct from 2",
            "a.v = 2 or a.v = 3",
            "a.v >= 2 and a.v <= 2",
        ] {
            assert!(const_keys(cond).is_empty(), "{cond}");
        }
    }

    /// The positions among the WHERE's conjuncts of those MOVED to a leaf.
    fn moved_in(sql: &str) -> Vec<usize> {
        let parsed = pg_query::parse(sql).unwrap();
        let stmt = parsed.protobuf.stmts[0].stmt.as_ref().unwrap();
        let Some(N::SelectStmt(s)) = stmt.node.as_ref() else {
            panic!("not a SELECT: {sql}");
        };
        let lookup = |name: &str| -> Option<TableDef> {
            let cols = match name {
                "a" => vec![
                    Column::new("id", "int4", true),
                    Column::new("v", "int4", false),
                ],
                "b" => vec![
                    Column::new("id", "int4", false),
                    Column::new("a_id", "int4", false),
                ],
                _ => return None,
            };
            Some(TableDef::new(name, cols))
        };
        pushdown_filters(s, &lookup).4
    }

    #[test]
    fn a_statement_leaves_no_planned_join_behind() {
        let lookup = |name: &str| {
            let column = Column::new("id", "int4", true);
            matches!(name, "a" | "b").then(|| TableDef::new(name, vec![column]))
        };
        let joined = "select a.id from a join b on a.id = b.id";
        // A statement planned inside another's planning keeps the outer's.
        let run = |_: &Statement| {
            let before = planned_joins_len();
            crate::plan(joined, &lookup)?;
            assert_eq!(planned_joins_len(), before);
            Ok(vec![vec![Bson::Int32(1)]])
        };
        for sql in [
            joined.to_string(),
            format!("select id from ({joined}) q where id = 1"),
            format!("select a.id, (select b.id from b) from a join ({joined}) j on j.id = a.id"),
            "select a.nothing from a join b on a.id = b.id".into(),
        ] {
            let refused = sql.contains("nothing");
            let planned = crate::plan_with_subqueries(&sql, &lookup, &[], &run);
            assert_eq!(planned.is_err(), refused, "{sql}: {planned:?}");
            assert_eq!(planned_joins_len(), 0, "{sql}");
            let _ = crate::plan(&sql, &lookup);
            assert_eq!(planned_joins_len(), 0, "{sql}");
        }
    }

    #[test]
    fn a_call_that_may_not_be_immutable_is_moved_not_copied() {
        // Volatile: it runs in a's scan, once a row of a (RP-019), and
        // leaves the outer WHERE, where it would run again per joined row.
        let volatile = "select 1 from a join b on b.a_id = a.id where random() < a.v";
        assert_eq!(pushed_to(volatile), vec!["a"]);
        assert_eq!(moved_in(volatile), vec![0]);
        // Stable, not immutable: moved too.
        let stable = "select 1 from a join b on b.a_id = a.id \
                      where b.id > 0 and a.v < extract(day from now())";
        assert_eq!(pushed_to(stable), vec!["b", "a"]);
        assert_eq!(moved_in(stable), vec![1]);
        // Only into a leaf that takes a filter: a renamed table does not.
        assert!(
            pushed_to("select 1 from a x(i, w) join b on b.a_id = x.i where random() < x.w")
                .is_empty()
        );
        // An aggregate cannot appear in a WHERE, and is never pushed.
        assert!(
            pushed_to("select 1 from a join b on b.a_id = a.id where a.v = count(*)").is_empty()
        );
        // A call over two aliases is a join clause, not a leaf filter.
        assert!(
            pushed_to("select 1 from a join b on b.a_id = a.id where abs(a.v - b.id) = 1")
                .is_empty()
        );
        // The nullable side of a LEFT join keeps its filter above the join.
        assert!(
            pushed_to("select 1 from a left join b on b.a_id = a.id where lower(b.w) is null")
                .is_empty()
        );
    }
}
