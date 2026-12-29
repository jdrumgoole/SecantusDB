//! `EXPLAIN`: the SHAPE of a statement's plan, in PostgreSQL's layout.
//!
//! The node TYPES and their nesting are real -- a scan is an `Index Scan`
//! exactly when the storage planner would use the index. A node's costs,
//! rows and width are PostgreSQL's estimate where the cost model prices
//! that node (a single relation's Seq Scan, `scan_estimate.rs`, RP-314; a
//! select with no FROM, a `Result`, RP-325 and RP-340; an INSERT,
//! UPDATE or DELETE, RP-331; a Nested Loop of two Seq Scans with its
//! Materialize, RP-329; an inner Hash Join of two Seq Scans and its Hash,
//! RP-330);
//! every other node still prints zeros, each kind its own backlog item.

use bson::Document;
use secantus_pgplan::joins::{JoinKind, JoinNode};
use secantus_pgplan::{ExplainOptions, Statement};

/// The row identity a DML join's plan carries (RP-435): every relation's
/// scan emits its `ctid` (6 bytes) for the ModifyTable, and every node above
/// it passes each one up (`add_row_identity_columns`, `build_joinrel_tlist`).
/// A Bitmap Index Scan returns a bitmap, no tuple, and keeps its width 0.
/// Returns the relations under `node`.
pub(crate) fn add_row_identity(node: &mut PlanNode) -> i64 {
    if node.name.starts_with("Bitmap Index Scan")
        || node.name == "BitmapOr"
        || node.name == "BitmapAnd"
    {
        return 0;
    }
    let mut relations: i64 = node.children.iter_mut().map(add_row_identity).sum();
    if node.children.is_empty() || node.name.starts_with("Bitmap Heap Scan") {
        relations += 1;
    }
    if let Some(e) = node.estimate.as_mut() {
        e.3 += 6 * relations;
    }
    relations
}

/// One plan node: its header, its detail lines, its children.
#[derive(Clone)]
pub(crate) struct PlanNode {
    pub name: String,
    /// `(label, value)`: `Sort Key: id`, `Group Key: g`, `Index Name: ...`.
    pub details: Vec<(String, String)>,
    pub children: Vec<PlanNode>,
    /// JSON-only facts (`Relation Name`, `Index Name`).
    pub props: Vec<(String, String)>,
    /// The planner's `(startup, total, rows, width)`; `None` prints zeros.
    pub estimate: Option<crate::scan_estimate::Estimate>,
    /// A join whose inner side can match each outer row at most once
    /// (`Join.inner_unique`, `innerrel_is_unique`), which the structured
    /// formats print as `Inner Unique` (RP-353).
    pub inner_unique: bool,
    /// For a join whose inner side is one table's scan: that table and
    /// the columns its join clauses and constant equalities fix, which
    /// [`resolve_inner_unique`] checks against the table's unique indexes.
    pub unique_probe: Option<(String, Vec<String>)>,
    /// The same two facts for the join's OUTER side, as written (RP-1030):
    /// where the cost model hashes that side instead ([`price_hash_join`]'s
    /// swap, a merge join reading it inner), it is the inner relation
    /// `innerrel_is_unique` checks, and [`PlanNode::swap_unique_sides`]
    /// moves them over.
    pub outer_unique: bool,
    pub outer_unique_probe: Option<(String, Vec<String>)>,
    /// A hash join whose sides the cost model swapped (RP-359): its
    /// `Hash Cond` is written outer side first, as `create_hashjoin_plan`
    /// commutes the clause to `outer = inner`.
    pub commute_cond: bool,
    /// A join whose clause an equivalence class with a constant replaced
    /// (RP-363): the ON's condition is not printed on it.
    pub skip_cond: bool,
    /// With `skip_cond`, a class-constant join's Nested Loop (RP-1573):
    /// its ON's conjuncts beside the equalities are still its `Join
    /// Filter`; only the equalities the classes replaced are not printed.
    pub skip_cond_keeps_filter: bool,
    /// A scan a class filters by its constant too (RP-363): `(own key
    /// column, (alias, key column) whose WHERE fixed the other key)`. Its
    /// `Filter` takes the other scan's constant, over this column. One for
    /// each class that adds it one (RP-1320).
    pub implied_filters: Vec<ImpliedFilter>,
    /// An index scan of a partial index: its predicate's conjuncts, which
    /// the WHERE's clauses equal to one are not checked against
    /// (`ScanIndex::predicate`, RP-1412).
    pub index_predicate: Vec<String>,
    /// Its columns whose every clause the predicate implies through an
    /// operator (`ScanIndex::implied`, RP-1949).
    pub index_implied: Vec<String>,
    /// A LEFT or anti join's clause whose outer key the WHERE fixes, which
    /// orders the clauses the join prints (RP-1495).
    pub fixed_clause: Option<FixedClause>,
    /// A nested loop redrawn from its hash join under a LIMIT (RP-1375):
    /// `Some(true)` where its Join Filter lists the ON's other conjuncts
    /// before its equalities -- `build_joinrel_restrictlist` takes the
    /// relations' `joininfo` before `generate_join_implied_equalities`,
    /// and an outer join's clause is distributed again after
    /// `reconsider_outer_join_clauses` -- and `Some(false)` where
    /// `order_qual_clauses` puts the cheaper equalities first.
    pub filters_first: Option<bool>,
    /// Under ANALYZE, an index-only scan's `Heap Fetches`
    /// (`ioss_HeapFetches`), printed after its quals (RP-360).
    pub heap_fetches: Option<usize>,
    /// A nested loop's inner index scan parameterized by the outer row
    /// (RP-354): `(alias, column)` whose comparison with the outer side
    /// is its `Index Cond`, taken from the join's filter.
    pub param_cond: Option<(String, String)>,
    /// That scan is under a join on the loop's inner side (RP-978), not
    /// the inner side itself: the loop above its joins holds the clause.
    pub param_above: bool,
    /// Under ANALYZE, a Bitmap Heap Scan's pages and recheck count
    /// (RP-383, RP-384).
    pub heap_blocks: Option<HeapBlocks>,
    /// Under ANALYZE, a child node's own `actual rows` (a Bitmap Index
    /// Scan's index tuples, RP-383); a child without one prints none.
    pub actual_rows: Option<usize>,
    /// Under ANALYZE, an index scan's `Rows Removed by Filter` (its
    /// `nfiltered1`): the rows its Index Cond fetched that its Filter
    /// rejected (RP-384).
    pub removed_by_filter: Option<usize>,
    /// Under ANALYZE, how many times a child ran (`nloops`), where it is
    /// not once: a nested loop's inner side, rescanned per outer row
    /// (RP-386). Its `actual_rows` is then the per-loop average.
    pub actual_loops: Option<usize>,
    /// Under ANALYZE, a join's `Rows Removed by Join Filter` (its
    /// `nfiltered1`): the pairs its Join Filter rejected (RP-386).
    pub join_filter_removed: Option<usize>,
    /// Under ANALYZE, a Hash node's table as `show_hash_info` prints it
    /// (RP-386).
    pub hash_info: Option<HashInfo>,
    /// Under ANALYZE, a Sort's in-memory quicksort as `show_sort_info`
    /// prints it: the bytes it held, `maxSpace` (RP-1033).
    pub sort_space: Option<usize>,
    /// The Sort finished as a bounded heap under a LIMIT: `show_sort_info`
    /// names its method `top-N heapsort`, not `quicksort` (RP-1296).
    pub sort_top_n: bool,
    /// A Memoize node's cache (RP-916): what its rows hold, and under
    /// ANALYZE what `show_memoize_info` prints.
    pub memo: Option<MemoInfo>,
    /// The InitPlans this node runs first (RP-440), each labelled by
    /// its `subplan_name`, printed after the node's details and before
    /// its children.
    pub init_plans: Vec<PlanNode>,
    /// A sub-plan's label: `InitPlan 1 (returns $0)`.
    pub subplan_name: Option<String>,
    /// The node runs as a parallel-aware part of a partial plan (RP-1706):
    /// the text format prefixes its name with `Parallel `, the structured
    /// ones set `Parallel Aware`.
    pub parallel_aware: bool,
    /// The plan runs under a Gather of this many workers, at this
    /// estimate (RP-1706), which [`draw_gather`] puts over it once every
    /// pass that reads the join at the top has run.
    pub gather: Option<(u32, crate::scan_estimate::Estimate)>,
    /// A `CTE Scan`'s CTE (`CteScan::id`), whose plan's rows it is priced
    /// from (RP-1330).
    pub cte_id: Option<u64>,
}

/// A Bitmap Heap Scan under ANALYZE: its `exact_pages` and `lossy_pages`
/// (`show_tidbitmap_info`), and its `Rows Removed by Index Recheck` (its
/// `nfiltered2`): the tuples of its lossy pages its Recheck Cond rejected
/// (RP-384).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HeapBlocks {
    pub exact: usize,
    pub lossy: usize,
    pub recheck_removed: usize,
}

impl HeapBlocks {
    /// The text format's line, absent when the scan read no page.
    fn text(&self) -> Option<String> {
        if self.exact == 0 && self.lossy == 0 {
            return None;
        }
        let mut line = String::from("Heap Blocks:");
        if self.exact > 0 {
            line.push_str(&format!(" exact={}", self.exact));
        }
        if self.lossy > 0 {
            line.push_str(&format!(" lossy={}", self.lossy));
        }
        Some(line)
    }
}

/// A Memoize node: the stored fields of each row its subplan returns, and
/// under ANALYZE the cache's counts (`MemoizeInstrumentation`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoInfo {
    pub read: Vec<String>,
    pub stats: Option<MemoStats>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoStats {
    pub hits: usize,
    pub misses: usize,
    pub evictions: usize,
    pub overflows: usize,
    /// `mem_peak`, in bytes.
    pub peak_bytes: usize,
}

impl MemoStats {
    /// `mem_peak` in kB, rounded up.
    pub(crate) fn peak_kb(&self) -> usize {
        self.peak_bytes.div_ceil(1024)
    }

    /// `show_memoize_info`'s text line.
    pub(crate) fn text(&self) -> String {
        format!(
            "Hits: {}  Misses: {}  Evictions: {}  Overflows: {}  Memory Usage: {}kB",
            self.hits,
            self.misses,
            self.evictions,
            self.overflows,
            self.peak_kb()
        )
    }
}

/// A hash join's hash table after it was built (`HashInstrumentation`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HashInfo {
    pub buckets: usize,
    pub original_buckets: usize,
    pub batches: usize,
    pub original_batches: usize,
    /// `spacePeak`, in bytes.
    pub peak_bytes: usize,
}

impl HashInfo {
    /// `spacePeak` in kB, rounded up (`BYTES_TO_KILOBYTES`).
    pub(crate) fn peak_kb(&self) -> usize {
        self.peak_bytes.div_ceil(1024)
    }

    /// `show_hash_info`'s text line.
    pub(crate) fn text(&self) -> String {
        let kb = self.peak_kb();
        if self.batches != self.original_batches {
            format!(
                "Buckets: {} (originally {})  Batches: {} (originally {})  Memory Usage: {kb}kB",
                self.buckets, self.original_buckets, self.batches, self.original_batches
            )
        } else if self.buckets != self.original_buckets {
            format!(
                "Buckets: {} (originally {})  Batches: {}  Memory Usage: {kb}kB",
                self.buckets, self.original_buckets, self.batches
            )
        } else {
            format!(
                "Buckets: {}  Batches: {}  Memory Usage: {kb}kB",
                self.buckets, self.batches
            )
        }
    }
}

impl PlanNode {
    /// The join's inner side became its outer one and the other way round
    /// (RP-1030): the uniqueness `innerrel_is_unique` reads is now the
    /// other side's, resolved or still waiting on its probe.
    pub(crate) fn swap_unique_sides(&mut self) {
        std::mem::swap(&mut self.inner_unique, &mut self.outer_unique);
        std::mem::swap(&mut self.unique_probe, &mut self.outer_unique_probe);
    }

    /// Neither side is proven unique: the join lost its clauses, or is an
    /// anti join, whose `inner_unique` `add_paths_to_joinrel` leaves
    /// unproven.
    pub(crate) fn clear_unique(&mut self) {
        self.inner_unique = false;
        self.unique_probe = None;
        self.outer_unique = false;
        self.outer_unique_probe = None;
    }

    pub(crate) fn new(name: impl Into<String>) -> Self {
        PlanNode {
            name: name.into(),
            details: Vec::new(),
            children: Vec::new(),
            props: Vec::new(),
            estimate: None,
            inner_unique: false,
            unique_probe: None,
            outer_unique: false,
            outer_unique_probe: None,
            commute_cond: false,
            heap_fetches: None,
            heap_blocks: None,
            actual_rows: None,
            removed_by_filter: None,
            actual_loops: None,
            join_filter_removed: None,
            hash_info: None,
            sort_space: None,
            sort_top_n: false,
            memo: None,
            skip_cond: false,
            skip_cond_keeps_filter: false,
            implied_filters: Vec::new(),
            index_predicate: Vec::new(),
            index_implied: Vec::new(),
            fixed_clause: None,
            filters_first: None,
            param_cond: None,
            param_above: false,
            init_plans: Vec::new(),
            subplan_name: None,
            cte_id: None,
            parallel_aware: false,
            gather: None,
        }
    }

    pub(crate) fn over(name: impl Into<String>, child: PlanNode) -> Self {
        let mut n = PlanNode::new(name);
        n.children.push(child);
        n
    }
}

/// How a statement's scans will run.
pub(crate) trait ChooseScan {
    /// The index a scan of `table` by `filter` reads.
    fn index(&self, table: &str, filter: &Document) -> Option<String>;

    /// The scan that gives a nested SELECT's rows in its ORDER BY's order,
    /// in place of a Sort over `scan`.
    fn ordered(&self, _: &secantus_pgplan::Select, _: &PlanNode) -> Option<PlanNode> {
        None
    }

    /// A computed ORDER BY key, as its Sort prints it.
    fn computed_key(
        &self,
        _: &secantus_pgplan::Select,
        _: &secantus_pgplan::OrderKey,
    ) -> Option<String> {
        None
    }
}

impl<F: Fn(&str, &Document) -> Option<String>> ChooseScan for F {
    fn index(&self, table: &str, filter: &Document) -> Option<String> {
        self(table, filter)
    }
}

pub(crate) type ScanChooser<'a> = dyn ChooseScan + 'a;

/// The plan tree of a planned statement.
/// `tuplesort_method_name` of a Sort's method.
fn sort_method(n: &PlanNode) -> &'static str {
    if n.sort_top_n {
        "top-N heapsort"
    } else {
        "quicksort"
    }
}

/// One ORDER BY key of a select as its Sort's `Sort Key` lists it: the
/// select list's name for the column, else the column, with a NULLS
/// placement other than the direction's default (`show_sortorder_options`).
pub(crate) fn order_key_text(
    sel: &secantus_pgplan::Select,
    k: &secantus_pgplan::OrderKey,
) -> String {
    directed(k, order_key_name(sel, k))
}

fn order_key_name(sel: &secantus_pgplan::Select, k: &secantus_pgplan::OrderKey) -> String {
    sel.columns
        .iter()
        .find(|(_, f)| *f == k.field)
        .map_or_else(|| display_alias(&k.field), |(o, _)| o.clone())
}

fn directed(k: &secantus_pgplan::OrderKey, name: String) -> String {
    match (k.ascending, &k.nulls) {
        (true, secantus_pgplan::Nulls::First) => format!("{name} NULLS FIRST"),
        (true, _) => name,
        (false, secantus_pgplan::Nulls::Last) => format!("{name} DESC NULLS LAST"),
        (false, _) => format!("{name} DESC"),
    }
}

pub(crate) fn plan_tree(stmt: &Statement, scan: &ScanChooser<'_>) -> PlanNode {
    match stmt {
        Statement::Select(sel) => {
            let mut node = if let Some(sub) = &sel.sub {
                match sub.plan.as_ref() {
                    Statement::JoinRows(j) => join_tree(&j.tree, scan),
                    Statement::CteScan(c) => cte_scan(c, &sub.alias, scan),
                    inner => {
                        let mut n = PlanNode::over(
                            format!("Subquery Scan on {}", display_alias(&sub.alias)),
                            plan_tree(inner, scan),
                        );
                        n.props.push(("Alias".into(), display_alias(&sub.alias)));
                        n
                    }
                }
            } else if sel.series.is_some() {
                PlanNode::new("Function Scan on generate_series")
            } else if let Some(j) = &sel.join {
                let join = join_select_tree(j, scan);
                // The narrow path's one ORDER BY column is the join's own
                // sort (`JoinSelect::order`): a Sort over the join, by
                // `alias.column` (RP-1056).
                match &j.order {
                    Some((alias, column, ascending)) if sel.order.is_empty() => {
                        let mut sort = PlanNode::over("Sort", join);
                        let key = if *ascending {
                            format!("{alias}.{column}")
                        } else {
                            format!("{alias}.{column} DESC")
                        };
                        sort.details.push(("Sort Key".into(), key));
                        sort
                    }
                    _ => join,
                }
            } else if sel.table.is_empty() {
                PlanNode::new("Result")
            } else {
                table_scan(&sel.table, &sel.filter, scan)
            };
            if sel.residual.is_some() && node.details.is_empty() && !sel.table.is_empty() {
                node.details
                    .push(("Filter".into(), FILTER_PLACEHOLDER.into()));
            }
            if !sel.windows.is_empty() {
                // Each distinct window is a WindowAgg, stacked in the order
                // PostgreSQL's `select_active_windows` gives them, each over
                // a Sort by its partition then order columns when the rows
                // below are not already in that order (RP-347, RP-355). A
                // stack this server cannot order as PostgreSQL does prints
                // one WindowAgg.
                match window_stack(sel) {
                    Some(steps) => {
                        for step in steps {
                            if step.sort {
                                let mut sort = PlanNode::over("Sort", node);
                                let shown: Vec<String> =
                                    step.keys.iter().map(|k| sort_key_text(k)).collect();
                                sort.details.push(("Sort Key".into(), shown.join(", ")));
                                node = sort;
                            }
                            node = PlanNode::over("WindowAgg", node);
                        }
                    }
                    None => node = PlanNode::over("WindowAgg", node),
                }
            }
            let ordered = scan.ordered(sel, &node);
            if let Some(ordered) = ordered {
                node = ordered;
            } else if !sel.order.is_empty() {
                let keys: Vec<String> = sel
                    .order
                    .iter()
                    .map(|k| {
                        let computed = k.expr.as_ref().and_then(|_| scan.computed_key(sel, k));
                        let name = computed.unwrap_or_else(|| order_key_name(sel, k));
                        directed(k, name)
                    })
                    .collect();
                // A sort that reads no set-returning call's output runs
                // below the ProjectSet, which keeps its order
                // (`make_sort_input_target` postpones the calls, RP-1777).
                let below = node.name == "ProjectSet"
                    && node.children.len() == 1
                    && !sel.order.iter().any(|k| reads_project_set(&k.field));
                if below {
                    let input = node.children.pop().expect("one child");
                    let mut sort = PlanNode::over("Sort", input);
                    sort.details.push(("Sort Key".into(), keys.join(", ")));
                    node.children.push(sort);
                } else {
                    let mut sort = PlanNode::over("Sort", node);
                    sort.details.push(("Sort Key".into(), keys.join(", ")));
                    node = sort;
                }
            }
            if !matches!(sel.distinct, secantus_pgplan::Distinct::None) {
                node = PlanNode::over("Unique", node);
            }
            if sel.limit.is_some() || sel.offset > 0 {
                node = PlanNode::over("Limit", node);
            }
            node
        }
        Statement::Aggregate(agg) => {
            // The select the planner filters a join's rows in is no node of
            // PostgreSQL's plan: its join is the aggregate's input (RP-1302).
            let source_sub = match agg.filtered_join() {
                Some(sel) => &sel.sub,
                None => &agg.sub,
            };
            let source = if let Some(sub) = source_sub {
                match sub.plan.as_ref() {
                    Statement::JoinRows(j) => join_tree(&j.tree, scan),
                    Statement::CteScan(c) => cte_scan(c, &sub.alias, scan),
                    inner => PlanNode::over(
                        format!("Subquery Scan on {}", display_alias(&sub.alias)),
                        plan_tree(inner, scan),
                    ),
                }
            } else if agg.table.is_empty() {
                PlanNode::new("Result")
            } else {
                table_scan(&agg.table, &agg.filter, scan)
            };
            let mut node = if agg.group_by.is_empty() {
                PlanNode::over("Aggregate", source)
            } else {
                let mut n = PlanNode::over("HashAggregate", source);
                // The keys as `preprocess_groupclause` reorders them: the
                // ORDER BY's first, then the rest in their own order
                // (RP-1162).
                let mut at: Vec<usize> = Vec::new();
                // Not a functionally dependent column (RP-2147): the plan
                // groups by the written keys.
                let written = agg.written_group_keys().len();
                for o in &agg.order {
                    if o.group_index < written && !at.contains(&o.group_index) {
                        at.push(o.group_index);
                    }
                }
                at.extend((0..written).filter(|i| !agg.order.iter().any(|o| o.group_index == *i)));
                let joined = source_sub.as_ref().and_then(|sub| match sub.plan.as_ref() {
                    Statement::JoinRows(j) => Some(&j.tree),
                    _ => None,
                });
                let keys: Vec<String> = at
                    .iter()
                    .map(|&i| match joined {
                        Some(tree) => joined_group_key_text(&agg.group_by[i], tree),
                        None => group_key_text(&agg.group_by[i]),
                    })
                    .collect();
                n.details.push(("Group Key".into(), keys.join(", ")));
                n
            };
            if !agg.order.is_empty() {
                let mut sort = PlanNode::over("Sort", node);
                // Each ORDER BY key is a group key, which the Sort reads
                // from the aggregate's output (`show_sort_keys`, RP-1108).
                // `attach_sort_keys` replaces these with the planned
                // expressions where the select list is not bare columns.
                let keys: Vec<String> = agg
                    .order
                    .iter()
                    .filter_map(|o| agg.group_by.get(o.group_index).map(|g| (o, g)))
                    .map(|(o, g)| agg_sort_key_text(g, o.ascending, o.nulls))
                    .collect();
                if keys.len() == agg.order.len() {
                    sort.details.push(("Sort Key".into(), keys.join(", ")));
                }
                node = sort;
            }
            if agg.limit.is_some() || agg.offset > 0 {
                node = PlanNode::over("Limit", node);
            }
            node
        }
        Statement::SetOp(set) => {
            let mut n = PlanNode::new("Append");
            n.children.push(plan_tree(&set.left, scan));
            n.children.push(plan_tree(&set.right, scan));
            n
        }
        Statement::SelectConstant(sc) => {
            let mut n = PlanNode::new("Result");
            // A WHERE folded to false or NULL gates the row (RP-341).
            if let Some(f) = &sc.one_time_filter {
                n.details.push(("One-Time Filter".into(), f.clone()));
            }
            // A LIMIT or an OFFSET is a Limit over it (RP-2063).
            match sc.limit {
                Some(_) => PlanNode::over("Limit", n),
                None => n,
            }
        }
        Statement::ValuesConstant(_) => PlanNode::new("Values Scan on \"*VALUES*\""),
        Statement::Insert(ins) => {
            let child = match &ins.source {
                Some(src) => plan_tree(src, scan),
                None if ins.rows.len() > 1 => PlanNode::new("Values Scan on \"*VALUES*\""),
                None => PlanNode::new("Result"),
            };
            modify_table("Insert", &ins.table, child)
        }
        Statement::Update(u) => {
            modify_table("Update", &u.table, table_scan(&u.table, &u.filter, scan))
        }
        Statement::Delete(d) => {
            modify_table("Delete", &d.table, table_scan(&d.table, &d.filter, scan))
        }
        _ => PlanNode::new("Result"),
    }
}

/// The row locks a planned statement takes (`FOR UPDATE` / `FOR SHARE`):
/// `None` where it takes none, else whether a clause skips a row another
/// transaction holds (`SKIP LOCKED`).
pub(crate) fn row_locks(stmt: &Statement) -> Option<bool> {
    let Statement::Select(sel) = stmt else {
        return None;
    };
    let mut waits = sel
        .lock
        .iter()
        .map(|l| l.wait)
        .chain(sel.lock_clauses.iter().map(|c| c.lock.wait))
        .peekable();
    waits.peek()?;
    Some(waits.any(|w| w == secantus_pgplan::RowLockWait::SkipLocked))
}

/// The scan of a stored table, whose row mark reads its `ctid`.
fn is_table_scan(name: &str) -> bool {
    is_scan_name(name) && !name.starts_with("CTE Scan on ")
}

/// Add each row mark's `ctid` (a `tid`, 6 bytes) to the widths of the
/// nodes that carry it: every node from a table's scan up. Returns the
/// marks below `n`.
fn add_row_mark_widths(n: &mut PlanNode, ctid: Option<&str>) -> usize {
    let marks = if is_table_scan(&n.name) {
        1
    } else {
        n.children
            .iter_mut()
            .map(|c| add_row_mark_widths(c, ctid))
            .sum()
    };
    if marks > 0 {
        if let Some(e) = n.estimate.as_mut() {
            e.3 += 6 * marks as i64;
        }
        if let Some(ctid) = ctid {
            add_ctid_output(n, ctid);
        }
    }
    marks
}

/// Under VERBOSE, the `ctid` junk column at the end of a node's target
/// list (`preprocess_targetlist` adds it after the resjunk sort keys).
fn add_ctid_output(n: &mut PlanNode, ctid: &str) {
    if let Some(d) = n.details.iter_mut().find(|(k, _)| k == "Output") {
        d.1.push_str(", ");
        d.1.push_str(ctid);
    }
}

/// `SELECT ... FOR UPDATE` / `FOR SHARE` (RP-1748): `grouping_planner`
/// puts a LockRows over the plan, after its Sort and below its Limit, and
/// `create_lockrows_path` charges it `cpu_tuple_cost` a row over its
/// input. Every relation's scan returns its `ctid`, which each node up to
/// the top carries ([`add_row_mark_widths`]), and the InitPlans are the
/// LockRows' when it is the top node (`SS_attach_initplans`), charged to
/// it alone (`SS_charge_for_initplans`). A plan that scans no table (a
/// FROM-less select) has no row marks and draws none.
///
/// `offset` and `limit` are the select's; `ctid` is the `Output` entry
/// VERBOSE adds, where its lists are drawn for one relation; `actual` the
/// rows under ANALYZE, which a LockRows returns as its input gives them
/// unless it skips a locked one.
pub(crate) fn draw_lock_rows(
    root: &mut PlanNode,
    (offset, limit): (i64, Option<i64>),
    skip_locked: bool,
    actual: Option<usize>,
    ctid: Option<&str>,
) {
    const CPU_TUPLE_COST: f64 = 0.01;
    let limited =
        root.name == "Limit" && root.children.len() == 1 && (limit.is_some() || offset > 0);
    let init_cost = |n: &PlanNode| -> Option<f64> {
        n.init_plans.iter().map(|i| i.estimate.map(|e| e.1)).sum()
    };
    let slot = if limited {
        &mut root.children[0]
    } else {
        &mut *root
    };
    let mut input = std::mem::replace(slot, PlanNode::new("LockRows"));
    if add_row_mark_widths(&mut input, ctid) == 0 {
        *slot = input;
        return;
    }
    let lock = slot;
    // The InitPlans move up to the LockRows, and their cost with them.
    let charged = init_cost(&input);
    lock.init_plans = std::mem::take(&mut input.init_plans);
    match (charged, input.estimate.as_mut()) {
        (Some(c), Some(e)) => {
            e.0 -= c;
            e.1 -= c;
        }
        _ => input.estimate = None,
    }
    let charged = charged.unwrap_or(0.0);
    lock.estimate = input
        .estimate
        .map(|(s, t, r, w)| (s + charged, t + charged + CPU_TUPLE_COST * r, r, w));
    if let Some((_, value)) = input.details.iter().find(|(k, _)| k == "Output") {
        lock.details.push(("Output".into(), value.clone()));
    }
    if actual.is_some() {
        if limited {
            lock.actual_rows = input.actual_rows;
            lock.actual_loops = input.actual_loops;
        } else if input.actual_rows.is_none() && !skip_locked {
            input.actual_rows = actual;
        }
    }
    lock.children.push(input);
    if limited {
        let count = limit.map_or(0, |n| n.max(1));
        let limit_inits = init_cost(root).unwrap_or(0.0);
        if let (Some(e), Some(lock_est)) = (root.estimate.as_mut(), root.children[0].estimate) {
            let (s, t, r, w) = crate::scan_estimate::limit_estimate(lock_est, offset, count);
            *e = (s + limit_inits, t + limit_inits, r, w);
        } else {
            root.estimate = None;
        }
        if let Some(ctid) = ctid {
            add_ctid_output(root, ctid);
        }
    }
}

/// Under VERBOSE, a FROM-less SELECT's `Result` prints its target list
/// as its `Output`, ahead of its `One-Time Filter` (`show_plan_tlist`,
/// RP-1744). Nothing where the target list was not deparsed.
pub(crate) fn result_output(n: &mut PlanNode, stmt: &Statement) {
    let Statement::SelectConstant(sc) = stmt else {
        return;
    };
    let Some(output) = &sc.output else {
        return;
    };
    // A Limit over it prints the same list (RP-2063).
    if sc.limit.is_some() && n.name == "Limit" && n.children.len() == 1 {
        if n.details.iter().any(|(k, _)| k == "Output") {
            return;
        }
        n.details.insert(0, ("Output".into(), output.join(", ")));
        let child = &mut n.children[0];
        if child.name == "Result" && !child.details.iter().any(|(k, _)| k == "Output") {
            child
                .details
                .insert(0, ("Output".into(), output.join(", ")));
        }
        return;
    }
    if n.name != "Result" || !n.children.is_empty() || n.details.iter().any(|(k, _)| k == "Output")
    {
        return;
    }
    n.details.insert(0, ("Output".into(), output.join(", ")));
}

/// A FROM-less SELECT's estimate (RP-325), on its `Result` and on the
/// Limit over it (`adjust_limit_rows_costs`, RP-2063).
pub(crate) fn price_select_constant(n: &mut PlanNode, sc: &secantus_pgplan::SelectConstant) {
    let estimate = crate::scan_estimate::result_estimate(sc);
    match sc.limit {
        Some((offset, count)) if n.name == "Limit" && n.children.len() == 1 => {
            n.children[0].estimate = estimate;
            n.estimate = estimate.map(|e| crate::scan_estimate::limit_estimate(e, offset, count));
        }
        _ => n.estimate = estimate,
    }
}

/// A ModifyTable over `child`: `<operation> on <table>`, naming its target
/// relation as a scan does (`ExplainModifyTarget` is `ExplainTargetRel`),
/// so the structured formats print its `Relation Name`, `Schema` and
/// `Alias` (RP-1989).
fn modify_table(operation: &str, table: &str, child: PlanNode) -> PlanNode {
    let mut n = PlanNode::over(format!("{operation} on {table}"), child);
    n.props.push(("Relation Name".into(), table.to_string()));
    n
}

/// A join node's `(Node Type, Join Type)` from the name the text format
/// prints (`Hash Left Join` is a `Hash Join` of type `Left`), as
/// `ExplainNode` builds the one from the other; `None` for any other node.
fn join_type_of(name: &str) -> Option<(&'static str, &'static str)> {
    let (pname, rest) = if let Some(r) = name.strip_prefix("Nested Loop") {
        ("Nested Loop", r)
    } else if let Some(r) = name.strip_prefix("Hash") {
        ("Hash Join", r)
    } else {
        ("Merge Join", name.strip_prefix("Merge")?)
    };
    let jt = match rest {
        "" if pname == "Nested Loop" => "Inner",
        " Join" if pname != "Nested Loop" => "Inner",
        " Left Join" => "Left",
        " Full Join" => "Full",
        " Right Join" => "Right",
        " Semi Join" => "Semi",
        " Anti Join" => "Anti",
        _ => return None,
    };
    Some((pname, jt))
}

/// A node's structured-format type (`sname` in `ExplainNode`) and the
/// strategy, partial mode and operation printed beside it, from the text
/// format's name (`pname`): every `Agg` is an `Aggregate` of the strategy
/// its text name gives (`HashAggregate` is `Hashed`), with a partial mode
/// (`Partial` / `Finalize` prefix it, else `Simple`); a ModifyTable's text
/// name is its operation (`Insert on t`). `node_type` is the name with
/// its relation and index cut off; any other node keeps it.
fn structured_node_type(
    name: &str,
    node_type: String,
) -> (
    String,
    Option<&'static str>,
    Option<&'static str>,
    Option<&'static str>,
) {
    let (partial, agg) = if let Some(r) = node_type.strip_prefix("Partial ") {
        ("Partial", r)
    } else if let Some(r) = node_type.strip_prefix("Finalize ") {
        ("Finalize", r)
    } else {
        ("Simple", node_type.as_str())
    };
    let strategy = match agg {
        "Aggregate" => Some("Plain"),
        "GroupAggregate" => Some("Sorted"),
        "HashAggregate" => Some("Hashed"),
        "MixedAggregate" => Some("Mixed"),
        _ => None,
    };
    if let Some(s) = strategy {
        return ("Aggregate".into(), Some(s), Some(partial), None);
    }
    for op in ["Insert", "Update", "Delete", "Merge"] {
        if node_type == op && name.starts_with(&format!("{op} on ")) {
            return ("ModifyTable".into(), None, None, Some(op));
        }
    }
    (node_type, None, None, None)
}

/// Decide each join's `inner_unique` (RP-353) as `innerrel_is_unique`
/// does for a base relation: its inner side is unique when one of the
/// table's unique indexes -- immediate, without a predicate, on plain
/// columns -- has every key column fixed by a join clause or a constant
/// equality (`relation_has_unique_index_for`). `unique` answers that for
/// `(table, fixed fields)`.
pub(crate) fn resolve_inner_unique(n: &mut PlanNode, unique: &dyn Fn(&str, &[String]) -> bool) {
    if let Some((table, fields)) = n.unique_probe.take() {
        n.inner_unique = unique(&table, &fields);
    }
    if let Some((table, fields)) = n.outer_unique_probe.take() {
        n.outer_unique = unique(&table, &fields);
    }
    for c in &mut n.children {
        resolve_inner_unique(c, unique);
    }
}

/// Whether a subquery's output is distinct on the output columns `fixed`
/// marks (by position), as `query_is_distinct_for` decides it: a DISTINCT
/// (or DISTINCT ON) whose every key is fixed, a GROUP BY whose every key
/// is a fixed output, `GROUP BY ()` or an aggregate without GROUP BY (one
/// row), or a UNION / INTERSECT / EXCEPT without ALL whose every output is
/// fixed. `None` when the statement is none of those, which leaves a plain
/// table scan to the unique-index check; `Some(false)` when it is one but
/// a key is not fixed.
fn query_is_distinct_for(plan: &Statement, fixed: &[bool]) -> Option<bool> {
    use secantus_pgplan::{Distinct, OutputCol};
    let is_fixed = |i: usize| fixed.get(i).copied().unwrap_or(false);
    let all_fixed = || !fixed.is_empty() && fixed.iter().all(|&f| f);
    match plan {
        Statement::Select(s) => match &s.distinct {
            Distinct::None => None,
            Distinct::All => Some(all_fixed()),
            // Each key a bare output column the join fixes.
            Distinct::On(keys) => Some(keys.iter().all(|k| {
                s.columns.iter().enumerate().any(|(i, (_, f))| {
                    f == k && s.casts.get(i).is_none_or(Option::is_none) && is_fixed(i)
                })
            })),
        },
        Statement::Aggregate(a) => {
            if a.distinct && all_fixed() {
                return Some(true);
            }
            Some(match &a.grouping_sets {
                // `GROUP BY ()` alone is one row; any other set is not
                // proven.
                Some(sets) => sets.len() == 1 && sets[0].is_empty(),
                None if a.group_by.is_empty() => true,
                None => (0..a.group_by.len()).all(|g| {
                    a.select.iter().enumerate().any(|(i, (_, o))| {
                        matches!(o, OutputCol::Group(x) if *x == g) && is_fixed(i)
                    })
                }),
            })
        }
        Statement::SetOp(op) => Some(!op.all && all_fixed()),
        _ => None,
    }
}

/// Whether the tree joins, and every join in it is a hash join.
pub(crate) fn joins_all_hash(n: &PlanNode) -> bool {
    fn walk(n: &PlanNode, joins: &mut usize) -> bool {
        if n.name.ends_with("Join") || n.name.starts_with("Nested Loop") {
            if !n.name.starts_with("Hash") {
                return false;
            }
            *joins += 1;
        }
        n.children.iter().all(|c| walk(c, joins))
    }
    let mut joins = 0;
    walk(n, &mut joins) && joins > 0
}

/// Whether any join in the tree waits on [`resolve_inner_unique`].
pub(crate) fn has_unique_probe(n: &PlanNode) -> bool {
    n.unique_probe.is_some()
        || n.outer_unique_probe.is_some()
        || n.children.iter().any(has_unique_probe)
}

/// The fields of a leaf table's rows that a scan filter fixes to a
/// constant: `{f: v}` or `{f: {$eq: v}}` at the top level, or under `$and`.
pub(crate) fn constant_equalities(filter: &Document, out: &mut Vec<String>) {
    for (k, v) in filter {
        if k == "$and" {
            if let bson::Bson::Array(a) = v {
                for d in a.iter().filter_map(bson::Bson::as_document) {
                    constant_equalities(d, out);
                }
            }
        } else if k.starts_with('$') {
            continue;
        } else if let bson::Bson::Document(d) = v {
            if d.len() == 1
                && d.contains_key("$eq")
                && !matches!(d.get("$eq"), Some(bson::Bson::Null))
            {
                out.push(k.clone());
            }
        } else if !matches!(v, bson::Bson::Null | bson::Bson::RegularExpression(_)) {
            out.push(k.clone());
        }
    }
}
/// A window's sort key as EXPLAIN's `Sort Key` prints it.
fn sort_key_text(k: &secantus_pgplan::OrderKey) -> String {
    // A joined row's key is `alias.column` (`useprefix`), each part quoted
    // as `get_variable` quotes it: the alias alone named no column.
    let name = k
        .field
        .split(secantus_pgplan::joins::SEP)
        .map(secantus_pgplan::scalar::quote_identifier)
        .collect::<Vec<_>>()
        .join(".");
    match (k.ascending, k.nulls) {
        (true, secantus_pgplan::Nulls::Last) => name,
        (true, secantus_pgplan::Nulls::First) => format!("{name} NULLS FIRST"),
        (false, secantus_pgplan::Nulls::First) => format!("{name} DESC"),
        (false, secantus_pgplan::Nulls::Last) => format!("{name} DESC NULLS LAST"),
    }
}

/// A Sort Key above an aggregate, over one of its group keys: the column
/// the key reads, `alias.column` over a join (`useprefix`), as
/// `get_variable` resolves the Sort's reference to the aggregate's output.
/// A computed key prints parenthesised, as `get_variable` wraps a non-Var
/// target it reaches through a child plan.
fn agg_sort_key_text(
    g: &secantus_pgplan::GroupKey,
    ascending: bool,
    nulls: secantus_pgplan::Nulls,
) -> String {
    let quote = secantus_pgplan::scalar::quote_identifier;
    let name = match &g.expr {
        Some(_) => format!("({})", g.name),
        None => g
            .field
            .split(secantus_pgplan::joins::SEP)
            .map(quote)
            .collect::<Vec<_>>()
            .join("."),
    };
    match (ascending, nulls) {
        (true, secantus_pgplan::Nulls::Last) => name,
        (true, secantus_pgplan::Nulls::First) => format!("{name} NULLS FIRST"),
        (false, secantus_pgplan::Nulls::First) => format!("{name} DESC"),
        (false, secantus_pgplan::Nulls::Last) => format!("{name} DESC NULLS LAST"),
    }
}

/// A GroupAggregate over a Sort over `scan`, the sorted path PostgreSQL
/// keeps for a grouping under an ORDER BY of its keys (RP-1162): the group
/// keys reordered with the ORDER BY's first, in its directions, then the
/// rest ascending (`preprocess_groupclause`). Both nodes read the keys
/// from the scan's output, so a computed one prints parenthesised.
/// `order_texts`, where it holds one text per ORDER BY key, is each key as
/// the parse tree prints it (`explain_sort_keys`), direction included.
/// A key a WHERE constant fixes (`fixed`, by GROUP BY position) is no
/// pathkey: the Group Key still prints it, the Sort omits it, and where
/// every key is fixed there is no Sort, the GroupAggregate straight over
/// `scan` (RP-1165).
pub(crate) fn group_aggregate_over_sort(
    agg: &secantus_pgplan::Aggregate,
    order_texts: Option<&[String]>,
    fixed: &[bool],
    scan: PlanNode,
) -> PlanNode {
    let fixed = |i: usize| fixed.get(i).copied().unwrap_or(false);
    let plain = |g: &secantus_pgplan::GroupKey| match (&g.explain, &g.expr) {
        (Some((alone, _)), Some(_)) => format!("({alone})"),
        _ => agg_sort_key_text(g, true, secantus_pgplan::Nulls::Last),
    };
    let texts = order_texts.filter(|t| t.len() == agg.order.len());
    let mut group_keys: Vec<String> = Vec::new();
    let mut sort_keys: Vec<String> = Vec::new();
    for (i, o) in agg.order.iter().enumerate() {
        let g = &agg.group_by[o.group_index];
        // A functionally dependent column is no key of the plan (RP-2147).
        if g.dependent {
            continue;
        }
        match texts {
            Some(t) => {
                let text = &t[i];
                let bare = [" DESC NULLS LAST", " NULLS FIRST", " NULLS LAST", " DESC"]
                    .iter()
                    .find_map(|d| text.strip_suffix(d))
                    .unwrap_or(text);
                // The Sort names a collation that is not the key's type's
                // (`show_sortorder_options`); its Group Key does not
                // (`show_grouping_keys`, RP-1820).
                let bare = match bare.rfind(" COLLATE ") {
                    Some(at) if bare[at + 9..].chars().all(|c| c != ' ' && c != ')') => &bare[..at],
                    _ => bare,
                };
                group_keys.push(bare.to_string());
                if !fixed(o.group_index) {
                    sort_keys.push(text.clone());
                }
            }
            None => {
                let text = plain(g);
                let direction = agg_sort_key_text(g, o.ascending, o.nulls);
                let bare = agg_sort_key_text(g, true, secantus_pgplan::Nulls::Last);
                if !fixed(o.group_index) {
                    sort_keys.push(format!("{text}{}", &direction[bare.len()..]));
                }
                group_keys.push(text);
            }
        }
    }
    for (i, g) in agg.written_group_keys().iter().enumerate() {
        if !agg.order.iter().any(|o| o.group_index == i) {
            group_keys.push(plain(g));
            if !fixed(i) {
                sort_keys.push(plain(g));
            }
        }
    }
    let input = if sort_keys.is_empty() {
        scan
    } else {
        let mut sort = PlanNode::over("Sort", scan);
        sort.details.push(("Sort Key".into(), sort_keys.join(", ")));
        sort
    };
    let mut node = PlanNode::over("GroupAggregate", input);
    node.details
        .push(("Group Key".into(), group_keys.join(", ")));
    node
}

/// One WindowAgg of a SELECT's stack: the window functions it computes
/// (indices into `Select::windows`), its window's partition then order
/// columns, and whether a Sort by them sits below it.
pub(crate) struct WindowStep<'a> {
    pub(crate) funcs: Vec<usize>,
    pub(crate) keys: Vec<&'a secantus_pgplan::OrderKey>,
    pub(crate) sort: bool,
}

/// A SELECT's WindowAggs, bottom first, as PostgreSQL 15 stacks them
/// (RP-355). Functions over identical windows share one WindowAgg
/// (`transformWindowFuncCall` reuses an identical WindowClause).
/// `select_active_windows` orders the windows by `common_prefix_cmp`:
/// position by position, the higher `tleSortGroupRef` first (refs number
/// the key columns in order of first appearance, each window's partition
/// columns then its order columns), and a longer list before its prefix.
/// `create_one_window_path` then sorts below a window only when the rows
/// are not already in its order.
///
/// `None` where this server does not reproduce PostgreSQL's order: a
/// computed key, a column repeated within one window, the same column at
/// one position under two directions (the comparator then falls to the
/// sort operators' oids), two windows with the same keys and different
/// frames (an unstable tie), and a window sharing only a prefix of the
/// order below it (an Incremental Sort).
pub(crate) fn window_stack(sel: &secantus_pgplan::Select) -> Option<Vec<WindowStep<'_>>> {
    let mut steps: Vec<WindowStep<'_>> = Vec::new();
    for (i, w) in sel.windows.iter().enumerate() {
        let same = steps.iter_mut().find(|s| {
            let f = &sel.windows[s.funcs[0]];
            f.partition_by == w.partition_by && f.order_by == w.order_by && f.frame == w.frame
        });
        match same {
            Some(s) => s.funcs.push(i),
            None => steps.push(WindowStep {
                funcs: vec![i],
                keys: w.partition_by.iter().chain(&w.order_by).collect(),
                sort: false,
            }),
        }
    }
    if steps.len() == 1 {
        // One window: a Sort below it whenever it has keys (RP-347).
        let s = &mut steps[0];
        s.sort = !s.keys.is_empty() && s.keys.iter().all(|k| k.expr.is_none());
        return Some(steps);
    }
    let mut refs: Vec<&str> = Vec::new();
    for s in &steps {
        for (j, k) in s.keys.iter().enumerate() {
            if k.expr.is_some() || s.keys[..j].iter().any(|p| p.field == k.field) {
                return None;
            }
            if !refs.contains(&k.field.as_str()) {
                refs.push(&k.field);
            }
        }
    }
    let rank = |k: &secantus_pgplan::OrderKey| refs.iter().position(|f| *f == k.field);
    let same_order = |a: &secantus_pgplan::OrderKey, b: &secantus_pgplan::OrderKey| {
        a.field == b.field && a.ascending == b.ascending && a.nulls == b.nulls
    };
    // The comparator's ties this server cannot break as PostgreSQL does.
    for (x, a) in steps.iter().enumerate() {
        for b in &steps[x + 1..] {
            let common = a
                .keys
                .iter()
                .zip(&b.keys)
                .take_while(|(p, q)| p.field == q.field);
            if common.clone().any(|(p, q)| !same_order(p, q)) {
                return None;
            }
            if common.count() == a.keys.len() && a.keys.len() == b.keys.len() {
                return None;
            }
        }
    }
    steps.sort_by(|a, b| {
        for (p, q) in a.keys.iter().zip(&b.keys) {
            match rank(q).cmp(&rank(p)) {
                std::cmp::Ordering::Equal => {}
                o => return o,
            }
        }
        b.keys.len().cmp(&a.keys.len())
    });
    let mut order: Vec<&secantus_pgplan::OrderKey> = Vec::new();
    for s in &mut steps {
        let held =
            s.keys.len() <= order.len() && s.keys.iter().zip(&order).all(|(p, q)| same_order(p, q));
        if held {
            continue;
        }
        if !s.keys.is_empty() && !order.is_empty() && same_order(s.keys[0], order[0]) {
            return None;
        }
        s.sort = true;
        order = s.keys.clone();
    }
    Some(steps)
}

thread_local! {
    /// The CTEs the plan being drawn scans, each drawn once as the InitPlan
    /// `CTE <name>` (RP-1158).
    static CTE_PLANS: std::cell::RefCell<Vec<CtePlan>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Where the EXPLAIN running leaves its plan tree instead of printing
    /// it, when another EXPLAIN asked for a CTE's plan (RP-1330).
    static CAPTURED_TREE: std::cell::RefCell<Option<Option<PlanNode>>> =
        const { std::cell::RefCell::new(None) };
    /// The plain aggregate about to be drawn had a LIMIT or an OFFSET,
    /// `(offset, count)`, drawn as a `Limit` over it (RP-2142).
    static LIMIT_OVER: std::cell::Cell<Option<(i64, Option<i64>)>> =
        const { std::cell::Cell::new(None) };
}

/// Draw the next EXPLAIN's plan under a `Limit` of `offset` and `count`
/// (RP-2142).
pub(crate) fn set_limit_over(offset: i64, count: Option<i64>) {
    LIMIT_OVER.with(|c| c.set(Some((offset, count))));
}

/// The `Limit` this EXPLAIN's plan goes under; asked once, first.
pub(crate) fn take_limit_over() -> Option<(i64, Option<i64>)> {
    LIMIT_OVER.with(|c| c.take())
}

/// A plain aggregate's plan under its `Limit` (RP-2142), priced by
/// `adjust_limit_rows_costs`: an OFFSET moves the startup by its share of
/// the input's run cost, and a count (a LIMIT 0 counts as one,
/// `preprocess_limit`) ends the total at its share, the rows clamped to
/// one. Under VERBOSE the Limit's `Output` reads its input's: each entry
/// but a constant in parentheses, as `ruleutils` prints a reference to a
/// lower node's expression.
pub(crate) fn limit_over(tree: PlanNode, offset: i64, count: Option<i64>) -> PlanNode {
    let estimate = tree.estimate.map(|(in_startup, in_total, in_rows, width)| {
        let run = in_total - in_startup;
        let (mut startup, mut total, mut rows) = (in_startup, in_total, in_rows);
        if offset > 0 {
            let offset_rows = (offset as f64).min(rows);
            if in_rows > 0.0 {
                startup += run * offset_rows / in_rows;
            }
            rows = (rows - offset_rows).max(1.0);
        }
        if let Some(count) = count {
            let count_rows = (count.max(1) as f64).min(rows);
            if in_rows > 0.0 {
                total = startup + run * count_rows / in_rows;
            }
            rows = count_rows.max(1.0);
        }
        (startup, total, rows, width)
    });
    let output = tree
        .details
        .iter()
        .find(|(k, _)| k == "Output")
        .map(|(_, v)| v.clone());
    let mut limit = PlanNode::over("Limit", tree);
    limit.estimate = estimate;
    if let Some(out) = output {
        let entries: Vec<String> = split_output(&out)
            .into_iter()
            .map(|e| match is_constant_text(&e) {
                true => e,
                false => format!("({e})"),
            })
            .collect();
        limit.details.push(("Output".into(), entries.join(", ")));
    }
    limit
}

/// An `Output` line's entries, split at the commas outside parentheses
/// and quotes.
fn split_output(out: &str) -> Vec<String> {
    let (mut parts, mut cur, mut depth, mut quoted) = (Vec::new(), String::new(), 0i32, false);
    let mut chars = out.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth -= 1,
            ',' if !quoted && depth == 0 && chars.peek() == Some(&' ') => {
                chars.next();
                parts.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    parts.push(cur);
    parts
}

/// Whether an `Output` entry is a constant as `get_const_expr` prints one:
/// a number, a quoted literal with its cast, `true`, `false` or `NULL`.
fn is_constant_text(e: &str) -> bool {
    let body = e.strip_prefix('-').unwrap_or(e);
    (!body.is_empty() && body.chars().all(|c| c.is_ascii_digit() || c == '.'))
        || (e.starts_with('\'') && (e.ends_with('\'') || e.contains("'::")))
        || matches!(e, "true" | "false")
        || e.starts_with("NULL")
}

/// A CTE drawn as the InitPlan `CTE <name>`: its `CteScan::id`, its plan,
/// and what [`secantus_pgplan::CteScan`] keeps of its body to plan it on
/// its own (`sql`, `outer`, `own`).
pub(crate) struct CtePlan {
    pub(crate) id: u64,
    pub(crate) plan: PlanNode,
    pub(crate) sql: String,
    pub(crate) outer: Vec<String>,
    pub(crate) own: Vec<String>,
}

/// The CTEs drawn so far, set aside.
pub(crate) fn set_aside_cte_plans() -> Vec<CtePlan> {
    CTE_PLANS.with(|p| std::mem::take(&mut *p.borrow_mut()))
}

/// Put back what [`set_aside_cte_plans`] took.
pub(crate) fn restore_cte_plans(plans: Vec<CtePlan>) {
    CTE_PLANS.with(|p| *p.borrow_mut() = plans);
}

/// The `CTE Scan`s of `n` and the nodes under it, as `(id, CTE name)`.
pub(crate) fn cte_scans(n: &PlanNode) -> Vec<(u64, String)> {
    let mut out = Vec::new();
    if let Some(id) = n.cte_id {
        let name = n
            .props
            .iter()
            .find(|(k, _)| k == "CTE Name")
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        out.push((id, name));
    }
    for c in n.children.iter().chain(&n.init_plans) {
        out.extend(cte_scans(c));
    }
    out
}

/// Whether the CTE `id` is one the EXPLAIN running draws: its plan, priced
/// or not, is the one [`cte_plan_estimate`] reads.
pub(crate) fn cte_plan_drawn(id: u64) -> bool {
    CTE_PLANS.with(|p| p.borrow().iter().any(|c| c.id == id))
}

/// The estimate of the plan of the CTE `id`, once priced.
pub(crate) fn cte_plan_estimate(id: u64) -> Option<crate::scan_estimate::Estimate> {
    CTE_PLANS.with(|p| {
        p.borrow()
            .iter()
            .find(|c| c.id == id)
            .and_then(|c| c.plan.estimate)
    })
}

/// What `SS_charge_for_initplans` adds to the top node for the CTEs
/// drawn: the total cost of each one's plan. `None` when one is unpriced.
pub(crate) fn cte_plans_cost() -> Option<f64> {
    CTE_PLANS.with(|p| {
        p.borrow()
            .iter()
            .map(|c| c.plan.estimate.map(|e| e.1))
            .sum()
    })
}

/// Whether a CTE's plan was drawn for the EXPLAIN running.
pub(crate) fn cte_plans_pending() -> bool {
    CTE_PLANS.with(|p| !p.borrow().is_empty())
}

/// Run `explain`, an EXPLAIN that leaves its tree with [`capture_tree`].
pub(crate) fn capturing_tree(explain: impl FnOnce()) -> Option<PlanNode> {
    let outer = CAPTURED_TREE.with(|c| c.borrow_mut().replace(None));
    explain();
    let tree = CAPTURED_TREE.with(|c| std::mem::replace(&mut *c.borrow_mut(), outer));
    tree.flatten()
}

/// Whether the EXPLAIN running will be asked for its tree.
pub(crate) fn tree_capture_pending() -> bool {
    CAPTURED_TREE.with(|c| c.borrow().is_some())
}

/// Whether the EXPLAIN running was asked for its tree; it then keeps
/// `tree` for [`capturing_tree`] and prints nothing.
pub(crate) fn capture_tree(tree: &PlanNode) -> bool {
    CAPTURED_TREE.with(|c| {
        let mut c = c.borrow_mut();
        match c.as_mut() {
            Some(slot) => {
                *slot = Some(tree.clone());
                true
            }
            None => false,
        }
    })
}

/// A reference to a CTE PostgreSQL does not inline: `CTE Scan on c`, or
/// `CTE Scan on c x` under another alias (`ExplainTargetRel`). Its body is
/// drawn once, for [`take_cte_plans`].
fn cte_scan(c: &secantus_pgplan::CteScan, alias: &str, scan: &ScanChooser<'_>) -> PlanNode {
    let alias = display_alias(alias);
    let mut n = if alias.is_empty() || alias == c.name {
        PlanNode::new(format!("CTE Scan on {}", c.name))
    } else {
        PlanNode::new(format!("CTE Scan on {} {alias}", c.name))
    };
    n.cte_id = Some(c.id);
    n.props.push(("CTE Name".into(), c.name.clone()));
    n.props.push((
        "Alias".into(),
        if alias.is_empty() {
            c.name.clone()
        } else {
            alias
        },
    ));
    if !CTE_PLANS.with(|p| p.borrow().iter().any(|p| p.id == c.id)) {
        let mut body = plan_tree(&c.plan, scan);
        body.subplan_name = Some(format!("CTE {}", c.name));
        CTE_PLANS.with(|p| {
            p.borrow_mut().push(CtePlan {
                id: c.id,
                plan: body,
                sql: c.sql.clone(),
                outer: c.outer.clone(),
                own: c.own.clone(),
            });
        });
    }
    n
}

/// The CTE InitPlans the trees drawn since the last call scan, in the
/// order of the query's WITH list, which their ids follow: PostgreSQL
/// attaches them to the plan's top node ahead of its other InitPlans, in
/// `cteList` order (`SS_process_ctes` runs before any sublink is planned),
/// whichever side of a join reads its CTE first.
pub(crate) fn take_cte_plans() -> Vec<PlanNode> {
    let mut plans = CTE_PLANS.with(|p| std::mem::take(&mut *p.borrow_mut()));
    plans.sort_by_key(|c| c.id);
    plans.into_iter().map(|c| c.plan).collect()
}

/// A join's key names are `alias<US>column`; a plan names only the alias.
pub(crate) fn display_alias(name: &str) -> String {
    name.split(secantus_pgplan::joins::SEP)
        .next()
        .unwrap_or(name)
        .to_string()
}

fn table_scan(table: &str, filter: &Document, scan: &ScanChooser<'_>) -> PlanNode {
    let mut n = match scan.index(table, filter) {
        Some(index) => {
            let mut n = PlanNode::new(format!("Index Scan using {index} on {table}"));
            n.props.push(("Index Name".into(), index));
            n
        }
        None => PlanNode::new(format!("Seq Scan on {table}")),
    };
    n.props.push(("Relation Name".into(), table.to_string()));
    n
}

/// Whether one side of a join is unique on the columns its join clauses
/// fix (`keys`, join keys `alias<US>column`): `(proven, probe)`, the
/// probe the table and fields [`resolve_inner_unique`] checks against the
/// table's unique indexes where the side is one table's plain scan.
fn side_uniqueness(
    side: &JoinNode,
    keys: &[&str],
    has_on: bool,
) -> (bool, Option<(String, Vec<String>)>) {
    let JoinNode::Leaf { plan, columns, .. } = side else {
        return (false, None);
    };
    // A subquery's DISTINCT, GROUP BY or set operation proves its output
    // unique on the columns the join fixes (`rel_is_distinct_for`, RP-356).
    let fixed_outputs: Vec<bool> = columns
        .iter()
        .map(|(c, _)| keys.iter().any(|k| k == c))
        .collect();
    if let Some(unique) = query_is_distinct_for(plan, &fixed_outputs) {
        // No join clause at all is never unique (`innerrel_is_unique`
        // returns false first).
        return (unique && (has_on || fixed_outputs.iter().any(|&f| f)), None);
    }
    let Statement::Select(leaf) = plan.as_ref() else {
        return (false, None);
    };
    if leaf.sub.is_some() || leaf.join.is_some() || leaf.series.is_some() || leaf.table.is_empty() {
        return (false, None);
    }
    // Column names: a join key is `alias<US>column`.
    let name = |key: &str| {
        key.split(secantus_pgplan::joins::SEP)
            .nth(1)
            .map(str::to_string)
    };
    let mut fixed: Vec<String> = keys
        .iter()
        .copied()
        .filter(|k| columns.iter().any(|(c, _)| c == k))
        .filter_map(name)
        .collect();
    if fixed.is_empty() {
        return (false, None);
    }
    let mut consts = Vec::new();
    constant_equalities(&leaf.filter, &mut consts);
    fixed.extend(consts.iter().filter_map(|f| {
        columns
            .iter()
            .find(|(_, cf)| cf == f)
            .and_then(|(k, _)| name(k))
    }));
    (false, Some((leaf.table.clone(), fixed)))
}

/// Whether a join's right side is the source a select list's
/// set-returning calls were lifted into (`srf_tlist`), planned once per
/// left row (`Lateral`) or, its calls constant, as its rows (`Leaf`).
pub(crate) fn is_project_set_source(node: &JoinNode) -> bool {
    let first = match node {
        JoinNode::Leaf { columns, .. } => columns.first().map(|(k, _)| k.as_str()),
        JoinNode::Lateral { columns, .. } => columns.first().map(|(k, _)| k.as_str()),
        JoinNode::Join { .. } => None,
    };
    first
        .and_then(|k| k.split(secantus_pgplan::joins::SEP).next())
        .is_some_and(secantus_pgplan::is_project_set_alias)
}

/// Whether a joined-row key is a column of a [`is_project_set_source`].
fn reads_project_set(key: &str) -> bool {
    key.split_once(secantus_pgplan::joins::SEP)
        .is_some_and(|(alias, _)| secantus_pgplan::is_project_set_alias(alias))
}

fn join_tree(node: &JoinNode, scan: &ScanChooser<'_>) -> PlanNode {
    match node {
        JoinNode::Lateral { .. } => PlanNode::new("Function Scan"),
        JoinNode::Leaf { plan, def, .. } if matches!(plan.as_ref(), Statement::CteScan(_)) => {
            let Statement::CteScan(c) = plan.as_ref() else {
                unreachable!()
            };
            cte_scan(c, &def.name, scan)
        }
        JoinNode::Leaf { plan, def, columns } => {
            let mut n = plan_tree(plan, scan);
            // The one row a FROM-less select's set-returning calls run over
            // is the Result PostgreSQL plans for no FROM (RP-1777).
            if n.name == "Result"
                && !def.name.is_empty()
                && def.name != secantus_pgplan::ONE_ROW_ALIAS
            {
                n.name = format!("Subquery Scan on {}", def.name);
            }
            // A scan of an aliased relation names the alias too.
            let alias = columns
                .first()
                .and_then(|(key, _)| key.split(secantus_pgplan::joins::SEP).next())
                .map(str::to_string);
            let relation = n
                .props
                .iter()
                .find(|(k, _)| k == "Relation Name")
                .map(|(_, v)| v.clone());
            if let (Some(alias), Some(rel)) = (alias, relation) {
                if alias != rel && !alias.is_empty() {
                    n.name = format!("{} {alias}", n.name);
                    n.props.push(("Alias".into(), alias));
                }
            }
            n
        }
        // A select list's set-returning calls, lifted into a LATERAL
        // source (`srf_tlist`), run in a ProjectSet over the rows below
        // (`make_project_set`, RP-1777): one per nesting level.
        JoinNode::Join {
            kind: JoinKind::Inner,
            left,
            right,
            on: None,
            ..
        } if is_project_set_source(right) => PlanNode::over("ProjectSet", join_tree(left, scan)),
        JoinNode::Join {
            kind,
            left,
            right,
            equi,
            merged,
            expr_keys,
            on,
            on_other,
            ..
        } => {
            let side = match kind {
                JoinKind::Inner => "",
                JoinKind::Left => " Left",
                JoinKind::Right => " Right",
                JoinKind::Full => " Full",
            };
            // A join whose ON is one equality of expressions over its two
            // sides is hashed on it (`hash_inner_and_outer` takes any
            // clause whose sides read disjoint relations), each row's
            // value computed once, as the server runs it (RP-2130): drawn
            // so where a side is itself a join, which the two-table
            // pricing does not redraw (RP-2129).
            let expr_hashed = equi.is_empty()
                && merged.is_empty()
                && expr_keys.len() == 1
                && !*on_other
                && matches!(kind, JoinKind::Inner | JoinKind::Left)
                && [left, right]
                    .iter()
                    .any(|s| matches!(s.as_ref(), JoinNode::Join { .. }));
            let equi_or_expr = !equi.is_empty() || expr_hashed;
            let name = if !equi_or_expr {
                format!("Nested Loop{side} Join").replace("Nested Loop Join", "Nested Loop")
            } else {
                format!("Hash{side} Join")
            };
            let mut n = PlanNode::new(name);
            // Each side one table's plain scan: the fields its join
            // clauses fix, for `resolve_inner_unique` -- the right side's
            // for the join as drawn, the left one's for a plan that reads
            // it inner (RP-1030).
            // A clause of an expression of one side and a bare column of
            // the other fixes that column too (`relation_has_unique_index_for`
            // matches `outer_expr = inner_var`; RP-1297).
            let right_keys: Vec<&str> = equi
                .iter()
                .map(|(_, r)| r.as_str())
                .chain(merged.iter().map(|(_, _, r)| r.as_str()))
                .chain(expr_keys.iter().filter_map(|e| e.right_column.as_deref()))
                .collect();
            let left_keys: Vec<&str> = equi
                .iter()
                .map(|(l, _)| l.as_str())
                .chain(merged.iter().map(|(_, l, _)| l.as_str()))
                .chain(expr_keys.iter().filter_map(|e| e.left_column.as_deref()))
                .collect();
            (n.inner_unique, n.unique_probe) = side_uniqueness(right, &right_keys, on.is_some());
            (n.outer_unique, n.outer_unique_probe) =
                side_uniqueness(left, &left_keys, on.is_some());
            n.children.push(join_tree(left, scan));
            let right = join_tree(right, scan);
            n.children.push(if !equi_or_expr {
                right
            } else {
                PlanNode::over("Hash", right)
            });
            n
        }
    }
}

/// The `Hash Semi Join` an IN or EXISTS sublink is pulled up into
/// (RP-411): the outer relation's scan, and the inner one's under a Hash.
/// Priced by the server where `semi_join_estimate` models the path.
pub(crate) fn semi_join_tree(sj: &secantus_pgplan::SemiJoin) -> PlanNode {
    let scan = |(table, shown): &(String, String)| {
        let mut n = PlanNode::new(if table == shown {
            format!("Seq Scan on {table}")
        } else {
            format!("Seq Scan on {table} {shown}")
        });
        n.props.push(("Relation Name".into(), table.clone()));
        if table != shown {
            n.props.push(("Alias".into(), shown.clone()));
        }
        n
    };
    let mut n = PlanNode::new("Hash Semi Join");
    n.details.push(("Hash Cond".into(), sj.hash_cond.clone()));
    n.children.push(scan(&sj.outer));
    n.children.push(PlanNode::over("Hash", scan(&sj.inner)));
    n
}

/// A [`semi_join_tree`]'s outer scan filtered by the WHERE's conjuncts
/// over the outer relation alone (RP-411).
pub(crate) fn outer_quals_on_semi_join(
    tree: &mut PlanNode,
    quals: &[(String, Option<String>)],
    index_columns: &dyn Fn(&str) -> Vec<String>,
) {
    if !quals.is_empty() {
        quals_on_scan(&mut tree.children[0], quals, index_columns);
    }
}

/// A [`semi_join_tree`]'s inner scan filtered by the IN subquery's own
/// WHERE (RP-411).
pub(crate) fn inner_quals_on_semi_join(
    tree: &mut PlanNode,
    quals: &[(String, Option<String>)],
    index_columns: &dyn Fn(&str) -> Vec<String>,
) {
    if !quals.is_empty() {
        quals_on_scan(&mut tree.children[1].children[0], quals, index_columns);
    }
}

/// A [`semi_join_tree`] planned as the inner join of its inner side made
/// unique on the compared column (`create_unique_path`, RP-411): a `Hash
/// Join` hashing a `HashAggregate` of the inner scan, grouped by the key.
pub(crate) fn unique_ify_semi_join(
    tree: &mut PlanNode,
    sj: &secantus_pgplan::SemiJoin,
    agg: crate::scan_estimate::Estimate,
) {
    tree.name = "Hash Join".into();
    let hash = &mut tree.children[1];
    let scan = hash.children.remove(0);
    let mut grouped = PlanNode::over("HashAggregate", scan);
    grouped.estimate = Some(agg);
    grouped.details.push((
        "Group Key".into(),
        match &sj.inner_expr {
            Some(e) => e.text.clone(),
            None => format!("{}.{}", sj.inner.1, sj.inner_col),
        },
    ));
    hash.children.push(grouped);
}

/// The plan tree of a two-table join planned on the narrow path
/// (`Select::join`, RP-361), as `join_tree` draws a `JoinRows` join: each
/// side its table's scan named by its alias, or its subquery's; an ON
/// equality a `Hash Join` with the right side under a `Hash` (a LEFT join
/// `Hash Left Join`), and a cross join a `Nested Loop`.
fn join_select_tree(j: &secantus_pgplan::JoinSelect, scan: &ScanChooser<'_>) -> PlanNode {
    let side = |(table, alias): &(String, String), sub: &Option<Box<Statement>>| {
        let mut n = match sub {
            Some(plan) if matches!(plan.as_ref(), Statement::CteScan(_)) => {
                let Statement::CteScan(c) = plan.as_ref() else {
                    unreachable!()
                };
                return cte_scan(c, alias, scan);
            }
            Some(plan) => {
                let mut n = PlanNode::over(
                    format!("Subquery Scan on {}", display_alias(alias)),
                    plan_tree(plan, scan),
                );
                n.props.push(("Alias".into(), display_alias(alias)));
                return n;
            }
            None => table_scan(table, &Document::new(), scan),
        };
        if !alias.is_empty() && alias != table {
            n.name = format!("{} {alias}", n.name);
            n.props.push(("Alias".into(), alias.clone()));
        }
        n
    };
    let kind = if j.left_join { " Left" } else { "" };
    let left = side(&j.left, &j.left_sub);
    let right = side(&j.right, &j.right_sub);
    match &j.on {
        Some((a, b)) => {
            let mut n = PlanNode::new(format!("Hash{kind} Join"));
            // The inner side a plain table: the column its join clause
            // fixes, for `resolve_inner_unique`.
            if j.right_sub.is_none() && !j.right.0.is_empty() {
                let col = if a.0 == j.right.1 { &a.1 } else { &b.1 };
                n.unique_probe = Some((j.right.0.clone(), vec![col.clone()]));
            }
            // The left one's, for a plan that reads it inner (RP-1030).
            if j.left_sub.is_none() && !j.left.0.is_empty() {
                let col = if a.0 == j.right.1 { &b.1 } else { &a.1 };
                n.outer_unique_probe = Some((j.left.0.clone(), vec![col.clone()]));
            }
            n.children.push(left);
            n.children.push(PlanNode::over("Hash", right));
            n
        }
        None => {
            let mut n = PlanNode::new(if j.left_join {
                "Nested Loop Left Join"
            } else {
                "Nested Loop"
            });
            n.children.push(left);
            n.children.push(right);
            n
        }
    }
}

/// Mark a two-table hash join, drawn and priced as its partial path `p`,
/// as the plan under a Gather at `gather` (RP-1706): its outer scan a
/// Parallel Seq Scan, and with a Parallel Hash the join, the Hash and the
/// inner scan parallel-aware too.
pub(crate) fn mark_partial_hash_join(
    root: &mut PlanNode,
    p: crate::parallel_paths::ParallelJoin,
    gather: crate::scan_estimate::Estimate,
) {
    let crate::parallel_paths::PartialKind::Hash { parallel_hash } = p.kind else {
        return;
    };
    let [scan, hash] = root.children.as_mut_slice() else {
        return;
    };
    scan.parallel_aware = true;
    hash.parallel_aware = parallel_hash;
    if let Some(inner) = hash.children.first_mut() {
        inner.parallel_aware = parallel_hash;
    }
    root.parallel_aware = parallel_hash;
    root.gather = Some((p.workers, gather));
}

/// Put the Gather a plan runs under over it (RP-1706): `Workers Planned`
/// after its target list, which is its input's.
pub(crate) fn draw_gather(root: &mut PlanNode) {
    let Some((workers, est)) = root.gather.take() else {
        return;
    };
    let input = std::mem::replace(root, PlanNode::new("Gather"));
    if let Some(output) = input.details.iter().find(|(k, _)| k == "Output") {
        root.details.push(output.clone());
    }
    root.details
        .push(("Workers Planned".into(), workers.to_string()));
    root.estimate = Some(est);
    root.children.push(input);
}

/// Give a `Nested Loop` over two scans the plan the cost model chose
/// (RP-329): its estimate and its inputs', the outer side first, and the
/// inner read through a `Materialize` when that is the cheaper path.
/// `a` and `b` are the scans in the order the join tree lists them.
pub(crate) fn price_nest_loop(
    root: &mut PlanNode,
    plan: &secantus_pgplan::joincost::NestLoopPlan,
    a: crate::scan_estimate::Estimate,
    b: crate::scan_estimate::Estimate,
    join: crate::scan_estimate::Estimate,
) {
    if !matches!(
        root.name.as_str(),
        "Nested Loop" | "Nested Loop Left Join" | "Nested Loop Anti Join"
    ) || root.children.len() != 2
    {
        return;
    }
    let mut right = root.children.pop().expect("two children");
    let mut left = root.children.pop().expect("two children");
    left.estimate = Some(a);
    right.estimate = Some(b);
    let (outer, inner) = if plan.b_outer {
        root.swap_unique_sides();
        (right, left)
    } else {
        (left, right)
    };
    let inner = match plan.material {
        Some((startup, total)) => {
            let (_, _, rows, width) = inner.estimate.expect("priced");
            let mut m = PlanNode::over("Materialize", inner);
            m.estimate = Some((startup, total, rows, width));
            m
        }
        None => inner,
    };
    root.children.push(outer);
    root.children.push(inner);
    root.estimate = Some(join);
}

/// Draw and price a two-table join's tree as the path
/// [`PgHandler::hash_join_estimate`] picked (RP-330 to RP-978): a hash, merge
/// or parameterized nested loop join, each side's scan named after the
/// index it reads. `join_conds` are the joins' clauses without their join
/// filters (`ExplainOptions::join_key_conds`, RP-1240).
pub(crate) fn apply_join_pick(
    tree: &mut PlanNode,
    sel: &secantus_pgplan::Select,
    est: crate::scan_estimate::JoinEstimate,
    join_conds: &[String],
) {
    let (a, b, join, pick, indexes) = est;
    match pick {
        crate::scan_estimate::JoinPick::Hash { swap } => price_hash_join(tree, a, b, join, swap),
        // The merge path PostgreSQL keeps (RP-366):
        // both inputs sorted on the join keys.
        crate::scan_estimate::JoinPick::Merge { b_outer, plan, .. } => {
            // On an expression key, the texts
            // of its one ON equality (RP-1032).
            // On several clauses, each clause's keys in the ON's order, as
            // `sort_inner_and_outer` sorts each input on all of them
            // (RP-1239).
            let several = matches!(join_conds, [cond] if split_conjuncts(cond).len() > 1);
            let keys = if several || crate::scan_estimate::has_expr_join_key(sel) {
                match join_conds {
                    [cond] => merge_keys_texts(&tree.children[0], cond),
                    _ => None,
                }
            } else {
                join_key_texts(sel)
            };
            if let Some(keys) = keys {
                price_merge_join(tree, a, b, join, &plan, b_outer, &keys);
            }
        }
        // A nested loop into the inner side's unique
        // key index, parameterized by the outer row
        // (RP-978).
        crate::scan_estimate::JoinPick::NestParam {
            b_outer,
            index_only,
            bitmap,
        } => {
            // Over an expression of the outer side (RP-1295), the key is
            // the inner operand of the join's one ON equality.
            let keys = if crate::scan_estimate::has_expr_join_key(sel) {
                match join_conds {
                    [cond] => expr_merge_key_texts(&tree.children[0], cond),
                    _ => None,
                }
            } else {
                join_key_texts(sel)
            };
            let inner_key = keys.and_then(|(l, r)| {
                let k = if b_outer { l } else { r };
                k.split_once('.')
                    .map(|(a, c)| (a.to_string(), c.to_string()))
            });
            let index = indexes[1].as_ref().map(|ix| ix.name.clone());
            if let (Some((alias, column)), Some(index)) = (inner_key, index) {
                price_param_nest_loop(
                    tree,
                    a,
                    b,
                    join,
                    b_outer,
                    &crate::scan_estimate::ParamScan {
                        index,
                        alias,
                        column,
                        index_only,
                        read: Vec::new(),
                        memoize: None,
                        bitmap,
                    },
                );
            }
        }
        // A LEFT join's nested loop over the two scans (RP-1103), or an
        // inner join's (RP-1171): the Hash removed, the ON its Join Filter
        // (`attach_join_conds`).
        crate::scan_estimate::JoinPick::Nest {
            plan,
            filters_first,
        } => {
            let name = match tree.name.as_str() {
                "Hash Left Join" => Some("Nested Loop Left Join"),
                "Hash Anti Join" => Some("Nested Loop Anti Join"),
                "Hash Join" => Some("Nested Loop"),
                _ => None,
            };
            if let Some(name) = name.filter(|_| {
                tree.children.len() == 2
                    && tree.children[1].name == "Hash"
                    && tree.children[1].children.len() == 1
            }) {
                let mut hash = tree.children.pop().expect("two children");
                tree.children.push(hash.children.pop().expect("one child"));
                tree.filters_first = filters_first;
                tree.name = name.into();
                price_nest_loop(tree, &plan, a, b, join);
            }
        }
    }
    // A side read through its index (RP-369).
    if tree.estimate.is_some() {
        match pick {
            // A merge's presorted input may be read index-only.
            crate::scan_estimate::JoinPick::Merge {
                index_only: (outer, inner),
                ..
            } => {
                let [first, second] = indexes;
                let only = |ix: Option<crate::scan_estimate::ScanIndex>, only| {
                    ix.map(|ix| crate::scan_estimate::ScanIndex { only, ..ix })
                };
                name_scan_indexes(tree, &[only(first, outer), only(second, inner)]);
            }
            _ => name_index_scans(tree, &indexes),
        }
    }
}

/// Draw and price a two-table Nested Loop as
/// [`PgHandler::nest_loop_estimate`] priced it (RP-329, RP-354): the inner
/// materialised or read through its index parameterized by the outer row,
/// each side its own cheapest path -- a LEFT join's preserved side, or a
/// side no join clause parameterizes, read through its index where that
/// wins (RP-354, RP-1068) -- before the loop orders them.
pub(crate) fn apply_nest_loop(tree: &mut PlanNode, est: crate::scan_estimate::NestLoopEstimate) {
    let (plan, a, b, join, param, indexes) = est;
    // Each side as the cost model priced it, its WHERE the Index Cond of
    // an index path or the Filter of its Seq Scan, as the scans' quals are
    // placed later by the index each names.
    if tree.children.len() == 2 {
        for (side, index) in tree.children.iter_mut().zip(indexes) {
            let table = scanned_table(&side.name);
            if let (Some(table), true) = (table, side.children.is_empty()) {
                scan_path_node(side, index, &table);
            }
        }
    }
    price_nest_loop(tree, &plan, a, b, join);
    // The inner read through its index, the join
    // clause its Index Cond (RP-354).
    if let Some(p) = param {
        param_index_inner(tree, &p);
    }
}

/// Make a priced `Nested Loop`'s inner scan the index scan parameterized
/// by the outer row the cost model chose (RP-354): its name and index,
/// and the column whose join clause [`move_param_conds`] makes its
/// `Index Cond`.
pub(crate) fn param_index_inner(root: &mut PlanNode, p: &crate::scan_estimate::ParamScan) {
    let Some(inner) = root.children.get_mut(1) else {
        return;
    };
    // Drawn as an index scan where the side's own qual has one (RP-1327).
    let Some(table) = scanned_table(&inner.name) else {
        return;
    };
    inner.props.retain(|(k, _)| k != "Index Name");
    if let Some((total, rows)) = p.bitmap {
        // A Bitmap Heap Scan over its Bitmap Index Scan (RP-1616),
        // [`move_param_conds`] giving the one its `Recheck Cond` and the
        // other its `Index Cond`.
        inner.name = format!("Bitmap Heap Scan on {table}");
        inner.children = vec![bitmap_index_scan(&p.index, (0.0, total, rows, 0))];
    } else {
        let kind = if p.index_only {
            "Index Only Scan"
        } else {
            "Index Scan"
        };
        inner.name = format!("{kind} using {} on {table}", p.index);
        inner
            .props
            .insert(0, ("Index Name".into(), p.index.clone()));
    }
    inner.param_cond = Some((p.alias.clone(), p.column.clone()));
    // Under a Memoize (`create_memoize_plan`), its rows and width the
    // scan's; [`move_param_conds`] gives it its cache key.
    if let Some((startup, total)) = p.memoize {
        let scan = root.children.pop().expect("an inner side");
        let (_, _, rows, width) = estimate_of(&scan);
        let mut m = PlanNode::over("Memoize", scan);
        m.estimate = Some((startup, total, rows, width));
        m.memo = Some(MemoInfo {
            read: p.read.clone(),
            stats: None,
        });
        root.children.push(m);
    }
}

/// A Nested Loop's inner side as the scan parameterized by the outer row:
/// the inner itself, or the scan under its Memoize.
pub(crate) fn param_scan(inner: &PlanNode) -> &PlanNode {
    match inner.children.as_slice() {
        [scan] if inner.name == "Memoize" => scan,
        _ => inner,
    }
}

/// `(l op r)`'s two operands, split at its comparison operator outside
/// any parentheses, string literal or quoted identifier.
pub(crate) fn comparison_operands(c: &str) -> Option<(String, String)> {
    let body = c.strip_prefix('(')?.strip_suffix(')')?;
    let bytes = body.as_bytes();
    let (mut depth, mut quoted, mut ident) = (0i32, false, false);
    for i in 0..bytes.len() {
        match bytes[i] {
            b'\'' if !ident => quoted = !quoted,
            b'"' if !quoted => ident = !ident,
            b'(' if !quoted && !ident => depth += 1,
            b')' if !quoted && !ident => depth -= 1,
            b' ' if !quoted && !ident && depth == 0 => {
                for op in ["<=", ">=", "<>", "<", ">", "="] {
                    let sep = format!(" {op} ");
                    if body[i..].starts_with(&sep) {
                        return Some((body[..i].to_string(), body[i + sep.len()..].to_string()));
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// Move each nested loop's join clause that its inner index scan takes as
/// a parameterized index qual from the join's `Join Filter` to the scan's
/// `Index Cond`, written inner column first and unqualified, its operator
/// commuted where the clause named the outer side first
/// (`fix_indexqual_references`, RP-354). The other conjuncts stay the
/// join's filter.
pub(crate) fn move_param_conds(root: &mut PlanNode) {
    for c in &mut root.children {
        move_param_conds(c);
    }
    if !root.name.starts_with("Nested Loop") || root.children.len() != 2 {
        return;
    }
    if move_cond_below(root) {
        return;
    }
    let Some((alias, column)) = param_scan(&root.children[1]).param_cond.clone() else {
        return;
    };
    let Some(at) = root.details.iter().position(|(k, _)| k == "Join Filter") else {
        return;
    };
    let text = root.details[at].1.clone();
    let conjuncts = split_conjuncts(&text);
    // Every clause bounding the column is an index qual, in the join's
    // order: two bounds print as one `Index Cond` of both.
    let own = format!("{alias}.{column}");
    let mut conds = Vec::new();
    let mut rest = Vec::new();
    let written = conjuncts.clone();
    for c in conjuncts {
        match index_cond_text(&c, &own, &column) {
            Some(moved) => conds.push(moved),
            None => rest.push(c),
        }
    }
    let cond = match conds.as_slice() {
        [] => return,
        [one] => one.clone(),
        many => format!("({})", many.join(" AND ")),
    };
    // The other join clauses move into the scan too
    // (`join_clause_is_movable_into`): its `Filter`, its own columns
    // unqualified. One that reads no inner column -- a LEFT join's ON
    // restriction of its outer side -- cannot move, and stays the join's
    // `Join Filter`.
    let (rest, kept): (Vec<String>, Vec<String>) =
        rest.into_iter().partition(|c| mentions_alias(c, &alias));
    match kept.as_slice() {
        [] => {
            root.details.remove(at);
        }
        [one] => root.details[at].1 = one.clone(),
        many => root.details[at].1 = format!("({})", many.join(" AND ")),
    }
    // A Memoize's cache key: each clause moved into the scan -- every one
    // reading the inner side -- its operand over the outer side
    // (`paraminfo_get_equal_hashops`), in the join's clause order, a
    // repeat included; binary, as none of them is an operator a hash join
    // could use (RP-916).
    if root.children[1].name == "Memoize" {
        let key: Vec<String> = written
            .iter()
            .filter(|c| mentions_alias(c, &alias))
            .filter_map(|c| {
                let (l, r) = comparison_operands(c)?;
                Some(if mentions_alias(&l, &alias) { r } else { l })
            })
            .collect();
        let memo = &mut root.children[1];
        memo.details = vec![
            ("Cache Key".into(), key.join(", ")),
            ("Cache Mode".into(), "binary".into()),
        ];
    }
    let inner = match root.children[1].name.as_str() {
        "Memoize" => &mut root.children[1].children[0],
        _ => &mut root.children[1],
    };
    // A Bitmap Heap Scan (RP-1616) rechecks the join clause as written,
    // its own columns unqualified (`bitmapqualorig`), and its Bitmap Index
    // Scan holds it as the `Index Cond` (`create_bitmap_scan_plan`). It
    // is drawn only where the scan has no index qual or filter of its own.
    if inner.name.starts_with("Bitmap Heap Scan on ") {
        if inner.details.iter().any(|(k, _)| k == "Index Cond") || !rest.is_empty() {
            return;
        }
        let recheck: Vec<String> = written
            .iter()
            .filter(|c| index_cond_text(c, &own, &column).is_some())
            .map(|c| unqualify(c, &alias))
            .collect();
        let recheck = match recheck.as_slice() {
            [one] => one.clone(),
            many => format!("({})", many.join(" AND ")),
        };
        inner.details.insert(0, ("Recheck Cond".into(), recheck));
        if let Some(index) = inner.children.first_mut() {
            index.details.insert(0, ("Index Cond".into(), cond));
        }
        return;
    }
    // The scan's own bound of the column is an index qual beside the
    // join's, printed after it (RP-979). The index quals go in index
    // column order, each column's join clauses before its own
    // (`get_join_index_paths`), so an `=` of the leading column the
    // join's column follows comes first: `((x = 5) AND (y > e.a))`
    // (RP-1444).
    let mut all = conds.clone();
    match inner.details.iter().position(|(k, _)| k == "Index Cond") {
        Some(i) => {
            let own = inner.details.remove(i).1;
            let (earlier, same): (Vec<String>, Vec<String>) = split_conjuncts(&own)
                .into_iter()
                .partition(|c| comparison_operands(c).is_some_and(|(l, _)| l != column));
            all = earlier;
            all.extend(conds.iter().cloned());
            all.extend(same);
            inner
                .details
                .insert(0, ("Index Cond".into(), format!("({})", all.join(" AND "))));
        }
        None => inner.details.insert(0, ("Index Cond".into(), cond)),
    }
    // A clause the index quals imply is not checked again
    // (`create_indexscan_plan`'s `predicate_implied_by`), though it was
    // costed: a strict `<` or `>` implies `<>` of the same two operands
    // (RP-1443).
    let rest: Vec<String> = rest
        .iter()
        .map(|c| unqualify(c, &alias))
        .filter(|c| !secantus_pgplan::optimizer::predtest::implied_by(c, &all))
        .collect();
    if !rest.is_empty() {
        drop_filter_placeholder(inner);
    }
    match rest.as_slice() {
        [] => {}
        [one] => inner.details.insert(1, ("Filter".into(), one.clone())),
        many => inner
            .details
            .insert(1, ("Filter".into(), format!("({})", many.join(" AND ")))),
    }
}

/// [`move_param_conds`] where the scan the outer row parameterizes is
/// below a join on `root`'s inner side ([`param_pair_loop`]): the loop's
/// one equality is that scan's `Index Cond`.
fn move_cond_below(root: &mut PlanNode) -> bool {
    fn find(n: &mut PlanNode) -> Option<&mut PlanNode> {
        if n.param_above {
            return Some(n);
        }
        n.children.iter_mut().find_map(find)
    }
    let at = root.details.iter().position(|(k, _)| k == "Join Filter");
    let Some(at) = at else {
        return false;
    };
    let text = root.details[at].1.clone();
    let Some(scan) = find(&mut root.children[1]) else {
        return false;
    };
    let Some((alias, column)) = scan.param_cond.clone() else {
        return false;
    };
    let Some(cond) = index_cond_text(&text, &format!("{alias}.{column}"), &column) else {
        return false;
    };
    scan.details.insert(0, ("Index Cond".into(), cond));
    scan.param_above = false;
    root.details.remove(at);
    true
}

/// The scan of a hash-joined pair's hashed side, where an outer row
/// parameterizes it.
fn param_leaf(pair: &mut PlanNode) -> Option<&mut PlanNode> {
    let hash = pair.children.get_mut(1).filter(|h| h.name == "Hash")?;
    let scan = hash.children.get_mut(0)?;
    scan.param_cond.is_some().then_some(scan)
}

/// Take that scan's `Index Cond`: its alias and the condition.
fn take_param_cond(pair: &mut PlanNode) -> Option<(String, String)> {
    let scan = param_leaf(pair)?;
    let at = scan.details.iter().position(|(k, _)| k == "Index Cond")?;
    let (alias, _) = scan.param_cond.clone()?;
    Some((alias, scan.details.remove(at).1))
}

/// Make the LEFT join of a table to a hash-joined pair the nested loop
/// into the pair parameterized by that table's row (RP-978): the loop's
/// Hash removed, the pair hashing its key table, read through the index
/// the outer row probes. `None` for a tree of another shape.
pub(crate) fn param_pair_loop(
    root: &mut PlanNode,
    plan: crate::scan_estimate::ParamPair,
) -> Option<()> {
    if root.name != "Hash Left Join"
        || root.children.len() != 2
        || root.children[1].name != "Hash"
        || root.children[1].children.len() != 1
    {
        return None;
    }
    let mut hash = root.children.pop()?;
    let mut pair = hash.children.pop()?;
    price_hash_join(&mut pair, plan.other, plan.key, plan.pair, plan.key_left);
    pair.estimate?;
    let scan = pair.children.get_mut(1)?.children.get_mut(0)?;
    name_scan_index(scan, &Some((plan.scan.index.clone(), plan.scan.index_only)));
    scan.param_cond = Some((plan.scan.alias, plan.scan.column));
    scan.param_above = true;
    root.children[0].estimate = Some(plan.preserved);
    root.children.push(pair);
    root.name = "Nested Loop Left Join".into();
    root.estimate = Some(plan.top);
    Some(())
}

/// Whether `text` names a column qualified by `alias` outside its string
/// literals.
fn mentions_alias(text: &str, alias: &str) -> bool {
    let prefix = format!("{alias}.");
    let mut quoted = false;
    let mut prev: Option<char> = None;
    for (i, c) in text.char_indices() {
        if c == '\'' {
            quoted = !quoted;
        } else if !quoted
            && text[i..].starts_with(&prefix)
            && prev.is_none_or(|p| !(p.is_alphanumeric() || p == '_' || p == '.' || p == '"'))
        {
            return true;
        }
        prev = Some(c);
    }
    false
}

/// `text` with each `alias.` qualifier dropped, as a scan prints its own
/// relation's columns.
fn unqualify(text: &str, alias: &str) -> String {
    let prefix = format!("{alias}.");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(&prefix) {
        let boundary = rest[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '.' || c == '"'));
        out.push_str(&rest[..at]);
        if !boundary {
            out.push_str(&prefix);
        }
        rest = &rest[at + prefix.len()..];
    }
    out.push_str(rest);
    out
}

/// The condition of a join whose ON keeps equalities beside one an
/// equivalence class with a constant replaced (RP-1138): each a class of
/// its own, which `generate_join_implied_equalities` turns back into a
/// clause, in the order the classes were made. `pairs` are `(left, right)`
/// operands. The one restriction list of the pair of relations serves both
/// join directions, so a nested loop's `Join Filter` has the left one
/// first whichever is outer; a hash or merge join's clauses are commuted
/// to put the outer one first (`get_switched_clauses`): `right_first`.
fn class_join_cond(pairs: &[(String, String)], right_first: bool) -> String {
    let parts: Vec<String> = pairs
        .iter()
        .map(|(l, r)| {
            if right_first {
                format!("({r} = {l})")
            } else {
                format!("({l} = {r})")
            }
        })
        .collect();
    and_conjuncts(&parts)
}

/// Draw a `Hash Join` of two scans as the plan of a class-constant join
/// (`ClassJoin`, RP-376, RP-1320): its Nested Loop, or its hash or merge
/// join on the further equalities alone, each scan filtered by the
/// classes' constants and named after the index it reads.
pub(crate) fn draw_class_join(
    root: &mut PlanNode,
    class: &crate::scan_estimate::ClassJoin,
    inner_unique: bool,
) {
    use crate::scan_estimate::{ClassPath, JoinPick};
    let hash_of_two =
        root.children.len() == 2 && root.children[1].name == "Hash" && root.name == "Hash Join";
    if !hash_of_two {
        return;
    }
    let [left_index, right_index] = class.indexes.clone();
    let b_outer = class.b_outer();
    let indexes = if b_outer {
        [right_index, left_index]
    } else {
        [left_index, right_index]
    };
    match &class.path {
        ClassPath::Nest(plan) => {
            let mut hash = root.children.pop().expect("two children");
            root.children.extend(hash.children.pop());
            root.name = "Nested Loop".into();
            if class.further.is_empty() {
                // Any other ON conjunct over both tables is its filter
                // (RP-1573).
                root.skip_cond_keeps_filter = true;
            } else {
                let text = class_join_cond(&class.further, false);
                root.details.insert(0, ("Join Filter".into(), text));
            }
            let (a, b) = class.scans;
            price_nest_loop(root, plan, a, b, class.join);
        }
        ClassPath::Keyed(keyed) => {
            let (outer, inner, join, pick, _) = keyed.as_ref();
            let label = match pick {
                JoinPick::Hash { swap } => {
                    price_hash_join(root, *outer, *inner, *join, *swap);
                    "Hash Cond"
                }
                JoinPick::Merge { plan, .. } => {
                    let (l, r): (Vec<&str>, Vec<&str>) = class
                        .further
                        .iter()
                        .map(|(l, r)| (l.as_str(), r.as_str()))
                        .unzip();
                    let keys = (l.join(", "), r.join(", "));
                    price_merge_join(root, *outer, *inner, *join, plan, b_outer, &keys);
                    "Merge Cond"
                }
                JoinPick::Nest { .. } | JoinPick::NestParam { .. } => return,
            };
            let text = class_join_cond(&class.further, b_outer);
            root.details.insert(0, (label.into(), text));
        }
    }
    root.skip_cond = true;
    root.clear_unique();
    root.inner_unique = inner_unique;
    for c in &class.fixed {
        mark_implied_filters(root, &c.added, &c.from);
    }
    name_scan_indexes(root, &indexes);
}

/// A `Join Filter`'s conjuncts: `((x) AND (y))` is `(x)` and `(y)`; one
/// conjunct is itself.
pub(crate) fn split_conjuncts(text: &str) -> Vec<String> {
    text.strip_prefix('(')
        .and_then(|t| t.strip_suffix(')'))
        .and_then(split_top_level_and)
        .filter(|parts| {
            parts.len() > 1 && parts.iter().all(|p| p.starts_with('(') && p.ends_with(')'))
        })
        .unwrap_or_else(|| vec![text.to_string()])
}

/// `body` split at each ` AND ` outside its parentheses, its string
/// literals and its quoted identifiers (a quote inside one is doubled);
/// `None` where its parentheses do not balance.
fn split_top_level_and(body: &str) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    let (mut depth, mut start) = (0i32, 0usize);
    let mut quote: Option<u8> = None;
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match (quote, bytes[i]) {
            (Some(q), b) => {
                if b == q {
                    quote = None;
                }
            }
            (None, b @ (b'\'' | b'"')) => quote = Some(b),
            (None, b'(') => depth += 1,
            (None, b')') => depth -= 1,
            (None, b' ') if depth == 0 && body[i..].starts_with(" AND ") => {
                parts.push(body[start..i].to_string());
                i += 5;
                start = i;
                continue;
            }
            _ => {}
        }
        if depth < 0 {
            return None;
        }
        i += 1;
    }
    parts.push(body[start..].to_string());
    (depth == 0).then_some(parts)
}

/// `(own op other)` or `(other op own)` as an index scan's `Index Cond`:
/// `(column op other)`, the operator commuted for the second.
fn index_cond_text(c: &str, own: &str, column: &str) -> Option<String> {
    let body = c.strip_prefix('(')?.strip_suffix(')')?;
    // An equality is the unique key's parameterized clause (RP-978).
    for op in ["<=", ">=", "<", ">", "="] {
        let sep = format!(" {op} ");
        let Some((l, r)) = body.split_once(&sep) else {
            continue;
        };
        if r.contains(&sep) {
            return None;
        }
        if l == own && r != own {
            return Some(format!("({column} {op} {r})"));
        }
        if r == own && l != own {
            let flipped = match op {
                "<" => ">",
                "<=" => ">=",
                ">" => "<",
                "=" => "=",
                _ => "<=",
            };
            return Some(format!("({column} {flipped} {l})"));
        }
        return None;
    }
    None
}

/// A two-table join's keys as a Sort Key prints them, `(left, right)`:
/// `alias.column` each (RP-366). From the narrow path's ON or the joined
/// rows' one equality; `None` for anything else.
pub(crate) fn join_key_texts(sel: &secantus_pgplan::Select) -> Option<(String, String)> {
    if let Some(j) = &sel.join {
        let (x, y) = j.on.as_ref()?;
        let (l, r) = if x.0 == j.left.1 { (x, y) } else { (y, x) };
        return Some((format!("{}.{}", l.0, l.1), format!("{}.{}", r.0, r.1)));
    }
    let sub = sel.sub.as_ref()?;
    let Statement::JoinRows(rows) = sub.plan.as_ref() else {
        return None;
    };
    let JoinNode::Join { equi, .. } = &rows.tree else {
        return None;
    };
    let [(l, r)] = equi.as_slice() else {
        return None;
    };
    let dotted = |k: &str| k.replace(secantus_pgplan::joins::SEP, ".");
    Some((dotted(l), dotted(r)))
}

/// A merge join's keys on an expression (RP-1032), `(left, right)` as
/// each Sort Key prints them, from its one ON equality `cond`: a column
/// as `alias.column`, an expression as a reference to the scan's
/// projected value, `((e2.b || 'x'::text))`. `left` is the outer scan as
/// the tree draws it before the merge is made.
pub(crate) fn expr_merge_key_texts(left: &PlanNode, cond: &str) -> Option<(String, String)> {
    let inner = cond.strip_prefix('(')?.strip_suffix(')')?;
    let (a, b) = inner.split_once(" = ")?;
    if b.contains(" = ") {
        return None;
    }
    let mut names = Vec::new();
    relation_names(left, &mut names);
    let text = merge_operand_text;
    match (
        names.contains(&first_qualifier(a)?),
        names.contains(&first_qualifier(b)?),
    ) {
        (true, false) => Some((text(a), text(b))),
        (false, true) => Some((text(b), text(a))),
        _ => None,
    }
}

/// The qualifier of the first qualified column in `o`, an operand's text:
/// `e2` of `upper(e2.b)` or of `((e2.a + 1))`. A `.` after anything but an
/// identifier (`1.5`) is not one.
fn first_qualifier(o: &str) -> Option<String> {
    let bytes = o.as_bytes();
    for (i, _) in o.match_indices('.') {
        let start = o[..i]
            .rfind(|c: char| !(c.is_alphanumeric() || c == '_'))
            .map_or(0, |p| p + 1);
        let ident = &o[start..i];
        if ident.starts_with(|c: char| c.is_alphabetic() || c == '_')
            && bytes
                .get(i + 1)
                .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_' || *b == b'"')
        {
            return Some(ident.to_string());
        }
    }
    None
}

/// A merge join key's text as a Merge Cond or a Sort Key prints it: a
/// column bare, anything else in parentheses, as `get_special_variable`
/// prints a reference to a non-Var entry of the Sort's target list --
/// `((e.a + 1))`, `(upper(e.b))`, `(COALESCE(e.a, 1))` (RP-1393).
fn merge_operand_text(o: &str) -> String {
    let column = !o.is_empty()
        && o.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '"' | '$'));
    if column {
        o.to_string()
    } else {
        format!("({o})")
    }
}

/// [`expr_merge_key_texts`] over each equality of an ON of one or several
/// (`((e.a + 1) = (e2.a + 2)) AND (e.b = e2.b)`): each side's keys in the
/// clauses' order, joined as a Sort Key lists them, `((e.a + 1)), e.b`
/// (RP-1239). `None` where any conjunct is not an equality of the two.
fn merge_keys_texts(left: &PlanNode, cond: &str) -> Option<(String, String)> {
    let (mut ls, mut rs) = (Vec::new(), Vec::new());
    for c in split_conjuncts(cond) {
        let (l, r) = expr_merge_key_texts(left, &c)?;
        ls.push(l);
        rs.push(r);
    }
    Some((ls.join(", "), rs.join(", ")))
}

/// The position of the conjunct of merge join ON `cond` comparing `key`,
/// the ORDER BY's column: the clause whose class
/// `select_outer_pathkeys_for_merge` puts first where the query's pathkeys
/// name it, the rest in the ON's order (RP-1367). `0` where none does.
pub(crate) fn merge_lead_index(cond: &str, key: &str) -> usize {
    let conds = split_conjuncts(cond);
    if conds.len() < 2 {
        return 0;
    }
    conds
        .iter()
        .position(|c| comparison_operands(c).is_some_and(|(l, r)| l == key || r == key))
        .unwrap_or(0)
}

/// `items` with the one at `at` moved first, where there is one.
fn lead_first(mut items: Vec<String>, at: usize) -> Vec<String> {
    if at > 0 && at < items.len() {
        let led = items.remove(at);
        items.insert(0, led);
    }
    items
}

/// Append `suffix` (` DESC`, ` NULLS FIRST`) to the lead Sort Key of
/// each Sort under merge join `root`, through a Materialize over the inner
/// one: the direction of an ORDER BY the merge's pathkeys adopt
/// (`select_outer_pathkeys_for_merge`, RP-1131). On several clauses the
/// key of clause `at` (from [`merge_lead_index`]) leads each Sort Key, the
/// rest in the ON's order, and only it takes the direction: `e.b DESC,
/// ((e.a + 1))` (RP-1367).
pub(crate) fn merge_sorts_direction(root: &mut PlanNode, suffix: &str, at: usize) {
    if suffix.is_empty() && at == 0 {
        return;
    }
    for c in &mut root.children {
        let sort = if c.name == "Materialize" && c.children.len() == 1 {
            &mut c.children[0]
        } else {
            c
        };
        if sort.name != "Sort" {
            continue;
        }
        for (k, v) in &mut sort.details {
            if k == "Sort Key" {
                let mut keys = lead_first(crate::split_top_level_commas(v), at);
                if let Some(first) = keys.first_mut() {
                    first.push_str(suffix);
                }
                *v = keys.join(", ");
            }
        }
    }
}

/// The `Merge Cond` of the merge join under `root` led by its clause `at`
/// (RP-1367), as [`merge_sorts_direction`] leads its Sorts.
pub(crate) fn merge_cond_lead(root: &mut PlanNode, at: usize) {
    if at == 0 {
        return;
    }
    if root.name.starts_with("Merge") && root.name.ends_with("Join") {
        for (k, v) in &mut root.details {
            if k == "Merge Cond" {
                let conds = split_conjuncts(v);
                if at < conds.len() {
                    *v = format!("({})", lead_first(conds, at).join(" AND "));
                }
            }
        }
        return;
    }
    for c in &mut root.children {
        merge_cond_lead(c, at);
    }
}

/// A `Merge Cond` equality with each expression operand as the Sort's
/// projected value it compares, `(e.b = ((e2.b || 'x'::text)))` (RP-1032);
/// several, each so, `((((e.a + 1)) = ((e2.a + 2))) AND (e.b = e2.b))`
/// (RP-1239).
fn merge_cond_text(c: &str) -> String {
    let parts = split_conjuncts(c);
    if parts.len() > 1 {
        let parts: Vec<String> = parts.iter().map(|p| merge_cond_text(p)).collect();
        return format!("({})", parts.join(" AND "));
    }
    let Some((a, b)) = c
        .strip_prefix('(')
        .and_then(|t| t.strip_suffix(')'))
        .and_then(|t| t.split_once(" = "))
        .filter(|(_, b)| !b.contains(" = "))
    else {
        return c.to_string();
    };
    format!("({} = {})", merge_operand_text(a), merge_operand_text(b))
}

/// Make the `Hash Join` this server drew the merge join PostgreSQL keeps
/// (RP-366): each input under a `Sort` on its key, the inner read through
/// a `Materialize` when the plan says so, and the join's, Sorts' and scans'
/// estimates. `b_outer` puts the right table outer (a LEFT join then the
/// `Merge Right Join` of the two the other way round); `outer` and `inner`
/// are the scans' estimates in that order; `keys` are the left and right
/// tables' key texts.
pub(crate) fn price_merge_join(
    root: &mut PlanNode,
    outer: crate::scan_estimate::Estimate,
    inner: crate::scan_estimate::Estimate,
    join: crate::scan_estimate::Estimate,
    plan: &secantus_pgplan::joincost::MergePlan,
    b_outer: bool,
    keys: &(String, String),
) {
    let kind = match root.name.as_str() {
        "Hash Join" => "Merge Join",
        "Hash Left Join" if b_outer => "Merge Right Join",
        "Hash Left Join" => "Merge Left Join",
        // Either side outer (RP-1297).
        "Hash Full Join" => "Merge Full Join",
        // The preserved side outer (RP-1389).
        "Hash Anti Join" if !b_outer => "Merge Anti Join",
        _ => return,
    };
    if root.children.len() != 2
        || root.children[1].name != "Hash"
        || root.children[1].children.len() != 1
    {
        return;
    }
    let mut hash = root.children.pop().expect("two children");
    let right = hash.children.pop().expect("one child");
    let left = root.children.pop().expect("two children");
    let (o, i, okey, ikey) = if b_outer {
        (right, left, &keys.1, &keys.0)
    } else {
        (left, right, &keys.0, &keys.1)
    };
    // An input read presorted through its index (RP-401) is that scan,
    // priced as the index's; any other is sorted on its key.
    let input = |mut n: PlanNode,
                 est: crate::scan_estimate::Estimate,
                 sort: (f64, f64),
                 presorted: bool,
                 key: &String| {
        if presorted {
            n.estimate = Some((sort.0, sort.1, est.2, est.3));
            return n;
        }
        n.estimate = Some(est);
        let mut s = PlanNode::over("Sort", n);
        s.details.push(("Sort Key".into(), key.clone()));
        s.estimate = Some((sort.0, sort.1, est.2, est.3));
        s
    };
    let osort = input(o, outer, plan.outer_sort, plan.presorted.0, okey);
    let isort = input(i, inner, plan.inner_sort, plan.presorted.1, ikey);
    let inner_node = match plan.material {
        Some((s, t)) => {
            let mut m = PlanNode::over("Materialize", isort);
            m.estimate = Some((s, t, inner.2, inner.3));
            m
        }
        None => isort,
    };
    root.children.push(osort);
    root.children.push(inner_node);
    root.name = kind.into();
    root.commute_cond = b_outer;
    if b_outer {
        root.swap_unique_sides();
    }
    root.estimate = Some(join);
}

/// How a merge join of a three-way chain reads one of its inputs.
pub(crate) enum MergeInput {
    /// Through this index, in its key's order (and whether index-only).
    Index(String, bool),
    /// Through a Sort on this key.
    Sort(String),
    /// As it is: the first join, a merge join already in the key's order.
    InOrder,
}

/// How a join of a three-way chain is drawn as the merge join the join
/// order search picked (RP-1059): how it reads each input, and whether it
/// reads its inner through a Materialize.
pub(crate) struct ChainMerge {
    pub(crate) outer: MergeInput,
    pub(crate) inner: MergeInput,
    pub(crate) material: bool,
}

/// How a join of a three-way chain is drawn as the nested loop the join
/// order search picked (RP-1059): how it reads its inner side.
pub(crate) enum ChainNest {
    /// Whole for each outer row, under a Materialize or not.
    Whole { material: bool },
    /// A table's scan of `index`, its `Index Cond` the outer row's key:
    /// index-only, or with `recheck` a bitmap heap scan (its `Recheck
    /// Cond`); under a Memoize on `cache_key`.
    Probe {
        index: String,
        only: bool,
        recheck: Option<String>,
        cond: String,
        cache_key: Option<String>,
    },
}

/// The scan of `rel`, its alias or, without one, its name, under `n`.
fn scan_for<'a>(n: &'a mut PlanNode, rel: &str) -> Option<&'a mut PlanNode> {
    if is_scan_name(&n.name) {
        let name = n
            .props
            .iter()
            .find(|(k, _)| k == "Alias")
            .or_else(|| n.props.iter().find(|(k, _)| k == "Relation Name"))
            .map(|(_, v)| v.clone());
        return (name.as_deref() == Some(rel)).then_some(n);
    }
    n.children.iter_mut().find_map(|c| scan_for(c, rel))
}

/// A three-way chain's merge joins and nested loops -- its first join, and
/// the top one; `None` in both for a hash join -- and the index each scan of a filtered table
/// reads (`None` a Seq Scan), by its alias.
pub(crate) struct ChainMerges {
    pub(crate) first: Option<ChainMerge>,
    pub(crate) top: Option<ChainMerge>,
    /// Each join likewise as a nested loop.
    pub(crate) first_nest: Option<ChainNest>,
    pub(crate) top_nest: Option<ChainNest>,
    pub(crate) scans: Vec<(String, Option<String>)>,
}

/// Make each join of a three-way chain the search drew as `Hash Join`s
/// (`reorder_three_table_chain`) the merge join or the nested loop (its
/// inner side out of the Hash, `ChainNest`) `m` says, if it says one:
/// the first join is the top join's outer side, or the one under its
/// `Hash`. A merge join's outer is first, each input its index's scan, a
/// `Sort` on its key or the first join already in order, the inner under
/// a `Materialize` where the path reads it so (`create_mergejoin_plan`).
/// `false`, the tree untouched, when the tree is not that shape.
pub(crate) fn merge_chain_joins(root: &mut PlanNode, m: &ChainMerges) -> bool {
    fn is_hash_join(n: &PlanNode) -> bool {
        n.name.starts_with("Hash")
            && n.name.ends_with("Join")
            && n.children.len() == 2
            && n.children[1].name == "Hash"
            && n.children[1].children.len() == 1
    }
    fn is_pair(n: &PlanNode) -> bool {
        is_hash_join(n)
            && n.children[0].children.is_empty()
            && n.children[1].children[0].children.is_empty()
    }
    fn input(mut n: PlanNode, how: &MergeInput) -> PlanNode {
        match how {
            MergeInput::Index(index, only) => {
                name_scan_index(&mut n, &Some((index.clone(), *only)));
                n
            }
            MergeInput::Sort(key) => {
                let mut s = PlanNode::over("Sort", n);
                s.details.push(("Sort Key".into(), key.clone()));
                s
            }
            MergeInput::InOrder => n,
        }
    }
    // `n` is a hash join here: its outer, then a Hash over its inner.
    fn to_merge(n: &mut PlanNode, m: &ChainMerge) {
        let mut hash = n.children.pop().expect("two children");
        let inner = hash.children.pop().expect("one child");
        let outer = n.children.pop().expect("two children");
        let inner = input(inner, &m.inner);
        n.children.push(input(outer, &m.outer));
        n.children.push(if m.material {
            PlanNode::over("Materialize", inner)
        } else {
            inner
        });
        n.name = n.name.replacen("Hash", "Merge", 1);
    }
    // The same join as a nested loop, its inner side out of the Hash.
    fn to_nest(n: &mut PlanNode, how: &ChainNest) {
        let mut hash = n.children.pop().expect("two children");
        let mut inner = hash.children.pop().expect("one child");
        match how {
            ChainNest::Whole { material } => {
                if *material {
                    inner = PlanNode::over("Materialize", inner);
                }
            }
            ChainNest::Probe {
                index,
                only,
                recheck,
                cond,
                cache_key,
            } => {
                let index_cond = ("Index Cond".to_string(), cond.clone());
                match recheck {
                    Some(recheck) => {
                        if let Some(table) = scanned_table(&inner.name) {
                            let ix = crate::scan_estimate::ScanIndex {
                                bitmap: Some((0.0, 0.0, 0.0, 0)),
                                ..crate::scan_estimate::ScanIndex::plain(index.clone())
                            };
                            index_path_node(&mut inner, ix, &table);
                        }
                        let recheck = ("Recheck Cond".to_string(), recheck.clone());
                        inner.details.insert(0, recheck);
                        if let Some(scan) = inner.children.first_mut() {
                            scan.details.insert(0, index_cond);
                        }
                    }
                    None => {
                        name_scan_index(&mut inner, &Some((index.clone(), *only)));
                        inner.details.insert(0, index_cond);
                    }
                }
                if let Some(key) = cache_key {
                    let mut memo = PlanNode::over("Memoize", inner);
                    memo.details = vec![
                        ("Cache Key".into(), key.clone()),
                        ("Cache Mode".into(), "logical".into()),
                    ];
                    inner = memo;
                }
            }
        }
        n.children.push(inner);
        n.name = match n.name.as_str() {
            "Hash Join" => "Nested Loop".into(),
            other => other.replacen("Hash", "Nested Loop", 1),
        };
    }
    if !is_hash_join(root)
        || !(is_pair(&root.children[0]) || is_pair(&root.children[1].children[0]))
    {
        return false;
    }
    // Before the merge joins, whose ordered inputs read their key's index.
    for (rel, index) in &m.scans {
        if let Some(scan) = scan_for(root, rel) {
            name_scan_index(scan, &index.clone().map(|i| (i, false)));
        }
    }
    let pair = if is_pair(&root.children[0]) {
        &mut root.children[0]
    } else if is_pair(&root.children[1].children[0]) {
        &mut root.children[1].children[0]
    } else {
        return false;
    };
    if let Some(first) = &m.first {
        to_merge(pair, first);
    }
    if let Some(first) = &m.first_nest {
        to_nest(pair, first);
    }
    if let Some(top) = &m.top {
        to_merge(root, top);
    }
    if let Some(top) = &m.top_nest {
        to_nest(root, top);
    }
    true
}

/// Whether a hash join's one-equality `Hash Cond` must be commuted so
/// its outer side's operand comes first (RP-373): `create_hashjoin_plan`
/// runs `get_switched_clauses`, which commutes every clause whose left
/// operand is not from the outer relation. `None` when the clause is not
/// one equality of two qualified columns, or neither operand names a
/// relation scanned under the outer child.
fn outer_first(n: &PlanNode, c: &str) -> Option<bool> {
    // A merge join's clauses are switched the same way
    // (`create_mergejoin_plan`, RP-1032).
    if !((n.name.starts_with("Hash") || n.name.starts_with("Merge")) && n.name.ends_with("Join"))
        || n.children.is_empty()
    {
        return None;
    }
    let inner = c.strip_prefix('(')?.strip_suffix(')')?;
    let (a, b) = inner.split_once(" = ")?;
    if b.contains(" = ") {
        return None;
    }
    // An operand may be an expression over one column, `(e2.a + 1)`
    // (RP-981).
    let qual = |o: &str| {
        o.trim_start_matches('(')
            .split_once('.')
            .map(|(q, _)| q.to_string())
    };
    let (qa, qb) = (qual(a)?, qual(b)?);
    let mut outer = Vec::new();
    relation_names(&n.children[0], &mut outer);
    match (outer.contains(&qa), outer.contains(&qb)) {
        (false, true) => Some(true),
        (true, false) => Some(false),
        _ => None,
    }
}

/// A hash or merge join's condition with each equality written outer
/// side first, as `create_hashjoin_plan` / `create_mergejoin_plan` leave
/// it: `get_switched_clauses` commutes every clause of the list whose
/// left operand is not from the outer relation, one clause at a time, so
/// `((e2.a = e.a) AND (e2.b = e.b))` over an outer `e` is `((e.a = e2.a)
/// AND (e.b = e2.b))` (RP-1062). A clause whose side `outer_first` cannot
/// tell is commuted when the join itself was swapped (`commute_cond`).
/// Anything else (a nested loop's `Join Filter`) is returned as is.
fn switched_clauses(n: &PlanNode, c: &str) -> String {
    let switch = |clause: &str| match outer_first(n, clause) {
        Some(true) => commute_equality(clause).unwrap_or_else(|| clause.to_string()),
        Some(false) => clause.to_string(),
        None if n.commute_cond => commute_equality(clause).unwrap_or_else(|| clause.to_string()),
        None => clause.to_string(),
    };
    let parts = split_conjuncts(c);
    if parts.len() == 1 {
        return switch(c);
    }
    if !((n.name.starts_with("Hash") || n.name.starts_with("Merge")) && n.name.ends_with("Join")) {
        return c.to_string();
    }
    let parts: Vec<String> = parts.iter().map(|p| switch(p)).collect();
    format!("({})", parts.join(" AND "))
}

/// A nested loop's ON conjuncts in the order PostgreSQL lists them
/// (RP-920): `build_joinrel_restrictlist` takes the outer rel's `joininfo`
/// first, and a join rel's `joininfo` holds its base rels' clauses in
/// the order of its own outer and inner sides, so each conjunct goes by
/// the first relation of the outer subtree it names, ties kept in ON
/// order (`order_qual_clauses` is stable). Anything not a plain AND of
/// parenthesised conjuncts, each naming an outer relation, is left as is.
fn joininfo_order(n: &PlanNode, c: &str) -> String {
    let Some(inner) = c.strip_prefix('(').and_then(|t| t.strip_suffix(')')) else {
        return c.to_string();
    };
    if !(inner.starts_with('(') && inner.ends_with(')') && inner.contains(") AND (")) {
        return c.to_string();
    }
    if n.children.len() != 2 {
        return c.to_string();
    }
    let parts: Vec<&str> = inner.split(" AND ").collect();
    if parts
        .iter()
        .any(|p| !(p.starts_with('(') && p.ends_with(')')))
    {
        return c.to_string();
    }
    let mut outer = Vec::new();
    relation_names(&n.children[0], &mut outer);
    let mut keyed = Vec::new();
    for p in &parts {
        let quals = qualifiers(p);
        let Some(rank) = outer.iter().position(|o| quals.contains(o)) else {
            return c.to_string();
        };
        keyed.push((rank, *p));
    }
    keyed.sort_by_key(|k| k.0);
    let parts: Vec<&str> = keyed.into_iter().map(|(_, p)| p).collect();
    format!("({})", parts.join(" AND "))
}

/// The qualifiers of the qualified columns in a printed expression: each
/// `name` of a `name.column` outside a string literal.
fn qualifiers(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let b = text.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut i = 0;
    let mut quoted = false;
    while i < b.len() {
        if b[i] == b'\'' {
            quoted = !quoted;
            i += 1;
            continue;
        }
        if !quoted && word(b[i]) && (i == 0 || !word(b[i - 1]) && b[i - 1] != b'.') {
            let start = i;
            while i < b.len() && word(b[i]) {
                i += 1;
            }
            if i < b.len() && b[i] == b'.' && !b[start].is_ascii_digit() {
                out.push(text[start..i].to_string());
            }
            continue;
        }
        i += 1;
    }
    out
}

/// The names a subtree's scans go by in a qualified column: each scan's
/// alias, or its relation's name when it has none.
fn relation_names(n: &PlanNode, out: &mut Vec<String>) {
    let prop = |k: &str| n.props.iter().find(|(p, _)| p == k).map(|(_, v)| v.clone());
    if let Some(name) = prop("Alias").or_else(|| prop("Relation Name")) {
        out.push(name);
    }
    for c in &n.children {
        relation_names(c, out);
    }
}

/// `(a = b)` as `(b = a)`: one equality of two operands, neither holding
/// an ` = ` of its own; `None` for anything else.
fn commute_equality(c: &str) -> Option<String> {
    let inner = c.strip_prefix('(')?.strip_suffix(')')?;
    let (a, b) = inner.split_once(" = ")?;
    if b.contains(" = ") {
        return None;
    }
    Some(format!("({b} = {a})"))
}

/// Give an inner `Hash Join` of two scans, the right one under a `Hash`,
/// the cost model's estimate (RP-330): the join's, each scan's, and the
/// Hash node's, which is its input's total for both startup and total
/// (`create_hashjoin_plan` copies the inner path's costs). With `swap`,
/// the path PostgreSQL keeps hashes the LEFT table (RP-359): the right
/// scan becomes the outer side and the left one goes under the Hash.
/// `outer` and `inner` are the estimates of the scans in the order
/// printed.
pub(crate) fn price_hash_join(
    root: &mut PlanNode,
    outer: crate::scan_estimate::Estimate,
    inner: crate::scan_estimate::Estimate,
    join: crate::scan_estimate::Estimate,
    swap: bool,
) {
    if !matches!(
        root.name.as_str(),
        "Hash Join" | "Hash Left Join" | "Hash Anti Join" | "Hash Full Join"
    ) || root.children.len() != 2
    {
        return;
    }
    if root.children[1].name != "Hash" || root.children[1].children.len() != 1 {
        return;
    }
    if swap {
        let mut hash = root.children.pop().expect("two children");
        let left = root.children.pop().expect("two children");
        let right = hash.children.pop().expect("one child");
        hash.children.push(left);
        root.children.push(right);
        root.children.push(hash);
        root.commute_cond = true;
        // A LEFT join hashing its preserved side is the right join of the
        // two the other way round (RP-362).
        if root.name == "Hash Left Join" {
            root.name = "Hash Right Join".into();
        }
        // The hashed side is now the left table: its uniqueness is the
        // join's `inner_unique` (RP-1030).
        root.swap_unique_sides();
    }
    let [scan, hash] = root.children.as_mut_slice() else {
        return;
    };
    scan.estimate = Some(outer);
    hash.children[0].estimate = Some(inner);
    hash.estimate = Some((inner.1, inner.1, inner.2, inner.3));
    root.estimate = Some(join);
}

/// Make the `Hash Join` this server drew the nested loop PostgreSQL keeps
/// over the inner side's unique key index (RP-978): the outer scan, then
/// the index scan parameterized by its row, whose join clause
/// [`move_param_conds`] makes its `Index Cond`. `b_outer` puts the right
/// table outer; `outer` and `inner` are the scans' estimates in that order,
/// the inner's one scan's.
pub(crate) fn price_param_nest_loop(
    root: &mut PlanNode,
    outer: crate::scan_estimate::Estimate,
    inner: crate::scan_estimate::Estimate,
    join: crate::scan_estimate::Estimate,
    b_outer: bool,
    param: &crate::scan_estimate::ParamScan,
) {
    // An anti join's outer side is always the preserved one (RP-1295), and
    // a LEFT join's (RP-1317).
    let name = match root.name.as_str() {
        "Hash Join" => "Nested Loop",
        "Hash Left Join" if !b_outer => "Nested Loop Left Join",
        "Hash Anti Join" if !b_outer => "Nested Loop Anti Join",
        _ => return,
    };
    if root.children.len() != 2 {
        return;
    }
    if root.children[1].name != "Hash" || root.children[1].children.len() != 1 {
        return;
    }
    let mut hash = root.children.pop().expect("two children");
    let left = root.children.pop().expect("two children");
    let right = hash.children.pop().expect("one child");
    let (mut o, mut i) = if b_outer {
        root.swap_unique_sides();
        (right, left)
    } else {
        (left, right)
    };
    o.estimate = Some(outer);
    i.estimate = Some(inner);
    root.name = name.into();
    root.children.push(o);
    root.children.push(i);
    param_index_inner(root, param);
    root.estimate = Some(join);
}

/// Name a priced join's two scans, outer then inner, after the index each
/// reads (RP-369): `Index Scan using <index> on <table>`, its `Index Name`
/// first among its properties, as [`table_scan`] builds one; a `None`
/// is the Seq Scan the cost model priced, and a bitmap path the Bitmap
/// Heap Scan over its Bitmap Index Scan (RP-1149). A scan already drawn
/// index-only (a parameterized inner, [`param_index_inner`]) is left as it
/// is.
pub(crate) fn name_index_scans(
    root: &mut PlanNode,
    indexes: &[Option<crate::scan_estimate::ScanIndex>; 2],
) {
    name_two_scans(root, indexes, true);
}

/// [`name_index_scans`] where a scan already drawn index-only may be
/// another path (RP-1065).
pub(crate) fn name_scan_indexes(
    root: &mut PlanNode,
    indexes: &[Option<crate::scan_estimate::ScanIndex>; 2],
) {
    name_two_scans(root, indexes, false);
}

fn name_two_scans(
    root: &mut PlanNode,
    indexes: &[Option<crate::scan_estimate::ScanIndex>; 2],
    keep_index_only: bool,
) {
    fn leaves<'a>(n: &'a mut PlanNode, out: &mut Vec<&'a mut PlanNode>) {
        if n.children.is_empty() {
            out.push(n);
        } else {
            for c in &mut n.children {
                leaves(c, out);
            }
        }
    }
    let mut scans = Vec::new();
    leaves(root, &mut scans);
    if scans.len() != 2 {
        return;
    }
    for (scan, index) in scans.into_iter().zip(indexes) {
        if keep_index_only && scan.name.starts_with("Index Only Scan using ") {
            continue;
        }
        match index {
            Some(ix) if ix.bitmap.is_some() => {
                if let Some(table) = scanned_table(&scan.name) {
                    index_path_node(scan, ix.clone(), &table);
                }
            }
            _ => name_scan_index(scan, &index.as_ref().map(|ix| (ix.name.clone(), ix.only))),
        }
        scan.index_predicate = index
            .as_ref()
            .map(|ix| ix.predicate.clone())
            .unwrap_or_default();
        scan.index_implied = index
            .as_ref()
            .map(|ix| ix.implied.clone())
            .unwrap_or_default();
    }
}

/// The table, and its alias, a relation's Seq Scan or index scan names.
fn scanned_table(name: &str) -> Option<String> {
    name.strip_prefix("Seq Scan on ")
        .or_else(|| {
            name.strip_prefix("Index Scan using ")
                .or_else(|| name.strip_prefix("Index Only Scan using "))
                .and_then(|r| r.split_once(" on "))
                .map(|(_, t)| t)
        })
        .map(str::to_string)
}

/// Name one scan after the index it reads, `(index, index-only)`; `None`
/// the Seq Scan. A node that is no table's scan is left as it is.
pub(crate) fn name_scan_index(scan: &mut PlanNode, index: &Option<(String, bool)>) {
    let Some(table) = scanned_table(&scan.name) else {
        return;
    };
    scan.props.retain(|(k, _)| k != "Index Name");
    match index {
        Some((index, only)) => {
            let kind = if *only {
                "Index Only Scan"
            } else {
                "Index Scan"
            };
            scan.name = format!("{kind} using {index} on {table}");
            scan.props.insert(0, ("Index Name".into(), index.clone()));
        }
        None => scan.name = format!("Seq Scan on {table}"),
    }
}

/// A node's estimate, zeros where it has none; `+ 0.0` turns the `-0.0` an
/// empty sum is into the `0.00` PostgreSQL prints.
fn estimate_of(n: &PlanNode) -> (f64, f64, f64, i64) {
    let (startup, total, rows, width) = n.estimate.unwrap_or((0.0, 0.0, 0.0, 0));
    (startup + 0.0, total + 0.0, rows + 0.0, width)
}

/// The header's costs, as `ExplainNode` prints them: `%.2f`, rows `%.0f`.
fn costs_text(n: &PlanNode) -> String {
    let (startup, total, rows, width) = estimate_of(n);
    format!("  (cost={startup:.2}..{total:.2} rows={rows:.0} width={width})")
}

/// The `QUERY PLAN` text rows, PostgreSQL's layout: a child at depth d is
/// `2 + 6(d-1)` spaces and `->  `, and a node's details sit at `2 + 6d`.
/// Name each scanned relation as `ExplainScanTarget` does (RP-1029,
/// RP-1031): its bare name, the schema only under VERBOSE (the session's
/// own temporary schema as `pg_temp`, `get_namespace_name_or_temp`), and
/// the alias only when it differs from that bare name. The plan carries
/// a relation's storage key (`q1.t`, `pg_temp_5.t`) until here.
pub(crate) fn name_relations(n: &mut PlanNode, verbose: bool) {
    if let Some(i) = n.props.iter().position(|(k, _)| k == "Relation Name") {
        let key = n.props[i].1.clone();
        let (schema, bare) = secantus_pgplan::schemas::relation_namespace(&key);
        let schema = if schema.starts_with("pg_temp_") {
            "pg_temp".to_string()
        } else {
            schema
        };
        if key != bare {
            if let Some(at) = n.name.find(&format!(" on {key}")) {
                let rest = &n.name[at + 4 + key.len()..];
                if rest.is_empty() || rest.starts_with(' ') {
                    let alias = rest.trim_start();
                    let shown = if verbose {
                        format!("{schema}.{bare}")
                    } else {
                        bare.clone()
                    };
                    let mut name = format!("{} on {shown}", &n.name[..at]);
                    if !alias.is_empty() && alias != bare {
                        name.push(' ');
                        name.push_str(alias);
                    }
                    n.name = name;
                }
            }
            n.props[i].1 = bare;
        }
        if verbose && !n.props.iter().any(|(k, _)| k == "Schema") {
            n.props.insert(i + 1, ("Schema".into(), schema));
        }
    }
    for c in &mut n.children {
        name_relations(c, verbose);
    }
}

/// Whether the select list of the plan under `tree` was computed for a
/// row, `rows` the rows the statement returned (RP-1742): an InitPlan of
/// the select list runs the first time its parameter is read
/// (`ExecSetParamPlan`), which is the first row the node projecting the
/// target list returns. A Limit projects nothing of its own: the node under
/// it does, for the rows an OFFSET skips too, and never when the Limit
/// never ran it.
pub(crate) fn select_list_computed(tree: &PlanNode, rows: usize) -> bool {
    let mut n = tree;
    let mut computed = rows;
    while n.name == "Limit" && n.children.len() == 1 {
        n = &n.children[0];
        if n.actual_loops == Some(0) {
            return false;
        }
        computed = n.actual_rows.unwrap_or(computed);
    }
    computed > 0
}

/// What the renderers read of an EXPLAIN's options: its flags, never the
/// facts its analysis found. A tree the planner port draws is printed from
/// these alone, which the compiler holds the renderers to
/// (`tasks/plan-pg-planner-port.md`, the `RenderFlags` refactor).
#[derive(Debug, Clone, Copy)]
pub(crate) struct RenderFlags {
    pub verbose: bool,
    pub costs: bool,
    pub timing: bool,
    pub summary: bool,
}

impl From<&ExplainOptions> for RenderFlags {
    fn from(o: &ExplainOptions) -> Self {
        RenderFlags {
            verbose: o.verbose,
            costs: o.costs,
            timing: o.timing,
            summary: o.summary,
        }
    }
}

pub(crate) fn render_text(
    root: &PlanNode,
    options: &RenderFlags,
    actual_rows: Option<usize>,
) -> Vec<String> {
    let mut out = Vec::new();
    // `pad`: the extra indent of a sub-plan, whose label line sits where
    // its parent's details do (`ExplainSubPlans`).
    fn walk(
        n: &PlanNode,
        depth: usize,
        pad: usize,
        options: &RenderFlags,
        actual: Option<usize>,
        out: &mut Vec<String>,
    ) {
        let name = if n.parallel_aware {
            format!("Parallel {}", n.name)
        } else {
            n.name.clone()
        };
        let mut header = if depth == 0 {
            name
        } else {
            format!("{}->  {}", " ".repeat(2 + 6 * (depth - 1) + pad), name)
        };
        if options.costs {
            header.push_str(&costs_text(n));
        }
        if let Some(rows) = actual {
            let loops = n.actual_loops.unwrap_or(1);
            if loops == 0 {
                header.push_str(" (never executed)");
            } else if options.timing {
                header.push_str(&format!(
                    " (actual time=0.000..0.000 rows={rows} loops={loops})"
                ));
            } else {
                header.push_str(&format!(" (actual rows={rows} loops={loops})"));
            }
        }
        out.push(header);
        // A join whose inner side is unique says so under VERBOSE, after
        // its `Output` (`ExplainNode` prints the text format's only when
        // true; RP-966).
        let unique_at = (options.verbose && n.inner_unique && join_type_of(&n.name).is_some())
            .then(|| usize::from(n.details.first().is_some_and(|(k, _)| k == "Output")));
        for (i, (label, value)) in n.details.iter().enumerate() {
            // An empty target list prints nothing (`show_plan_tlist`).
            if label == "Output" && value.is_empty() {
                continue;
            }
            if unique_at == Some(i) {
                out.push(format!(
                    "{}Inner Unique: true",
                    " ".repeat(2 + 6 * depth + pad)
                ));
            }
            out.push(format!(
                "{}{label}: {value}",
                " ".repeat(2 + 6 * depth + pad)
            ));
            // `show_instrumentation_count`: the text format prints a
            // non-zero count only.
            if let (Some(r), Some(_), "Filter") = (n.removed_by_filter, actual, label.as_str()) {
                if r > 0 {
                    out.push(format!(
                        "{}Rows Removed by Filter: {r}",
                        " ".repeat(2 + 6 * depth + pad)
                    ));
                }
            }
            if let (Some(b), Some(_), "Recheck Cond") = (n.heap_blocks, actual, label.as_str()) {
                if b.recheck_removed > 0 {
                    out.push(format!(
                        "{}Rows Removed by Index Recheck: {}",
                        " ".repeat(2 + 6 * depth + pad),
                        b.recheck_removed
                    ));
                }
            }
            if let (Some(r), Some(_), "Join Filter") =
                (n.join_filter_removed, actual, label.as_str())
            {
                if r > 0 {
                    out.push(format!(
                        "{}Rows Removed by Join Filter: {r}",
                        " ".repeat(2 + 6 * depth + pad)
                    ));
                }
            }
        }
        // A join with no qual after its `Output` (a nested loop whose join
        // clause is its inner scan's Index Cond) still says so.
        if unique_at == Some(n.details.len()) {
            out.push(format!(
                "{}Inner Unique: true",
                " ".repeat(2 + 6 * depth + pad)
            ));
        }
        // `show_sort_info`, after the Sort Key: the space in kB, rounded
        // up.
        if let (Some(b), Some(_)) = (n.sort_space, actual) {
            out.push(format!(
                "{}Sort Method: {}  Memory: {}kB",
                " ".repeat(2 + 6 * depth + pad),
                sort_method(n),
                b.div_ceil(1024)
            ));
        }
        if let (Some(n), Some(_)) = (n.heap_fetches, actual) {
            out.push(format!(
                "{}Heap Fetches: {n}",
                " ".repeat(2 + 6 * depth + pad)
            ));
        }
        if let (Some(line), Some(_)) = (n.heap_blocks.and_then(|b| b.text()), actual) {
            out.push(format!("{}{line}", " ".repeat(2 + 6 * depth + pad)));
        }
        if let (Some(h), Some(_)) = (n.hash_info, actual) {
            out.push(format!("{}{}", " ".repeat(2 + 6 * depth + pad), h.text()));
        }
        // `show_memoize_info`: only once the cache has missed.
        if let (Some(m), Some(_)) = (n.memo.as_ref().and_then(|m| m.stats), actual) {
            if m.misses > 0 {
                out.push(format!("{}{}", " ".repeat(2 + 6 * depth + pad), m.text()));
            }
        }
        for c in &n.init_plans {
            let label = c.subplan_name.as_deref().unwrap_or("InitPlan");
            out.push(format!("{}{label}", " ".repeat(2 + 6 * depth + pad)));
            walk(
                c,
                depth + 1,
                pad + 2,
                options,
                actual.and(c.actual_rows),
                out,
            );
        }
        for c in &n.children {
            let a = actual.and(c.actual_rows);
            walk(c, depth + 1, pad, options, a, out);
        }
    }
    walk(root, 0, 0, options, actual_rows, &mut out);
    if options.summary {
        out.push("Planning Time: 0.000 ms".into());
        if actual_rows.is_some() {
            out.push("Execution Time: 0.000 ms".into());
        }
    }
    out
}

/// The `QUERY PLAN` as PostgreSQL's `FORMAT JSON`: one array holding one
/// object whose `Plan` is the tree.
/// The plan as the structured formats (JSON / YAML / XML) share it: the
/// `[{"Plan": {...}}]` value tree, keys in PostgreSQL's order.
fn structured(
    root: &PlanNode,
    options: &RenderFlags,
    actual_rows: Option<usize>,
) -> serde_json_lite::Value {
    use serde_json_lite::Value;
    fn node(
        n: &PlanNode,
        options: &RenderFlags,
        actual: Option<usize>,
        relationship: Option<&str>,
    ) -> Value {
        let mut fields: Vec<(String, Value)> = Vec::new();
        let node_type = n
            .name
            .split(" on ")
            .next()
            .unwrap_or(&n.name)
            .split(" using ")
            .next()
            .unwrap_or(&n.name)
            .to_string();
        // A backward scan's direction is a field of its own; its node type
        // is the scan's (`ExplainIndexScanDetails`).
        let backward = node_type.ends_with(" Backward");
        let node_type = node_type.trim_end_matches(" Backward").to_string();
        let join_type = join_type_of(&node_type);
        let node_type = match join_type {
            Some((pname, _)) => pname.to_string(),
            None => node_type,
        };
        // An Agg node's type is `Aggregate` whatever its strategy, and a
        // ModifyTable's is `ModifyTable` whatever its operation: the
        // structured formats print `sname`, and add the strategy and the
        // partial mode, or the operation, before the parent relationship
        // (`ExplainNode`).
        let (node_type, strategy, partial_mode, operation) =
            structured_node_type(&n.name, node_type);
        fields.push(("Node Type".into(), Value::Str(node_type.clone())));
        if let Some(s) = strategy {
            fields.push(("Strategy".into(), Value::Str(s.into())));
        }
        if let Some(p) = partial_mode {
            fields.push(("Partial Mode".into(), Value::Str(p.into())));
        }
        if let Some(o) = operation {
            fields.push(("Operation".into(), Value::Str(o.into())));
        }
        if let Some(r) = relationship {
            fields.push(("Parent Relationship".into(), Value::Str(r.into())));
        }
        if let Some(name) = &n.subplan_name {
            fields.push(("Subplan Name".into(), Value::Str(name.clone())));
        }
        let aware = if n.parallel_aware { "true" } else { "false" };
        fields.push(("Parallel Aware".into(), Value::Num(aware.into())));
        fields.push(("Async Capable".into(), Value::Num("false".into())));
        // A join names its type after `Async Capable` (`ExplainNode`).
        if let Some((_, jt)) = join_type {
            fields.push(("Join Type".into(), Value::Str(jt.into())));
        }
        // An index scan reads its index forward unless an ORDER BY runs
        // it backward (`ExplainIndexScanDetails`).
        if node_type == "Index Scan" || node_type == "Index Only Scan" {
            let direction = if backward { "Backward" } else { "Forward" };
            fields.push(("Scan Direction".into(), Value::Str(direction.into())));
        }
        for (k, v) in &n.props {
            fields.push((k.clone(), Value::Str(v.clone())));
        }
        // A scanned relation's alias is its name unless the plan named one.
        if n.props.iter().any(|(k, _)| k == "Relation Name")
            && !n.props.iter().any(|(k, _)| k == "Alias")
        {
            let rel = n
                .props
                .iter()
                .find(|(k, _)| k == "Relation Name")
                .map(|(_, v)| v.clone())
                .unwrap_or_default();
            fields.push(("Alias".into(), Value::Str(rel)));
        }
        // The costs come before the node's quals, as `ExplainNode` prints.
        if options.costs {
            let (startup, total, rows, width) = estimate_of(n);
            fields.push(("Startup Cost".into(), Value::Num(format!("{startup:.2}"))));
            fields.push(("Total Cost".into(), Value::Num(format!("{total:.2}"))));
            fields.push(("Plan Rows".into(), Value::Num(format!("{rows:.0}"))));
            fields.push(("Plan Width".into(), Value::Num(width.to_string())));
        }
        // The actuals follow the costs, before any node's quals
        // (`ExplainNode`).
        if let Some(rows) = actual {
            if options.timing {
                fields.push(("Actual Startup Time".into(), Value::Num("0.000".into())));
                fields.push(("Actual Total Time".into(), Value::Num("0.000".into())));
            }
            fields.push(("Actual Rows".into(), Value::Num(rows.to_string())));
            let loops = n.actual_loops.unwrap_or(1);
            fields.push(("Actual Loops".into(), Value::Num(loops.to_string())));
        }
        // Every join says whether its inner side is unique, before its
        // quals; the text format only under VERBOSE (`ExplainNode`).
        // Under VERBOSE the target list comes first (`show_plan_tlist`).
        let tlist = n.details.first().filter(|(k, _)| k == "Output");
        // An empty one prints nothing (`show_plan_tlist`).
        if let Some((k, v)) = tlist.filter(|(_, v)| !v.is_empty()) {
            let items = v.split(", ").map(|s| Value::Str(s.to_string())).collect();
            fields.push((k.clone(), Value::Arr(items)));
        }
        if join_type.is_some() {
            let b = if n.inner_unique { "true" } else { "false" };
            fields.push(("Inner Unique".into(), Value::Num(b.into())));
        }
        for (k, v) in &n.details[usize::from(tlist.is_some())..] {
            // A Memoize's key is one text (`show_memoize_info`).
            let value = if k.ends_with("Key") && k != "Cache Key" {
                Value::Arr(v.split(", ").map(|s| Value::Str(s.to_string())).collect())
            } else if k == "Workers Planned" {
                Value::Num(v.clone())
            } else {
                Value::Str(v.clone())
            };
            fields.push((k.clone(), value));
            // A Gather's (`ExplainNode`'s T_Gather): the structured
            // formats say whether it runs a single copy.
            if k == "Workers Planned" {
                fields.push(("Single Copy".into(), Value::Num("false".into())));
            }
            // An index scan's counts after the qual each belongs to
            // (`ExplainNode`'s T_IndexScan); the structured formats print
            // a zero too (RP-384).
            if let (Some(r), Some(_)) = (n.removed_by_filter, actual) {
                match k.as_str() {
                    "Index Cond" => fields.push((
                        "Rows Removed by Index Recheck".into(),
                        Value::Num("0".into()),
                    )),
                    "Filter" => {
                        fields.push(("Rows Removed by Filter".into(), Value::Num(r.to_string())))
                    }
                    _ => {}
                }
            }
            // A bitmap heap scan's, after its Recheck Cond.
            if let (Some(b), Some(_), "Recheck Cond") = (n.heap_blocks, actual, k.as_str()) {
                fields.push((
                    "Rows Removed by Index Recheck".into(),
                    Value::Num(b.recheck_removed.to_string()),
                ));
            }
            if let (Some(r), Some(_), "Join Filter") = (n.join_filter_removed, actual, k.as_str()) {
                fields.push((
                    "Rows Removed by Join Filter".into(),
                    Value::Num(r.to_string()),
                ));
            }
        }
        // A Sort's (`show_sort_info`), structured.
        if let (Some(_), Some(b)) = (actual, n.sort_space) {
            fields.push(("Sort Method".into(), Value::Str(sort_method(n).into())));
            fields.push((
                "Sort Space Used".into(),
                Value::Num(b.div_ceil(1024).to_string()),
            ));
            fields.push(("Sort Space Type".into(), Value::Str("Memory".into())));
        }
        // An index-only scan's instrumentation after its quals; the
        // structured formats print a zero count too (`show_instrumentation_count`).
        if let (Some(_), Some(f)) = (actual, n.heap_fetches) {
            fields.push((
                "Rows Removed by Index Recheck".into(),
                Value::Num("0".into()),
            ));
            fields.push(("Heap Fetches".into(), Value::Num(f.to_string())));
        }
        // A bitmap heap scan's (`show_tidbitmap_info`), after its quals.
        if let (Some(_), Some(b)) = (actual, n.heap_blocks) {
            fields.push(("Exact Heap Blocks".into(), Value::Num(b.exact.to_string())));
            fields.push(("Lossy Heap Blocks".into(), Value::Num(b.lossy.to_string())));
        }
        // A Memoize's cache (`show_memoize_info`), structured.
        if let (Some(_), Some(m)) = (actual, n.memo.as_ref().and_then(|m| m.stats)) {
            if m.misses > 0 {
                for (k, v) in [
                    ("Cache Hits", m.hits),
                    ("Cache Misses", m.misses),
                    ("Cache Evictions", m.evictions),
                    ("Cache Overflows", m.overflows),
                    ("Peak Memory Usage", m.peak_kb()),
                ] {
                    fields.push((k.into(), Value::Num(v.to_string())));
                }
            }
        }
        // A Hash node's table (`show_hash_info`), structured.
        if let (Some(_), Some(h)) = (actual, n.hash_info) {
            for (k, v) in [
                ("Hash Buckets", h.buckets),
                ("Original Hash Buckets", h.original_buckets),
                ("Hash Batches", h.batches),
                ("Original Hash Batches", h.original_batches),
                ("Peak Memory Usage", h.peak_kb()),
            ] {
                fields.push((k.into(), Value::Num(v.to_string())));
            }
        }
        // An Append's members the executor pruned, printed whatever their
        // number in the structured formats (`ExplainMissingMembers`): none
        // here, where no table is partitioned.
        if node_type == "Append" {
            fields.push(("Subplans Removed".into(), Value::Num("0".into())));
        }
        if !n.children.is_empty() || !n.init_plans.is_empty() {
            let inits = n
                .init_plans
                .iter()
                .map(|c| node(c, options, actual.and(c.actual_rows), Some("InitPlan")));
            let kids = n.children.iter().enumerate().map(|(i, c)| {
                // ExplainNode's `Member` plans: an Append's, and a
                // BitmapOr's / BitmapAnd's (RP-378).
                let rel = if matches!(node_type.as_str(), "Append" | "BitmapOr" | "BitmapAnd") {
                    "Member"
                } else if node_type == "Subquery Scan" {
                    "Subquery"
                } else if i == 0 {
                    "Outer"
                } else {
                    "Inner"
                };
                node(c, options, actual.and(c.actual_rows), Some(rel))
            });
            let kids = inits.chain(kids).collect();
            fields.push(("Plans".into(), Value::Arr(kids)));
        }
        Value::Obj(fields)
    }
    let mut top = vec![("Plan".to_string(), node(root, options, actual_rows, None))];
    if options.summary {
        top.push(("Planning Time".into(), Value::Num("0.000".into())));
    }
    if actual_rows.is_some() {
        top.push(("Triggers".into(), Value::Arr(Vec::new())));
        if options.summary {
            top.push(("Execution Time".into(), Value::Num("0.000".into())));
        }
    }
    Value::Arr(vec![Value::Obj(top)])
}

/// `FORMAT JSON`.
pub(crate) fn render_json(
    root: &PlanNode,
    options: &RenderFlags,
    actual_rows: Option<usize>,
) -> String {
    structured(root, options, actual_rows).pretty(0)
}

/// `FORMAT YAML`: PostgreSQL's layout -- a list of one mapping, a nested
/// mapping or list opening on a line of its own after `key: ` (with that
/// trailing blank), strings double-quoted, numbers and booleans bare.
pub(crate) fn render_yaml(
    root: &PlanNode,
    options: &RenderFlags,
    actual_rows: Option<usize>,
) -> String {
    use serde_json_lite::Value;
    fn scalar(v: &Value) -> Option<String> {
        match v {
            Value::Str(s) => Some(serde_json_lite::quote(s)),
            Value::Num(n) => Some(n.clone()),
            _ => None,
        }
    }
    fn field(key: &str, v: &Value, col: usize, lead: &str, out: &mut Vec<String>) {
        match v {
            Value::Obj(fs) => {
                out.push(format!("{lead}{key}: "));
                for (k, v) in fs {
                    field(k, v, col + 2, &" ".repeat(col + 2), out);
                }
            }
            Value::Arr(items) => {
                out.push(format!("{lead}{key}: "));
                for item in items {
                    list_item(item, col + 2, out);
                }
            }
            other => out.push(format!(
                "{lead}{key}: {}",
                scalar(other).unwrap_or_default()
            )),
        }
    }
    fn list_item(item: &Value, col: usize, out: &mut Vec<String>) {
        let dash = format!("{}- ", " ".repeat(col));
        match item {
            Value::Obj(fs) => {
                for (i, (k, v)) in fs.iter().enumerate() {
                    let lead = if i == 0 {
                        dash.clone()
                    } else {
                        " ".repeat(col + 2)
                    };
                    field(k, v, col + 2, &lead, out);
                }
            }
            other => out.push(format!("{dash}{}", scalar(other).unwrap_or_default())),
        }
    }
    let mut out = Vec::new();
    if let Value::Arr(items) = structured(root, options, actual_rows) {
        for item in &items {
            list_item(item, 0, &mut out);
        }
    }
    out.join("\n")
}

/// `FORMAT XML`: the `explain` document PostgreSQL writes, keys with their
/// blanks as hyphens, a list's items as `<Item>` (plans as `<Plan>`).
pub(crate) fn render_xml(
    root: &PlanNode,
    options: &RenderFlags,
    actual_rows: Option<usize>,
) -> String {
    use serde_json_lite::Value;
    fn escape(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }
    fn element(tag: &str, v: &Value, depth: usize, out: &mut Vec<String>) {
        let pad = " ".repeat(depth * 2);
        let tag = tag.replace(' ', "-");
        match v {
            Value::Str(s) => out.push(format!("{pad}<{tag}>{}</{tag}>", escape(s))),
            Value::Num(n) => out.push(format!("{pad}<{tag}>{n}</{tag}>")),
            Value::Obj(fs) => {
                out.push(format!("{pad}<{tag}>"));
                for (k, v) in fs {
                    element(k, v, depth + 1, out);
                }
                out.push(format!("{pad}</{tag}>"));
            }
            Value::Arr(items) => {
                out.push(format!("{pad}<{tag}>"));
                let item_tag = if tag == "Plans" { "Plan" } else { "Item" };
                for item in items {
                    element(item_tag, item, depth + 1, out);
                }
                out.push(format!("{pad}</{tag}>"));
            }
        }
    }
    let mut out = vec!["<explain xmlns=\"http://www.postgresql.org/2009/explain\">".to_string()];
    if let Value::Arr(items) = structured(root, options, actual_rows) {
        for item in &items {
            element("Query", item, 1, &mut out);
        }
    }
    out.push("</explain>".into());
    out.join("\n")
}

/// The little JSON writer `FORMAT JSON` needs, laid out as PostgreSQL lays it
/// out (two-space indent, `"key": value`).
mod serde_json_lite {
    pub enum Value {
        Str(String),
        Num(String),
        Arr(Vec<Value>),
        Obj(Vec<(String, Value)>),
    }

    pub fn quote(s: &str) -> String {
        let mut out = String::from("\"");
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }

    impl Value {
        pub fn pretty(&self, indent: usize) -> String {
            let pad = " ".repeat(indent);
            let inner = " ".repeat(indent + 2);
            match self {
                Value::Str(s) => quote(s),
                Value::Num(n) => n.clone(),
                // An empty group (`Triggers`), opened and closed on lines
                // of their own as `ExplainOpenGroup` / `ExplainCloseGroup`
                // write it; no property list here is ever empty.
                Value::Arr(items) if items.is_empty() => format!("[\n{pad}]"),
                Value::Arr(items)
                    if items
                        .iter()
                        .all(|v| matches!(v, Value::Str(_) | Value::Num(_))) =>
                {
                    let parts: Vec<String> = items.iter().map(|v| v.pretty(indent)).collect();
                    format!("[{}]", parts.join(", "))
                }
                Value::Arr(items) => {
                    let parts: Vec<String> = items
                        .iter()
                        .map(|v| format!("{inner}{}", v.pretty(indent + 2)))
                        .collect();
                    format!("[\n{}\n{pad}]", parts.join(",\n"))
                }
                Value::Obj(fields) => {
                    let parts: Vec<String> = fields
                        .iter()
                        .map(|(k, v)| format!("{inner}{}: {}", quote(k), v.pretty(indent + 2)))
                        .collect();
                    format!("{{\n{}\n{pad}}}", parts.join(",\n"))
                }
            }
        }
    }
}

/// The `Filter` text `plan_tree` gives a scan whose statement keeps a
/// residual it cannot print from the lowered filter.
const FILTER_PLACEHOLDER: &str = "(...)";

/// Drop the placeholder `Filter` from a scan about to print its real one:
/// the printed WHERE replaces what a residual left, alone (RP-367) or as a
/// join's scan (RP-405), where it was printed above the real line.
fn drop_filter_placeholder(scan: &mut PlanNode) {
    scan.details
        .retain(|(k, v)| !(k == "Filter" && v == FILTER_PLACEHOLDER));
}

/// A `generate_series` Function Scan's alias and Filter (RP-847).
pub(crate) fn attach_series_scan(
    root: &mut PlanNode,
    series: &Option<(Option<String>, Option<String>)>,
) {
    let Some((alias, filter)) = series else {
        return;
    };
    fn find(n: &mut PlanNode) -> Option<&mut PlanNode> {
        if n.name == "Function Scan on generate_series" {
            return Some(n);
        }
        n.children.iter_mut().find_map(find)
    }
    let Some(scan) = find(root) else {
        return;
    };
    if let Some(a) = alias {
        scan.name = format!(
            "{} {}",
            scan.name,
            secantus_pgplan::scalar::quote_identifier(a)
        );
    }
    if let Some(f) = filter {
        if !scan.details.iter().any(|(k, _)| k == "Filter") {
            scan.details.push(("Filter".into(), f.clone()));
        }
    }
}

/// A FROM-less select of one set-returning call (RP-1777), planned as the
/// series or the rows the call yields, drawn as PostgreSQL runs it: a
/// ProjectSet over a one-row Result, under whatever Sort, Unique or Limit
/// the select has. `estimate` is the pair's (`project_set_result_estimate`),
/// when known. Returns whether it was drawn.
pub(crate) fn draw_project_set_result(
    root: &mut PlanNode,
    estimate: Option<(
        crate::scan_estimate::Estimate,
        crate::scan_estimate::Estimate,
    )>,
) -> bool {
    let mut at_root = true;
    let mut n = root;
    while matches!(n.name.as_str(), "Limit" | "Sort" | "Unique") && n.children.len() == 1 {
        at_root = false;
        n = &mut n.children[0];
    }
    if !n.children.is_empty()
        || !(n.name == "Function Scan on generate_series"
            || n.name == "Values Scan on \"*VALUES*\"")
        || n.details.iter().any(|(k, _)| k != "Output")
    {
        return false;
    }
    let mut result = PlanNode::new("Result");
    // The Result returns its one row once, all a ProjectSet at the top
    // pulls (`ExecProjectSet` reads its input until it is done).
    if at_root {
        result.actual_rows = Some(1);
    }
    let mut set = PlanNode::over("ProjectSet", result);
    set.actual_rows = n.actual_rows;
    if let Some((r, p)) = estimate {
        set.children[0].estimate = Some(r);
        set.estimate = Some(p);
    }
    *n = set;
    true
}

/// A FROM-less aggregate reads the one row of `over_one_row`'s derived
/// table, `(select 1) "*one*"` -- under a WHERE, twice over -- which
/// PostgreSQL never has: its Aggregate reads the statement's own `Result`
/// (RP-2140). Draws that `Result` in place of the chain of Subquery
/// Scans, with `input`'s `One-Time Filter` and estimate (`select where
/// <the WHERE>`, no columns). Returns its estimate; `None` where the tree
/// has no such scan.
pub(crate) fn pull_up_one_row(
    root: &mut PlanNode,
    input: &secantus_pgplan::SelectConstant,
) -> Option<crate::scan_estimate::Estimate> {
    const ONE: &str = "Subquery Scan on *one*";
    fn chain(n: &PlanNode) -> bool {
        n.name == ONE
            && n.details.is_empty()
            && n.children.len() == 1
            && (chain(&n.children[0])
                || (n.children[0].name == "Result"
                    && n.children[0].children.is_empty()
                    && n.children[0].details.is_empty()))
    }
    fn find(n: &mut PlanNode) -> Option<&mut PlanNode> {
        if chain(n) {
            return Some(n);
        }
        n.children.iter_mut().find_map(find)
    }
    let scan = find(root)?;
    let mut result = PlanNode::new("Result");
    if let Some(f) = &input.one_time_filter {
        result.details.push(("One-Time Filter".into(), f.clone()));
    }
    let estimate = crate::scan_estimate::result_estimate(input)?;
    result.estimate = Some(estimate);
    *scan = result;
    Some(estimate)
}

/// A HAVING over one relation, priced as `cost_agg` does its quals
/// (RP-1566) on an aggregate node the paths priced without them: `ops`
/// operators a group added to the total, and the groups `selectivity`
/// keeps, clamped to one (`clamp_row_est`). A plain aggregate's one row
/// stays one. Any node not priced, or a HAVING not modelled, is left
/// unpriced.
pub(crate) fn price_having(
    root: &mut PlanNode,
    ops: Option<u32>,
    selectivity: Option<f64>,
    plain: bool,
) {
    const CPU_OPERATOR_COST: f64 = 0.0025;
    if !matches!(
        root.name.as_str(),
        "Aggregate" | "HashAggregate" | "GroupAggregate"
    ) {
        return;
    }
    let Some((startup, total, groups, width)) = root.estimate else {
        return;
    };
    let rows = if plain {
        Some(groups)
    } else {
        selectivity.map(|sel| (groups * sel).round().max(1.0))
    };
    root.estimate = match (ops, rows) {
        (Some(ops), Some(rows)) => Some((
            startup,
            total + groups * f64::from(ops) * CPU_OPERATOR_COST,
            rows,
            width,
        )),
        _ => None,
    };
}

/// A HAVING is its Agg's qual, printed as the node's `Filter` after its
/// `Group Key` (`show_upper_qual`, RP-1566). Draws it on the statement's
/// aggregate node, under any Sort, Limit or Unique over it. A HAVING over
/// a FROM-less statement whose select list names no aggregate is planned
/// as a `__grp` subquery the select reads; PostgreSQL has no such node, so
/// the Aggregate it scans takes its place. Leaves the tree as it is where
/// it has no aggregate node to draw on.
pub(crate) fn attach_having_filter(root: &mut PlanNode, filter: &Option<String>) {
    let Some(filter) = filter else {
        return;
    };
    fn is_agg(n: &PlanNode) -> bool {
        matches!(
            n.name.as_str(),
            "Aggregate" | "HashAggregate" | "GroupAggregate"
        )
    }
    fn find(n: &mut PlanNode) -> Option<&mut PlanNode> {
        if is_agg(n) {
            return Some(n);
        }
        let over = matches!(
            n.name.as_str(),
            "Sort" | "Limit" | "Unique" | "Incremental Sort"
        );
        if over && n.children.len() == 1 {
            return find(&mut n.children[0]);
        }
        None
    }
    if (root.name == "Subquery Scan on __grp" || root.name == "Subquery Scan on *grp*")
        && root.details.is_empty()
        && root.children.len() == 1
        && is_agg(&root.children[0])
    {
        let agg = root.children.remove(0);
        *root = agg;
    }
    let Some(agg) = find(root) else {
        return;
    };
    if agg.details.iter().any(|(k, _)| k == "Filter") {
        return;
    }
    let at = agg
        .details
        .iter()
        .rposition(|(k, _)| matches!(k.as_str(), "Output" | "Group Key" | "Sort Key"))
        .map_or(0, |i| i + 1);
    agg.details.insert(at, ("Filter".into(), filter.clone()));
}

/// The series an aggregate reads through its FROM subquery (RP-2144):
/// `(series, alias, whether a WHERE filters it, the Subquery Scans drawn
/// over its Function Scan)`. A WHERE the series does not take is the
/// executor's residual over a subquery that is the series alone, a second
/// Subquery Scan: PostgreSQL's Function Scan filters by it.
fn series_source(
    agg: &secantus_pgplan::Aggregate,
) -> Option<(&secantus_pgplan::Series, &str, bool, usize)> {
    let sub = agg.sub.as_deref()?;
    let Statement::Select(sel) = sub.plan.as_ref() else {
        return None;
    };
    if let Some(series) = &sel.series {
        if !simple_series_sub(sel) {
            return None;
        }
        let filters = !agg.filter.is_empty() || sel.residual.is_some() || !sel.filter.is_empty();
        return Some((series, &sub.alias, filters, 1));
    }
    let inner = sel.sub.as_deref()?;
    let Statement::Select(i) = inner.plan.as_ref() else {
        return None;
    };
    let series = i.series.as_ref()?;
    let wrapper_only = sel.join.is_none()
        && sel.windows.is_empty()
        && sel.order.is_empty()
        && sel.limit.is_none()
        && sel.offset == 0
        && matches!(sel.distinct, secantus_pgplan::Distinct::None)
        && sel.casts.iter().all(Option::is_none)
        && sel.residual.is_some()
        && sel.columns.iter().all(|(a, b)| a == b);
    // The WHERE may split, the conjuncts that lower a filter beside the
    // residual: the scan's Filter prints them all, and `series_qual` prices
    // them.
    let bare =
        simple_series_sub(i) && i.sub.is_none() && i.residual.is_none() && agg.filter.is_empty();
    (wrapper_only && bare).then_some((series, sub.alias.as_str(), true, 2))
}

/// The Function Scan over a series under `depth` Subquery Scans with
/// nothing of their own, its details a Filter at most.
fn series_scan_under(mut n: &PlanNode, depth: usize) -> Option<&PlanNode> {
    for _ in 0..depth {
        if !n.name.starts_with("Subquery Scan on ") || !n.details.is_empty() {
            return None;
        }
        let [child] = n.children.as_slice() else {
            return None;
        };
        n = child;
    }
    (n.children.is_empty()
        && n.name.starts_with("Function Scan on generate_series")
        && n.details.iter().all(|(k, _)| k == "Filter"))
    .then_some(n)
}

/// A series' Function Scan as PostgreSQL names it, by its alias.
fn series_scan_name(alias: &str) -> String {
    if alias == "generate_series" {
        "Function Scan on generate_series".to_string()
    } else {
        format!(
            "Function Scan on generate_series {}",
            secantus_pgplan::scalar::quote_identifier(alias)
        )
    }
}

/// A FROM subquery that is the series alone: no join, window, ordering,
/// limit, DISTINCT or cast between it and the aggregate over it.
fn simple_series_sub(sel: &secantus_pgplan::Select) -> bool {
    sel.sub.is_none()
        && sel.join.is_none()
        && sel.windows.is_empty()
        && sel.order.is_empty()
        && sel.limit.is_none()
        && sel.offset == 0
        && matches!(sel.distinct, secantus_pgplan::Distinct::None)
        && sel.casts.iter().all(Option::is_none)
}

/// An aggregate with no grouping, ordering, limit or DISTINCT whose
/// select list is its aggregates in order, each over a column or nothing:
/// the plain Aggregate `cost_agg`'s AGG_PLAIN prices.
fn plain_aggregate(agg: &secantus_pgplan::Aggregate) -> bool {
    use secantus_pgplan::OutputCol;
    agg.group_by.is_empty()
        && agg.grouping_sets.is_none()
        && agg.groupings.is_empty()
        && agg.having.is_none()
        && agg.exprs.is_empty()
        && agg.order.is_empty()
        && agg.limit.is_none()
        && agg.offset == 0
        && !agg.distinct
        && agg.join.is_none()
        && agg.items.len() == agg.select.len()
        && agg
            .select
            .iter()
            .enumerate()
            .all(|(i, (_, c))| *c == OutputCol::Agg(i))
}

/// A plain aggregate over a built-in FROM function answered at plan time
/// (RP-2144): its Function Scan, priced (RP-2137), returns its columns only
/// where an aggregate reads one (`use_physical_tlist` is refused under an
/// Agg, so the scan's target list is what the aggregates read), and the
/// Aggregate over it is `cost_agg`'s AGG_PLAIN. Leaves the tree as it is
/// where the scan is not priced or the aggregates not modelled.
pub(crate) fn function_aggregate(
    tree: &mut PlanNode,
    agg: &secantus_pgplan::Aggregate,
    shown: &str,
) {
    if !plain_aggregate(agg) || tree.name != "Aggregate" || !tree.details.is_empty() {
        return;
    }
    let Some(clause) = crate::scan_estimate::agg_clause_costs_of(&agg.items) else {
        return;
    };
    let [scan] = tree.children.as_mut_slice() else {
        return;
    };
    if scan.name != shown || !scan.children.is_empty() {
        return;
    }
    let Some(estimate) = scan.estimate.as_mut() else {
        return;
    };
    if estimate.1 <= 0.0 {
        return;
    }
    if agg
        .items
        .iter()
        .all(|it| it.field.is_none() && it.expr.is_none())
    {
        estimate.3 = 0;
    }
    let input = *estimate;
    tree.estimate = Some(crate::scan_estimate::plain_agg_estimate_of(input, &clause));
}

/// A plain aggregate over a FROM `generate_series` (RP-2144): the
/// executor reads the series as a FROM subquery, drawn as a `Subquery Scan
/// on <alias>` over `Function Scan on generate_series <alias>_1`, both at
/// zeros; PostgreSQL's Aggregate reads the Function Scan itself. Draws that
/// scan, named by the alias and keeping its Filter, priced by
/// `cost_functionscan` (the WHERE's quals and selectivity where
/// `series_qual` gives them) and as wide as the series' column where an
/// aggregate reads it, and the Aggregate over it. Leaves the tree as it is
/// where any of that is not modelled.
pub(crate) fn series_aggregate(
    tree: &mut PlanNode,
    agg: &secantus_pgplan::Aggregate,
    qual: Option<&secantus_pgplan::SeriesQual>,
) {
    let Some((series, alias, filters, depth)) = series_source(agg) else {
        return;
    };
    let plain = plain_aggregate(agg) && agg.items.iter().all(|it| it.expr.is_none());
    if !plain || tree.name != "Aggregate" || !tree.details.is_empty() {
        return;
    }
    let Some(clause) = crate::scan_estimate::agg_clause_costs_of(&agg.items) else {
        return;
    };
    let [wrapper] = tree.children.as_slice() else {
        return;
    };
    let Some(scan) = series_scan_under(wrapper, depth) else {
        return;
    };
    // The WHERE is the Aggregate's filter over the subquery's rows, which
    // the scan's Filter prints.
    let filtered = scan.details.iter().any(|(k, _)| k == "Filter");
    if filtered != filters {
        return;
    }
    // The scan returns the series' column only where an aggregate reads it.
    let columns = usize::from(agg.items.iter().any(|it| it.field.is_some()));
    let (_, _, _, width) = crate::scan_estimate::series_scan_estimate(series, columns);
    let estimate = match (filtered, qual) {
        (false, _) => crate::scan_estimate::series_scan_estimate(series, columns),
        (true, Some(qual)) => {
            let (startup, total, rows, _) =
                crate::scan_estimate::filtered_series_scan_estimate(series, qual);
            (startup, total, rows, width)
        }
        (true, None) => return,
    };
    let mut node = PlanNode::new(series_scan_name(alias));
    node.details = scan.details.clone();
    node.estimate = Some(estimate);
    tree.children = vec![node];
    tree.estimate = Some(crate::scan_estimate::plain_agg_estimate_of(
        estimate, &clause,
    ));
}

/// `estimate_num_groups` over a FROM function's column with no
/// statistics: `get_variable_numdistinct` takes the relation's rows where
/// fewer than `DEFAULT_NUM_DISTINCT`, else 200; a restriction keeping
/// `rows` of its `tuples` scales that by `1 - ((tuples - rows) / tuples) ^
/// (tuples / distinct)`, and the groups are at most the input's rows
/// (PostgreSQL 15.20: `g < 100` over a series of 1,000 keeps 333 rows in
/// 174 groups).
fn no_stats_groups(tuples: f64, rows: f64) -> f64 {
    let clamp = secantus_pgplan::costsize::clamp_row_est;
    let mut distinct = if tuples < 200.0 { clamp(tuples) } else { 200.0 };
    if distinct > tuples {
        distinct = tuples;
    }
    if distinct > 0.0 && rows < tuples {
        distinct *= 1.0 - ((tuples - rows) / tuples).powf(tuples / distinct);
    }
    clamp(distinct).ceil().min(rows).max(1.0)
}

/// A GROUP BY over a FROM `generate_series` (RP-2144): the executor reads
/// the series as a FROM subquery, drawn as a HashAggregate over a `Subquery
/// Scan` over `Function Scan on generate_series <alias>_1`, at zeros (a
/// Sort over it under an ORDER BY of its keys). PostgreSQL's grouping reads
/// the Function Scan itself, which computes an expression key
/// (`make_group_input_target`); its groups are `estimate_num_groups`' with
/// no statistics, and `add_paths_to_grouping_rel` weighs the HashAggregate
/// (`cost_agg`'s AGG_HASHED) against a GroupAggregate over a Sort by the
/// keys (`grouping_choice`), under the ORDER BY the hashed path with a Sort
/// over it. Leaves the tree as it is where any of that is not modelled: a
/// WHERE `series_qual` does not price, one under an ORDER BY (a constant
/// may fix a key), a HAVING, grouping sets, a LIMIT.
pub(crate) fn series_grouped_aggregate(
    tree: &mut PlanNode,
    agg: &secantus_pgplan::Aggregate,
    qual: Option<&secantus_pgplan::SeriesQual>,
    gucs: crate::scan_estimate::SortGucs,
    sort_texts: Option<&[String]>,
) {
    use crate::scan_estimate as se;
    use secantus_pgplan::costsize::{grouping_choice, presorted_group, AggCosts};
    let Some((series, alias, filters, depth)) = series_source(agg) else {
        return;
    };
    let keys = &agg.group_by;
    let ordered = !agg.order.is_empty();
    if keys.is_empty()
        || agg.grouping_sets.is_some()
        || !agg.groupings.is_empty()
        || agg.having.is_some()
        || !agg.exprs.is_empty()
        || agg.limit.is_some()
        || agg.offset != 0
        || agg.with_ties
        || agg.distinct
        || agg.join.is_some()
        || !se::grouped_select_is_plain(agg)
        || (1..keys.len()).any(|i| keys[..i].iter().any(|k| se::same_group_key(k, &keys[i])))
        || !agg.order.iter().enumerate().all(|(i, o)| {
            o.group_index < keys.len()
                && !agg.order[..i]
                    .iter()
                    .any(|p| p.group_index == o.group_index)
        })
    {
        return;
    }
    let Some((calls, finals, _)) = se::agg_clause_costs(&agg.items) else {
        return;
    };
    let Some(agg_width) = se::output_agg_width(agg) else {
        return;
    };
    let Some(parts) = se::group_key_parts(keys, |f| Some(f.to_string())) else {
        return;
    };
    let hash = if ordered {
        if tree.name != "Sort" || tree.children.len() != 1 {
            return;
        }
        &tree.children[0]
    } else {
        &*tree
    };
    if hash.name != "HashAggregate"
        || hash.details.len() != 1
        || hash.details[0].0 != "Group Key"
        || hash.children.len() != 1
    {
        return;
    }
    let Some(scan) = series_scan_under(&hash.children[0], depth) else {
        return;
    };
    let scan_details = scan.details.clone();
    let filtered = !scan_details.is_empty();
    if filtered != filters || (filtered && ordered) {
        return;
    }
    let column_width = if series.int8 { 8 } else { 4 };
    let all = se::series_scan_estimate(series, 1);
    let mut scan = match (filtered, qual) {
        (false, _) => all,
        (true, Some(q)) => se::filtered_series_scan_estimate(series, q),
        (true, None) => return,
    };
    let reads_column = !parts.plain.is_empty() || agg.items.iter().any(|it| it.field.is_some());
    scan.3 = if reads_column { column_width } else { 0 } + parts.width;
    scan.1 += parts.cost * scan.2;
    let groups = no_stats_groups(all.2, scan.2);
    if groups > 50_000.0 {
        return;
    }
    let width = if parts.plain.is_empty() {
        0
    } else {
        column_width
    } + parts.width
        + agg_width;
    let (hs, ht, _, _) =
        se::hashed_count_agg_estimate(scan, keys.len(), (calls, finals, 0), groups, 0);
    let hashed = (hs, ht + parts.cost * groups, groups, width);
    let sort = se::sort_estimate(scan, gucs);
    let (gs, gt) = presorted_group(
        sort.0,
        sort.1,
        scan.2,
        groups,
        keys.len(),
        Some(AggCosts::simple(calls, finals)),
    );
    let grouped = (gs, gt + parts.cost * groups, groups, width);
    let mut scan_node = PlanNode::new(series_scan_name(alias));
    scan_node.details = scan_details;
    scan_node.estimate = Some(scan);
    if grouping_choice(
        (hashed.0, hashed.1),
        &[(grouped.0, grouped.1)],
        groups,
        ordered,
    )
    .is_some()
    {
        let mut node = group_aggregate_over_sort(agg, sort_texts, &[], scan_node);
        node.children[0].estimate = Some(sort);
        node.estimate = Some(grouped);
        *tree = node;
    } else {
        let hash = if ordered {
            &mut tree.children[0]
        } else {
            &mut *tree
        };
        hash.children = vec![scan_node];
        hash.estimate = Some(hashed);
        if ordered {
            tree.estimate = Some(se::sort_estimate(hashed, gucs));
        }
    }
}

/// A FROM function answered at plan time is planned as its rows' VALUES
/// list under a Subquery Scan; PostgreSQL prints the `Function Scan` it
/// runs (RP-475).
pub(crate) fn attach_function_scan(root: &mut PlanNode, scan: &Option<String>) {
    let Some(name) = scan else {
        return;
    };
    fn find(n: &mut PlanNode) -> Option<&mut PlanNode> {
        if n.name.starts_with("Subquery Scan on ")
            && n.children.len() == 1
            && n.children[0].name.starts_with("Values Scan")
        {
            return Some(n);
        }
        n.children.iter_mut().find_map(find)
    }
    if let Some(n) = find(root) {
        let details = std::mem::take(&mut n.details);
        let estimate = n.estimate.take();
        *n = PlanNode::new(name.clone());
        n.details = details;
        n.estimate = estimate;
    }
}

/// Draw the scan that stands for a `security_barrier` view (RP-1326) as
/// `set_plan_references` leaves its Subquery Scan, `scan` the estimate of
/// the subquery's own plan. One given the physical target list
/// (`use_physical_tlist`) passes every column through and is removed
/// (`trivial_subqueryscan`), its plan in its place. Under a node that asks
/// for a small one (`CP_SMALL_TLIST`) -- a Hash, a Sort, a Materialize, or
/// a hash join of several batches -- it returns only what the join reads,
/// and stays unless that is every column in order; the join's clause and
/// sort keys then name the view's column. Returns whether it stays.
pub(crate) fn draw_barrier_scan(
    root: &mut PlanNode,
    side: &secantus_pgplan::BarrierSide,
    scan: crate::scan_estimate::Estimate,
) -> bool {
    fn prop<'n>(n: &'n PlanNode, name: &str) -> Option<&'n str> {
        n.props
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
    fn reads(n: &PlanNode, alias: &str) -> bool {
        prop(n, "Relation Name").is_some_and(|rel| {
            let bare = || secantus_pgplan::schemas::split_key(rel).1;
            prop(n, "Alias").map_or_else(|| bare() == alias, |a| a == alias)
        })
    }
    /// Whether the scan is under `n`, and then whether it is kept.
    fn place(
        n: &mut PlanNode,
        side: &secantus_pgplan::BarrierSide,
        scan: crate::scan_estimate::Estimate,
    ) -> Option<bool> {
        let hash_join = n.name.starts_with("Hash ") && n.name.ends_with("Join");
        let batches = match n.children.get(1).and_then(|hash| hash.estimate) {
            Some((_, _, rows, width)) if hash_join => {
                secantus_pgplan::joincost::hash_table_size(rows, width).1
            }
            _ => 1,
        };
        let small = matches!(n.name.as_str(), "Hash" | "Sort" | "Materialize") || batches > 1;
        for i in 0..n.children.len() {
            if !reads(&n.children[i], &side.alias) {
                if let Some(kept) = place(&mut n.children[i], side, scan) {
                    // Nothing proves a subquery's rows unique.
                    if i == 1 {
                        n.inner_unique = false;
                    }
                    return Some(kept);
                }
                continue;
            }
            if i == 1 {
                n.inner_unique = false;
            }
            let kept = small && !side.all_in_order;
            let child = &mut n.children[i];
            let subquery = child.estimate.replace(scan);
            if kept {
                let mut table = std::mem::replace(child, PlanNode::new(""));
                let rel = prop(&table, "Relation Name")
                    .unwrap_or_default()
                    .to_string();
                if let Some(at) = table.props.iter().position(|(k, _)| k == "Alias") {
                    let (_, alias) = table.props.remove(at);
                    if let Some(name) = table.name.strip_suffix(&format!(" {alias}")) {
                        table.name = name.to_string();
                    }
                }
                if side.under != secantus_pgplan::schemas::split_key(&rel).1 {
                    table.name = format!("{} {}", table.name, side.under);
                    table.props.push(("Alias".into(), side.under.clone()));
                }
                let view = display_alias(&side.view);
                let shown = secantus_pgplan::scalar::quote_identifier(&view);
                let mut node = PlanNode::over(format!("Subquery Scan on {shown}"), table);
                node.props.push(("Alias".into(), view));
                node.estimate = subquery;
                *child = node;
            }
            return Some(kept);
        }
        None
    }
    fn rename(n: &mut PlanNode, (view, table): &(String, String)) {
        for (label, text) in &mut n.details {
            match label.as_str() {
                "Sort Key" if text == table => *text = view.clone(),
                "Hash Cond" | "Merge Cond" | "Join Filter" => {
                    if let Some((l, r)) = comparison_operands(text) {
                        if l == *table {
                            *text = format!("({view} = {r})");
                        } else if r == *table {
                            *text = format!("({l} = {view})");
                        }
                    }
                }
                _ => {}
            }
        }
        for c in &mut n.children {
            rename(c, &(view.clone(), table.clone()));
        }
    }
    let kept = place(root, side, scan) == Some(true);
    if kept {
        rename(root, &side.key);
    }
    kept
}

thread_local! {
    /// The Subquery Scan of a `security_barrier` view read alone, drawn
    /// over the plan of its subquery being rendered (RP-1704).
    static BARRIER_READ: std::cell::RefCell<Option<secantus_pgplan::BarrierScan>> =
        const { std::cell::RefCell::new(None) };
}

/// Holds a view's [`secantus_pgplan::BarrierScan`] until it is dropped.
pub(crate) struct BarrierReadGuard(());

impl Drop for BarrierReadGuard {
    fn drop(&mut self) {
        BARRIER_READ.with(|c| *c.borrow_mut() = None);
    }
}

/// Draw `scan` over the next plan rendered, until the guard is dropped.
pub(crate) fn explain_barrier_read(scan: &secantus_pgplan::BarrierScan) -> BarrierReadGuard {
    BARRIER_READ.with(|c| *c.borrow_mut() = Some(scan.clone()));
    BarrierReadGuard(())
}

/// The Subquery Scan to draw over the plan being rendered, once.
pub(crate) fn take_barrier_read() -> Option<secantus_pgplan::BarrierScan> {
    BARRIER_READ.with(|c| c.borrow_mut().take())
}

/// Draw the Subquery Scan of a `security_barrier` view read alone over
/// `root`, the plan of its subquery (RP-1704). `set_plan_references`
/// removes one that only passes the view's columns through
/// (`trivial_subqueryscan`), leaving that plan as it is. One kept is
/// `cost_subqueryscan`'s: `cpu_tuple_cost` a row above its subplan, as
/// wide as what the query reads; the subquery computes each column it
/// does not read as a NULL of its type (`remove_unused_subquery_outputs`),
/// as wide as that type's values are taken to be, and its table is named
/// apart from the view (`set_rtable_names`).
pub(crate) fn draw_barrier_read(root: &mut PlanNode, scan: &secantus_pgplan::BarrierScan) {
    fn rename_scan(n: &mut PlanNode, under: &str) -> bool {
        let rel = n
            .props
            .iter()
            .find(|(k, _)| k == "Relation Name")
            .map(|(_, v)| v.clone());
        let Some(rel) = rel else {
            return n.children.iter_mut().any(|c| rename_scan(c, under));
        };
        if let Some(at) = n.props.iter().position(|(k, _)| k == "Alias") {
            let (_, alias) = n.props.remove(at);
            if let Some(name) = n.name.strip_suffix(&format!(" {alias}")) {
                n.name = name.to_string();
            }
        }
        if under != secantus_pgplan::schemas::split_key(&rel).1 {
            n.name = format!("{} {under}", n.name);
            n.props.push(("Alias".into(), under.to_string()));
        }
        true
    }
    let above = |e: crate::scan_estimate::Estimate| {
        let (startup, total, rows, width) = e;
        let total = total + secantus_pgplan::costsize::CPU_TUPLE_COST * rows;
        (startup, total, rows, width)
    };
    let unread: i64 = scan
        .unread
        .iter()
        .map(|(t, m)| crate::scan_estimate::type_width(t, *m))
        .sum();
    // A WHERE that cannot hold gates the subquery's rel with a Result
    // (`create_gating_plan`), which projects what the query reads in the
    // Subquery Scan's place, at its cost: the Subquery Scan is removed
    // whatever it reads.
    if root.name == "Result"
        && root.details.iter().any(|(k, _)| k == "One-Time Filter")
        && root.children.len() == 1
    {
        root.estimate = root.estimate.map(above);
        if let Some(e) = root.children[0].estimate.as_mut() {
            e.3 += unread;
        }
        return;
    }
    if scan.trivial {
        return;
    }
    let mut subplan = std::mem::replace(root, PlanNode::new(""));
    let estimate = subplan.estimate.map(above);
    if let Some(e) = subplan.estimate.as_mut() {
        e.3 += unread;
    }
    rename_scan(&mut subplan, &scan.under);
    let view = display_alias(&scan.view);
    let shown = secantus_pgplan::scalar::quote_identifier(&view);
    let mut node = PlanNode::over(format!("Subquery Scan on {shown}"), subplan);
    node.props.push(("Alias".into(), view));
    node.estimate = estimate;
    *root = node;
}

/// The first node named `name`, depth first.
pub(crate) fn find_node<'a>(n: &'a mut PlanNode, name: &str) -> Option<&'a mut PlanNode> {
    if n.name == name {
        return Some(n);
    }
    n.children.iter_mut().find_map(|c| find_node(c, name))
}

/// A single-relation SELECT's ORDER BY Sort prints its keys as the
/// planned expressions (RP-840): the Sort below any Limit / Unique.
pub(crate) fn attach_sort_keys(root: &mut PlanNode, keys: &Option<Vec<String>>) {
    let Some(keys) = keys else {
        return;
    };
    let mut n = root;
    while matches!(n.name.as_str(), "Limit" | "Unique") && n.children.len() == 1 {
        n = &mut n.children[0];
    }
    // An index scan's ORDER BY operator: an expression in its own
    // parentheses alone, where a Sort's key has a pair around it.
    if let Some(d) = n.details.iter_mut().find(|(k, _)| k == "Order By") {
        if let ([key], true) = (keys.as_slice(), d.1.starts_with("__order")) {
            d.1 = key
                .strip_prefix('(')
                .and_then(|k| k.strip_suffix(')'))
                .filter(|k| k.starts_with('('))
                .unwrap_or(key)
                .to_string();
        }
        return;
    }
    if n.name != "Sort" {
        return;
    }
    if let Some(d) = n.details.iter_mut().find(|(k, _)| k == "Sort Key") {
        d.1 = keys.join(", ");
    }
}

/// Put a single-relation statement's WHERE on its scan, as PostgreSQL shows
/// it: the conjuncts an index scan's key constrains as `Index Cond`, the
/// rest as `Filter`. A plan with more than one scan is left alone. `ranks`
/// holds each qual's position in `baserestrictinfo` (empty: as listed).
pub(crate) fn attach_scan_quals(
    root: &mut PlanNode,
    quals: &[(String, Option<String>)],
    ranks: &[usize],
    or_arms: &secantus_pgplan::ruleutils::OrArms,
    index_columns: &dyn Fn(&str) -> Vec<String>,
) {
    if quals.is_empty() {
        return;
    }
    fn scans<'a>(n: &'a mut PlanNode, out: &mut Vec<&'a mut PlanNode>) {
        if is_scan_name(&n.name) {
            out.push(n);
            return;
        }
        for c in &mut n.children {
            scans(c, out);
        }
    }
    let mut found = Vec::new();
    scans(root, &mut found);
    let [scan] = found.as_mut_slice() else {
        return;
    };
    if !or_quals_on_scan(scan, quals, or_arms, index_columns) {
        ranked_quals_on_scan(scan, quals, ranks, index_columns);
    }
}

/// A Bitmap Heap Scan over a BitmapOr (RP-378), as
/// `create_bitmap_scan_plan` prints it: each arm's Bitmap Index Scan takes
/// that arm's conjuncts on its index's columns as its `Index Cond`; the
/// heap rechecks the `OR` of those (`Recheck Cond`), and filters on every
/// other conjunct and, where an arm held more than its index conditions,
/// the whole `OR` (`Filter`). `false` for any other scan.
fn or_quals_on_scan(
    scan: &mut PlanNode,
    quals: &[(String, Option<String>)],
    or_arms: &[secantus_pgplan::ruleutils::OrConjunct],
    index_columns: &dyn Fn(&str) -> Vec<String>,
) -> bool {
    if !scan.name.starts_with("Bitmap Heap Scan on ")
        || !scan.children.first().is_some_and(|c| c.name == "BitmapOr")
    {
        return false;
    }
    let children = scan.children[0].children.len();
    let Some((at, arms)) = quals.iter().enumerate().find_map(|(i, (text, _))| {
        or_arms
            .iter()
            .find(|(t, a)| t == text && a.len() == children)
            .map(|(_, a)| (i, a))
    }) else {
        return false;
    };
    let join = |parts: &[&String]| -> String {
        match parts {
            [one] => (*one).clone(),
            many => format!(
                "({})",
                many.iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(" AND ")
            ),
        }
    };
    let mut whole = true;
    let mut conds = Vec::with_capacity(children);
    for (child, arm) in scan.children[0].children.iter_mut().zip(arms) {
        let keys = child
            .props
            .iter()
            .find(|(k, _)| k == "Index Name")
            .map(|(_, v)| index_columns(v))
            .unwrap_or_default();
        let mut keyed: Vec<(usize, &String, &str)> = arm
            .iter()
            .filter_map(|(text, col)| {
                let col = col.as_deref()?;
                Some((keys.iter().position(|k| k == col)?, text, col))
            })
            .collect();
        if keyed.is_empty() {
            return false;
        }
        whole &= keyed.len() == arm.len();
        keyed.sort_by_key(|(at, _, _)| *at);
        let cond = join(&keyed.iter().map(|(_, t, _)| *t).collect::<Vec<_>>());
        // The index's own clauses with the key on the left (RP-1137); the
        // heap rechecks them as written.
        let own: Vec<String> = keyed.iter().map(|(_, t, c)| index_key_left(t, c)).collect();
        child
            .details
            .push(("Index Cond".into(), join(&own.iter().collect::<Vec<_>>())));
        conds.push(cond);
    }
    let (text, _) = &quals[at];
    let recheck = if whole {
        text.clone()
    } else {
        format!("({})", conds.join(" OR "))
    };
    drop_filter_placeholder(scan);
    scan.details.push(("Recheck Cond".into(), recheck));
    let filter: Vec<&String> = quals
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != at || !whole)
        .map(|(_, (t, _))| t)
        .collect();
    if !filter.is_empty() {
        scan.details.push(("Filter".into(), join(&filter)));
    }
    true
}

/// Gate a single-relation plan's scan with the `false` pseudoconstants its
/// equivalence classes generated (RP-350): a `Result` directly over the
/// scan, as `create_gating_plan` builds it, printing `One-Time Filter:
/// false` (one) or `(false AND false ...)`. A constant qual costs nothing,
/// so the Result carries the scan's estimate. The scan itself returns its
/// relation's target list, `scan_width` wide where that is known
/// (RP-1597), while the Result projects the query's. A plan with more than
/// one scan is left alone.
pub(crate) fn gate_scan(root: &mut PlanNode, falses: usize, scan_width: Option<i64>) {
    if falses == 0 {
        return;
    }
    fn scans<'a>(n: &'a mut PlanNode, out: &mut Vec<&'a mut PlanNode>) {
        if is_scan_name(&n.name) {
            out.push(n);
            return;
        }
        for c in &mut n.children {
            scans(c, out);
        }
    }
    let mut found = Vec::new();
    scans(root, &mut found);
    let [scan] = found.as_mut_slice() else {
        return;
    };
    let filter = if falses == 1 {
        "false".to_string()
    } else {
        format!("({})", vec!["false"; falses].join(" AND "))
    };
    let mut child = std::mem::replace(&mut **scan, PlanNode::new("Result"));
    scan.estimate = child.estimate;
    if let (Some(e), Some(width)) = (child.estimate.as_mut(), scan_width) {
        e.3 = width;
    }
    scan.details.push(("One-Time Filter".into(), filter));
    scan.children.push(child);
}

/// Gate a single-relation plan's scan with its pseudoconstant WHERE
/// conjuncts (RP-2138): a `Result` directly over the scan, below any Sort,
/// Limit, LockRows or Aggregate, printing them as its `One-Time Filter`
/// (`create_gating_plan`). Their `cost_qual_eval` (`cost`) is a sequential
/// or bitmap heap scan's startup and total too (`get_restriction_qual_cost`;
/// an index scan's `extract_nonindex_conditions` skips it), so every node
/// up to the root moves by it, unless the scan was priced with it
/// (`charged`). The Result projects a computed select list
/// (`projection` per row, which the scan's estimate carried), the scan
/// returning the columns it reads; it carries the scan's estimate
/// otherwise, and the top node's InitPlans where the scan was the top. A
/// plan with more than one scan is left alone.
pub(crate) fn gate_scan_qual(
    root: &mut PlanNode,
    filter: &str,
    cost: f64,
    projection: f64,
    charged: bool,
) {
    fn count(n: &PlanNode) -> usize {
        if is_scan_name(&n.name) {
            return 1;
        }
        n.children.iter().map(count).sum()
    }
    fn shift(n: &mut PlanNode, cost: f64) {
        if let Some(e) = n.estimate.as_mut() {
            e.0 += cost;
            e.1 += cost;
        }
    }
    fn apply(n: &mut PlanNode, filter: &str, cost: f64, projection: f64) -> bool {
        if is_scan_name(&n.name) {
            shift(n, cost);
            let mut scan = std::mem::replace(n, PlanNode::new("Result"));
            n.estimate = scan.estimate;
            if let Some(e) = scan.estimate.as_mut() {
                e.1 -= projection * e.2;
            }
            n.init_plans = std::mem::take(&mut scan.init_plans);
            n.details
                .push(("One-Time Filter".into(), filter.to_string()));
            n.children.push(scan);
            return true;
        }
        for c in &mut n.children {
            if apply(c, filter, cost, projection) {
                shift(n, cost);
                return true;
            }
        }
        false
    }
    fn scan_name(n: &PlanNode) -> Option<&str> {
        if is_scan_name(&n.name) {
            return Some(&n.name);
        }
        n.children.iter().find_map(scan_name)
    }
    if count(root) != 1 {
        return;
    }
    let charges = scan_name(root)
        .is_some_and(|n| n.starts_with("Seq Scan on ") || n.starts_with("Bitmap Heap Scan on "));
    let cost = if charged || !charges { 0.0 } else { cost };
    apply(root, filter, cost, projection);
}

/// Gate the scan of one named relation with `falses` `false`
/// pseudoconstants (RP-400): a LEFT join's nullable side whose ON made an
/// equivalence class contradictory, as `create_gating_plan` builds it
/// beneath the join (and any Materialize over the scan).
pub(crate) fn gate_named_scan(root: &mut PlanNode, gate: &Option<(String, usize)>) {
    let Some((name, falses)) = gate else {
        return;
    };
    fn find<'a>(n: &'a mut PlanNode, name: &str) -> Option<&'a mut PlanNode> {
        if is_scan_name(&n.name) {
            let rel = n.name.rsplit_once(" on ").map(|(_, r)| r)?;
            return (rel.split_whitespace().last() == Some(name)).then_some(n);
        }
        n.children.iter_mut().find_map(|c| find(c, name))
    }
    let Some(scan) = find(root, name) else {
        return;
    };
    let filter = if *falses == 1 {
        "false".to_string()
    } else {
        format!("({})", vec!["false"; *falses].join(" AND "))
    };
    let child = std::mem::replace(scan, PlanNode::new("Result"));
    scan.estimate = child.estimate;
    scan.details.push(("One-Time Filter".into(), filter));
    scan.children.push(child);
}

/// Each JOIN side in `sides` is a dummy relation (RP-1730): a subquery
/// whose WHERE folded to constant FALSE or NULL, pulled up as its table.
/// `set_dummy_rel_pathlist` leaves it a `Result` costing nothing, with
/// `One-Time Filter: false` and nothing under it, where its scan would be;
/// a Hash over it hashes nothing. No plan node scans the relation, so
/// `select_rtable_names_for_explain` names it nothing and every column of
/// it prints unqualified (`e.a = a`).
pub(crate) fn dummy_sides(root: &mut PlanNode, sides: &[String]) {
    fn scan_of(n: &PlanNode, name: &str) -> bool {
        is_scan_name(&n.name)
            && n.name
                .rsplit_once(" on ")
                .is_some_and(|(_, r)| r.split_whitespace().last() == Some(name))
    }
    fn replace(n: &mut PlanNode, name: &str) -> bool {
        if let Some(at) = n.children.iter().position(|c| scan_of(c, name)) {
            let scan = &mut n.children[at];
            let mut result = PlanNode::new("Result");
            result.estimate = scan.estimate.map(|_| (0.0, 0.0, 0.0, 0));
            result.actual_rows = scan.actual_rows;
            result.actual_loops = scan.actual_loops;
            result
                .details
                .push(("One-Time Filter".into(), "false".into()));
            *scan = result;
            if n.name == "Hash" {
                n.estimate = n.estimate.map(|_| (0.0, 0.0, 0.0, 0));
            }
            return true;
        }
        n.children.iter_mut().any(|c| replace(c, name))
    }
    fn unqualify_all(n: &mut PlanNode, name: &str) {
        for (_, v) in &mut n.details {
            *v = unqualify(v, name);
        }
        for c in &mut n.children {
            unqualify_all(c, name);
        }
    }
    for name in sides {
        // As EXPLAIN prints it, in the scan's name and a qualifier.
        let name = secantus_pgplan::scalar::quote_identifier(name);
        if replace(root, &name) {
            unqualify_all(root, &name);
        }
    }
}

/// A relation whose WHERE folded to constant FALSE or NULL is dummy
/// (`relation_excluded_by_constraints`, RP-409): where its scan, or the join
/// of its tables, would be, PostgreSQL prints a `Result` costing nothing
/// whose `One-Time Filter` is `false`, with nothing under it. The topmost
/// scan or join is replaced; the nodes above it (an Aggregate, a Sort, a
/// ModifyTable) stay.
pub(crate) fn dummy_relation(root: &mut PlanNode) {
    fn relation(n: &PlanNode) -> bool {
        is_scan_name(&n.name) || n.name.ends_with(" Join") || n.name == "Nested Loop"
    }
    fn find(n: &mut PlanNode) -> Option<&mut PlanNode> {
        if relation(n) {
            return Some(n);
        }
        n.children.iter_mut().find_map(find)
    }
    if let Some(node) = find(root) {
        let mut result = PlanNode::new("Result");
        // Under ANALYZE it ran once and returned nothing.
        result.actual_rows = Some(0);
        result
            .details
            .push(("One-Time Filter".into(), "false".into()));
        *node = result;
    }
}

/// The `Result` [`dummy_relation`] put where the relation was.
pub(crate) fn dummy_result_mut(root: &mut PlanNode) -> Option<&mut PlanNode> {
    if root.name == "Result"
        && root
            .details
            .iter()
            .any(|(k, v)| k == "One-Time Filter" && v == "false")
    {
        return Some(root);
    }
    root.children.iter_mut().find_map(dummy_result_mut)
}

/// Put a set operation's per-arm WHERE conjuncts on its scans, left to
/// right, as PostgreSQL prints each arm's own `Filter` / `Index Cond`
/// (RP-346). A plan whose scans do not pair one-to-one with the arms is
/// left alone.
pub(crate) fn attach_setop_quals(
    root: &mut PlanNode,
    arms: &[Vec<(String, Option<String>)>],
    index_columns: &dyn Fn(&str) -> Vec<String>,
) {
    if arms.iter().all(Vec::is_empty) {
        return;
    }
    fn scans<'a>(n: &'a mut PlanNode, out: &mut Vec<&'a mut PlanNode>) {
        if is_scan_name(&n.name) {
            out.push(n);
            return;
        }
        for c in &mut n.children {
            scans(c, out);
        }
    }
    let mut found = Vec::new();
    scans(root, &mut found);
    if found.len() != arms.len() {
        return;
    }
    for (scan, quals) in found.into_iter().zip(arms) {
        if !quals.is_empty() {
            quals_on_scan(scan, quals, index_columns);
        }
    }
}

pub(crate) fn quals_on_scan(
    scan: &mut PlanNode,
    quals: &[(String, Option<String>)],
    index_columns: &dyn Fn(&str) -> Vec<String>,
) {
    ranked_quals_on_scan(scan, quals, &[], index_columns);
}

/// [`quals_on_scan`], with each qual's position in the relation's
/// `baserestrictinfo` (`ranks`, parallel to `quals`; empty: as listed):
/// `match_clauses_to_index` gives an index column its clauses in that
/// order, which is not the Filter's cost order (RP-1787).
fn ranked_quals_on_scan(
    scan: &mut PlanNode,
    quals: &[(String, Option<String>)],
    ranks: &[usize],
    index_columns: &dyn Fn(&str) -> Vec<String>,
) {
    drop_filter_placeholder(scan);
    // A clause a partial index's predicate implies is neither an index
    // qual nor a filter of its scan (`check_index_predicates`, RP-1412):
    // each one equal to a conjunct of the predicate, which names the
    // scanned relation's columns bare.
    let alias = scan
        .name
        .rsplit_once(" on ")
        .and_then(|(_, rel)| rel.rsplit(' ').next())
        .unwrap_or_default()
        .to_string();
    // And one the predicate implies through an operator (RP-1949): a
    // comparison of a column with a constant, an `IS NOT NULL`, an `= ANY`
    // or a `<> ALL` of a constant array, whose column and operator are
    // among those `ScanIndex::implied` names.
    let implied = |text: &String| {
        let bare = unqualify(text, &alias);
        let shape = secantus_pgplan::optimizer::predtest::compared_column(&bare)
            .map(|(c, op)| format!("{c} {op}"))
            .or_else(|| {
                let body = bare.strip_prefix('(')?.strip_suffix(')')?;
                if let Some(c) = body.strip_suffix(" IS NOT NULL") {
                    return Some(format!("{c} IS NOT NULL"));
                }
                ["= ANY", "<> ALL"].into_iter().find_map(|op| {
                    let (c, rest) = body.split_once(&format!(" {op} ("))?;
                    (rest.starts_with('\'') && !c.contains([' ', '('])).then(|| format!("{c} {op}"))
                })
            });
        scan.index_predicate.contains(&bare)
            || shape.is_some_and(|s| scan.index_implied.contains(&s))
    };
    let predicate = scan.index_predicate.clone();
    let (quals, ranks): (Vec<(String, Option<String>)>, Vec<usize>) = quals
        .iter()
        .enumerate()
        .filter(|(_, (text, _))| !implied(text))
        .map(|(i, q)| (q.clone(), ranks.get(i).copied().unwrap_or(i)))
        .unzip();
    let quals = quals.as_slice();
    let bitmap = scan.name.starts_with("Bitmap Heap Scan on ");
    let index_node = if bitmap {
        scan.children.first()
    } else {
        Some(&*scan)
    };
    let keys = index_node
        .and_then(|n| n.props.iter().find(|(k, _)| k == "Index Name"))
        .map(|(_, v)| index_columns(v))
        .unwrap_or_default();
    let (cond, filter): (Vec<(&String, Option<&str>)>, Vec<&String>) = {
        let mut cond = Vec::new();
        let mut filter = Vec::new();
        let mut keyed: Vec<((usize, usize), &String, Option<&str>)> = Vec::new();
        for ((text, col), rank) in quals.iter().zip(&ranks) {
            match col.as_ref().and_then(|c| keys.iter().position(|k| k == c)) {
                Some(at) => keyed.push(((at, *rank), text, col.as_deref())),
                None => filter.push(text),
            }
        }
        // In the index's column order, and a column's clauses as
        // `baserestrictinfo` holds them (`fix_indexqual_references` keeps
        // the path's index clauses, which `match_clauses_to_index` lists
        // column by column).
        keyed.sort_by_key(|(at, _, _)| *at);
        cond.extend(keyed.into_iter().map(|(_, t, c)| (t, c)));
        (cond, filter)
    };
    // The index's own clauses with the key on the left (RP-1137); a
    // bitmap heap scan rechecks the clauses as written.
    let index_cond: Vec<String> = cond
        .iter()
        .map(|(t, c)| c.map_or_else(|| (*t).clone(), |c| index_key_left(t, c)))
        .collect();
    let index_cond: Vec<&String> = index_cond.iter().collect();
    let cond: Vec<&String> = cond.into_iter().map(|(t, _)| t).collect();
    let join = |parts: &[&String]| -> String {
        match parts {
            [one] => (*one).clone(),
            many => format!(
                "({})",
                many.iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(" AND ")
            ),
        }
    };
    // A Bitmap Heap Scan rechecks its index quals on each heap row
    // (`Recheck Cond`, its `bitmapqualorig`); its Bitmap Index Scan child
    // holds them as `Index Cond` (`create_bitmap_scan_plan`).
    // A bitmap heap scan rechecks the predicate after its index quals,
    // each conjunct of it they do not imply (`create_bitmap_subplan` adds
    // it to `bitmapqualorig`): an `IS NOT NULL` of a column an index qual
    // bounds is.
    let bounded: Vec<String> = quals
        .iter()
        .filter_map(|(_, c)| c.as_ref())
        .filter(|c| keys.contains(c))
        .map(|c| format!("({c} IS NOT NULL)"))
        .collect();
    let rechecked: Vec<&String> = predicate.iter().filter(|p| !bounded.contains(p)).collect();
    // A clause the index quals imply is not checked again
    // (`create_indexscan_plan`'s and `create_bitmap_scan_plan`'s
    // `predicate_implied_by`), though it was costed: `a <> 7` beside an
    // Index Cond `a = 5` (RP-1443). A bitmap scan's quals include the
    // predicate it rechecks.
    let mut proof: Vec<String> = index_cond.iter().map(|s| (*s).clone()).collect();
    if bitmap {
        proof.extend(rechecked.iter().map(|s| (*s).clone()));
    }
    let filter: Vec<&String> = filter
        .into_iter()
        .filter(|f| !secantus_pgplan::optimizer::predtest::implied_by(f, &proof))
        .collect();
    if bitmap && !rechecked.is_empty() {
        let all: Vec<&String> = cond.iter().copied().chain(rechecked).collect();
        scan.details.push(("Recheck Cond".into(), join(&all)));
        if !cond.is_empty() {
            if let Some(child) = scan.children.first_mut() {
                child.details.push(("Index Cond".into(), join(&index_cond)));
            }
        }
    } else if !cond.is_empty() {
        if bitmap {
            scan.details.push(("Recheck Cond".into(), join(&cond)));
            if let Some(child) = scan.children.first_mut() {
                child.details.push(("Index Cond".into(), join(&index_cond)));
            }
        } else {
            scan.details.push(("Index Cond".into(), join(&index_cond)));
        }
    }
    if !filter.is_empty() {
        scan.details.push(("Filter".into(), join(&filter)));
    }
}

/// An index clause `(constant op column)` as `fix_indexqual_clause`
/// prints it, the index key on the left and the operator commuted
/// (`CommuteOpExpr`): `(3 > a)` is `(a < 3)` (RP-1137). Anything else is
/// returned as it is.
fn index_key_left(text: &str, column: &str) -> String {
    let commuted = || {
        let body = text.strip_prefix('(')?.strip_suffix(')')?;
        let quoted = format!("\"{column}\"");
        for (op, flipped) in [
            ("<=", ">="),
            (">=", "<="),
            ("=", "="),
            ("<", ">"),
            (">", "<"),
        ] {
            for col in [column, quoted.as_str()] {
                let Some(lhs) = body.strip_suffix(&format!(" {op} {col}")) else {
                    continue;
                };
                let literal = lhs.starts_with('\'')
                    || lhs.starts_with('$')
                    || lhs
                        .strip_prefix('-')
                        .unwrap_or(lhs)
                        .starts_with(|c: char| c.is_ascii_digit());
                if !literal || lhs == col {
                    return None;
                }
                return Some(format!("({col} {flipped} {lhs})"));
            }
        }
        None
    };
    // An expression's key (an expression index's hidden field): the
    // constant written first, commuted onto the expression's right.
    if secantus_pgplan::is_expression_field(column) {
        if let Some(c) = commute_literal_first(text) {
            return c;
        }
    }
    commuted().unwrap_or_else(|| text.to_string())
}

/// `(constant op expression)` as `(expression op' constant)`, the
/// operator commuted (`CommuteOpExpr`): the constant a string literal
/// (with any cast), a number or a parameter. `None` for any other text.
fn commute_literal_first(text: &str) -> Option<String> {
    let body = text.strip_prefix('(')?.strip_suffix(')')?;
    // Where the constant ends.
    let end = if let Some(rest) = body.strip_prefix('\'') {
        let mut chars = rest.char_indices().peekable();
        let mut close = None;
        while let Some((i, c)) = chars.next() {
            if c == '\'' {
                if chars.peek().is_some_and(|(_, n)| *n == '\'') {
                    chars.next();
                    continue;
                }
                close = Some(i + 2);
                break;
            }
        }
        close?
    } else if body.starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '$') {
        body.find(' ')?
    } else {
        return None;
    };
    let rest = &body[end..];
    // A cast's type runs to the operator: no type name holds one.
    let (at, op, flipped) = [
        ("<=", ">="),
        (">=", "<="),
        ("<>", "<>"),
        ("=", "="),
        ("<", ">"),
        (">", "<"),
    ]
    .into_iter()
    .filter_map(|(op, flipped)| Some((rest.find(&format!(" {op} "))?, op, flipped)))
    .min_by_key(|(at, op, _)| (*at, std::cmp::Reverse(op.len())))?;
    let typed = &rest[..at];
    if !(typed.is_empty() || typed.starts_with("::")) || typed.contains(['(', '\'']) {
        return None;
    }
    let lhs = &body[..end + at];
    let rhs = &rest[at + op.len() + 2..];
    Some(format!("({rhs} {flipped} {lhs})"))
}

/// Make `tree`, one relation's scan, the index path `index` names: an
/// Index Scan or Index Only Scan naming its index, or a Bitmap Heap Scan
/// over one Bitmap Index Scan (RP-338) or over a BitmapOr of one per arm
/// (RP-378).
pub(crate) fn index_path_node(
    tree: &mut PlanNode,
    index: crate::scan_estimate::ScanIndex,
    table: &str,
) {
    tree.name = index.node_name(table);
    tree.index_predicate = index.predicate.clone();
    tree.index_implied = index.implied.clone();
    tree.props.retain(|(k, _)| k != "Index Name");
    tree.children.clear();
    match index.bitmap {
        Some(child) if !index.or_arms.is_empty() => {
            let mut or = PlanNode::new("BitmapOr");
            or.estimate = Some(child);
            for (name, estimate) in index.or_arms {
                or.children.push(bitmap_index_scan(&name, estimate));
            }
            tree.children.push(or);
        }
        Some(child) => tree.children.push(bitmap_index_scan(&index.name, child)),
        None => tree.props.insert(0, ("Index Name".into(), index.name)),
    }
}

/// Make `tree`, one relation's scan under a Sort, a Limit or an
/// Aggregate, the path chosen for it (RP-382): `index`'s, or with none
/// the relation's Seq Scan.
pub(crate) fn scan_path_node(
    tree: &mut PlanNode,
    index: Option<crate::scan_estimate::ScanIndex>,
    table: &str,
) {
    match index {
        Some(index) => index_path_node(tree, index, table),
        None => {
            tree.name = format!("Seq Scan on {table}");
            tree.props.retain(|(k, _)| k != "Index Name");
            tree.children.clear();
        }
    }
}

/// Whether `name` is one relation's scan node the storage planner prints
/// under a Sort, a Limit or an Aggregate: a Seq Scan or an index scan,
/// which the cost model may replace (RP-382).
pub(crate) fn is_relation_scan(name: &str) -> bool {
    name.starts_with("Seq Scan on ")
        || name.starts_with("Index Scan using ")
        || name.starts_with("Index Only Scan using ")
}

/// The Bitmap Index Scan under a Bitmap Heap Scan (RP-338): it names its
/// index and no relation, and prints `estimate`, width 0.
pub(crate) fn bitmap_index_scan(index: &str, estimate: crate::scan_estimate::Estimate) -> PlanNode {
    let mut n = PlanNode::new(format!("Bitmap Index Scan on {index}"));
    n.props.push(("Index Name".into(), index.to_string()));
    n.estimate = Some(estimate);
    n
}

/// A join's `Join Filter` text from the written ONs' clauses placed on it
/// (RP-919): each `(written join, place in its ON, its ON's clause
/// count)`. A whole ON prints as written; clauses from several are ANDed
/// in the order given, which [`joininfo_order`] then sorts. A clause whose
/// ON's text does not split into as many conjuncts prints nothing.
pub(crate) fn placed_join_cond(conds: &[String], clauses: &[(usize, usize, usize)]) -> String {
    if let [(w, _, of)] = clauses {
        if *of == 1 {
            return conds.get(*w).cloned().unwrap_or_default();
        }
    }
    if let Some((w, _, of)) = clauses.first() {
        if clauses.len() == *of && clauses.iter().all(|c| c.0 == *w) {
            return conds.get(*w).cloned().unwrap_or_default();
        }
    }
    let mut parts: Vec<String> = Vec::new();
    for &(w, at, of) in clauses {
        let Some(text) = conds.get(w) else {
            return String::new();
        };
        if of == 1 {
            parts.push(text.clone());
            continue;
        }
        let Some(inner) = text.strip_prefix('(').and_then(|t| t.strip_suffix(')')) else {
            return String::new();
        };
        let split: Vec<&str> = inner.split(" AND ").collect();
        if split.len() != of
            || split
                .iter()
                .any(|p| !(p.starts_with('(') && p.ends_with(')')))
        {
            return String::new();
        }
        parts.push(split[at].to_string());
    }
    match parts.len() {
        0 => String::new(),
        1 => parts.remove(0),
        _ => format!("({})", parts.join(" AND ")),
    }
}

/// A two-table join's ON as its equivalence classes leave it (RP-1117,
/// [`crate::scan_estimate::JoinClasses`]): its join clauses, `(left
/// member = right member)` each, as the join's condition, and each
/// side's restrictions, `(earlier member = later member)` each, by the
/// scan's alias with the operators each evaluates. Each member's text is
/// its operand in the ON conjunct that first wrote it. `None` where `on`
/// is not those conjuncts.
#[allow(clippy::type_complexity)]
pub(crate) fn class_join_texts(
    on: &str,
    classes: &crate::scan_estimate::JoinClasses<'_>,
    aliases: (&str, &str),
) -> Option<(String, Vec<(String, Vec<(u32, String)>)>)> {
    let parts = split_conjuncts(on);
    let operands: Vec<(String, String)> = parts
        .iter()
        .map(|p| comparison_operands(p))
        .collect::<Option<_>>()?;
    let text = |m: usize| -> Option<&str> {
        let member = classes.members.get(m)?;
        let (l, r) = operands.get(member.at.0)?;
        Some(if member.at.1 { r } else { l })
    };
    let mut conds = Vec::new();
    for &(l, r) in &classes.joins {
        conds.push(format!("({} = {})", text(l)?, text(r)?));
    }
    let cond = match conds.len() {
        1 => conds.remove(0),
        _ => format!("({})", conds.join(" AND ")),
    };
    let mut filters: Vec<(String, Vec<(u32, String)>)> = Vec::new();
    for &(a, b) in &classes.restricts {
        let (x, y) = (&classes.members[a], &classes.members[b]);
        let alias = if x.left { aliases.0 } else { aliases.1 };
        let qual = (
            x.ops? + y.ops? + 1,
            format!("({} = {})", text(a)?, text(b)?),
        );
        match filters.iter_mut().find(|(n, _)| n == alias) {
            Some((_, quals)) => quals.push(qual),
            None => filters.push((alias.to_string(), vec![qual])),
        }
    }
    Some((cond, filters))
}

/// The restrictions an equivalence class a WHERE constant fixes gives its
/// expression members (RP-1347, [`crate::scan_estimate::class_constant_members`]):
/// `(member = constant)` each, by the scan's alias with the operators it
/// evaluates, as [`attach_scan_filters`] takes them. Each member's text is
/// its operand in the ON conjunct that first wrote it (`on`), the
/// constant's the WHERE equality's on the fixed column `from`, `(alias,
/// column)`, among `quals`. `None` where `on` is not the class's
/// conjuncts or no such equality is found.
#[allow(clippy::type_complexity)]
pub(crate) fn class_constant_filters(
    on: &str,
    classes: &crate::scan_estimate::JoinClasses<'_>,
    aliases: (&str, &str),
    exprs: &[usize],
    from: &(String, String),
    quals: &[secantus_pgplan::ruleutils::JoinQual],
) -> Option<Vec<(String, Vec<(u32, String)>)>> {
    let operands: Vec<(String, String)> = split_conjuncts(on)
        .iter()
        .map(|p| comparison_operands(p))
        .collect::<Option<_>>()?;
    let (alias, column) = from;
    let qualified = format!("{alias}.{column}");
    let constant = quals
        .iter()
        .filter(|q| q.1.as_deref() == Some(alias.as_str()))
        .find_map(|q| {
            let body = q.0.strip_prefix('(')?.strip_suffix(')')?;
            let (l, r) = body.split_once(" = ")?;
            if r.contains(" = ") {
                return None;
            }
            let col = |t: &str| t == column || t == qualified;
            match (col(l), col(r)) {
                (true, false) => Some(r.to_string()),
                (false, true) => Some(l.to_string()),
                _ => None,
            }
        })?;
    let mut filters: Vec<(String, Vec<(u32, String)>)> = Vec::new();
    for &m in exprs {
        let member = classes.members.get(m)?;
        let (l, r) = operands.get(member.at.0)?;
        let text = if member.at.1 { r } else { l };
        let side = if member.left { aliases.0 } else { aliases.1 };
        let qual = (member.ops? + 1, format!("({text} = {constant})"));
        match filters.iter_mut().find(|(a, _)| a == side) {
            Some((_, q)) => q.push(qual),
            None => filters.push((side.to_string(), vec![qual])),
        }
    }
    Some(filters)
}

/// Give each scan named in `filters` (by its alias, or its relation's
/// name) those quals as its `Filter`, cheapest first as
/// `order_qual_clauses` sorts them (stable, so ties keep their order),
/// prefixed only under VERBOSE (`show_scan_qual`). A scan with a
/// `Filter` of its own (its WHERE's conjuncts) holds those first in its
/// `baserestrictinfo`, the class's restrictions appended after them
/// (`generate_base_implied_equalities`), so each class qual goes before
/// the first of its own that costs more (`cost`, in operators: an IN
/// list of five, RP-1347), and after one whose cost is not modelled.
pub(crate) fn attach_scan_filters(
    root: &mut PlanNode,
    filters: &[(String, Vec<(u32, String)>)],
    verbose: bool,
    cost: &dyn Fn(&str, &str) -> Option<f64>,
) {
    let mut own = Vec::new();
    let prop = |k: &str| {
        root.props
            .iter()
            .find(|(p, _)| p == k)
            .map(|(_, v)| v.clone())
    };
    if let Some(name) = prop("Alias").or_else(|| prop("Relation Name")) {
        own.push(name);
    }
    if root.children.is_empty() && is_relation_scan(&root.name) {
        if let Some((alias, quals)) = filters.iter().find(|(a, _)| own.contains(a)) {
            let mut quals = quals.clone();
            quals.sort_by_key(|(cost, _)| *cost);
            // Each of the scan's own conjuncts, and what it costs.
            let mut texts: Vec<(Option<f64>, String)> = Vec::new();
            let own_filter = root.details.iter().position(|(k, _)| k == "Filter");
            if let Some(i) = own_filter {
                let (_, text) = root.details.remove(i);
                texts.extend(split_conjuncts(&text).into_iter().map(|t| {
                    let priced = cost(alias, &t).or_else(|| cost(alias, &unqualify(&t, alias)));
                    (priced, t)
                }));
            }
            for (ops, q) in quals {
                let q = if verbose { q } else { unqualify(&q, alias) };
                let ops = f64::from(ops);
                // After every conjunct that costs no more, or is not
                // priced: the last of them.
                let at = texts
                    .iter()
                    .rposition(|(c, _)| c.is_none_or(|c| c <= ops))
                    .map_or(0, |i| i + 1);
                texts.insert(at, (Some(ops), q));
            }
            let mut texts: Vec<String> = texts.into_iter().map(|(_, t)| t).collect();
            let text = match texts.len() {
                1 => texts.remove(0),
                _ => format!("({})", texts.join(" AND ")),
            };
            let at = own_filter.unwrap_or(root.details.len());
            root.details.insert(at, ("Filter".into(), text));
        }
    }
    for c in &mut root.children {
        attach_scan_filters(c, filters, verbose, cost);
    }
}

/// The join clauses of a LEFT or anti join whose outer keys WHERE
/// constants fix (RP-1495, RP-1595): their two keys each, `alias.column`,
/// and whether the ON's other conjuncts cost more than an equality.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FixedClause {
    pub keys: Vec<(String, String)>,
    pub filters_last: bool,
}

/// An outer join's clauses in the order PostgreSQL holds them:
/// `reconsider_outer_join_clauses` throws back those a constant fixes
/// before those nothing does, each kept in the ON's order.
fn fixed_clause_first(cond: &str, fixed: &FixedClause) -> Vec<String> {
    // A varchar key is compared as text.
    let bare = |c: &str| c.replace(['(', ')'], "").replace("::text", "");
    let (mut first, rest): (Vec<String>, Vec<String>) =
        split_conjuncts(cond).into_iter().partition(|c| {
            let c = bare(c);
            fixed
                .keys
                .iter()
                .any(|(l, r)| c == format!("{l} = {r}") || c == format!("{r} = {l}"))
        });
    first.extend(rest);
    first
}

/// One conjunct as it is, several as `((x) AND (y))`.
fn and_conjuncts(parts: &[String]) -> String {
    match parts {
        [one] => one.clone(),
        many => format!("({})", many.join(" AND ")),
    }
}

/// Put each join's ON condition on its join node (post-order, as
/// `join_conditions` lists them): `Hash Cond` on a hash join, `Join Filter`
/// on a nested loop. A hash or merge join whose ON also holds conjuncts
/// that are not join-key equalities (`splits`) takes only the equalities
/// as its `Hash Cond` / `Merge Cond` and the rest as its `Join Filter`
/// (RP-375).
pub(crate) fn attach_join_conds(
    root: &mut PlanNode,
    conds: &[String],
    splits: &[Option<(String, String)>],
) {
    fn walk(
        n: &mut PlanNode,
        conds: &[String],
        splits: &[Option<(String, String)>],
        next: &mut usize,
    ) {
        for c in &mut n.children {
            walk(c, conds, splits, next);
        }
        let label = if n.name.starts_with("Hash") && n.name.ends_with("Join") {
            "Hash Cond"
        } else if n.name.starts_with("Merge") && n.name.ends_with("Join") {
            "Merge Cond"
        } else if n.name.starts_with("Nested Loop") {
            "Join Filter"
        } else {
            return;
        };
        let split = splits.get(*next).and_then(Option::as_ref);
        // An outer join whose outer key is fixed (RP-1495): its join
        // clauses, the fixed one first, after the ON's other conjuncts in
        // a Join Filter -- distributed before any outer-join clause is --
        // unless those cost more (`order_qual_clauses`).
        let ordered = n.fixed_clause.as_ref().and_then(|fixed| {
            let keys = fixed_clause_first(split.map_or(conds.get(*next)?, |(k, _)| k), fixed);
            Some(match (split, label) {
                (Some((_, rest)), "Join Filter") => {
                    let rest = split_conjuncts(rest);
                    let all = if fixed.filters_last {
                        [keys, rest].concat()
                    } else {
                        [rest, keys].concat()
                    };
                    (and_conjuncts(&all), None)
                }
                (Some((_, rest)), _) => (String::new(), Some((and_conjuncts(&keys), rest.clone()))),
                (None, _) => (and_conjuncts(&keys), None),
            })
        });
        // A nested loop's other conjuncts and its equalities, in the order
        // the cost model gave (RP-1375).
        let ordered = match (ordered, split, n.filters_first) {
            (None, Some((hash, rest)), Some(first)) if label == "Join Filter" => {
                let (rest, hash) = (split_conjuncts(rest), split_conjuncts(hash));
                let all = if first {
                    [rest, hash].concat()
                } else {
                    [hash, rest].concat()
                };
                Some((and_conjuncts(&all), None))
            }
            (ordered, _, _) => ordered,
        };
        let split = match &ordered {
            Some((_, split)) => split.as_ref(),
            None => split,
        };
        // A class-constant join's ON conjuncts beside its equalities
        // (RP-1573): its Join Filter, the equalities printed nowhere.
        if n.skip_cond && n.skip_cond_keeps_filter && label == "Join Filter" {
            if let Some((_, rest)) = split {
                n.details.insert(0, (label.into(), rest.clone()));
            }
            *next += 1;
            return;
        }
        if let (Some((hash, rest)), "Hash Cond" | "Merge Cond") = (split, label) {
            if !n.skip_cond {
                let c = switched_clauses(n, hash);
                let c = if label == "Merge Cond" {
                    merge_cond_text(&c)
                } else {
                    c
                };
                n.details.insert(0, ("Join Filter".into(), rest.clone()));
                n.details.insert(0, (label.into(), c));
            }
            *next += 1;
            return;
        }
        if let Some(c) = ordered.as_ref().map(|(c, _)| c).or(conds.get(*next)) {
            if !c.is_empty() && !n.skip_cond {
                let c = if label == "Join Filter" {
                    joininfo_order(n, c)
                } else {
                    c.clone()
                };
                let c = switched_clauses(n, &c);
                let c = if label == "Merge Cond" {
                    merge_cond_text(&c)
                } else {
                    c
                };
                n.details.insert(0, (label.into(), c));
            }
        }
        *next += 1;
    }
    if conds.is_empty() {
        return;
    }
    let mut next = 0;
    walk(root, conds, splits, &mut next);
}

/// Give each scan an equivalence class filters (RP-363, RP-364) the
/// constant the other side's WHERE compares the other key with. The class
/// re-derives both equalities (`generate_base_implied_equalities_const`),
/// so on each side the key's equality takes the class's place among the
/// scan's own class equalities (`class_ranks`, the order
/// `root->eq_classes` holds them, RP-1101), after its other quals, all in
/// one `Filter`; with no `class_ranks` it comes last -- but before the
/// first of them whose `cost(alias, text)` is more than the equality's one
/// operator (an IN list of three, an OR), and before the last
/// `costly(alias)`, the expression comparisons, whose cost may not be
/// known: `order_qual_clauses`' sort by cost puts those after it (RP-1147,
/// RP-1300). A filter whose parentheses do not balance is left as it is.
/// `(own key column, (alias, key column) whose WHERE fixed the other
/// key)`: a scan an equivalence class filters by a constant (RP-363).
pub(crate) type ImpliedFilter = (String, (String, String));

/// A leaf's alias, its implied filter, its printed `Filter` and its
/// `Index Cond`.
type LeafFilters = (
    Option<String>,
    Option<ImpliedFilter>,
    Option<String>,
    Option<String>,
);

/// A class equality an index scan takes as an index qual: the scan's
/// alias, its column and its text.
type ClassCond = (String, String, String);

///
/// A scan may take several classes' constants (RP-1320), and fix one class
/// while another adds it a filter: each class is placed in turn, by the key
/// whose WHERE fixed it, over the filters the one before left.
pub(crate) fn apply_implied_filters(
    root: &mut PlanNode,
    index_columns: &dyn Fn(&str) -> Vec<String>,
    class_ranks: &[Vec<(String, String)>],
    costly: &dyn Fn(&str) -> usize,
    cost: &dyn Fn(&str, &str) -> Option<f64>,
) {
    fn first_class(n: &PlanNode) -> Option<(String, String)> {
        match n.implied_filters.first() {
            Some((_, from)) => Some(from.clone()),
            None => n.children.iter().find_map(first_class),
        }
    }
    while let Some(from) = first_class(root) {
        apply_class_filter(root, &from, index_columns, class_ranks, costly, cost);
    }
}

/// [`apply_implied_filters`] of the class whose constant `class_from`'s
/// WHERE wrote, taken off every node's `implied_filters`.
fn apply_class_filter(
    root: &mut PlanNode,
    class_from: &(String, String),
    index_columns: &dyn Fn(&str) -> Vec<String>,
    class_ranks: &[Vec<(String, String)>],
    costly: &dyn Fn(&str) -> usize,
    cost: &dyn Fn(&str, &str) -> Option<f64>,
) {
    // The class's filters, taken off the nodes: a scan no class text is
    // found for is left as it is, and never looked at again. One a node
    // at a time: a LEFT join's outer key fixed in two ON clauses filters
    // the nullable side's two keys (RP-1595), placed in turn.
    fn take(n: &mut PlanNode, from: &(String, String), out: &mut Vec<(String, ImpliedFilter)>) {
        let alias = n
            .props
            .iter()
            .find(|(k, _)| k == "Alias")
            .or_else(|| n.props.iter().find(|(k, _)| k == "Relation Name"))
            .map(|(_, v)| v.clone());
        if let Some(i) = n.implied_filters.iter().position(|f| f.1 == *from) {
            let f = n.implied_filters.remove(i);
            if let Some(alias) = &alias {
                out.push((alias.clone(), f));
            }
        }
        for c in &mut n.children {
            take(c, from, out);
        }
    }
    let mut taken = Vec::new();
    take(root, class_from, &mut taken);
    // `(col = constant)`'s constant, its closing parenthesis kept, and the
    // column as its class holds it: bare, or a varchar's `(col)::text`.
    // `col = ANY (...)` is no equality to a constant (an IN list is a
    // `ScalarArrayOpExpr`).
    fn class_rhs<'p>(part: &'p str, col: &str) -> Option<(bool, &'p str)> {
        [false, true].into_iter().find_map(|cast| {
            let rhs = part
                .strip_prefix(&format!("({}", class_key(col, cast)))?
                .strip_prefix(" = ")?;
            (!rhs.starts_with("ANY ")).then_some((cast, rhs))
        })
    }
    fn class_key(col: &str, cast: bool) -> String {
        if cast {
            format!("({col})::text")
        } else {
            col.to_string()
        }
    }
    // The place of the class `alias.col` is a member of.
    let rank = |alias: &str, col: &str| {
        class_ranks
            .iter()
            .position(|c| c.iter().any(|(a, k)| a == alias && k == col))
    };
    // The column a class equality `(col = ...)` conjunct is over, or
    // `(constant = col)`'s (RP-1137).
    fn class_column(part: &str) -> Option<&str> {
        let ident =
            |c: &str| !c.is_empty() && c.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_');
        let (key, rhs) = part.strip_prefix('(')?.split_once(" = ")?;
        let col = key
            .strip_prefix('(')
            .and_then(|k| k.strip_suffix(")::text"))
            .unwrap_or(key);
        if ident(col) && !rhs.starts_with("ANY ") {
            return Some(col);
        }
        let (_, col) = part.strip_suffix(')')?.rsplit_once(" = ")?;
        (ident(col) && class_key_reversed(part, col).is_some()).then_some(col)
    }
    // Where the class equality on `alias.col` goes among `parts`, the
    // scan's other quals in their printed order (`at` where it stood):
    // before the first equality of a class created after its class, else
    // after the last other class equality, PostgreSQL's
    // `generate_base_implied_equalities` order once `order_qual_clauses`
    // has sorted the list by cost. `None`: at the end.
    let place = |parts: &[String], alias: &str, col: &str, at: Option<usize>| {
        let own = rank(alias, col)?;
        let ranked = |p: &String| class_column(p).and_then(|c| rank(alias, c));
        if let Some(i) = parts
            .iter()
            .position(|p| ranked(p).is_some_and(|r| r > own))
        {
            return Some(i);
        }
        let after_last = parts
            .iter()
            .rposition(|p| ranked(p).is_some())
            .map(|i| i + 1);
        match (at, after_last) {
            (Some(at), Some(last)) => Some(at.max(last)),
            (Some(at), None) => Some(at),
            (None, last) => last,
        }
    };
    fn alias_of(n: &PlanNode) -> Option<String> {
        n.props
            .iter()
            .find(|(k, _)| k == "Alias")
            .or_else(|| n.props.iter().find(|(k, _)| k == "Relation Name"))
            .map(|(_, v)| v.clone())
    }
    // `(constant = col)`, the class constant written on the left of its
    // equality, as `(col = constant)` (RP-1137). Only a literal counts:
    // `(b = a)` equates two columns, never a class constant.
    fn class_key_reversed(part: &str, col: &str) -> Option<String> {
        let inner = part.strip_prefix('(')?.strip_suffix(')')?;
        let lhs = inner.strip_suffix(&format!(" = {col}"))?;
        let literal = lhs.starts_with('\'')
            || lhs
                .strip_prefix('-')
                .unwrap_or(lhs)
                .starts_with(|c: char| c.is_ascii_digit());
        (literal && !lhs.contains(" = ")).then(|| format!("({col} = {lhs})"))
    }
    // The conjuncts of a printed Filter. An AND list is parenthesised as a
    // whole; a conjunct of it need not be (a boolean column).
    fn conjuncts(text: &str) -> Option<Vec<String>> {
        let list = text
            .strip_prefix('(')
            .and_then(|t| t.strip_suffix(')'))
            .and_then(split_top_level_and)
            .filter(|parts| parts.len() > 1);
        list.or_else(|| split_top_level_and(text).filter(|parts| parts.len() == 1))
    }
    fn render(parts: &[String]) -> String {
        if parts.len() == 1 {
            parts[0].clone()
        } else {
            format!("({})", parts.join(" AND "))
        }
    }
    // A relation's scan: a Bitmap Heap Scan has its index scans as
    // children (RP-1149).
    fn bitmap_heap(n: &PlanNode) -> bool {
        n.name.starts_with("Bitmap Heap Scan on ")
    }
    fn is_leaf(n: &PlanNode) -> bool {
        n.children.is_empty() || bitmap_heap(n)
    }
    // The node whose `Index Cond` holds its index quals, the key on the
    // left: a Bitmap Heap Scan's index scan (its own `Recheck Cond` holds
    // them as written).
    fn index_node(n: &PlanNode) -> Option<&PlanNode> {
        if bitmap_heap(n) {
            n.children.first()
        } else {
            Some(n)
        }
    }
    let mut found: Vec<LeafFilters> = Vec::new();
    fn collect(n: &PlanNode, taken: &[(String, ImpliedFilter)], out: &mut Vec<LeafFilters>) {
        if is_leaf(n) {
            let alias = alias_of(n);
            let implied = taken
                .iter()
                .find(|(a, _)| Some(a) == alias.as_ref())
                .map(|(_, f)| f.clone());
            let filter = n
                .details
                .iter()
                .find(|(k, v)| k == "Filter" && v != FILTER_PLACEHOLDER)
                .map(|(_, v)| v.clone());
            let cond = index_node(n)
                .and_then(|n| n.details.iter().find(|(k, _)| k == "Index Cond"))
                .map(|(_, v)| v.clone());
            out.push((alias, implied, filter, cond));
            return;
        }
        for c in &n.children {
            collect(c, taken, out);
        }
    }
    collect(root, &taken, &mut found);
    // The new Filter text for each alias.
    let mut texts: Vec<(String, String)> = Vec::new();
    let mut conds: Vec<ClassCond> = Vec::new();
    for (alias, implied, filter, _) in &found {
        let (Some(alias), Some((own_col, (from_alias, from_col)))) = (alias, implied) else {
            continue;
        };
        let Some((_, _, src, src_cond)) = found
            .iter()
            .find(|(a, _, _, _)| a.as_deref() == Some(from_alias))
        else {
            continue;
        };
        // A class of more than the fixing key and its constant is rebuilt
        // by `generate_base_implied_equalities_const` as each member's
        // `member = constant`, whichever side the WHERE wrote the
        // constant on (RP-1137). A LEFT join's outer key keeps a class of
        // its own (`reconsider_outer_join_clauses` builds the nullable
        // side's equality apart), two members, whose one source clause is
        // used as written.
        let rebuilt = match (rank(from_alias, from_col), rank(alias, own_col)) {
            (Some(x), Some(y)) => x == y,
            _ => true,
        };
        let in_filter = src.as_deref().and_then(conjuncts).and_then(|mut parts| {
            let at = parts.iter().position(|p| {
                class_rhs(p, from_col).is_some() || class_key_reversed(p, from_col).is_some()
            })?;
            let written = parts.remove(at);
            let key = class_key_reversed(&written, from_col).unwrap_or_else(|| written.clone());
            Some((key, written, parts, at))
        });
        let (cast, rhs) = match in_filter {
            Some((key, written, mut src_parts, at)) => {
                let Some((cast, rhs)) = class_rhs(&key, from_col) else {
                    continue;
                };
                let rhs = (cast, rhs.to_string());
                let key = if rebuilt { key } else { written };
                match place(&src_parts, from_alias, from_col, Some(at)) {
                    Some(i) => src_parts.insert(i, key),
                    None => src_parts.push(key),
                }
                texts.push((from_alias.clone(), render(&src_parts)));
                rhs
            }
            // The fixing side reads its key through an index: the
            // constant is its Index Cond, its Filter left as it is
            // (RP-1065).
            None => {
                let Some(key) = src_cond.as_deref().and_then(conjuncts).and_then(|parts| {
                    parts
                        .iter()
                        .find_map(|p| class_rhs(p, from_col))
                        .map(|(cast, rhs)| (cast, rhs.to_string()))
                }) else {
                    continue;
                };
                key
            }
        };
        let mut own = match filter {
            Some(f) => match conjuncts(f) {
                Some(p) => p,
                None => continue,
            },
            None => Vec::new(),
        };
        // A `varchar` key is relabelled as `text`, a `text` one is not: a
        // LEFT join of the two carries the constant to a key compared as
        // its own join clause prints it (RP-1595).
        let cast = join_cond_cast(root, alias, own_col).unwrap_or(cast);
        let generated = format!("({} = {rhs}", class_key(own_col, cast));
        // An index scan over the class's own column takes the generated
        // constant as an index qual (`match_clause_to_indexcol`): its
        // Index Cond, not a Filter (RP-977).
        if index_scan_reads(root, alias, own_col, index_columns) {
            conds.push((alias.clone(), own_col.clone(), generated));
            if !own.is_empty() {
                texts.push((alias.clone(), render(&own)));
            }
            continue;
        }
        // The generated equality is appended after the scan's own quals,
        // then sorted by cost, stably: it precedes each that costs more
        // than its one operator, the costliest at the end (RP-1147,
        // RP-1300).
        let cheap = own
            .iter()
            .position(|q| cost(alias, q).is_some_and(|c| c > 1.0))
            .unwrap_or(own.len())
            .min(own.len().saturating_sub(costly(alias)));
        let at = place(&own, alias, own_col, None).map_or(cheap, |i| i.min(cheap));
        own.insert(at, generated);
        texts.push((alias.clone(), render(&own)));
    }
    // Whether a join condition under `n` reads `alias.col` relabelled as
    // `text` (`(alias.col)::text`), or bare; `None` where none reads it.
    fn join_cond_cast(n: &PlanNode, alias: &str, col: &str) -> Option<bool> {
        let name = format!("{alias}.{col}");
        let ident = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.';
        let found = n
            .details
            .iter()
            .filter(|(k, _)| matches!(k.as_str(), "Join Filter" | "Hash Cond" | "Merge Cond"))
            .find_map(|(_, v)| {
                v.match_indices(&name).find_map(|(i, _)| {
                    let (before, after) = (&v[..i], &v[i + name.len()..]);
                    if before.ends_with(ident) || after.starts_with(ident) {
                        return None;
                    }
                    Some(before.ends_with('(') && after.starts_with(")::text"))
                })
            });
        found.or_else(|| {
            n.children
                .iter()
                .find_map(|c| join_cond_cast(c, alias, col))
        })
    }
    // The index a leaf reads.
    fn leaf_index(n: &PlanNode) -> Option<&str> {
        let name = &index_node(n)?.name;
        name.strip_prefix("Bitmap Index Scan on ").or_else(|| {
            name.strip_prefix("Index Scan using ")
                .or_else(|| name.strip_prefix("Index Only Scan using "))
                .and_then(|r| r.split_once(" on "))
                .map(|(ix, _)| ix)
        })
    }
    fn index_scan_reads(
        n: &PlanNode,
        alias: &str,
        col: &str,
        index_columns: &dyn Fn(&str) -> Vec<String>,
    ) -> bool {
        if is_leaf(n) {
            return alias_of(n).as_deref() == Some(alias)
                && leaf_index(n).is_some_and(|ix| index_columns(ix).iter().any(|c| c == col));
        }
        n.children
            .iter()
            .any(|c| index_scan_reads(c, alias, col, index_columns))
    }
    // `cond`, on column `col`, ANDed to a node's index quals under
    // `label`: before those on a later column of the index, whose order
    // `match_clauses_to_index` lists them in.
    fn add_cond(n: &mut PlanNode, label: &str, (col, cond): (&str, &str), columns: &[String]) {
        let place = |c: &str| columns.iter().position(|x| x == c);
        match n.details.iter_mut().find(|(k, _)| k == label) {
            Some((_, c)) => {
                let mut parts = conjuncts(c).unwrap_or_else(|| vec![c.clone()]);
                let at = parts.iter().position(|p| {
                    let key = p.trim_start_matches('(');
                    let end = key
                        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                        .unwrap_or(key.len());
                    place(&key[..end]) > place(col)
                });
                parts.insert(at.unwrap_or(parts.len()), cond.to_string());
                *c = render(&parts);
            }
            None => n.details.insert(0, (label.into(), cond.to_string())),
        }
    }
    fn apply(
        n: &mut PlanNode,
        texts: &[(String, String)],
        conds: &[ClassCond],
        index_columns: &dyn Fn(&str) -> Vec<String>,
    ) {
        if is_leaf(n) {
            if let Some(alias) = alias_of(n) {
                if let Some((_, col, cond)) = conds.iter().find(|(a, _, _)| *a == alias) {
                    let columns = leaf_index(n).map(index_columns).unwrap_or_default();
                    let cond = (col.as_str(), cond.as_str());
                    if bitmap_heap(n) {
                        add_cond(n, "Recheck Cond", cond, &columns);
                        if let Some(scan) = n.children.first_mut() {
                            add_cond(scan, "Index Cond", cond, &columns);
                        }
                    } else {
                        add_cond(n, "Index Cond", cond, &columns);
                    }
                    if !texts.iter().any(|(a, _)| *a == alias) {
                        drop_filter_placeholder(n);
                    }
                }
                if let Some((_, text)) = texts.iter().find(|(a, _)| *a == alias) {
                    drop_filter_placeholder(n);
                    match n.details.iter_mut().find(|(k, _)| k == "Filter") {
                        Some((_, f)) => *f = text.clone(),
                        None => n.details.push(("Filter".into(), text.clone())),
                    }
                }
            }
            return;
        }
        for c in &mut n.children {
            apply(c, texts, conds, index_columns);
        }
    }
    apply(root, &texts, &conds, index_columns);
}

/// Make a narrow-path `Hash Join` whose clause an equivalence class
/// replaced (RP-363) the Nested Loop over the two scans it is: the Hash
/// removed, the ON's condition not printed, and each scan named in
/// `implied` (`(alias, key column)`) filtered by the constant too.
pub(crate) fn implied_nest_loop(
    root: &mut PlanNode,
    implied: &[(String, String)],
    from: &(String, String),
) {
    if root.children.len() != 2 || root.children[1].name != "Hash" {
        return;
    }
    let mut hash = root.children.pop().expect("two children");
    let right = hash.children.pop().expect("one child");
    root.children.push(right);
    root.name = "Nested Loop".into();
    root.skip_cond = true;
    root.clear_unique();
    mark_implied_filters(root, implied, from);
}

/// Draw a chain whose join keys an equivalence class with a constant
/// joins (RP-1065): every join a Nested Loop with no clause (its Hash
/// removed), each member's scan filtered by the constant
/// ([`mark_implied_filters`]), and each scan named after the index it
/// reads (`indexes`, by alias; `(index, index-only)`, `None` a Seq Scan).
pub(crate) fn class_constant_chain(
    root: &mut PlanNode,
    implied: &[(String, String)],
    from: &(String, String),
    indexes: &[(String, Option<(String, bool)>)],
) {
    fn unhash(n: &mut PlanNode) {
        for c in &mut n.children {
            unhash(c);
        }
        if n.name == "Hash Join"
            && n.children.len() == 2
            && n.children[1].name == "Hash"
            && n.children[1].children.len() == 1
        {
            let mut hash = n.children.pop().expect("two children");
            n.children.push(hash.children.pop().expect("one child"));
            n.name = "Nested Loop".into();
            n.details.retain(|(k, _)| k != "Hash Cond");
            n.skip_cond = true;
            // No join clause at all is never unique (`innerrel_is_unique`).
            n.clear_unique();
            n.estimate = None;
        } else if n.name == "Nested Loop" && !n.children.is_empty() {
            n.skip_cond = true;
            n.clear_unique();
        }
    }
    unhash(root);
    mark_implied_filters(root, implied, from);
    fn name(n: &mut PlanNode, indexes: &[(String, Option<(String, bool)>)]) {
        if !n.children.is_empty() {
            for c in &mut n.children {
                name(c, indexes);
            }
            return;
        }
        let alias = n
            .props
            .iter()
            .find(|(k, _)| k == "Alias")
            .or_else(|| n.props.iter().find(|(k, _)| k == "Relation Name"))
            .map(|(_, v)| v.clone());
        let Some((_, index)) = indexes.iter().find(|(a, _)| Some(a) == alias.as_ref()) else {
            return;
        };
        name_scan_index(n, index);
    }
    name(root, indexes);
}

/// Mark the scans (anywhere under `root`) whose alias `implied` names
/// (`(alias, key column)`) to take `from`'s constant as a Filter too
/// ([`apply_implied_filters`], RP-363, RP-364).
pub(crate) fn mark_implied_filters(
    root: &mut PlanNode,
    implied: &[(String, String)],
    from: &(String, String),
) {
    if root.children.is_empty() {
        let alias = root
            .props
            .iter()
            .find(|(k, _)| k == "Alias")
            .or_else(|| root.props.iter().find(|(k, _)| k == "Relation Name"))
            .map(|(_, v)| v.clone());
        if let Some((_, col)) = implied.iter().find(|(a, _)| Some(a) == alias.as_ref()) {
            root.implied_filters.push((col.clone(), from.clone()));
        }
        return;
    }
    for c in &mut root.children {
        mark_implied_filters(c, implied, from);
    }
}

/// Place a joined SELECT's WHERE conjuncts: one naming a single relation
/// that no outer join null-extends filters that relation's scan; any other
/// filters the top join. `or_arms` holds, per relation, its `OR`
/// conjuncts' arms, which a scan read through a BitmapOr places on its
/// Bitmap Index Scans (RP-1413).
pub(crate) fn attach_join_where(
    root: &mut PlanNode,
    quals: &[secantus_pgplan::ruleutils::JoinQual],
    or_arms: &[(String, secantus_pgplan::ruleutils::OrArms)],
    index_columns: &dyn Fn(&str) -> Vec<String>,
) {
    if quals.is_empty() {
        return;
    }
    fn is_scan(n: &PlanNode) -> bool {
        is_scan_name(&n.name)
    }
    fn top_join(n: &mut PlanNode) -> Option<&mut PlanNode> {
        if n.name.contains("Join") || n.name.starts_with("Nested Loop") {
            return Some(n);
        }
        n.children.iter_mut().find_map(top_join)
    }
    let combine = |parts: &[&String]| -> String {
        match parts {
            [one] => (*one).clone(),
            many => format!(
                "({})",
                many.iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(" AND ")
            ),
        }
    };
    fn is_inner_join(n: &PlanNode) -> bool {
        matches!(n.name.as_str(), "Nested Loop" | "Hash Join" | "Merge Join")
    }
    fn holds(n: &PlanNode, rel: &str) -> bool {
        if is_scan(n) {
            let name = n
                .props
                .iter()
                .find(|(k, _)| k == "Alias")
                .or_else(|| n.props.iter().find(|(k, _)| k == "Relation Name"));
            return name.is_some_and(|(_, v)| v == rel);
        }
        n.children.iter().any(|c| holds(c, rel))
    }
    // The child path from `n` to the lowest join holding every one of
    // `rels` through inner joins only (`distribute_qual_to_rels`: a clause
    // is evaluated at the lowest join whose relations cover it, RP-919).
    // A join under a single-input node (a Materialize, a Hash) counts.
    fn lowest_join(n: &PlanNode, rels: &[String], path: &mut Vec<usize>) {
        if !is_inner_join(n) {
            return;
        }
        for (i, c) in n.children.iter().enumerate() {
            let mut below = c;
            let mut steps = vec![i];
            while !is_inner_join(below) && below.children.len() == 1 {
                below = &below.children[0];
                steps.push(0);
            }
            if is_inner_join(below) && rels.iter().all(|r| holds(below, r)) {
                path.extend(steps);
                lowest_join(below, rels, path);
                return;
            }
        }
    }
    fn at_path<'a>(mut n: &'a mut PlanNode, path: &[usize]) -> &'a mut PlanNode {
        for i in path {
            n = &mut n.children[*i];
        }
        n
    }
    fn top_join_path(n: &PlanNode, path: &mut Vec<usize>) -> bool {
        if n.name.contains("Join") || n.name.starts_with("Nested Loop") {
            return true;
        }
        for (i, c) in n.children.iter().enumerate() {
            path.push(i);
            if top_join_path(c, path) {
                return true;
            }
            path.pop();
        }
        false
    }
    // Where a conjunct goes: a relation's scan, or the join at a path.
    #[derive(PartialEq)]
    enum Place {
        Scan(String),
        Join(Vec<usize>),
    }
    // Per home: its conjuncts' texts, and each with its column.
    type Home<'q> = (Place, Vec<&'q String>, Vec<(String, Option<String>)>);
    let mut homes: Vec<Home<'_>> = Vec::new();
    for (text, home, column, rels, _) in quals {
        let place = match home {
            Some(rel) => Place::Scan(rel.clone()),
            None => {
                let mut path = Vec::new();
                if top_join_path(root, &mut path) && rels.len() > 1 {
                    let mut below = Vec::new();
                    lowest_join(at_path(root, &path), rels, &mut below);
                    path.extend(below);
                }
                Place::Join(path)
            }
        };
        let i = match homes.iter().position(|(h, _, _)| *h == place) {
            Some(i) => i,
            None => {
                homes.push((place, Vec::new(), Vec::new()));
                homes.len() - 1
            }
        };
        homes[i].1.push(text);
        homes[i].2.push((text.clone(), column.clone()));
    }
    for (place, parts, with_columns) in homes {
        let (target, home) = match &place {
            Place::Scan(rel) => (scan_for(root, rel), Some(rel)),
            Place::Join(path) if top_join(root).is_some() => (Some(at_path(root, path)), None),
            Place::Join(_) => (None, None),
        };
        if let Some(n) = target {
            // An index scan takes the conjuncts on its key columns as its
            // `Index Cond`, the rest as its `Filter`, as a lone scan does
            // (RP-369); so does a bitmap heap scan, whose index is its
            // child's.
            let indexed = |n: &PlanNode| n.props.iter().any(|(k, _)| k == "Index Name");
            let bitmap = n.name.starts_with("Bitmap Heap Scan on ")
                && n.children.first().is_some_and(indexed);
            // A bitmap heap scan over a BitmapOr places its `OR`'s arms on
            // its Bitmap Index Scans, as a lone scan does (RP-1413).
            if let Some(rel) = home {
                let arms = or_arms
                    .iter()
                    .find(|(r, _)| r == rel)
                    .map(|(_, a)| a.as_slice())
                    .unwrap_or_default();
                if or_quals_on_scan(n, &with_columns, arms, index_columns) {
                    continue;
                }
            }
            if home.is_some() && (indexed(n) || bitmap) {
                quals_on_scan(n, &with_columns, index_columns);
                continue;
            }
            // Over an inner join a WHERE conjunct is a join qual.
            let inner = home.is_none()
                && (n.name == "Hash Join" || n.name == "Nested Loop" || n.name == "Merge Join");
            let label = if inner { "Join Filter" } else { "Filter" };
            // An anti join's `IS NULL`, the only WHERE it has, is what
            // made it one: `reduce_outer_joins` leaves nothing to check
            // above it (RP-908).
            if home.is_none() && n.name.ends_with(" Anti Join") {
                continue;
            }
            if home.is_some() {
                drop_filter_placeholder(n);
            }
            // An inner join's ON and WHERE clauses are one list of join
            // quals, the ON's first (`deconstruct_jointree`), so a
            // parameterised inner scan takes a WHERE comparison as its
            // `Filter` as it does an ON's (RP-966).
            if inner {
                if let Some(at) = n.details.iter().position(|(k, _)| k == "Join Filter") {
                    let mut all = split_conjuncts(&n.details[at].1);
                    all.extend(parts.iter().map(|p| (*p).clone()));
                    let all: Vec<&String> = all.iter().collect();
                    n.details[at].1 = combine(&all);
                    continue;
                }
            }
            n.details.push((label.into(), combine(&parts)));
        }
    }
}

/// A GROUP BY key as the Group Key over one relation prints it, and as the
/// Sort below a GroupAggregate prints it (`Sort Key`).
pub(crate) fn group_key_text(k: &secantus_pgplan::GroupKey) -> String {
    match &k.explain {
        Some((alone, _)) => alone.clone(),
        // A joined row's column, `alias<US>column`, is `alias.column`, as
        // the Sort above prints it.
        None if k.expr.is_none() && k.field.contains(secantus_pgplan::joins::SEP) => k
            .field
            .split(secantus_pgplan::joins::SEP)
            .map(secantus_pgplan::scalar::quote_identifier)
            .collect::<Vec<_>>()
            .join("."),
        None => k.name.clone(),
    }
}

/// [`group_key_text`] for a grouping over the joined rows of `tree`: a
/// bare key reading a USING join's merged column is the Var
/// `buildMergedJoinVar` made of it, the `COALESCE` of both sides' columns
/// under a FULL join and the preserved side's column otherwise (RP-1338).
pub(crate) fn joined_group_key_text(
    k: &secantus_pgplan::GroupKey,
    tree: &secantus_pgplan::joins::JoinNode,
) -> String {
    if k.expr.is_none() && k.explain.is_none() {
        if let Some(text) = secantus_pgplan::joins::merged_column_text(&k.field, tree) {
            return text;
        }
    }
    group_key_text(k)
}

#[cfg(test)]
mod class_join_cond_tests {
    use super::class_join_cond;

    /// A further ON equality is printed left side first, or right side
    /// first for a hash or merge join with that side outer, several joined
    /// by AND in ON order (RP-1138, RP-1673).
    #[test]
    fn the_operands_follow_the_side_asked_for() {
        let one = [("e.b".to_string(), "k.b".to_string())];
        assert_eq!(class_join_cond(&one, false), "(e.b = k.b)");
        assert_eq!(class_join_cond(&one, true), "(k.b = e.b)");
        let two = [
            ("e.b".to_string(), "k.b".to_string()),
            ("e.c".to_string(), "k.c".to_string()),
        ];
        assert_eq!(
            class_join_cond(&two, false),
            "((e.b = k.b) AND (e.c = k.c))"
        );
    }
}

#[cfg(test)]
mod attach_scan_filters_tests {
    use super::{attach_scan_filters, PlanNode};

    fn scan(filter: &str) -> PlanNode {
        let mut k = PlanNode::new("Seq Scan on k");
        k.props.push(("Relation Name".into(), "k".into()));
        k.details.push(("Filter".into(), filter.into()));
        k
    }

    /// A class's restriction goes before the first of the scan's own
    /// conjuncts that costs more, after each that costs no more or is not
    /// priced, as `order_qual_clauses` sorts the list stably (RP-1347).
    #[test]
    fn a_class_qual_is_ordered_by_cost_among_the_scans_own() {
        let list = "(b = ANY ('{v1,v2,v3,v4,v5}'::text[]))";
        let ne = "(b <> 'v9'::text)";
        let class = vec![("k".to_string(), vec![(2, "((k.a - 1) = k.a)".to_string())])];
        for (filter, costs, expected) in [
            // An IN list of five costs 2.5 operators.
            (
                list.to_string(),
                vec![(list, 2.5)],
                format!("(((a - 1) = a) AND {list})"),
            ),
            // A tie keeps the scan's own first.
            (
                "((b = 'v1'::text) OR (b = 'v2'::text))".to_string(),
                vec![("((b = 'v1'::text) OR (b = 'v2'::text))", 2.0)],
                "(((b = 'v1'::text) OR (b = 'v2'::text)) AND ((a - 1) = a))".to_string(),
            ),
            (
                format!("({ne} AND {list})"),
                vec![(ne, 1.0), (list, 2.5)],
                format!("({ne} AND ((a - 1) = a) AND {list})"),
            ),
            // A conjunct whose cost is not modelled keeps its place first.
            (
                list.to_string(),
                vec![],
                format!("({list} AND ((a - 1) = a))"),
            ),
        ] {
            let mut root = scan(&filter);
            let cost = |alias: &str, text: &str| {
                assert_eq!(alias, "k");
                costs.iter().find(|(t, _)| *t == text).map(|(_, c)| *c)
            };
            attach_scan_filters(&mut root, &class, false, &cost);
            assert_eq!(
                root.details,
                vec![("Filter".to_string(), expected)],
                "{filter}"
            );
        }
    }
}

#[cfg(test)]
mod index_key_left_tests {
    use super::index_key_left;

    /// An index clause written with its constant on the left prints with
    /// the key on the left, the operator commuted (RP-1137).
    #[test]
    fn a_constant_on_the_left_is_commuted() {
        assert_eq!(index_key_left("(3 = a)", "a"), "(a = 3)");
        assert_eq!(index_key_left("(3 > a)", "a"), "(a < 3)");
        assert_eq!(index_key_left("(3 <= a)", "a"), "(a >= 3)");
        assert_eq!(index_key_left("('x'::text = b)", "b"), "(b = 'x'::text)");
        assert_eq!(index_key_left("(-3 >= a)", "a"), "(a <= -3)");
        assert_eq!(index_key_left("($1 < a)", "a"), "(a > $1)");
        // Already key-first, or no constant on the left: as written.
        assert_eq!(index_key_left("(a = 3)", "a"), "(a = 3)");
        assert_eq!(index_key_left("(a < 'x = a')", "a"), "(a < 'x = a')");
        assert_eq!(index_key_left("(b = a)", "a"), "(b = a)");
    }
}

#[cfg(test)]
mod merge_cond_text_tests {
    use super::{merge_cond_text, merge_keys_texts, PlanNode};

    /// Each clause of a merge on several prints its expression operands as
    /// the Sorts' projected values, and each Sort keys on every clause in
    /// the ON's order (RP-1239).
    #[test]
    fn several_clauses() {
        let cond = "(((e.a + 1) = (e2.a + 2)) AND (e.b = e2.b))";
        assert_eq!(
            merge_cond_text(cond),
            "((((e.a + 1)) = ((e2.a + 2))) AND (e.b = e2.b))"
        );
        assert_eq!(merge_cond_text("(e.b = e2.b)"), "(e.b = e2.b)");
        let mut left = PlanNode::new("Seq Scan on e");
        left.props.push(("Alias".into(), "e".into()));
        assert_eq!(
            merge_keys_texts(&left, cond),
            Some(("((e.a + 1)), e.b".into(), "((e2.a + 2)), e2.b".into()))
        );
        assert_eq!(
            merge_keys_texts(&left, "((e.a = e2.a) AND (e.a < e2.a))"),
            None
        );
    }

    /// A call or COALESCE key is parenthesised as any computed key is, and
    /// its side is found by the column it reads (RP-1393).
    #[test]
    fn call_keys() {
        assert_eq!(
            merge_cond_text("(e.b = upper(e2.b))"),
            "(e.b = (upper(e2.b)))"
        );
        assert_eq!(
            merge_cond_text("(COALESCE(e.a, 1) = e2.a)"),
            "((COALESCE(e.a, 1)) = e2.a)"
        );
        let mut left = PlanNode::new("Seq Scan on e");
        left.props.push(("Alias".into(), "e".into()));
        assert_eq!(
            merge_keys_texts(&left, "(upper(e2.b) = e.b)"),
            Some(("e.b".into(), "(upper(e2.b))".into()))
        );
        assert_eq!(
            merge_keys_texts(&left, "((1.5 + e.a) = e2.a)"),
            Some(("((1.5 + e.a))".into(), "e2.a".into()))
        );
    }
}

#[cfg(test)]
mod merge_sorts_direction_tests {
    use super::{merge_cond_lead, merge_lead_index, merge_sorts_direction, PlanNode};

    fn sort(key: &str) -> PlanNode {
        let mut s = PlanNode::over("Sort", PlanNode::new("Seq Scan on e"));
        s.details.push(("Sort Key".into(), key.into()));
        s
    }

    /// Each merge input's Sort takes the ORDER BY's direction, the inner
    /// one through its Materialize (RP-1131).
    #[test]
    fn each_input_sort_takes_the_direction() {
        let mut root = PlanNode::new("Merge Join");
        root.children.push(sort("e.b"));
        root.children
            .push(PlanNode::over("Materialize", sort("((e2.b || 'x'::text))")));
        merge_sorts_direction(&mut root, " DESC", 0);
        assert_eq!(root.children[0].details[0].1, "e.b DESC");
        assert_eq!(
            root.children[1].children[0].details[0].1,
            "((e2.b || 'x'::text)) DESC"
        );
        merge_sorts_direction(&mut root, "", 0);
        assert_eq!(root.children[0].details[0].1, "e.b DESC");
    }

    /// On several clauses the ORDER BY's leads the Merge Cond and each
    /// Sort Key, and only its key takes the direction (RP-1367).
    #[test]
    fn the_ordered_clause_leads() {
        let on = "(((e.a + 1) = (e2.a + 2)) AND (e.b = e2.b))";
        assert_eq!(merge_lead_index(on, "e2.b"), 1);
        assert_eq!(merge_lead_index(on, "e.a"), 0);
        assert_eq!(merge_lead_index("(e.b = e2.b)", "e.b"), 0);
        let mut root = PlanNode::new("Merge Join");
        root.details.push((
            "Merge Cond".into(),
            "((((e.a + 1)) = ((e2.a + 2))) AND (e.b = e2.b))".into(),
        ));
        root.children.push(sort("((e.a + 1)), e.b"));
        root.children.push(sort("((e2.a + 2)), e2.b"));
        merge_sorts_direction(&mut root, " DESC", 1);
        merge_cond_lead(&mut root, 1);
        assert_eq!(
            root.details[0].1,
            "((e.b = e2.b) AND (((e.a + 1)) = ((e2.a + 2))))"
        );
        assert_eq!(root.children[0].details[0].1, "e.b DESC, ((e.a + 1))");
        assert_eq!(root.children[1].details[0].1, "e2.b DESC, ((e2.a + 2))");
    }
}

#[cfg(test)]
mod sort_key_expr_tests {
    use super::sort_key_expr;

    #[test]
    fn an_expression_key_is_its_parenthesised_reference() {
        let k = "((e2.b || 'x'::text))";
        assert_eq!(sort_key_expr(k).as_deref(), Some(k));
        assert_eq!(
            sort_key_expr("(lower(e2.b)) DESC").as_deref(),
            Some("(lower(e2.b))")
        );
        // A parenthesis inside a literal does not close the reference.
        assert_eq!(
            sort_key_expr("((e2.b || ')'::text))").as_deref(),
            Some("((e2.b || ')'::text))")
        );
        // Outer parentheses that close before the end are no reference.
        assert_eq!(sort_key_expr("(e2.a) + (e2.b)"), None);
        assert_eq!(sort_key_expr("((e2.b)) NULLS FIRST"), None);
    }
}

#[cfg(test)]
mod cost_tests {
    use super::*;

    #[test]
    fn a_nested_loops_conjuncts_follow_its_outer_relations() {
        let scan = |rel: &str, alias: &str| {
            let mut n = PlanNode::new(format!("Seq Scan on {rel} {alias}"));
            n.props.push(("Relation Name".into(), rel.into()));
            n.props.push(("Alias".into(), alias.into()));
            n
        };
        let mut lower = PlanNode::new("Nested Loop");
        lower.children = vec![scan("e", "e"), scan("e", "e2")];
        let mut top = PlanNode::new("Nested Loop");
        top.children = vec![lower, scan("e", "e3")];
        assert_eq!(
            joininfo_order(&top, "((e2.a < e3.a) AND (e.a < e3.a))"),
            "((e.a < e3.a) AND (e2.a < e3.a))"
        );
        assert_eq!(joininfo_order(&top, "(e2.a < e3.a)"), "(e2.a < e3.a)");
    }

    #[test]
    fn a_node_prints_its_estimate_or_zeros() {
        let mut n = PlanNode::new("Seq Scan on t");
        assert_eq!(costs_text(&n), "  (cost=0.00..0.00 rows=0 width=0)");
        // PostgreSQL 15.19's `Seq Scan on pg_class` through a filter; an
        // empty sum's -0.0 prints as 0.00.
        n.estimate = Some((-0.0, 19.125, 140.0, 265));
        assert_eq!(costs_text(&n), "  (cost=0.00..19.12 rows=140 width=265)");
    }
}

#[cfg(test)]
mod query_relation_names_tests {
    use super::*;

    fn names(n: &PlanNode, out: &mut Vec<String>) {
        if n.name.contains(" Scan on ") {
            out.push(n.name.clone());
        }
        for c in &n.children {
            names(c, out);
        }
    }

    fn numbered(mut tree: PlanNode) -> Vec<String> {
        number_query_relations(&mut tree);
        let mut out = Vec::new();
        names(&tree, &mut out);
        out
    }

    // A relation's scan, as `plan_tree` draws it: its relation named.
    fn scan(rel: &str) -> PlanNode {
        let mut n = PlanNode::new(format!("Seq Scan on {rel}"));
        n.props.push(("Relation Name".into(), rel.into()));
        n
    }

    fn append(arms: Vec<PlanNode>) -> PlanNode {
        let mut n = PlanNode::new("Append");
        n.children = arms;
        n
    }

    #[test]
    fn a_union_alls_scans_are_numbered_in_arm_order() {
        // RP-1749: a nested Append is flattened by `pull_up_simple_union_all`.
        let tree = append(vec![append(vec![scan("e"), scan("e")]), scan("e")]);
        assert_eq!(
            numbered(tree),
            ["Seq Scan on e", "Seq Scan on e e_1", "Seq Scan on e e_2"]
        );
    }

    #[test]
    fn an_arm_planned_on_its_own_is_named_after_the_pulled_up_ones() {
        let mut join = PlanNode::new("Hash Join");
        join.details
            .push(("Hash Cond".into(), "(e.a = k.a)".into()));
        join.children.push(scan("e"));
        join.children.push(PlanNode::over("Hash", scan("k")));
        let mut tree = append(vec![join, scan("e")]);
        number_query_relations(&mut tree);
        let mut out = Vec::new();
        names(&tree, &mut out);
        assert_eq!(out, ["Seq Scan on e e_1", "Seq Scan on k", "Seq Scan on e"]);
        // The join's own condition follows its renamed scan.
        assert_eq!(tree.children[0].details[0].1, "(e_1.a = k.a)");
    }

    #[test]
    fn a_subquery_scans_body_is_named_after_the_query() {
        let mut join = PlanNode::new("Nested Loop");
        join.children
            .push(PlanNode::over("Subquery Scan on kvs", scan("k")));
        join.children.push(scan("k"));
        assert_eq!(
            numbered(join),
            ["Subquery Scan on kvs", "Seq Scan on k k_1", "Seq Scan on k"]
        );
    }
}

#[cfg(test)]
mod setop_quals_tests {
    use super::*;

    fn append() -> PlanNode {
        let mut root = PlanNode::new("Append");
        root.children.push(PlanNode::new("Seq Scan on e"));
        root.children.push(PlanNode::new("Seq Scan on k"));
        root
    }

    #[test]
    fn each_arm_filters_its_own_scan() {
        let mut root = append();
        let arms = vec![
            vec![("(a < 100)".to_string(), Some("a".to_string()))],
            vec![],
        ];
        attach_setop_quals(&mut root, &arms, &|_| Vec::new());
        assert_eq!(
            root.children[0].details,
            vec![("Filter".to_string(), "(a < 100)".to_string())]
        );
        assert!(root.children[1].details.is_empty());
    }

    #[test]
    fn unpaired_scans_are_left_alone() {
        let mut root = append();
        let arms = vec![vec![("(a < 100)".to_string(), None)]];
        attach_setop_quals(&mut root, &arms, &|_| Vec::new());
        assert!(root.children.iter().all(|c| c.details.is_empty()));
    }
}

#[cfg(test)]
mod join_type_tests {
    use super::*;

    /// An equivalence class's filter (RP-363) copies the other scan's
    /// constant onto this scan's key, ANDed after its own quals.
    #[test]
    fn implied_filters_and_after_own_quals() {
        let scan = |alias: &str, filter: Option<&str>, implied: Option<(&str, &str)>| {
            let mut n = PlanNode::new(format!("Seq Scan on {alias}"));
            n.props.push(("Relation Name".into(), alias.into()));
            if let Some(f) = filter {
                n.details.push(("Filter".into(), f.into()));
            }
            n.implied_filters = implied
                .map(|(c, f)| (c.into(), (f.into(), "b".into())))
                .into_iter()
                .collect();
            n
        };
        let mut root = PlanNode::new("Nested Loop");
        root.children
            .push(scan("e", Some("(b = 'v2'::text)"), None));
        root.children
            .push(scan("k", Some("(a < 500)"), Some(("c", "e"))));
        apply_implied_filters(&mut root, &|_| Vec::new(), &[], &|_| 0, &|_, _| None);
        assert_eq!(
            root.children[1].details,
            vec![(
                "Filter".to_string(),
                "((a < 500) AND (c = 'v2'::text))".to_string()
            )]
        );
        let mut root = PlanNode::new("Nested Loop");
        root.children
            .push(scan("e", Some("(b = 'v2'::text)"), None));
        root.children.push(scan("k", None, Some(("b", "e"))));
        apply_implied_filters(&mut root, &|_| Vec::new(), &[], &|_| 0, &|_, _| None);
        assert_eq!(root.children[1].details[0].1, "(b = 'v2'::text)");
    }

    /// A scan that fixes one class and takes another's constant holds
    /// both, in the classes' order, and so does the other scan (RP-1320).
    #[test]
    fn implied_filters_of_two_classes() {
        let var = |a: &str, c: &str| (a.to_string(), c.to_string());
        let scan = |alias: &str, filter: &str, implied: (&str, (String, String))| {
            let mut n = PlanNode::new(format!("Seq Scan on {alias}"));
            n.props.push(("Relation Name".into(), alias.into()));
            n.details.push(("Filter".into(), filter.into()));
            n.implied_filters = vec![(implied.0.into(), implied.1)];
            n
        };
        let ranks = vec![
            vec![var("e", "a"), var("k", "a")],
            vec![var("e", "b"), var("k", "b")],
        ];
        let mut root = PlanNode::new("Nested Loop");
        root.children
            .push(scan("e", "(a = 3)", ("b", var("k", "b"))));
        root.children
            .push(scan("k", "(b = 'v3'::text)", ("a", var("e", "a"))));
        apply_implied_filters(&mut root, &|_| Vec::new(), &ranks, &|_| 0, &|_, _| None);
        for n in &root.children {
            assert_eq!(n.details[0].1, "((a = 3) AND (b = 'v3'::text))");
            assert!(n.implied_filters.is_empty());
        }
    }

    /// The class's equality takes its class's place among each scan's
    /// class equalities (RP-1101): `e.a = k.a` made the class of `e.a`
    /// before `e.b = 'v3'` made `e.b`'s, so `a = 3` prints first on both
    /// sides, while a class created after the others still comes last.
    #[test]
    fn implied_filters_keep_the_class_order() {
        let scan = |alias: &str, filter: Option<&str>, implied: Option<(&str, &str)>| {
            let mut n = PlanNode::new(format!("Seq Scan on {alias}"));
            n.props.push(("Relation Name".into(), alias.into()));
            if let Some(f) = filter {
                n.details.push(("Filter".into(), f.into()));
            }
            n.implied_filters = implied
                .map(|(c, f)| (c.into(), (f.into(), "a".into())))
                .into_iter()
                .collect();
            n
        };
        let var = |a: &str, c: &str| (a.to_string(), c.to_string());
        let ranks = vec![
            vec![var("e", "a"), var("k", "a")],
            vec![var("e", "b")],
            vec![var("k", "b")],
        ];
        // The fixing side: its WHERE's `a = 3` moves ahead of `b`.
        let mut root = PlanNode::new("Nested Loop");
        root.children
            .push(scan("e", Some("((b = 'v3'::text) AND (a = 3))"), None));
        root.children.push(scan("k", None, Some(("a", "e"))));
        apply_implied_filters(&mut root, &|_| Vec::new(), &ranks, &|_| 0, &|_, _| None);
        assert_eq!(
            root.children[0].details[0].1,
            "((a = 3) AND (b = 'v3'::text))"
        );
        // The generated side: ahead of its own later class, after a
        // non-class qual.
        let mut root = PlanNode::new("Nested Loop");
        root.children.push(scan("e", Some("(a = 3)"), None));
        root.children.push(scan(
            "k",
            Some("((b > 'a'::text) AND (b = 'v3'::text))"),
            Some(("a", "e")),
        ));
        apply_implied_filters(&mut root, &|_| Vec::new(), &ranks, &|_| 0, &|_, _| None);
        assert_eq!(
            root.children[1].details[0].1,
            "((b > 'a'::text) AND (a = 3) AND (b = 'v3'::text))"
        );
        // A class created first by the WHERE's `e.b = 'v3'` keeps its place.
        let ranks = vec![vec![var("e", "b")], vec![var("e", "a"), var("k", "a")]];
        let mut root = PlanNode::new("Nested Loop");
        root.children
            .push(scan("e", Some("((a = 3) AND (b = 'v3'::text))"), None));
        root.children.push(scan("k", None, Some(("a", "e"))));
        apply_implied_filters(&mut root, &|_| Vec::new(), &ranks, &|_| 0, &|_, _| None);
        assert_eq!(
            root.children[0].details[0].1,
            "((b = 'v3'::text) AND (a = 3))"
        );
    }

    /// The class's constant on an index scan's own key column is that
    /// scan's Index Cond (RP-977), its other quals staying the Filter.
    #[test]
    fn implied_constant_is_an_index_scans_cond() {
        let mut e = PlanNode::new("Seq Scan on e");
        e.props.push(("Relation Name".into(), "e".into()));
        e.details.push(("Filter".into(), "(a = 5)".into()));
        let mut k = PlanNode::new("Index Scan using k_pkey on k");
        k.props.push(("Relation Name".into(), "k".into()));
        k.details.push(("Filter".into(), "(b <> 'x'::text)".into()));
        k.implied_filters = vec![("a".into(), ("e".into(), "a".into()))];
        let mut root = PlanNode::new("Nested Loop");
        root.children.push(e);
        root.children.push(k);
        apply_implied_filters(
            &mut root,
            &|ix| {
                if ix == "k_pkey" {
                    vec!["a".into()]
                } else {
                    Vec::new()
                }
            },
            &[],
            &|_| 0,
            &|_, _| None,
        );
        assert_eq!(
            root.children[1].details,
            vec![
                ("Index Cond".to_string(), "(a = 5)".to_string()),
                ("Filter".to_string(), "(b <> 'x'::text)".to_string()),
            ]
        );
    }

    /// A Bitmap Heap Scan rechecks the class's constant and its index scan
    /// takes it, in the index's column order; the constant is read from a
    /// bitmap's own `Index Cond`, its key on the left (RP-1149).
    #[test]
    fn implied_constant_of_a_bitmap_heap_scan() {
        let bitmap = |recheck: &str, cond: &str| {
            let mut heap = PlanNode::new("Bitmap Heap Scan on c");
            heap.props.push(("Relation Name".into(), "c".into()));
            heap.details.push(("Recheck Cond".into(), recheck.into()));
            let mut index = PlanNode::new("Bitmap Index Scan on c_ab");
            index.details.push(("Index Cond".into(), cond.into()));
            heap.children.push(index);
            heap
        };
        let seq = |filter: Option<&str>| {
            let mut e = PlanNode::new("Seq Scan on e");
            e.props.push(("Relation Name".into(), "e".into()));
            e.details
                .extend(filter.map(|f| ("Filter".to_string(), f.to_string())));
            e
        };
        let apply = |outer: PlanNode, inner: PlanNode| {
            let mut root = PlanNode::new("Nested Loop Left Join");
            root.children = vec![outer, inner];
            let columns = |_: &str| vec!["a".to_string(), "b".to_string()];
            apply_implied_filters(&mut root, &columns, &[], &|_| 0, &|_, _| None);
            root
        };
        let mut c = bitmap("(b = 'v3'::text)", "(b = 'v3'::text)");
        c.implied_filters = vec![("a".into(), ("e".into(), "a".into()))];
        let root = apply(seq(Some("(a = 3)")), c);
        let both = "((a = 3) AND (b = 'v3'::text))".to_string();
        let c = &root.children[1];
        assert_eq!(c.details, vec![("Recheck Cond".to_string(), both.clone())]);
        assert_eq!(
            c.children[0].details,
            vec![("Index Cond".to_string(), both)]
        );
        let mut e = seq(None);
        e.implied_filters = vec![("a".into(), ("c".into(), "a".into()))];
        let root = apply(bitmap("(3 = a)", "(a = 3)"), e);
        assert_eq!(
            root.children[1].details,
            vec![("Filter".to_string(), "(a = 3)".to_string())]
        );
    }

    /// A varchar key's class holds it cast to text (RP-1496), and an IN
    /// list on the key is not its constant (RP-1149).
    #[test]
    fn implied_constant_of_a_varchar_key_and_beside_an_in_list() {
        let scan = |table: &str, filter: Option<&str>| {
            let mut n = PlanNode::new(format!("Seq Scan on {table}"));
            n.props.push(("Relation Name".into(), table.into()));
            n.details
                .extend(filter.map(|f| ("Filter".to_string(), f.to_string())));
            n
        };
        for (written, implied) in [
            ("((a)::text = 'v3'::text)", "((a)::text = 'v3'::text)"),
            ("((a = ANY ('{3,4}'::integer[])) AND (a = 3))", "(a = 3)"),
        ] {
            let mut k = scan("k", None);
            k.implied_filters = vec![("a".into(), ("e".into(), "a".into()))];
            let mut root = PlanNode::new("Nested Loop");
            root.children = vec![scan("e", Some(written)), k];
            apply_implied_filters(&mut root, &|_| Vec::new(), &[], &|_| 0, &|_, _| None);
            let filter = |f: &str| vec![("Filter".to_string(), f.to_string())];
            assert_eq!(root.children[0].details, filter(written));
            assert_eq!(root.children[1].details, filter(implied));
        }
    }

    /// The class's generated equality goes before the scan's costlier
    /// expression comparisons, as `order_qual_clauses` sorts it, and after
    /// its cheaper quals (RP-1147).
    #[test]
    fn implied_constant_before_a_costlier_expression() {
        let mut k = PlanNode::new("Index Scan using k_pkey on k");
        k.props.push(("Relation Name".into(), "k".into()));
        k.details.push(("Index Cond".into(), "(a = 3)".into()));
        let mut e = PlanNode::new("Seq Scan on e");
        e.props.push(("Relation Name".into(), "e".into()));
        e.details.push((
            "Filter".into(),
            "((b ~~ 'v%'::text) AND (length(b) > 1))".into(),
        ));
        e.implied_filters = vec![("a".into(), ("k".into(), "a".into()))];
        let mut root = PlanNode::new("Nested Loop");
        root.children.push(e);
        root.children.push(k);
        apply_implied_filters(
            &mut root,
            &|_| Vec::new(),
            &[],
            &|alias| usize::from(alias == "e"),
            &|_, _| None,
        );
        assert_eq!(
            root.children[0].details,
            vec![(
                "Filter".to_string(),
                "((b ~~ 'v%'::text) AND (a = 3) AND (length(b) > 1))".to_string()
            )]
        );
    }

    /// It goes before the first conjunct costing more than its one
    /// operator (RP-1300), each conjunct taken whole: an AND inside an OR
    /// or a literal does not end one.
    #[test]
    fn implied_constant_before_a_costlier_conjunct() {
        let or = "((b = 'v3'::text) OR ((b > 'v5'::text) AND (c = 'w1'::text)))";
        let list = "(b = ANY ('{\"x) AND (y\",v3,v5}'::text[]))";
        for (filter, costs, expected) in [
            (
                format!("((b <> 'v9'::text) AND {list})"),
                vec![("(b <> 'v9'::text)", 1.0), (list, 1.5)],
                format!("((b <> 'v9'::text) AND (a = 3) AND {list})"),
            ),
            (
                or.to_string(),
                vec![(or, 3.0)],
                format!("((a = 3) AND {or})"),
            ),
            // A boolean column is a conjunct with no parentheses.
            (
                "d".to_string(),
                vec![("d", 0.0)],
                "(d AND (a = 3))".to_string(),
            ),
            (
                format!("(d AND {or})"),
                vec![("d", 0.0), (or, 3.0)],
                format!("(d AND (a = 3) AND {or})"),
            ),
            // Two elements cost the equality's one operator: a tie keeps
            // the equality, added last, behind it.
            (
                list.to_string(),
                vec![(list, 1.0)],
                format!("({list} AND (a = 3))"),
            ),
        ] {
            let mut k = PlanNode::new("Index Scan using k_pkey on k");
            k.props.push(("Relation Name".into(), "k".into()));
            k.details.push(("Index Cond".into(), "(a = 3)".into()));
            let mut e = PlanNode::new("Seq Scan on e");
            e.props.push(("Relation Name".into(), "e".into()));
            e.details.push(("Filter".into(), filter));
            e.implied_filters = vec![("a".into(), ("k".into(), "a".into()))];
            let mut root = PlanNode::new("Nested Loop");
            root.children.push(e);
            root.children.push(k);
            apply_implied_filters(&mut root, &|_| Vec::new(), &[], &|_| 0, &|alias, text| {
                assert_eq!(alias, "e");
                costs.iter().find(|(t, _)| *t == text).map(|(_, c)| *c)
            });
            assert_eq!(
                root.children[0].details,
                vec![("Filter".to_string(), expected)]
            );
        }
    }

    /// The class's constant taken from the fixing side's `Index Cond`
    /// where that side reads its key through an index (RP-1065).
    #[test]
    fn implied_constant_from_an_index_cond() {
        let mut k = PlanNode::new("Index Scan using k_pkey on k");
        k.props.push(("Relation Name".into(), "k".into()));
        k.details.push(("Index Cond".into(), "(a = 3)".into()));
        let mut e = PlanNode::new("Seq Scan on e");
        e.props.push(("Relation Name".into(), "e".into()));
        e.implied_filters = vec![("a".into(), ("k".into(), "a".into()))];
        let mut root = PlanNode::new("Nested Loop");
        root.children.push(e);
        root.children.push(k);
        apply_implied_filters(&mut root, &|_| Vec::new(), &[], &|_| 0, &|_, _| None);
        assert_eq!(
            root.children[0].details,
            vec![("Filter".to_string(), "(a = 3)".to_string())]
        );
        assert_eq!(
            root.children[1].details,
            vec![("Index Cond".to_string(), "(a = 3)".to_string())]
        );
    }

    /// A chain whose class holds a constant is Nested Loops with no join
    /// clause, each member's scan filtered by the constant and named after
    /// the index it reads (RP-1065).
    #[test]
    fn class_constant_chain_is_nested_loops() {
        let scan = |name: &str, table: &str, alias: Option<&str>| {
            let mut n = PlanNode::new(name);
            n.props.push(("Relation Name".into(), table.into()));
            if let Some(a) = alias {
                n.props.push(("Alias".into(), a.into()));
            }
            n
        };
        let mut e = scan("Seq Scan on e", "e", None);
        e.details.push(("Filter".into(), "(a = 3)".into()));
        let mut lower = PlanNode::new("Hash Join");
        lower.children.push(e);
        lower
            .children
            .push(PlanNode::over("Hash", scan("Seq Scan on k", "k", None)));
        let mut top = PlanNode::new("Hash Join");
        top.children.push(lower);
        top.children.push(PlanNode::over(
            "Hash",
            scan("Seq Scan on k k2", "k", Some("k2")),
        ));
        class_constant_chain(
            &mut top,
            &[("k".into(), "a".into()), ("k2".into(), "a".into())],
            &("e".into(), "a".into()),
            &[
                ("e".into(), None),
                ("k".into(), Some(("k_pkey".into(), false))),
                ("k2".into(), Some(("k_pkey".into(), true))),
            ],
        );
        apply_implied_filters(
            &mut top,
            &|ix| {
                if ix == "k_pkey" {
                    vec!["a".into()]
                } else {
                    Vec::new()
                }
            },
            &[],
            &|_| 0,
            &|_, _| None,
        );
        assert_eq!(top.name, "Nested Loop");
        assert!(top.skip_cond && top.children[0].skip_cond);
        assert_eq!(top.children[0].name, "Nested Loop");
        assert_eq!(
            top.children[0].children[1].name,
            "Index Scan using k_pkey on k"
        );
        assert_eq!(
            top.children[0].children[1].details,
            vec![("Index Cond".to_string(), "(a = 3)".to_string())]
        );
        assert_eq!(top.children[1].name, "Index Only Scan using k_pkey on k k2");
        assert_eq!(
            top.children[1].details,
            vec![("Index Cond".to_string(), "(a = 3)".to_string())]
        );
    }

    /// A swapped hash join's `Hash Cond` is written outer side first
    /// (RP-359); anything but one plain equality is left as it was.
    /// A nested loop's parameterized inner takes the join clause on its
    /// index column as its `Index Cond`, inner column first, and the
    /// other clauses as its `Filter`, unqualified (RP-354).
    #[test]
    fn a_parameterized_inner_takes_its_join_clauses() {
        assert_eq!(
            index_cond_text("(e.a < k.a)", "k.a", "a").as_deref(),
            Some("(a > e.a)")
        );
        assert_eq!(
            index_cond_text("(k.a <= e.a)", "k.a", "a").as_deref(),
            Some("(a <= e.a)")
        );
        assert_eq!(index_cond_text("(e.b <> k.a)", "k.a", "a"), None);
        assert_eq!(
            split_conjuncts("((e.a < k.a) AND (e.b <> k.b))"),
            vec!["(e.a < k.a)".to_string(), "(e.b <> k.b)".to_string()]
        );
        assert_eq!(unqualify("(e.b <> k.b)", "k"), "(e.b <> b)");
        assert_eq!(unqualify("(kk.b <> k.b)", "k"), "(kk.b <> b)");
        let rel = |name: &str| {
            let mut n = PlanNode::new(format!("Seq Scan on {name}"));
            n.props.push(("Relation Name".into(), name.to_string()));
            n
        };
        let mut root = PlanNode::new("Nested Loop");
        root.children.push(rel("e"));
        root.children.push(rel("k"));
        param_index_inner(
            &mut root,
            &crate::scan_estimate::ParamScan {
                index: "k_pkey".into(),
                alias: "k".into(),
                column: "a".into(),
                index_only: false,
                read: Vec::new(),
                memoize: None,
                bitmap: None,
            },
        );
        root.details.push((
            "Join Filter".into(),
            "((e.a > k.a) AND (e.a <> k.a) AND (e.b <> k.b))".into(),
        ));
        move_param_conds(&mut root);
        assert!(root.details.is_empty());
        assert_eq!(root.children[1].name, "Index Scan using k_pkey on k");
        assert_eq!(
            root.children[1].details,
            vec![
                ("Index Cond".to_string(), "(a < e.a)".to_string()),
                ("Filter".to_string(), "(e.b <> b)".to_string()),
            ]
        );
        // Two bounds on the column are one Index Cond of both, in the
        // join's order.
        let mut root = PlanNode::new("Nested Loop Left Join");
        root.children.push(rel("e"));
        root.children.push(rel("k"));
        param_index_inner(
            &mut root,
            &crate::scan_estimate::ParamScan {
                index: "k_pkey".into(),
                alias: "k".into(),
                column: "a".into(),
                index_only: false,
                read: Vec::new(),
                memoize: None,
                bitmap: None,
            },
        );
        root.details.push((
            "Join Filter".into(),
            "((e.a < k.a) AND (e.a > k.a) AND (e.a <> k.a))".into(),
        ));
        move_param_conds(&mut root);
        assert!(root.details.is_empty());
        assert_eq!(
            root.children[1].details,
            vec![(
                "Index Cond".to_string(),
                "((a > e.a) AND (a < e.a))".to_string()
            )]
        );
        // An inner whose index holds every column read is index-only.
        let mut root = PlanNode::new("Nested Loop");
        root.children.push(rel("e"));
        root.children.push(rel("k"));
        param_index_inner(
            &mut root,
            &crate::scan_estimate::ParamScan {
                index: "k_pkey".into(),
                alias: "k".into(),
                column: "a".into(),
                index_only: true,
                read: Vec::new(),
                memoize: None,
                bitmap: None,
            },
        );
        assert_eq!(root.children[1].name, "Index Only Scan using k_pkey on k");
    }

    /// A LEFT join's ON restriction of its outer side reads no inner
    /// column, so no inner scan can take it (`join_clause_is_movable_into`):
    /// it stays the join's `Join Filter`, a literal naming the inner's
    /// column included (RP-354).
    #[test]
    fn an_outer_restriction_stays_the_join_filter() {
        assert!(mentions_alias("(e.a <> k.b)", "k"));
        assert!(!mentions_alias("(e.a > 990)", "k"));
        assert!(!mentions_alias("(e.b <> 'k.a'::text)", "k"));
        assert!(!mentions_alias("(kk.a > 990)", "k"));
        let rel = |name: &str| {
            let mut n = PlanNode::new(format!("Seq Scan on {name}"));
            n.props.push(("Relation Name".into(), name.to_string()));
            n
        };
        let joined = |filter: &str| {
            let mut root = PlanNode::new("Nested Loop Left Join");
            root.children.push(rel("e"));
            root.children.push(rel("k"));
            param_index_inner(
                &mut root,
                &crate::scan_estimate::ParamScan {
                    index: "k_pkey".into(),
                    alias: "k".into(),
                    column: "a".into(),
                    index_only: false,
                    read: Vec::new(),
                    memoize: None,
                    bitmap: None,
                },
            );
            root.details.push(("Join Filter".into(), filter.into()));
            move_param_conds(&mut root);
            root
        };
        let root = joined("((e.a < k.a) AND (e.a > 990))");
        assert_eq!(
            root.details,
            vec![("Join Filter".to_string(), "(e.a > 990)".to_string())]
        );
        assert_eq!(
            root.children[1].details,
            vec![("Index Cond".to_string(), "(a > e.a)".to_string())]
        );
        let root = joined("((e.a < k.a) AND (e.a > 990) AND (e.b <> k.b) AND (e.b = 'v1'::text))");
        assert_eq!(
            root.details,
            vec![(
                "Join Filter".to_string(),
                "((e.a > 990) AND (e.b = 'v1'::text))".to_string()
            )]
        );
        assert_eq!(
            root.children[1].details,
            vec![
                ("Index Cond".to_string(), "(a > e.a)".to_string()),
                ("Filter".to_string(), "(e.b <> b)".to_string()),
            ]
        );
    }

    /// A hash join the cost model swaps hashes the table written first:
    /// that table's uniqueness becomes the join's `Inner Unique`, as
    /// `innerrel_is_unique` checks the side the plan reads inner (RP-1030).
    #[test]
    fn a_swapped_hash_join_takes_the_left_sides_uniqueness() {
        let mut root = PlanNode::new("Hash Join");
        root.children.push(PlanNode::new("Seq Scan on k"));
        root.children
            .push(PlanNode::over("Hash", PlanNode::new("Seq Scan on e")));
        root.unique_probe = Some(("e".into(), vec!["a".into()]));
        root.outer_unique_probe = Some(("k".into(), vec!["a".into()]));
        // Resolved before the swap, as the server does.
        resolve_inner_unique(&mut root, &|table, _| table == "k");
        assert!(!root.inner_unique);
        let est = (0.0, 1.0, 1.0, 1);
        price_hash_join(&mut root, est, est, est, true);
        assert!(root.inner_unique);
        assert_eq!(root.children[1].children[0].name, "Seq Scan on k");
        // Unswapped, the right side's stays.
        let mut root = PlanNode::new("Hash Join");
        root.children.push(PlanNode::new("Seq Scan on k"));
        root.children
            .push(PlanNode::over("Hash", PlanNode::new("Seq Scan on e")));
        root.outer_unique = true;
        price_hash_join(&mut root, est, est, est, false);
        assert!(!root.inner_unique);
    }

    #[test]
    fn commute_equality_swaps_one_equality() {
        assert_eq!(
            commute_equality("(e.b = k.b)").as_deref(),
            Some("(k.b = e.b)")
        );
        assert_eq!(commute_equality("((e.a = k.a) AND (e.b = k.b))"), None);
        assert_eq!(commute_equality("e.b = k.b"), None);
    }

    /// A `Hash Cond` written inner side first is printed outer side
    /// first, as `get_switched_clauses` commutes it (RP-373).
    #[test]
    fn a_hash_cond_is_written_outer_side_first() {
        let rel = |name: &str| {
            let mut n = PlanNode::new(format!("Seq Scan on {name}"));
            n.props.push(("Relation Name".into(), name.to_string()));
            n
        };
        let mut root = PlanNode::new("Hash Join");
        root.children.push(rel("e"));
        root.children.push(PlanNode::over("Hash", rel("k")));
        attach_join_conds(&mut root, &["(k.b = e.b)".to_string()], &[]);
        assert_eq!(root.details[0].1, "(e.b = k.b)");
        let mut root = PlanNode::new("Hash Join");
        root.children.push(rel("e"));
        root.children.push(PlanNode::over("Hash", rel("k")));
        attach_join_conds(&mut root, &["(e.b = k.b)".to_string()], &[]);
        assert_eq!(root.details[0].1, "(e.b = k.b)");
    }

    /// Every clause of a multi-clause `Hash Cond` is switched outer side
    /// first on its own, as `get_switched_clauses` walks the list
    /// (RP-1062): PostgreSQL 15.19 prints `e full join e e2 on e2.a = e.a
    /// and e2.b = e.b` as `Hash Cond: ((e.a = e2.a) AND (e.b = e2.b))`. A
    /// nested loop's `Join Filter` is not switched.
    #[test]
    fn each_clause_of_a_hash_cond_is_written_outer_side_first() {
        let rel = |name: &str, alias: &str| {
            let mut n = PlanNode::new(format!("Seq Scan on {name}"));
            n.props.push(("Relation Name".into(), name.to_string()));
            n.props.push(("Alias".into(), alias.to_string()));
            n
        };
        let mut root = PlanNode::new("Hash Full Join");
        root.children.push(rel("e", "e"));
        root.children.push(PlanNode::over("Hash", rel("e", "e2")));
        let on = "((e2.a = e.a) AND (e.b = e2.b))".to_string();
        attach_join_conds(&mut root, std::slice::from_ref(&on), &[]);
        assert_eq!(root.details[0].1, "((e.a = e2.a) AND (e.b = e2.b))");
        let mut root = PlanNode::new("Nested Loop Full Join");
        root.children.push(rel("e", "e"));
        root.children.push(rel("e", "e2"));
        attach_join_conds(&mut root, std::slice::from_ref(&on), &[]);
        assert_eq!(root.details[0].1, on);
    }

    /// A LEFT join's clause whose outer key is fixed comes before its other
    /// equalities, and in a nested loop's `Join Filter` after the ON's
    /// other conjuncts, unless those cost more (RP-1495).
    /// A nested loop redrawn from its hash join under a LIMIT (RP-1375):
    /// its Join Filter's other conjuncts before its equalities, or after
    /// them where they cost more; with no order given, the ON's.
    #[test]
    fn a_limited_nested_loop_orders_its_join_filter() {
        let on = "((e.b = e2.b) AND (e.a < e2.a))".to_string();
        let split = Some(("(e.b = e2.b)".to_string(), "(e.a < e2.a)".to_string()));
        let details = |filters_first| {
            let mut root = PlanNode::new("Nested Loop");
            root.filters_first = filters_first;
            attach_join_conds(
                &mut root,
                std::slice::from_ref(&on),
                std::slice::from_ref(&split),
            );
            root.details
        };
        let line = |v: &str| vec![("Join Filter".to_string(), v.to_string())];
        assert_eq!(details(Some(true)), line("((e.a < e2.a) AND (e.b = e2.b))"));
        assert_eq!(
            details(Some(false)),
            line("((e.b = e2.b) AND (e.a < e2.a))")
        );
        assert_eq!(details(None), line("((e.b = e2.b) AND (e.a < e2.a))"));
    }

    #[test]
    fn a_fixed_clause_orders_an_outer_joins_conditions() {
        let keys = "((e.b = k.b) AND (k.a = e.a))".to_string();
        let filter = "(e.b < k.b)".to_string();
        let on = "((e.b = k.b) AND (e.b < k.b) AND (k.a = e.a))".to_string();
        let split = Some((keys.clone(), filter.clone()));
        let details = |name: &str, split: &Option<(String, String)>, filters_last| {
            let mut root = PlanNode::new(name);
            root.fixed_clause = Some(FixedClause {
                keys: vec![("e.a".into(), "k.a".into())],
                filters_last,
            });
            let cond = if split.is_some() { &on } else { &keys };
            attach_join_conds(
                &mut root,
                std::slice::from_ref(cond),
                std::slice::from_ref(split),
            );
            root.details
        };
        let line = |k: &str, v: &str| (k.to_string(), v.to_string());
        assert_eq!(
            details("Nested Loop Left Join", &None, false),
            [line("Join Filter", "((k.a = e.a) AND (e.b = k.b))")]
        );
        assert_eq!(
            details("Nested Loop Anti Join", &split, false),
            [line(
                "Join Filter",
                "((e.b < k.b) AND (k.a = e.a) AND (e.b = k.b))"
            )]
        );
        assert_eq!(
            details("Nested Loop Left Join", &split, true),
            [line(
                "Join Filter",
                "((k.a = e.a) AND (e.b = k.b) AND (e.b < k.b))"
            )]
        );
        assert_eq!(
            details("Hash Left Join", &split, false),
            [
                line("Hash Cond", "((k.a = e.a) AND (e.b = k.b))"),
                line("Join Filter", "(e.b < k.b)"),
            ]
        );
    }

    /// An ON split into its join clauses and its join filter gives a merge
    /// join its clauses as any `Merge Cond` prints them, an expression
    /// operand the Sort's projected value (RP-1240); a hash join's
    /// `Hash Cond` prints the expression itself.
    #[test]
    fn a_split_on_prints_a_merge_conds_expressions_as_projected() {
        let on = "((e.b = (e2.b || 'x'::text)) AND (e.a < e2.a))".to_string();
        let split = Some((
            "(e.b = (e2.b || 'x'::text))".to_string(),
            "(e.a < e2.a)".to_string(),
        ));
        for (name, label, cond) in [
            ("Merge Join", "Merge Cond", "(e.b = ((e2.b || 'x'::text)))"),
            ("Hash Join", "Hash Cond", "(e.b = (e2.b || 'x'::text))"),
        ] {
            let mut root = PlanNode::new(name);
            attach_join_conds(
                &mut root,
                std::slice::from_ref(&on),
                std::slice::from_ref(&split),
            );
            assert_eq!(
                root.details,
                vec![
                    (label.to_string(), cond.to_string()),
                    ("Join Filter".to_string(), "(e.a < e2.a)".to_string()),
                ]
            );
        }
    }

    #[test]
    fn a_join_name_splits_into_node_and_join_type() {
        // `ExplainNode` builds the text name from the two (RP-353).
        assert_eq!(join_type_of("Nested Loop"), Some(("Nested Loop", "Inner")));
        assert_eq!(
            join_type_of("Nested Loop Left Join"),
            Some(("Nested Loop", "Left"))
        );
        assert_eq!(join_type_of("Hash Join"), Some(("Hash Join", "Inner")));
        assert_eq!(join_type_of("Hash Full Join"), Some(("Hash Join", "Full")));
        assert_eq!(
            join_type_of("Merge Anti Join"),
            Some(("Merge Join", "Anti"))
        );
        assert_eq!(join_type_of("Hash"), None);
        assert_eq!(join_type_of("HashAggregate"), None);
        assert_eq!(join_type_of("Seq Scan"), None);
    }

    #[test]
    fn an_agg_or_modify_table_name_splits_into_its_structured_type() {
        // `ExplainNode`'s `sname`, strategy, partial mode and operation
        // (RP-1164, RP-1989).
        let t = |name: &str, node_type: &str| structured_node_type(name, node_type.into());
        assert_eq!(
            t("HashAggregate", "HashAggregate"),
            ("Aggregate".into(), Some("Hashed"), Some("Simple"), None)
        );
        assert_eq!(
            t("GroupAggregate", "GroupAggregate"),
            ("Aggregate".into(), Some("Sorted"), Some("Simple"), None)
        );
        assert_eq!(
            t("Aggregate", "Aggregate"),
            ("Aggregate".into(), Some("Plain"), Some("Simple"), None)
        );
        assert_eq!(
            t("Partial HashAggregate", "Partial HashAggregate"),
            ("Aggregate".into(), Some("Hashed"), Some("Partial"), None)
        );
        assert_eq!(
            t("Finalize Aggregate", "Finalize Aggregate"),
            ("Aggregate".into(), Some("Plain"), Some("Finalize"), None)
        );
        assert_eq!(
            t("Update on e", "Update"),
            ("ModifyTable".into(), None, None, Some("Update"))
        );
        assert_eq!(
            t("WindowAgg", "WindowAgg"),
            ("WindowAgg".into(), None, None, None)
        );
        assert_eq!(
            t("Seq Scan on e", "Seq Scan"),
            ("Seq Scan".into(), None, None, None)
        );
    }

    #[test]
    fn a_scan_names_its_relation_bare_and_its_schema_only_under_verbose() {
        // PostgreSQL 15.19 (RP-1029): `Seq Scan on t x` for a temporary
        // `t`, `Seq Scan on pg_temp.t x` under VERBOSE.
        let scan = |name: &str| {
            let mut n = PlanNode::new(name.to_string());
            n.props.push(("Relation Name".into(), "pg_temp_5.t".into()));
            n
        };
        let mut plain = scan("Seq Scan on pg_temp_5.t x");
        name_relations(&mut plain, false);
        assert_eq!(plain.name, "Seq Scan on t x");
        assert_eq!(plain.props, vec![("Relation Name".into(), "t".into())]);
        let mut bare = scan("Seq Scan on pg_temp_5.t t");
        name_relations(&mut bare, false);
        assert_eq!(bare.name, "Seq Scan on t");
        let mut verbose = scan("Seq Scan on pg_temp_5.t x");
        name_relations(&mut verbose, true);
        assert_eq!(verbose.name, "Seq Scan on pg_temp.t x");
        assert_eq!(verbose.props[1], ("Schema".into(), "pg_temp".into()));
    }

    #[test]
    fn a_computed_sort_key_is_a_resjunk_entry_under_verbose() {
        // PostgreSQL 15.19, `explain verbose select a from k order by
        // a+1 desc` (RP-966).
        let v = secantus_pgplan::ruleutils::VerboseScan {
            relation: "public.k".into(),
            plain: "k".into(),
            output: vec!["a".into()],
            refname: "k".into(),
            columns: vec!["a".into(), "b".into()],
            sort_exprs: vec![("(a + 1)".into(), "(k.a + 1)".into())],
            ..Default::default()
        };
        let mut sort = PlanNode::over("Sort", PlanNode::new("Seq Scan on k"));
        sort.details
            .push(("Sort Key".into(), "((a + 1)) DESC".into()));
        attach_verbose(&mut sort, &Some(v), None);
        assert_eq!(
            sort.details,
            [
                ("Output".to_string(), "a, ((a + 1))".to_string()),
                ("Sort Key".to_string(), "((k.a + 1)) DESC".to_string()),
            ]
        );
        assert_eq!(sort.children[0].name, "Seq Scan on public.k");
        assert_eq!(
            sort.children[0].details,
            [("Output".to_string(), "a, (a + 1)".to_string())]
        );
    }

    #[test]
    fn a_merge_join_under_a_limit_prints_every_output() {
        // PostgreSQL 15.20, `explain (verbose, costs off) select e.b from e
        // join k on e.a = k.a order by k.a limit 10 offset 2` (`e`, `k`
        // analysed, 1000 rows; RP-966): the Limit and the Merge Join return
        // the resjunk key, the Index Only Scan its index's column, the
        // sorted side what the join needs.
        use secantus_pgplan::ruleutils::{VerboseJoin, VerboseRel};
        let rel = |name: &str, cols: &[&str], needed: &[&str]| VerboseRel {
            relation: format!("public.{name}"),
            plain: name.into(),
            columns: cols.iter().map(|c| format!("{name}.{c}")).collect(),
            needed: needed.iter().map(|c| format!("{name}.{c}")).collect(),
            refname: name.into(),
            pkey: (name == "k").then(|| ("k_pkey".into(), "k.a".into())),
            ..Default::default()
        };
        let v = VerboseJoin {
            rels: [
                rel("e", &["a", "b"], &["b", "a"]),
                rel("k", &["a", "b"], &["a"]),
            ],
            output: vec!["e.b".into(), "k.a".into()],
            all_equal: true,
            sort_keys: vec!["k.a".into()],
            limit: true,
            ..Default::default()
        };
        let mut sort = PlanNode::over("Sort", PlanNode::new("Seq Scan on e"));
        sort.details.push(("Sort Key".into(), "e.a".into()));
        let mut merge = PlanNode::new("Merge Join");
        merge
            .details
            .push(("Merge Cond".into(), "(k.a = e.a)".into()));
        merge
            .children
            .push(PlanNode::new("Index Only Scan using k_pkey on k"));
        merge.children.push(sort);
        let mut limit = PlanNode::over("Limit", merge);
        attach_verbose_join(&mut limit, &Some(v));
        let out = |n: &PlanNode| n.details[0].clone();
        let o = |s: &str| ("Output".to_string(), s.to_string());
        assert_eq!(out(&limit), o("e.b, k.a"));
        let merge = &limit.children[0];
        assert_eq!(out(merge), o("e.b, k.a"));
        assert_eq!(
            merge.children[0].name,
            "Index Only Scan using k_pkey on public.k"
        );
        assert_eq!(out(&merge.children[0]), o("k.a"));
        assert_eq!(out(&merge.children[1]), o("e.b, e.a"));
        assert_eq!(merge.children[1].children[0].name, "Seq Scan on public.e");
        assert_eq!(out(&merge.children[1].children[0]), o("e.b, e.a"));
    }

    #[test]
    fn verbose_class_constant_loop_prefixes_each_scan() {
        // `select e.b from e join k on e.a = k.a where e.a = 3 and e.b <>
        // 'x'` on a private PostgreSQL 15.20 cluster (RP-966): each scan's
        // physical target list, its quals and the class's equality
        // prefixed; a scan holding no class equality is another plan.
        use secantus_pgplan::ruleutils::{VerboseJoin, VerboseRel};
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        let rel = |name: &str| VerboseRel {
            relation: format!("public.{name}"),
            plain: name.into(),
            columns: vec![format!("{name}.a"), format!("{name}.b")],
            refname: name.into(),
            pkey: (name == "k").then(|| ("k_pkey".into(), "k.a".into())),
            ..Default::default()
        };
        let mut e = rel("e");
        e.quals = vec![
            pair("(b <> 'x'::text)", "(e.b <> 'x'::text)"),
            pair("(a = 3)", "(e.a = 3)"),
        ];
        let mut k = rel("k");
        k.class_quals = vec![pair("(a = 3)", "(k.a = 3)")];
        let v = VerboseJoin {
            rels: [e, k],
            output: vec!["e.b".into()],
            all_equal: true,
            ..Default::default()
        };
        let plan = |cond: &str| {
            let mut root = PlanNode::new("Nested Loop");
            let mut seq = PlanNode::new("Seq Scan on e");
            seq.details
                .push(pair("Filter", "((b <> 'x'::text) AND (a = 3))"));
            let mut ios = PlanNode::new("Index Only Scan using k_pkey on k");
            ios.details.push(pair("Index Cond", cond));
            root.children = vec![seq, ios];
            root
        };
        let mut root = plan("(a = 3)");
        assert!(attach_verbose_class_join(&mut root, &v));
        assert_eq!(root.details, vec![pair("Output", "e.b")]);
        assert_eq!(root.children[0].name, "Seq Scan on public.e");
        assert_eq!(
            root.children[0].details,
            vec![
                pair("Output", "e.a, e.b"),
                pair("Filter", "((e.b <> 'x'::text) AND (e.a = 3))"),
            ]
        );
        assert_eq!(
            root.children[1].name,
            "Index Only Scan using k_pkey on public.k"
        );
        assert_eq!(
            root.children[1].details,
            vec![pair("Output", "k.a"), pair("Index Cond", "(k.a = 3)")]
        );
        let mut other = plan("(a = e.a)");
        let before = other.clone();
        assert!(!attach_verbose_class_join(&mut other, &v));
        assert_eq!(other.name, before.name);
        assert_eq!(other.children[0].name, before.children[0].name);
    }

    #[test]
    fn a_constant_equality_fixes_its_field() {
        let mut out = Vec::new();
        let f = bson::doc! {
            "a": 3, "b": {"$eq": 4}, "c": {"$gt": 1}, "d": null,
            "$and": [{"e": "x"}],
        };
        constant_equalities(&f, &mut out);
        assert_eq!(out, ["a", "b", "e"]);
    }
}

/// A relation scan's node name: a Seq Scan, or an Index Scan or Index Only
/// Scan over one of its indexes.
/// `EXPLAIN VERBOSE` of a plan that is one relation's scan (RP-925): the
/// relation schema-qualified, its `Output` list first, its quals
/// prefixed. Every other plan prints as without VERBOSE.
/// Each `Group Key` of the tree that is a bare column qualified by
/// `alias`, as a range table of more than one relation prints it
/// (`show_sort_group_keys`'s `useprefix`; a join removed, RP-1060).
pub(crate) fn qualify_group_keys(n: &mut PlanNode, alias: &str) {
    qualify_node_keys(n, alias);
    for c in &mut n.children {
        qualify_group_keys(c, alias);
    }
}

/// The name a scan's columns are prefixed by: its alias, else its
/// relation's (`Seq Scan on k kk`, `Index Scan using k_pkey on k`, `CTE
/// Scan on c x`). `None` for a node that is no scan of one relation.
fn scan_refname(n: &PlanNode) -> Option<String> {
    if !n.children.is_empty() && !n.name.starts_with("Subquery Scan on ") {
        return None;
    }
    let (kind, target) = n.name.split_once(" on ")?;
    if !kind.contains("Scan") {
        return None;
    }
    target.split(' ').next_back().map(str::to_string)
}

/// Each `Sort Key` and `Group Key` of the tree that is bare columns,
/// qualified by the one scan below its node, as a plan with a CTE that is
/// not inlined prints them (RP-1331): the CTE's range table entry, and its
/// body's, make the range table longer than one (`show_sort_group_keys`'s
/// `useprefix`). A node over more than one scan is a join's, whose keys
/// are qualified already.
pub(crate) fn qualify_keys_by_scan(n: &mut PlanNode) {
    fn scans(n: &PlanNode, out: &mut Vec<String>) {
        match scan_refname(n) {
            Some(name) => out.push(name),
            None => n.children.iter().for_each(|c| scans(c, out)),
        }
    }
    let mut below = Vec::new();
    n.children.iter().for_each(|c| scans(c, &mut below));
    if let [alias] = below.as_slice() {
        qualify_node_keys(n, alias);
    }
    for c in n.children.iter_mut().chain(&mut n.init_plans) {
        qualify_keys_by_scan(c);
    }
}

/// [`qualify_group_keys`] for one node.
fn qualify_node_keys(n: &mut PlanNode, alias: &str) {
    let bare = |k: &str| {
        !k.is_empty()
            && k.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '"')
    };
    for (label, value) in &mut n.details {
        if label == "Group Key" {
            if value.split(", ").all(bare) {
                *value = value
                    .split(", ")
                    .map(|k| format!("{alias}.{k}"))
                    .collect::<Vec<_>>()
                    .join(", ");
            }
        } else if label == "Sort Key" {
            // The Sort above the aggregate (RP-1108): each key's column,
            // its direction after it.
            let column = |k: &str| k.split(' ').next().unwrap_or(k).to_string();
            if value.split(", ").all(|k| bare(&column(k))) {
                *value = value
                    .split(", ")
                    .map(|k| format!("{alias}.{k}"))
                    .collect::<Vec<_>>()
                    .join(", ");
            }
        }
    }
}

/// The name a scan of the plan is known by (`set_rtable_names`): its
/// alias, else its relation's bare name, else the last word of its
/// target (`CTE Scan on c`, `Subquery Scan on s`, `Function Scan on f`).
/// `None` for a node that scans no range table entry: a join, a Bitmap
/// Index Scan (which names its index), a Result.
fn rtable_refname(n: &PlanNode) -> Option<String> {
    let (kind, target) = n.name.split_once(" on ")?;
    if !kind.contains("Scan") || kind.starts_with("Bitmap Index Scan") {
        return None;
    }
    let prop = |key: &str| {
        n.props
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    };
    prop("Alias")
        .or_else(|| prop("Relation Name").map(|r| secantus_pgplan::schemas::split_key(&r).1))
        .or_else(|| target.split(' ').next_back().map(str::to_string))
}

/// Number the relations of the query's own plan `tree` in the order
/// `set_plan_references` flattens its range table, which
/// `select_rtable_names_for_explain` names (RP-1749): the query's own
/// entries first -- among them each UNION ALL arm `pull_up_simple_union_all`
/// pulled up, in arm order -- and then, as the plan is walked, each
/// subquery planned on its own (`set_subqueryscan_references`): a Subquery
/// Scan's, and an arm that is not one relation's scan
/// (`is_safe_append_member`, `is_simple_subquery`: a join, an aggregate, a
/// sort, a limit), drawn without its trivial Subquery Scan. A name taken is
/// tried with `_1`, `_2`, ... (`set_rtable_names`), so the second arm's `e`
/// of `select a from e union all select a from e` is `e e_1`, and a join
/// arm's `e` beside a later scan arm's is `e_1`.
///
/// The subplans (CTEs, InitPlans) are named after all of these
/// ([`number_cte_relations`], [`number_subplan_relations`]).
pub(crate) fn number_query_relations(tree: &mut PlanNode) {
    #[derive(Default)]
    struct Names {
        used: Vec<String>,
        counters: std::collections::HashMap<String, usize>,
    }
    // One arm `pull_up_simple_union_all` pulls up: a relation's scan (with
    // its bitmap index scans), a Subquery Scan of a view not pulled up, a
    // FROM-less Result, or a UNION ALL within, whose arms it flattens into
    // the same Append (`pull_up_union_leaf_queries`).
    fn pulled_up(n: &PlanNode) -> bool {
        if n.name.starts_with("Subquery Scan") || n.name == "Append" {
            return true;
        }
        (n.name.contains(" Scan") || n.name.starts_with("Bitmap") || n.name == "Result")
            && n.children
                .iter()
                .filter(|c| c.subplan_name.is_none())
                .all(pulled_up)
    }
    // The children of `n` that are this query level's (`true`), and the
    // roots of the subqueries planned on their own (`false`), in plan order.
    fn level_children(n: &PlanNode) -> Vec<(usize, bool)> {
        let subquery_scan = n.name.starts_with("Subquery Scan");
        let append = n.name == "Append";
        n.children
            .iter()
            .enumerate()
            .filter(|(_, c)| c.subplan_name.is_none())
            .map(|(i, c)| (i, !subquery_scan && (!append || pulled_up(c))))
            .collect()
    }
    // Name this level's scans, requalifying each renamed scan's own
    // columns; a subquery's level (`own == false`) requalifies its whole
    // level, whose joins and keys read those scans.
    fn name_level(n: &mut PlanNode, names: &mut Names, renamed: &mut Vec<(String, String)>) {
        if let Some(old) = rtable_refname(n) {
            if names.used.contains(&old) {
                let counter = names.counters.entry(old.clone()).or_insert(0);
                let new = loop {
                    *counter += 1;
                    let candidate = format!("{old}_{counter}");
                    if !names.used.contains(&candidate) {
                        break candidate;
                    }
                };
                rename_scan(n, &old, &new);
                for (_, value) in &mut n.details {
                    *value = requalified(value, &old, &new);
                }
                renamed.push((old, new.clone()));
                names.used.push(new);
            } else {
                names.used.push(old);
            }
        }
        for (i, same) in level_children(n) {
            if same {
                name_level(&mut n.children[i], names, renamed);
            }
        }
    }
    fn requalify_level(n: &mut PlanNode, renamed: &[(String, String)]) {
        for (_, value) in &mut n.details {
            for (old, new) in renamed {
                *value = requalified(value, old, new);
            }
        }
        for (i, same) in level_children(n) {
            if same {
                requalify_level(&mut n.children[i], renamed);
            }
        }
    }
    fn subqueries(n: &mut PlanNode, names: &mut Names) {
        for (i, same) in level_children(n) {
            if same {
                subqueries(&mut n.children[i], names);
            } else {
                number(&mut n.children[i], false, names);
            }
        }
    }
    fn number(n: &mut PlanNode, top: bool, names: &mut Names) {
        let mut renamed = Vec::new();
        name_level(n, names, &mut renamed);
        if !top && !renamed.is_empty() {
            requalify_level(n, &renamed);
        }
        subqueries(n, names);
    }
    number(tree, true, &mut Names::default());
}

/// Number each relation of the CTEs' plans `ctes` after the query's own
/// in `tree` (RP-1737), as `select_rtable_names_for_explain` names the
/// final range table: `set_plan_references` flattens the top query's
/// entries first and then each subplan's in `glob->subplans` order, the
/// CTEs' first among them (`SS_process_ctes` plans them before any
/// sublink), so a CTE body's `k` beside the query's is `k_1`. A subplan
/// planned inside a CTE's (a WITH within it, its sublinks) is appended
/// before that CTE's own, so it is named first. A name taken is tried
/// with `_1`, `_2`, ... from that name's own counter (`set_rtable_names`),
/// and every qualified column of a renamed scan in its own plan follows
/// it.
///
/// Only the top query's scans are counted before the CTEs: a sublink's
/// InitPlan or SubPlan of the query is a later subplan, numbered after
/// them.
pub(crate) fn number_cte_relations(tree: &PlanNode, ctes: &mut [PlanNode]) {
    number_subplan_relations(tree, &[], ctes);
}

/// Number each relation of the subplans `plans` after the query's own in
/// How many InitPlans `node` holds at any depth, itself not counted.
pub(crate) fn init_plans_within(node: &PlanNode) -> usize {
    node.init_plans
        .iter()
        .chain(&node.children)
        .map(|n| usize::from(n.subplan_name.is_some()) + init_plans_within(n))
        .sum()
}

/// `text` with each Param `$n` mapped through `f`, outside a quoted
/// literal and not inside a name (`a$1`).
fn renumber_params(text: &str, f: &dyn Fn(usize) -> usize) -> String {
    let b = text.as_bytes();
    let (mut out, mut i, mut quoted) = (String::with_capacity(text.len()), 0, false);
    while i < b.len() {
        let c = b[i];
        if c == b'\'' {
            quoted = !quoted;
        }
        let named =
            i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_' || b[i - 1] == b'$');
        if c == b'$' && !quoted && !named && b.get(i + 1).is_some_and(u8::is_ascii_digit) {
            let end = (i + 1..b.len())
                .find(|&j| !b[j].is_ascii_digit())
                .unwrap_or(b.len());
            match text[i + 1..end].parse::<usize>() {
                Ok(n) => out.push_str(&format!("${}", f(n))),
                Err(_) => out.push_str(&text[i..end]),
            }
            i = end;
            continue;
        }
        let ch = text[i..].chars().next().expect("a char");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Every subplan number printed in `node` and below mapped through `plan`
/// and every Param through `param`, zero-based: `InitPlan k (returns
/// $n)`, `SubPlan k` and each `$n` (RP-2073). A min/max aggregate's own
/// InitPlans inside a select-list InitPlan are planned before it
/// (`build_minmax_path` runs in the subquery's planning), so it and
/// everything numbered after it move up by their count; its Params move
/// the later Params even where the plain Aggregate won.
pub(crate) fn renumber_subplans(
    node: &mut PlanNode,
    plan: &dyn Fn(usize) -> usize,
    param: &dyn Fn(usize) -> usize,
) {
    if let Some(name) = node.subplan_name.as_mut() {
        for kind in ["InitPlan ", "SubPlan "] {
            if let Some(rest) = name.strip_prefix(kind) {
                let end = rest
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(rest.len());
                if let Some(k) = rest[..end].parse::<usize>().ok().filter(|k| *k > 0) {
                    let tail = renumber_params(&rest[end..], param);
                    *name = format!("{kind}{}{tail}", plan(k - 1) + 1);
                }
                break;
            }
        }
    }
    let f = param;
    for (_, v) in node.details.iter_mut().chain(node.props.iter_mut()) {
        *v = renumber_params(v, f);
    }
    for v in node
        .index_predicate
        .iter_mut()
        .chain(node.index_implied.iter_mut())
    {
        *v = renumber_params(v, f);
    }
    node.name = renumber_params(&node.name, f);
    for n in node.init_plans.iter_mut().chain(node.children.iter_mut()) {
        renumber_subplans(n, plan, param);
    }
}

/// `tree` and every one of the subplans `earlier`, named already
/// ([`number_cte_relations`]): a select list's InitPlans after the CTEs'
/// (RP-1743), so a subquery's `e` beside the query's is `e_1`.
pub(crate) fn number_subplan_relations(
    tree: &PlanNode,
    earlier: &[PlanNode],
    plans: &mut [PlanNode],
) {
    struct Names {
        used: Vec<String>,
        counters: std::collections::HashMap<String, usize>,
    }
    fn query_names(n: &PlanNode, out: &mut Vec<String>) {
        if let Some(name) = rtable_refname(n) {
            out.push(name);
        }
        for c in &n.children {
            if c.subplan_name.is_none() {
                query_names(c, out);
            }
        }
    }
    // Name one subplan: each subplan inside it first, then its own scans.
    fn number_subplan(n: &mut PlanNode, names: &mut Names) {
        fn nested(n: &mut PlanNode, names: &mut Names) {
            for p in &mut n.init_plans {
                number_subplan(p, names);
            }
            for c in &mut n.children {
                if c.subplan_name.is_some() {
                    number_subplan(c, names);
                } else {
                    nested(c, names);
                }
            }
        }
        fn rename(n: &mut PlanNode, names: &mut Names, renamed: &mut Vec<(String, String)>) {
            if let Some(old) = rtable_refname(n) {
                if names.used.contains(&old) {
                    let counter = names.counters.entry(old.clone()).or_insert(0);
                    let new = loop {
                        *counter += 1;
                        let candidate = format!("{old}_{counter}");
                        if !names.used.contains(&candidate) {
                            break candidate;
                        }
                    };
                    rename_scan(n, &old, &new);
                    renamed.push((old, new.clone()));
                    names.used.push(new);
                } else {
                    names.used.push(old);
                }
            }
            for c in &mut n.children {
                if c.subplan_name.is_none() {
                    rename(c, names, renamed);
                }
            }
        }
        fn requalify(n: &mut PlanNode, renamed: &[(String, String)]) {
            for (_, value) in &mut n.details {
                for (old, new) in renamed {
                    *value = requalified(value, old, new);
                }
            }
            for c in &mut n.children {
                if c.subplan_name.is_none() {
                    requalify(c, renamed);
                }
            }
        }
        nested(n, names);
        let mut renamed = Vec::new();
        rename(n, names, &mut renamed);
        if !renamed.is_empty() {
            requalify(n, &renamed);
        }
    }
    let mut names = Names {
        used: Vec::new(),
        counters: std::collections::HashMap::new(),
    };
    query_names(tree, &mut names.used);
    fn every_name(n: &PlanNode, out: &mut Vec<String>) {
        if let Some(name) = rtable_refname(n) {
            out.push(name);
        }
        for c in n.children.iter().chain(&n.init_plans) {
            every_name(c, out);
        }
    }
    for p in earlier {
        every_name(p, &mut names.used);
    }
    for plan in plans {
        number_subplan(plan, &mut names);
    }
}

/// Show the scan `n`, known as `old`, as `new`: `Seq Scan on k` gains the
/// alias; `Seq Scan on k x` (and `Subquery Scan on s`, whose word is its
/// alias) changes its last word; `CTE Scan on c`, whose word is the CTE's
/// name, gains one.
fn rename_scan(n: &mut PlanNode, old: &str, new: &str) {
    let relation = n
        .props
        .iter()
        .find(|(k, _)| k == "Relation Name")
        .map(|(_, v)| v.clone());
    let last = n.name.rsplit_once(' ').map(|(_, w)| w.to_string());
    let has_alias_word = last.as_deref() == Some(old)
        && relation
            .as_deref()
            .is_none_or(|r| r != old && secantus_pgplan::schemas::split_key(r).1 != old)
        && !n.props.iter().any(|(k, v)| k == "CTE Name" && v == old);
    if has_alias_word {
        let keep = n.name.len() - old.len();
        n.name = format!("{}{new}", &n.name[..keep]);
    } else {
        n.name = format!("{} {new}", n.name);
    }
    match n.props.iter().position(|(k, _)| k == "Alias") {
        Some(i) => n.props[i].1 = new.to_string(),
        None => n.props.push(("Alias".into(), new.to_string())),
    }
}

/// `text` with each column qualified by `old` (`old.x`) qualified by
/// `new` instead: an `old.` that starts an identifier, outside a quoted
/// literal or identifier.
fn requalified(text: &str, old: &str, new: &str) -> String {
    let prefix = format!("{old}.");
    let mut out = String::with_capacity(text.len());
    let mut quote: Option<char> = None;
    let mut prev: Option<char> = None;
    let mut rest = text;
    while let Some(ch) = rest.chars().next() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                }
            }
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None => {
                let starts_word =
                    prev.is_none_or(|p| !(p.is_alphanumeric() || p == '_' || p == '.' || p == '$'));
                if starts_word && rest.starts_with(&prefix) {
                    out.push_str(new);
                    out.push('.');
                    rest = &rest[prefix.len()..];
                    prev = Some('.');
                    continue;
                }
            }
        }
        out.push(ch);
        prev = Some(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

/// `order_keys`, where given, is every ORDER BY key as an unreduced Sort
/// Key would list it: a key a WHERE constant fixes is no Sort Key, but is
/// still a resjunk entry of each target list (RP-1348).
pub(crate) fn attach_verbose(
    root: &mut PlanNode,
    scan: &Option<secantus_pgplan::ruleutils::VerboseScan>,
    order_keys: Option<&[String]>,
) {
    let Some(v) = scan else {
        return;
    };
    // The Sorts and Limits above the scan print its targetlist too, with
    // each ORDER BY column the select list lacks (a resjunk entry), and
    // their keys qualified (`show_plan_tlist`, `show_sort_keys` under
    // VERBOSE; RP-966).
    let plain = format!(" on {}", v.plain);
    fn upper(n: &PlanNode) -> bool {
        matches!(n.name.as_str(), "Sort" | "Limit") && n.children.len() == 1
    }
    // A computed key is a resjunk entry the scan computes, which the nodes
    // above it reference: they print it parenthesised, and the Sort Key
    // its qualified text so (RP-966).
    // With a join removed (RP-1060) the plain plan's keys are already
    // qualified: a computed one is its qualified text.
    let computed = |key: &str| {
        v.sort_exprs.iter().find_map(|(u, q)| {
            let wrapped = format!("({})", if v.prefixed { q } else { u });
            (key == wrapped
                || key
                    .strip_prefix(&wrapped)
                    .is_some_and(|r| r.starts_with(' ')))
            .then_some((u, q, wrapped.len()))
        })
    };
    // A key over a COLLATE or a relabelling cast (RP-1971): its plain
    // text, then its direction.
    let relabel = |key: &str| {
        v.sort_relabels.iter().find(|r| {
            key == r.plain
                || key
                    .strip_prefix(r.plain.as_str())
                    .is_some_and(|rest| rest.starts_with(' '))
        })
    };
    if v.prefixed && !v.sort_relabels.is_empty() {
        return;
    }
    let own = format!("{}.", v.refname);
    let mut texts: Vec<String> = Vec::new();
    let mut n: &PlanNode = root;
    while upper(n) {
        if let Some((_, text)) = n.details.iter().find(|(k, _)| k == "Sort Key") {
            texts.extend(text.split(", ").map(str::to_string));
        }
        n = &n.children[0];
    }
    if let Some(all) = order_keys {
        texts = all.to_vec();
    }
    let mut keys: Vec<String> = Vec::new();
    let mut relabels: Vec<&secantus_pgplan::ruleutils::SortRelabel> = Vec::new();
    for key in &texts {
        if let Some(r) = relabel(key) {
            relabels.push(r);
            continue;
        }
        if let Some((u, _, _)) = computed(key) {
            keys.push(u.clone());
            continue;
        }
        let col = key.split_once(' ').map_or(key.as_str(), |(c, _)| c);
        let col = if v.prefixed {
            match col.strip_prefix(&own) {
                Some(c) => c,
                None => return,
            }
        } else {
            col
        };
        if !v.columns.iter().any(|c| c == col) {
            return;
        }
        keys.push(col.to_string());
    }
    // A dropped pseudoconstant key is a resjunk entry still, in its ORDER
    // BY place among the others (RP-2061).
    if !v.junk_keys.is_empty() {
        for (u, _) in &v.junk_keys {
            if !keys.contains(u) {
                keys.push(u.clone());
            }
        }
        let place = |k: &String| {
            v.order_entries
                .iter()
                .position(|e| e == k)
                .unwrap_or(usize::MAX)
        };
        keys.sort_by_key(place);
    }
    if !is_scan_name(&n.name)
        || !(n.children.is_empty() || over_one_bitmap_index(n))
        || !n.name.ends_with(&plain)
    {
        return;
    }
    // Each entry unqualified, and as it prints: prefixed when the range
    // table holds more than the scan's relation.
    let shown = |unqualified: &str, prefixed: &str| {
        if v.prefixed {
            prefixed.to_string()
        } else {
            unqualified.to_string()
        }
    };
    let mut output: Vec<(String, String)> = v
        .output
        .iter()
        .zip(
            v.output_prefixed
                .iter()
                .chain(std::iter::repeat(&String::new())),
        )
        .map(|(u, p)| (u.clone(), shown(u, p)))
        .collect();
    for col in keys {
        if !output.iter().any(|(u, _)| *u == col) {
            let printed = match v.sort_exprs.iter().find(|(u, _)| *u == col) {
                Some((_, q)) => shown(&col, q),
                None => shown(&col, &format!("{own}{col}")),
            };
            output.push((col, printed));
        }
    }
    // A node above the scan references each entry the scan computed, and
    // prints it parenthesised; a Const it keeps as itself
    // (`set_dummy_tlist_references`, RP-2071).
    let mut above: Vec<String> = output
        .iter()
        .enumerate()
        .map(|(i, (u, p))| {
            let junk_const = v.junk_keys.iter().any(|(k, c)| k == u && *c);
            if v.columns.contains(u) || v.constants.get(i).copied().unwrap_or(false) || junk_const {
                p.clone()
            } else {
                format!("({p})")
            }
        })
        .collect();
    let mut output: Vec<String> = output.into_iter().map(|(_, p)| p).collect();
    // A relabelled key is an entry of its own, even beside its column.
    for r in &relabels {
        output.push(r.scan.clone());
        above.push(r.above.clone());
    }
    let mut root = root;
    while upper(root) {
        if let Some(d) = root.details.iter_mut().find(|(k, _)| k == "Sort Key") {
            d.1 =
                d.1.split(", ")
                    .map(|key| match (relabel(key), computed(key)) {
                        (Some(r), _) => format!("{}{}", r.sorted, &key[r.plain.len()..]),
                        (None, Some((_, q, len))) => format!("({q}){}", &key[len..]),
                        (None, None) if v.prefixed => key.to_string(),
                        (None, None) => format!("{}.{key}", v.refname),
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
        }
        root.details.insert(0, ("Output".into(), above.join(", ")));
        root = &mut root.children[0];
    }
    let Some(head) = root.name.strip_suffix(&plain) else {
        return;
    };
    root.name = format!("{head} on {}", v.relation);
    prefix_quals(root, &v.quals);
    for index_scan in &mut root.children {
        prefix_quals(index_scan, &v.quals);
    }
    root.details.insert(0, ("Output".into(), output.join(", ")));
    // `ExplainNode` prints a Function Scan's call after its target list
    // (RP-2064).
    if let Some(call) = &v.function_call {
        root.details
            .insert(1, ("Function Call".into(), call.clone()));
    }
}

/// A Bitmap Heap Scan over a single Bitmap Index Scan. Under VERBOSE the
/// heap scan prints its target list and its quals prefixed, and the
/// index scan, which returns no tuples, its Index Cond prefixed
/// (`show_scan_qual`). A BitmapAnd's or BitmapOr's arm is an arm of a
/// conjunct, which is not one of the quals [`prefix_quals`] knows.
fn over_one_bitmap_index(n: &PlanNode) -> bool {
    n.name.starts_with("Bitmap Heap Scan on ")
        && matches!(n.children.as_slice(), [index]
            if index.name.starts_with("Bitmap Index Scan on ") && index.children.is_empty())
}

/// `EXPLAIN VERBOSE` of an aggregate over one relation (RP-1152): the
/// Sorts and Limits above the Agg print its target list, each entry it
/// computes parenthesised, and their keys prefixed; the Agg prints its
/// target list and its Group Key prefixed; the scan names its relation
/// schema-qualified and prints its target list -- the physical one
/// (`use_physical_tlist`; an index-only scan's is the index's columns)
/// unless a grouping key is an expression -- and its quals prefixed.
/// Any other plan prints as without VERBOSE. `index_columns` names an
/// index's key columns.
pub(crate) fn attach_verbose_agg(
    root: &mut PlanNode,
    agg: &Option<secantus_pgplan::ruleutils::VerboseAgg>,
    index_columns: &dyn Fn(&str) -> Vec<String>,
) {
    let Some(v) = agg else {
        return;
    };
    fn upper(n: &PlanNode) -> bool {
        matches!(n.name.as_str(), "Sort" | "Limit") && n.children.len() == 1
    }
    // Each Sort Key above the Agg names one of its entries, as a node
    // above prints it; its direction after it.
    let mut sort_keys: Vec<Option<String>> = Vec::new();
    let mut n: &PlanNode = root;
    while upper(n) {
        match n.details.iter().find(|(k, _)| k == "Sort Key") {
            Some((_, value)) => {
                let mut keys = Vec::new();
                for key in value.split(", ") {
                    let found = v.entries.iter().find_map(|e| {
                        let plain = e.above(false);
                        (key == plain
                            || key.strip_prefix(&plain).is_some_and(|r| r.starts_with(' ')))
                        .then(|| format!("{}{}", e.above(true), &key[plain.len()..]))
                    });
                    let Some(found) = found else {
                        return;
                    };
                    keys.push(found);
                }
                sort_keys.push(Some(keys.join(", ")));
            }
            None => sort_keys.push(None),
        }
        n = &n.children[0];
    }
    if !matches!(
        n.name.as_str(),
        "Aggregate" | "HashAggregate" | "GroupAggregate"
    ) || n.children.len() != 1
    {
        return;
    }
    if n.name == "GroupAggregate" && n.children[0].name == "Sort" {
        let above: Vec<String> = v.entries.iter().map(|e| e.above(false)).collect();
        let mut node = root;
        let mut keys = sort_keys.into_iter();
        while upper(node) {
            if let Some(Some(k)) = keys.next() {
                if let Some(d) = node.details.iter_mut().find(|(k, _)| k == "Sort Key") {
                    d.1 = k;
                }
            }
            node.details.insert(0, ("Output".into(), above.join(", ")));
            node = &mut node.children[0];
        }
        attach_verbose_sorted_agg(node, v);
        return;
    }
    // The plain plan's Group Key is the keys unqualified, in the order
    // `preprocess_groupclause` leaves them, or there is none to print.
    let group_key = match n.details.iter().find(|(k, _)| k == "Group Key") {
        Some((_, value)) => match reword_keys(value, &v.group_keys, false, true) {
            Some(k) => Some(k),
            None => return,
        },
        None if v.group_keys.is_empty() => None,
        None => return,
    };
    let scan = &n.children[0];
    let plain = format!(" on {}", v.scan.plain);
    let bitmap = over_one_bitmap_index(scan);
    if !is_scan_name(&scan.name)
        || !(scan.children.is_empty() || bitmap)
        || !scan.name.ends_with(&plain)
    {
        return;
    }
    // A bitmap scan whose path target is empty keeps it so
    // (`use_physical_tlist`), which lets the executor skip heap fetches:
    // it prints no Output.
    let empty_target = match (&v.scan_output, &v.group_input) {
        (None, Some(input)) => bitmap && input.is_empty(),
        (None, None) if bitmap => return,
        _ => false,
    };
    let scan_output = match &v.scan_output {
        Some(out) => out.clone(),
        None => match scan
            .name
            .strip_prefix("Index Only Scan using ")
            .or_else(|| scan.name.strip_prefix("Index Only Scan Backward using "))
        {
            Some(rest) => {
                let Some((index, _)) = rest.split_once(" on ") else {
                    return;
                };
                let columns = index_columns(index);
                if columns.is_empty() || columns.iter().any(|c| !v.scan.columns.contains(c)) {
                    return;
                }
                columns
            }
            None => v.scan.columns.clone(),
        },
    };
    let above: Vec<String> = v.entries.iter().map(|e| e.above(false)).collect();
    let at_agg: Vec<String> = v
        .entries
        .iter()
        .map(secantus_pgplan::ruleutils::AggEntry::at_agg)
        .collect();
    let mut node = root;
    let mut keys = sort_keys.into_iter();
    while upper(node) {
        if let Some(Some(k)) = keys.next() {
            if let Some(d) = node.details.iter_mut().find(|(k, _)| k == "Sort Key") {
                d.1 = k;
            }
        }
        node.details.insert(0, ("Output".into(), above.join(", ")));
        node = &mut node.children[0];
    }
    if let (Some(d), Some(k)) = (
        node.details.iter_mut().find(|(k, _)| k == "Group Key"),
        group_key,
    ) {
        d.1 = k;
    }
    node.details.insert(0, ("Output".into(), at_agg.join(", ")));
    let scan = &mut node.children[0];
    let Some(head) = scan.name.strip_suffix(&plain) else {
        return;
    };
    scan.name = format!("{head} on {}", v.scan.relation);
    prefix_quals(scan, &v.scan.quals);
    for index_scan in &mut scan.children {
        prefix_quals(index_scan, &v.scan.quals);
    }
    if !empty_target {
        scan.details
            .insert(0, ("Output".into(), scan_output.join(", ")));
    }
    // A Function Scan's call follows its target list (RP-2064).
    if let Some(call) = &v.scan.function_call {
        scan.details.insert(
            usize::from(!empty_target),
            ("Function Call".into(), call.clone()),
        );
    }
}

/// A key list read key by key from its start, each key the plain form of
/// one of `forms` (`(plain, verbose)`), with a direction after it where
/// `directions`: the list in the verbose forms, or `None` where some key
/// is none of them or `every` and the keys are not each form once.
fn reword_keys(
    value: &str,
    forms: &[(String, String)],
    directions: bool,
    every: bool,
) -> Option<String> {
    let mut rest = value;
    let mut out: Vec<String> = Vec::new();
    let mut used: Vec<usize> = Vec::new();
    while !rest.is_empty() {
        let (i, (plain, verbose)) = forms
            .iter()
            .enumerate()
            .filter(|(_, (plain, _))| rest.starts_with(plain.as_str()))
            .max_by_key(|(_, (plain, _))| plain.len())?;
        used.push(i);
        rest = &rest[plain.len()..];
        // A Sort's key names a collation not its type's before its
        // direction (`show_sortorder_options`, RP-1820).
        let mut collation = "";
        if directions {
            if let Some(after) = rest.strip_prefix(" COLLATE ") {
                let name = after.find([',', ' ']).map_or(after, |at| &after[..at]);
                collation = &rest[.." COLLATE ".len() + name.len()];
                rest = &rest[collation.len()..];
            }
        }
        let mut direction = "";
        if directions {
            for d in [" DESC NULLS LAST", " NULLS FIRST", " NULLS LAST", " DESC"] {
                if rest.starts_with(d) {
                    direction = d;
                    break;
                }
            }
            rest = &rest[direction.len()..];
        }
        out.push(format!("{verbose}{collation}{direction}"));
        if rest.is_empty() {
            break;
        }
        rest = rest.strip_prefix(", ")?;
    }
    if every {
        used.sort_unstable();
        if used != (0..forms.len()).collect::<Vec<_>>() {
            return None;
        }
    }
    Some(out.join(", "))
}

/// [`attach_verbose_agg`] for a GroupAggregate over a Sort over the
/// relation's scan (RP-1162). Both nodes read each grouping expression
/// from the scan's output, so its keys print it parenthesised, prefixed;
/// the Sort returns the group input target (`make_group_input_target`),
/// a computed key parenthesised, and the scan below it computes that
/// target alone (`CP_SMALL_TLIST`), its relation schema-qualified. Left as
/// it is where a key does not parse as one of the grouping keys.
fn attach_verbose_sorted_agg(agg: &mut PlanNode, v: &secantus_pgplan::ruleutils::VerboseAgg) {
    use secantus_pgplan::ruleutils::AggEntryKind;
    let Some(input) = &v.group_input else {
        return;
    };
    let is_expr = |u: &str| {
        v.entries
            .iter()
            .any(|e| e.unqualified == u && matches!(e.kind, AggEntryKind::GroupRef))
    };
    // Each key as the plain plan prints it and as VERBOSE does.
    let forms: Vec<(String, String)> = v
        .group_keys
        .iter()
        .map(|(u, p)| {
            if is_expr(u) {
                (format!("({u})"), format!("({p})"))
            } else {
                (u.clone(), p.clone())
            }
        })
        .collect();
    let reword = |value: &str, directions: bool| reword_keys(value, &forms, directions, true);
    let group_key = agg
        .details
        .iter()
        .find(|(k, _)| k == "Group Key")
        .and_then(|(_, value)| reword(value, false));
    let sort = &agg.children[0];
    // The Sort omits a key a WHERE constant fixes (RP-1165): its keys are
    // grouping keys, not each of them.
    let sort_key = sort
        .details
        .iter()
        .find(|(k, _)| k == "Sort Key")
        .and_then(|(_, value)| reword_keys(value, &forms, true, false));
    let plain = format!(" on {}", v.scan.plain);
    let (Some(group_key), Some(sort_key)) = (group_key, sort_key) else {
        return;
    };
    if sort.children.len() != 1 {
        return;
    }
    let scan = &sort.children[0];
    if !is_scan_name(&scan.name)
        || scan.name.starts_with("Index Only Scan")
        || !scan.children.is_empty()
        || !scan.name.ends_with(&plain)
    {
        return;
    }
    let at_agg: Vec<String> = v
        .entries
        .iter()
        .map(secantus_pgplan::ruleutils::AggEntry::at_agg)
        .collect();
    let sort_output: Vec<String> = input
        .iter()
        .map(|c| {
            if is_expr(c) {
                format!("({c})")
            } else {
                c.clone()
            }
        })
        .collect();
    if let Some(d) = agg.details.iter_mut().find(|(k, _)| k == "Group Key") {
        d.1 = group_key;
    }
    agg.details.insert(0, ("Output".into(), at_agg.join(", ")));
    let sort = &mut agg.children[0];
    if let Some(d) = sort.details.iter_mut().find(|(k, _)| k == "Sort Key") {
        d.1 = sort_key;
    }
    sort.details
        .insert(0, ("Output".into(), sort_output.join(", ")));
    let scan = &mut sort.children[0];
    let Some(head) = scan.name.strip_suffix(&plain) else {
        return;
    };
    scan.name = format!("{head} on {}", v.scan.relation);
    prefix_quals(scan, &v.scan.quals);
    scan.details.insert(0, ("Output".into(), input.join(", ")));
}

/// A scan's quals as VERBOSE prints them: each conjunct the plain plan
/// printed replaced by its prefixed form.
fn prefix_quals(scan: &mut PlanNode, quals: &[(String, String)]) {
    for (label, value) in &mut scan.details {
        if matches!(label.as_str(), "Filter" | "Index Cond" | "Recheck Cond") {
            for (bare, qualified) in quals {
                if *value == *bare {
                    value.clone_from(qualified);
                } else {
                    *value = value.replace(&format!("{bare} AND "), &format!("{qualified} AND "));
                    *value = value.replace(&format!(" AND {bare}"), &format!(" AND {qualified}"));
                }
            }
        }
    }
}

/// `EXPLAIN VERBOSE` of a two-relation hash join (RP-966): every node
/// prints its target list, prefixed, and each scan names its relation
/// schema-qualified. The outer scan returns its physical target list
/// (`use_physical_tlist`); the Hash and the scan under it only the
/// columns the join needs (`CP_SMALL_TLIST`). Any other plan prints as
/// without VERBOSE.
pub(crate) fn attach_verbose_join(
    root: &mut PlanNode,
    join: &Option<secantus_pgplan::ruleutils::VerboseJoin>,
) {
    let Some(v) = join else {
        return;
    };
    // A LIMIT's `Limit` and an ORDER BY's `Sort` above the join return
    // the join's target list, the ORDER BY's resjunk keys included, and
    // the Sort prints its keys prefixed (`show_plan_tlist`,
    // `show_sort_keys`; RP-966). A Merge Join may deliver the order
    // itself, with no Sort.
    let mut above = 0;
    let mut n: &PlanNode = root;
    if v.limit {
        if n.name != "Limit" || n.children.len() != 1 || !n.details.is_empty() {
            return;
        }
        n = &n.children[0];
        above += 1;
    }
    if n.name == "Sort" {
        let keys = v.sort_keys.join(", ");
        if v.sort_keys.is_empty()
            || n.children.len() != 1
            || n.details.len() != 1
            || n.details[0] != ("Sort Key".to_string(), keys)
        {
            return;
        }
        above += 1;
    } else if !v.sort_keys.is_empty() && !n.name.starts_with("Merge ") {
        return;
    }
    let mut join_node: &mut PlanNode = root;
    for _ in 0..above {
        join_node = &mut join_node.children[0];
    }
    if v.right && !join_node.name.starts_with("Nested Loop") {
        return;
    }
    attach_verbose_join_node(join_node, v);
    if join_node.details.first().map(|(k, _)| k.as_str()) != Some("Output") {
        return;
    }
    let mut n: &mut PlanNode = root;
    for _ in 0..above {
        n.details.insert(0, ("Output".into(), v.output.join(", ")));
        n = &mut n.children[0];
    }
}

fn attach_verbose_join_node(root: &mut PlanNode, v: &secantus_pgplan::ruleutils::VerboseJoin) {
    if attach_verbose_class_join(root, v) {
        return;
    }
    if root.name.starts_with("Merge ") {
        attach_verbose_merge_join(root, v);
        return;
    }
    // A WHERE comparing the two relations is the join's `Join Filter`,
    // already prefixed; its plan must print exactly that.
    let join_filters = root
        .details
        .iter()
        .filter(|(k, _)| k == "Join Filter")
        .count();
    // A nested loop into a parameterised index scan has moved it into
    // that scan's `Filter` (RP-966).
    // A Materialize loop evaluates it in its one `Join Filter`, the ON's
    // conjuncts first.
    let moved = root.name.starts_with("Nested Loop")
        && (join_filters == 0
            || join_filters == 1
                && root.children.len() == 2
                && root.children[1].name == "Materialize");
    if v.join_filter && !moved && (join_filters != 1 || !root.name.starts_with("Hash ")) {
        return;
    }
    if root.name.starts_with("Nested Loop") {
        // An ON over an expression prints as the Materialize loop's
        // `Join Filter`, already prefixed; an index scan cannot serve it.
        if v.expr_on && !(root.children.len() == 2 && root.children[1].name == "Materialize") {
            return;
        }
        attach_verbose_nested_loop(root, v);
        return;
    }
    if !(v.all_equal || v.on_filter)
        || join_filters != usize::from(v.join_filter || v.on_filter)
        || !root.name.starts_with("Hash ")
        || join_type_of(&root.name).is_none()
    {
        return;
    }
    let [outer, hash] = root.children.as_mut_slice() else {
        return;
    };
    if hash.name != "Hash" || hash.children.len() != 1 || !outer.children.is_empty() {
        return;
    }
    let inner = &hash.children[0];
    if !inner.children.is_empty() {
        return;
    }
    let rel_of = |n: &PlanNode| -> Option<usize> {
        if !is_scan_name(&n.name)
            || n.details
                .iter()
                .any(|(k, _)| k != "Index Cond" && k != "Filter")
        {
            return None;
        }
        v.rels
            .iter()
            .position(|r| n.name.ends_with(&format!(" on {}", r.plain)))
    };
    let (Some(o), Some(i)) = (rel_of(outer), rel_of(inner)) else {
        return;
    };
    // A scan with a Filter or an Index Cond must print each of its
    // relation's WHERE conjuncts, and one without none of them: a bound
    // on the hashed side's key is its index scan's `Index Cond` (RP-978).
    let filtered = |n: &PlanNode, r: &secantus_pgplan::ruleutils::VerboseRel| {
        n.details
            .iter()
            .any(|(k, _)| k == "Filter" || k == "Index Cond")
            == !r.quals.is_empty()
    };
    if o == i || !filtered(outer, &v.rels[o]) || !filtered(inner, &v.rels[i]) {
        return;
    }
    let requalify = |n: &mut PlanNode, r: &secantus_pgplan::ruleutils::VerboseRel| {
        let at = n.name.len() - r.plain.len();
        n.name = format!("{}{}", &n.name[..at], r.relation);
    };
    requalify(outer, &v.rels[o]);
    prefix_quals(outer, &v.rels[o].quals);
    outer
        .details
        .insert(0, ("Output".into(), v.rels[o].columns.join(", ")));
    let needed = v.rels[i].needed.join(", ");
    hash.details.insert(0, ("Output".into(), needed.clone()));
    let inner = &mut hash.children[0];
    requalify(inner, &v.rels[i]);
    prefix_quals(inner, &v.rels[i].quals);
    inner.details.insert(0, ("Output".into(), needed));
    root.details
        .insert(0, ("Output".into(), v.output.join(", ")));
}

/// `EXPLAIN VERBOSE` of a two-relation merge join on column equalities
/// (RP-966): a side read in order from an index returns its physical
/// target list (an Index Only Scan its index's), a side under a Sort only
/// the columns the join needs (`create_mergejoin_plan` asks
/// `CP_SMALL_TLIST` of a sorted side), the Sort printing its key
/// prefixed. A side sorted on an expression of its columns (`e.b =
/// e2.b || 'x'`, RP-1071) returns that expression too, after the columns:
/// `prepare_sort_from_pathkeys` adds the key the scan's target list lacks
/// as a resjunk entry the scan computes, printed `(e2.b || 'x'::text)`,
/// and the Sort above references it, printed `((e2.b || 'x'::text))`.
/// Any other merge join prints as without VERBOSE.
fn attach_verbose_merge_join(root: &mut PlanNode, v: &secantus_pgplan::ruleutils::VerboseJoin) {
    let join_filters = root
        .details
        .iter()
        .filter(|(k, _)| k == "Join Filter")
        .count();
    if !(v.all_equal || v.on_filter)
        || v.unprinted_filter
        || join_filters != usize::from(v.join_filter || v.on_filter)
        || join_type_of(&root.name).is_none()
        || root
            .details
            .iter()
            .any(|(k, _)| k != "Merge Cond" && k != "Join Filter")
        || root.children.len() != 2
    {
        return;
    }
    let rel_of = |n: &PlanNode| -> Option<usize> {
        if !is_scan_name(&n.name)
            || !n.children.is_empty()
            || n.details
                .iter()
                .any(|(k, _)| k != "Index Cond" && k != "Filter")
        {
            return None;
        }
        v.rels
            .iter()
            .position(|r| n.name.ends_with(&format!(" on {}", r.plain)))
    };
    // Each side: its relation, whether a Sort is over its scan, and the
    // expressions that Sort orders by, as its `Sort Key` prints them
    // (`((e2.b || 'x'::text))`).
    let side = |n: &PlanNode| -> Option<(usize, bool, Vec<String>)> {
        if n.name != "Sort" {
            return Some((rel_of(n)?, false, Vec::new()));
        }
        let [scan] = n.children.as_slice() else {
            return None;
        };
        let i = rel_of(scan)?;
        let [(k, key)] = n.details.as_slice() else {
            return None;
        };
        if k != "Sort Key" {
            return None;
        }
        // The plain plan prints a sorted side's key bare or prefixed, an
        // expression key parenthesised and prefixed (two relations).
        let r = &v.rels[i];
        let mut exprs = Vec::new();
        for c in crate::split_top_level_commas(key) {
            if c.starts_with('(') {
                let expr = sort_key_expr(&c)?;
                if !expr.contains(&format!("{}.", r.refname)) || exprs.contains(&expr) {
                    return None;
                }
                exprs.push(expr);
                continue;
            }
            let c = if c.contains('.') {
                c
            } else {
                format!("{}.{c}", r.refname)
            };
            let col = c.split_once(' ').map_or(c.as_str(), |(c, _)| c);
            if !r.needed.iter().any(|n| n == col) {
                return None;
            }
        }
        Some((i, true, exprs))
    };
    let (Some((o, o_sorted, o_exprs)), Some((i, i_sorted, i_exprs))) =
        (side(&root.children[0]), side(&root.children[1]))
    else {
        return;
    };
    // An ON over an expression is a merge key one side sorts by.
    if o == i || v.expr_key == (o_exprs.is_empty() && i_exprs.is_empty()) {
        return;
    }
    fn scan_of(n: &PlanNode) -> &PlanNode {
        if n.name == "Sort" {
            &n.children[0]
        } else {
            n
        }
    }
    // A scan prints a `Filter` or an `Index Cond` exactly when its
    // relation has WHERE conjuncts.
    for (n, r) in [(&root.children[0], o), (&root.children[1], i)] {
        let scan = scan_of(n);
        let has = scan
            .details
            .iter()
            .any(|(k, _)| k == "Filter" || k == "Index Cond");
        if has == v.rels[r].quals.is_empty() {
            return;
        }
    }
    // An unsorted side's physical target list: the table's columns, or an
    // Index Only Scan's index columns (a one-column primary key only).
    let physical = |n: &PlanNode, r: &secantus_pgplan::ruleutils::VerboseRel| -> Option<String> {
        if n.name.starts_with("Index Only Scan") {
            let (index, col) = r.pkey.as_ref()?;
            let name = n.name.replacen(" Backward", "", 1);
            return name
                .starts_with(&format!("Index Only Scan using {index} on "))
                .then(|| col.clone());
        }
        Some(r.columns.join(", "))
    };
    // Each side's Sort's target list and its scan's: a sorted side's
    // needed columns, then each expression key, which the Sort references
    // and the scan computes.
    let mut outputs = Vec::new();
    for (n, r, sorted, exprs) in [
        (&root.children[0], o, o_sorted, &o_exprs),
        (&root.children[1], i, i_sorted, &i_exprs),
    ] {
        outputs.push(if sorted {
            let needed = &v.rels[r].needed;
            let above = needed.iter().chain(exprs).cloned().collect::<Vec<_>>();
            let below = needed
                .iter()
                .cloned()
                .chain(exprs.iter().map(|e| e[1..e.len() - 1].to_string()))
                .collect::<Vec<_>>();
            (above.join(", "), below.join(", "))
        } else {
            let Some(p) = physical(n, &v.rels[r]) else {
                return;
            };
            (p.clone(), p)
        });
    }
    for ((n, (r, sorted)), (out, scan_out)) in root
        .children
        .iter_mut()
        .zip([(o, o_sorted), (i, i_sorted)])
        .zip(outputs)
    {
        let rel = &v.rels[r];
        let scan = if sorted {
            if let Some(d) = n.details.iter_mut().find(|(k, _)| k == "Sort Key") {
                d.1 = crate::split_top_level_commas(&d.1)
                    .into_iter()
                    .map(|c| {
                        if c.contains('.') {
                            c
                        } else {
                            format!("{}.{c}", rel.refname)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
            }
            n.details.insert(0, ("Output".into(), out));
            &mut n.children[0]
        } else {
            n
        };
        let at = scan.name.len() - rel.plain.len();
        scan.name = format!("{}{}", &scan.name[..at], rel.relation);
        prefix_quals(scan, &rel.quals);
        scan.details.insert(0, ("Output".into(), scan_out));
    }
    root.details
        .insert(0, ("Output".into(), v.output.join(", ")));
}

/// A `Sort Key` entry over an expression, `((e2.b || 'x'::text))` or
/// `(lower(e2.b)) DESC`, as the Sort's target list prints it: the
/// reference to the scan's computed entry, which ruleutils parenthesises
/// (`get_variable` of a non-Var subplan entry), without its direction.
/// `None` when the outer parentheses do not enclose the whole reference.
fn sort_key_expr(key: &str) -> Option<String> {
    let mut depth = 0i32;
    let mut quoted = false;
    for (at, ch) in key.char_indices() {
        match ch {
            '\'' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => {
                depth -= 1;
                if depth == 0 {
                    let (expr, rest) = key.split_at(at + 1);
                    return matches!(rest, "" | " DESC").then(|| expr.to_string());
                }
            }
            _ => {}
        }
    }
    None
}

/// `EXPLAIN VERBOSE` of a two-relation nested loop whose inner side is a
/// parameterised index scan (RP-966): both scans return their physical
/// target list (no Hash or Material above them asks for `CP_SMALL_TLIST`),
/// the inner scan's `Index Cond` prefixes its own column, as
/// PostgreSQL 15.19 prints `Index Cond: (k.a > e.a)`, and a WHERE
/// conjunct over one relation prints as its scan's `Filter`, prefixed.
/// Any other nested loop prints as without VERBOSE.
fn attach_verbose_nested_loop(root: &mut PlanNode, v: &secantus_pgplan::ruleutils::VerboseJoin) {
    if root.children.len() == 2 && root.children[1].name == "Materialize" {
        attach_verbose_materialized_loop(root, v);
        return;
    }
    if attach_verbose_plain_loop(root, v) || attach_verbose_bitmap_loop(root, v) {
        return;
    }
    if !root.details.is_empty() || root.children.len() != 2 {
        return;
    }
    let rel_of = |n: &PlanNode| -> Option<usize> {
        if !is_scan_name(&n.name) || !n.children.is_empty() {
            return None;
        }
        v.rels
            .iter()
            .position(|r| n.name.ends_with(&format!(" on {}", r.plain)))
    };
    let (Some(o), Some(i)) = (rel_of(&root.children[0]), rel_of(&root.children[1])) else {
        return;
    };
    if o == i {
        return;
    }
    // A scan prints a `Filter` exactly when its relation has WHERE
    // conjuncts, and nothing else but the inner scan's `Index Cond`, or
    // the outer's own, whose quals are then all its relation's (RP-1317).
    let filter_ok = |n: &PlanNode, r: &secantus_pgplan::ruleutils::VerboseRel| {
        n.details.iter().filter(|(k, _)| k == "Filter").count() == usize::from(!r.quals.is_empty())
    };
    let outer = &root.children[0];
    let outer_quals = if outer.details.iter().any(|(k, _)| k == "Index Cond") {
        match all_scan_quals(outer, &v.rels[o].quals) {
            Some(texts) => Some(texts),
            None => return,
        }
    } else if !filter_ok(outer, &v.rels[o]) || outer.details.iter().any(|(k, _)| k != "Filter") {
        return;
    } else {
        None
    };
    // The inner scan's `Index Cond: (<its column> <op> <outer ref>)`, and
    // beside it, ANDed, each WHERE conjunct on the index's key
    // (`((a = e.a) AND (a < 2000))`, RP-978).
    let inner_rel = &v.rels[i];
    let index_cond_parts = |text: &str| -> Option<Vec<String>> {
        let body = text.strip_prefix('(')?.strip_suffix(')')?;
        if !body.starts_with('(') {
            return Some(vec![text.to_string()]);
        }
        let parts: Vec<String> = body.split(" AND ").map(str::to_string).collect();
        parts
            .iter()
            .all(|p| p.starts_with('(') && p.ends_with(')'))
            .then_some(parts)
    };
    // The WHERE conjuncts the inner scan's `Index Cond` holds.
    let in_cond: Vec<&(String, String)> = inner_rel
        .quals
        .iter()
        .filter(|(bare, _)| {
            root.children[1].details.iter().any(|(k, t)| {
                k == "Index Cond" && index_cond_parts(t).is_some_and(|ps| ps.contains(bare))
            })
        })
        .collect();
    let inner_filter_ok = |n: &PlanNode, r: &secantus_pgplan::ruleutils::VerboseRel| {
        n.details.iter().filter(|(k, _)| k == "Filter").count()
            == usize::from(r.quals.len() > in_cond.len())
    };
    // The inner scan may also evaluate an ON comparison as its `Filter`.
    let inner = &root.children[1];
    let inner_filters = inner.details.iter().filter(|(k, _)| k == "Filter").count();
    if !(inner_filter_ok(inner, inner_rel)
        || inner_filters == 1 && !inner_rel.join_quals.is_empty())
    {
        return;
    }
    // A Filter evaluating such a conjunct prints bare columns no
    // `join_quals` entry prefixes: only an `Index Cond` carries it.
    if v.unprinted_filter
        && inner.details.iter().any(|(k, t)| {
            k == "Filter"
                && !t.split(" AND ").all(|part| {
                    inner_rel
                        .quals
                        .iter()
                        .chain(&inner_rel.join_quals)
                        .any(|(b, _)| b == part)
                })
        })
    {
        return;
    }
    let mut cond = None;
    for (at, (k, text)) in inner.details.iter().enumerate() {
        if k == "Filter" {
            continue;
        }
        if k != "Index Cond" || cond.is_some() {
            return;
        }
        let Some(parts) = index_cond_parts(text) else {
            return;
        };
        let mut params = 0;
        let mut printed = Vec::new();
        for part in &parts {
            if let Some((_, qualified)) = in_cond.iter().find(|(bare, _)| bare == part) {
                printed.push(qualified.clone());
                continue;
            }
            let Some(body) = part.strip_prefix('(').and_then(|t| t.strip_suffix(')')) else {
                return;
            };
            let Some((col, rest)) = body.split_once(' ') else {
                return;
            };
            let qualified = format!("{}.{col}", inner_rel.refname);
            if !inner_rel.columns.contains(&qualified) || !rest.contains('.') {
                return;
            }
            params += 1;
            printed.push(format!("({qualified} {rest})"));
        }
        if params != 1 {
            return;
        }
        cond = Some((
            at,
            match printed.as_slice() {
                [one] => one.clone(),
                _ => format!("({})", printed.join(" AND ")),
            },
        ));
    }
    let Some((at, cond)) = cond else {
        return;
    };
    // Each scan's target list: its physical one (`use_physical_tlist`),
    // an Index Only Scan's its index's (`indextlist`), known here for a
    // one-column primary key.
    let mut outputs = Vec::new();
    for (n, idx) in [(0usize, o), (1, i)] {
        let r = &v.rels[idx];
        let name = &root.children[n].name;
        if !name.starts_with("Index Only Scan ") {
            outputs.push(r.columns.join(", "));
            continue;
        }
        match &r.pkey {
            Some((index, col))
                if name.starts_with(&format!("Index Only Scan using {index} on ")) =>
            {
                outputs.push(col.clone());
            }
            _ => return,
        }
    }
    root.children[1].details[at].1 = cond;
    let indexed_outer = outer_quals.is_some();
    for ((_, text), full) in root.children[0]
        .details
        .iter_mut()
        .zip(outer_quals.into_iter().flatten())
    {
        *text = full;
    }
    for ((n, idx), out) in [(0usize, o), (1, i)].into_iter().zip(outputs) {
        let r = &v.rels[idx];
        let node = &mut root.children[n];
        let cut = node.name.len() - r.plain.len();
        node.name = format!("{}{}", &node.name[..cut], r.relation);
        for (k, value) in &mut node.details {
            if k == "Filter" && !(n == 0 && indexed_outer) {
                let join = if n == 1 { r.join_quals.as_slice() } else { &[] };
                for (bare, qualified) in r.quals.iter().chain(join) {
                    if value == bare {
                        value.clone_from(qualified);
                    } else {
                        *value =
                            value.replace(&format!("{bare} AND "), &format!("{qualified} AND "));
                        *value =
                            value.replace(&format!(" AND {bare}"), &format!(" AND {qualified}"));
                    }
                }
            }
        }
        node.details.insert(0, ("Output".into(), out));
    }
    root.details
        .insert(0, ("Output".into(), v.output.join(", ")));
}

/// `EXPLAIN VERBOSE` of a nested loop whose inner side is a Bitmap Heap
/// Scan parameterized by the outer row (RP-1616): drawn as the same loop
/// over an index scan would be, then the heap scan takes that scan's
/// relation, `Output` and `Filter`, its Bitmap Index Scan the qualified
/// `Index Cond`, and its `Recheck Cond`, the join clause as written, the
/// inner column qualified too. `false`, the plan untouched, for any other.
fn attach_verbose_bitmap_loop(
    root: &mut PlanNode,
    v: &secantus_pgplan::ruleutils::VerboseJoin,
) -> bool {
    let [_, heap] = root.children.as_slice() else {
        return false;
    };
    let Some(plain) = heap.name.strip_prefix("Bitmap Heap Scan on ") else {
        return false;
    };
    let ([index], Some(("Recheck Cond", recheck))) = (
        heap.children.as_slice(),
        heap.details.first().map(|(k, t)| (k.as_str(), t.clone())),
    ) else {
        return false;
    };
    let (Some(index_name), [(label, _)]) = (
        index.name.strip_prefix("Bitmap Index Scan on "),
        index.details.as_slice(),
    ) else {
        return false;
    };
    if label != "Index Cond"
        || !index.children.is_empty()
        || heap.details[1..].iter().any(|(k, _)| k != "Filter")
    {
        return false;
    }
    let Some(rel) = v.rels.iter().find(|r| r.plain == plain) else {
        return false;
    };
    // The written clause's bare operand is the inner column.
    let Some((l, r)) = comparison_operands(&recheck) else {
        return false;
    };
    let qualify = |x: &str| {
        let q = format!("{}.{x}", rel.refname);
        if !x.contains('.') && rel.columns.contains(&q) {
            q
        } else {
            x.to_string()
        }
    };
    let op = &recheck[1 + l.len()..recheck.len() - 1 - r.len()];
    let recheck = format!("({}{op}{})", qualify(&l), qualify(&r));
    let mut drawn = root.clone();
    let scan = &mut drawn.children[1];
    scan.name = format!("Index Scan using {index_name} on {plain}");
    scan.children.clear();
    scan.details = index.details.clone();
    scan.details.extend(heap.details[1..].iter().cloned());
    attach_verbose_nested_loop(&mut drawn, v);
    if drawn.details.first().map(|(k, _)| k.as_str()) != Some("Output") {
        return false;
    }
    let Some(relation) = drawn.children[1]
        .name
        .split_once(" on ")
        .map(|(_, r)| r.to_string())
    else {
        return false;
    };
    let mut details = std::mem::take(&mut drawn.children[1].details);
    let Some(at) = details.iter().position(|(k, _)| k == "Index Cond") else {
        return false;
    };
    let cond = details.remove(at);
    details.insert(1, ("Recheck Cond".into(), recheck));
    let mut heap = root.children[1].clone();
    heap.name = format!("Bitmap Heap Scan on {relation}");
    heap.details = details;
    heap.children[0].details = vec![cond];
    drawn.children[1] = heap;
    *root = drawn;
    true
}

/// The conjuncts of a printed `Filter` or `Index Cond`, each
/// parenthesised: one when it is not an AND of parenthesised parts.
fn printed_conjuncts(text: &str) -> Vec<String> {
    if let Some(inner) = text.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
        if inner.starts_with('(') && inner.ends_with(')') && inner.contains(") AND (") {
            return inner.split(" AND ").map(str::to_string).collect();
        }
    }
    vec![text.to_string()]
}

/// A scan whose every detail is a `Filter`, an `Index Cond` or a `Recheck
/// Cond` made of `quals` and `class_quals` (plain, prefixed): each detail prefixed, in
/// order, and whether a class equality was among them. `None` when a
/// detail holds anything else.
fn class_scan_quals(
    n: &PlanNode,
    quals: &[(String, String)],
    class_quals: &[(String, String)],
) -> Option<(Vec<String>, bool)> {
    let mut out = Vec::new();
    let mut class = false;
    for (k, text) in &n.details {
        if !matches!(k.as_str(), "Filter" | "Index Cond" | "Recheck Cond") {
            return None;
        }
        let mut parts = Vec::new();
        for part in printed_conjuncts(text) {
            if let Some((_, full)) = class_quals.iter().find(|(bare, _)| *bare == part) {
                class = true;
                parts.push(full.clone());
            } else if let Some((_, full)) = quals.iter().find(|(bare, _)| *bare == part) {
                parts.push(full.clone());
            } else if k == "Index Cond" {
                // A clause written constant first has its key on the left
                // there (`fix_indexqual_clause`).
                parts.push(quals.iter().find_map(|(bare, full)| {
                    let column = |t: &str| {
                        let (_, col) = t.strip_suffix(')')?.rsplit_once(' ')?;
                        Some(index_key_left(t, col))
                    };
                    (column(bare)? == part).then(|| column(full))?
                })?);
            } else {
                return None;
            }
        }
        out.push(match parts.as_slice() {
            [one] => one.clone(),
            _ => format!("({})", parts.join(" AND ")),
        });
    }
    Some((out, class))
}

/// A scan's details, prefixed, where they hold `quals`, its relation's
/// WHERE conjuncts (plain, prefixed), each once and nothing else.
fn all_scan_quals(n: &PlanNode, quals: &[(String, String)]) -> Option<Vec<String>> {
    let printed: usize = n
        .details
        .iter()
        .map(|(_, t)| printed_conjuncts(t).len())
        .sum();
    let (texts, _) = class_scan_quals(n, quals, &[])?;
    (printed == quals.len()).then_some(texts)
}

/// A scan's physical target list (`use_physical_tlist`): its table's
/// columns, or an Index Only Scan's index columns (a one-column primary
/// key only, `pkey` its index and column).
fn physical_output(
    n: &PlanNode,
    pkey: &Option<(String, String)>,
    columns: &[String],
) -> Option<String> {
    if n.name.starts_with("Index Only Scan") {
        let (index, col) = pkey.as_ref()?;
        let name = n.name.replacen(" Backward", "", 1);
        return name
            .starts_with(&format!("Index Only Scan using {index} on "))
            .then(|| col.clone());
    }
    Some(columns.join(", "))
}

/// Print a class-constant scan under VERBOSE: its relation's name, its
/// `Output` and its prefixed quals, a Bitmap Heap Scan's index scan's too
/// (RP-1149). `false`, the node untouched, when it is not such a scan: a
/// member's scan must hold its class equality.
fn verbose_class_scan(
    n: &mut PlanNode,
    plain: &str,
    relation: &str,
    columns: &[String],
    pkey: &Option<(String, String)>,
    quals: &[(String, String)],
    class_quals: &[(String, String)],
) -> bool {
    let bitmap = n.name.starts_with("Bitmap Heap Scan on ")
        && matches!(n.children.as_slice(), [c] if c.children.is_empty());
    if !is_scan_name(&n.name)
        || !(n.children.is_empty() || bitmap)
        || !n.name.ends_with(&format!(" on {plain}"))
    {
        return false;
    }
    let mut below = Vec::new();
    for c in &n.children {
        let Some((details, _)) = class_scan_quals(c, quals, class_quals) else {
            return false;
        };
        below.push(details);
    }
    let Some((details, class)) = class_scan_quals(n, quals, class_quals) else {
        return false;
    };
    let Some(output) = physical_output(n, pkey, columns) else {
        return false;
    };
    if !class && !class_quals.is_empty() {
        return false;
    }
    let cut = n.name.len() - plain.len();
    n.name = format!("{}{relation}", &n.name[..cut]);
    for ((_, text), full) in n.details.iter_mut().zip(details) {
        *text = full;
    }
    for (c, details) in n.children.iter_mut().zip(below) {
        for ((_, text), full) in c.details.iter_mut().zip(details) {
            *text = full;
        }
    }
    n.details.insert(0, ("Output".into(), output));
    true
}

/// `EXPLAIN VERBOSE` of a two-relation join a WHERE constant on a join key
/// fixes, each scan holding the constants the keys' classes give it: an
/// inner join's Nested Loop with no join clause (RP-1065, RP-966) or with
/// its further ON equalities as the `Join Filter`, or its hash or merge
/// join on those (RP-1320); a LEFT join's nested loop or hash join on its
/// ON, either side hashed (RP-1149). A scan under a Materialize, a Hash or
/// a Sort returns only the columns the join needs (`CP_SMALL_TLIST`), any
/// other its physical target list (an Index Only Scan its index's), and
/// prints its own WHERE conjuncts and its classes' equalities prefixed.
/// `false`, the plan untouched, for any other.
fn attach_verbose_class_join(
    root: &mut PlanNode,
    v: &secantus_pgplan::ruleutils::VerboseJoin,
) -> bool {
    let label = match root.name.as_str() {
        "Nested Loop" | "Nested Loop Left Join" => "Join Filter",
        "Hash Join" | "Hash Left Join" | "Hash Right Join" => "Hash Cond",
        "Merge Join" => "Merge Cond",
        _ => return false,
    };
    let clauses = match root.details.as_slice() {
        [] => root.name == "Nested Loop",
        [(k, _)] => k == label,
        _ => false,
    };
    // An ON over expressions leaves no clause where its one class takes
    // a constant (RP-1347): each expression member's restriction is
    // attached after this ([`attach_scan_filters`]).
    let no_clause = root.name == "Nested Loop" && root.details.is_empty();
    // Its comparisons over both tables beside the classes' equalities are
    // its Nested Loop's `Join Filter` (RP-1573), printed prefixed already;
    // a hash or merge join beside them is not drawn here.
    let filtered = v.join_filter || !v.all_equal;
    if !clauses
        || root.children.len() != 2
        || (filtered && root.name != "Nested Loop")
        || (v.expr_on && !no_clause)
        || v.rels.iter().all(|r| r.class_quals.is_empty())
    {
        return false;
    }
    // The scan under `n`, and every node above it printed as returning
    // what the join needs.
    fn draw(
        n: &mut PlanNode,
        narrowed: bool,
        v: &secantus_pgplan::ruleutils::VerboseJoin,
        used: &mut Vec<usize>,
    ) -> Option<usize> {
        let narrows = match n.name.as_str() {
            "Materialize" | "Hash" => n.details.is_empty(),
            "Sort" => matches!(n.details.as_slice(), [(k, _)] if k == "Sort Key"),
            _ => false,
        };
        if narrows {
            let [child] = n.children.as_mut_slice() else {
                return None;
            };
            let at = draw(child, true, v, used)?;
            let needed = v.rels[at].needed.join(", ");
            n.details.insert(0, ("Output".into(), needed));
            return Some(at);
        }
        let at = (0..2).find(|&i| {
            let r = &v.rels[i];
            !used.contains(&i)
                && verbose_class_scan(
                    n,
                    &r.plain,
                    &r.relation,
                    &r.columns,
                    &r.pkey,
                    &r.quals,
                    &r.class_quals,
                )
        })?;
        used.push(at);
        // An Index Only Scan returns its index's columns all the same.
        if narrowed && !n.name.starts_with("Index Only Scan ") {
            n.details[0].1 = v.rels[at].needed.join(", ");
        }
        Some(at)
    }
    let mut drawn = root.clone();
    let mut used = Vec::new();
    for child in &mut drawn.children {
        if draw(child, false, v, &mut used).is_none() {
            return false;
        }
    }
    drawn
        .details
        .insert(0, ("Output".into(), v.output.join(", ")));
    *root = drawn;
    true
}

/// `EXPLAIN VERBOSE` of a chain whose one equivalence class a WHERE
/// constant fixes (RP-1065, RP-966), drawn as left-deep Nested Loops with
/// no join clause: each scan as [`verbose_class_scan`] prints it, each
/// join its `build_joinrel_tlist` (its outer side's columns, then its
/// inner side's, each one the target list reads or an ON clause still
/// reaching outside it needs), the top join the query's target list, as
/// PostgreSQL 15.20 prints `Output: e.b, e.a, k.b` under `(... join k k2
/// on k2.a = e.a)`. `false`, the plan untouched, for any other plan.
fn attach_verbose_class_chain(
    root: &mut PlanNode,
    c: &secantus_pgplan::ruleutils::VerboseChain,
) -> bool {
    use secantus_pgplan::ruleutils::ChainNeed;
    type Tlist = Vec<(String, ChainNeed)>;
    fn walk(
        n: &mut PlanNode,
        c: &secantus_pgplan::ruleutils::VerboseChain,
    ) -> Option<(Vec<usize>, Tlist)> {
        if n.children.is_empty() {
            let i = (0..c.rels.len()).find(|&i| {
                let r = &c.rels[i];
                verbose_class_scan(
                    n,
                    &r.plain,
                    &r.relation,
                    &r.columns,
                    &r.pkey,
                    &r.quals,
                    &r.class_quals,
                )
            })?;
            return Some((vec![i], c.rels[i].reltarget.clone()));
        }
        if n.name != "Nested Loop" || !n.details.is_empty() || n.children.len() != 2 {
            return None;
        }
        let (mut rels, outer) = walk(&mut n.children[0], c)?;
        let (inner_rels, inner) = walk(&mut n.children[1], c)?;
        if inner_rels.iter().any(|r| rels.contains(r)) {
            return None;
        }
        rels.extend(inner_rels);
        let tlist: Tlist = outer
            .into_iter()
            .chain(inner)
            .filter(|(_, need)| {
                need.output
                    || need
                        .clause_rels
                        .iter()
                        .any(|pair| pair.iter().any(|r| !rels.contains(r)))
            })
            .collect();
        let shown: Vec<&str> = tlist.iter().map(|(t, _)| t.as_str()).collect();
        n.details.insert(0, ("Output".into(), shown.join(", ")));
        Some((rels, tlist))
    }
    if !c.class_constant || !c.outer.is_empty() || root.name != "Nested Loop" {
        return false;
    }
    let mut drawn = root.clone();
    let Some((rels, _)) = walk(&mut drawn, c) else {
        return false;
    };
    if rels.len() != c.rels.len() {
        return false;
    }
    drawn.details[0].1 = c.output.join(", ");
    *root = drawn;
    true
}

/// `EXPLAIN VERBOSE` of a two-relation nested loop over two scans, the ON
/// its `Join Filter` (RP-1317): with no Materialize between them both
/// return their physical target list (`create_nestloop_plan` asks nothing
/// of either), as PostgreSQL 15.20 prints them. `false`, the plan
/// untouched, for any other.
fn attach_verbose_plain_loop(
    root: &mut PlanNode,
    v: &secantus_pgplan::ruleutils::VerboseJoin,
) -> bool {
    if !matches!(root.details.as_slice(), [(k, _)] if k == "Join Filter")
        || root.children.len() != 2
        || v.join_filter
        || v.expr_on
    {
        return false;
    }
    let mut drawn = root.clone();
    let mut used = Vec::new();
    for scan in &mut drawn.children {
        if !is_scan_name(&scan.name) || !scan.children.is_empty() {
            return false;
        }
        let Some(at) = v
            .rels
            .iter()
            .position(|r| scan.name.ends_with(&format!(" on {}", r.plain)))
            .filter(|at| !used.contains(at))
        else {
            return false;
        };
        used.push(at);
        let r = &v.rels[at];
        let (Some(texts), Some(output)) = (
            all_scan_quals(scan, &r.quals),
            physical_output(scan, &r.pkey, &r.columns),
        ) else {
            return false;
        };
        let cut = scan.name.len() - r.plain.len();
        scan.name = format!("{}{}", &scan.name[..cut], r.relation);
        for ((_, text), full) in scan.details.iter_mut().zip(texts) {
            *text = full;
        }
        scan.details.insert(0, ("Output".into(), output));
    }
    drawn
        .details
        .insert(0, ("Output".into(), v.output.join(", ")));
    *root = drawn;
    true
}

/// `EXPLAIN VERBOSE` of a two-relation nested loop whose inner side is a
/// Materialize over a scan, the ON evaluated as its `Join Filter`
/// (RP-966): the outer scan returns its physical target list, the
/// Materialize and the scan under it only the columns the join needs
/// (`CP_SMALL_TLIST`), as PostgreSQL 15.19 prints them. The `Join
/// Filter` is already prefixed: two relations are in the range table.
fn attach_verbose_materialized_loop(
    root: &mut PlanNode,
    v: &secantus_pgplan::ruleutils::VerboseJoin,
) {
    if root.details.len() != 1 || root.details[0].0 != "Join Filter" {
        return;
    }
    let [outer, mat] = root.children.as_mut_slice() else {
        return;
    };
    if !mat.details.is_empty() || mat.children.len() != 1 {
        return;
    }
    let rel_of = |n: &PlanNode| -> Option<usize> {
        if !is_scan_name(&n.name)
            || !n.children.is_empty()
            || n.details.iter().any(|(k, _)| k != "Filter")
        {
            return None;
        }
        v.rels
            .iter()
            .position(|r| n.name.ends_with(&format!(" on {}", r.plain)))
    };
    let (Some(o), Some(i)) = (rel_of(outer), rel_of(&mat.children[0])) else {
        return;
    };
    let filtered = |n: &PlanNode, r: &secantus_pgplan::ruleutils::VerboseRel| {
        n.details.iter().any(|(k, _)| k == "Filter") == !r.quals.is_empty()
    };
    if o == i || !filtered(outer, &v.rels[o]) || !filtered(&mat.children[0], &v.rels[i]) {
        return;
    }
    let requalify = |n: &mut PlanNode, r: &secantus_pgplan::ruleutils::VerboseRel| {
        let at = n.name.len() - r.plain.len();
        n.name = format!("{}{}", &n.name[..at], r.relation);
    };
    requalify(outer, &v.rels[o]);
    prefix_quals(outer, &v.rels[o].quals);
    outer
        .details
        .insert(0, ("Output".into(), v.rels[o].columns.join(", ")));
    let needed = v.rels[i].needed.join(", ");
    mat.details.insert(0, ("Output".into(), needed.clone()));
    let inner = &mut mat.children[0];
    requalify(inner, &v.rels[i]);
    prefix_quals(inner, &v.rels[i].quals);
    inner.details.insert(0, ("Output".into(), needed));
    root.details
        .insert(0, ("Output".into(), v.output.join(", ")));
}

/// A single-relation plan's scan names the relation's alias after it, as
/// `ExplainTargetRel` prints `Seq Scan on k x` (RP-967).
pub(crate) fn attach_scan_alias(root: &mut PlanNode, alias: &Option<String>) {
    let Some(alias) = alias else {
        return;
    };
    fn scans<'a>(n: &'a mut PlanNode, out: &mut Vec<&'a mut PlanNode>) {
        if is_scan_name(&n.name) {
            out.push(n);
            return;
        }
        for c in &mut n.children {
            scans(c, out);
        }
    }
    let mut found = Vec::new();
    scans(root, &mut found);
    let [scan] = found.as_mut_slice() else {
        return;
    };
    let Some(rel) = scan
        .props
        .iter()
        .find(|(k, _)| k == "Relation Name")
        .map(|(_, v)| v.clone())
    else {
        return;
    };
    if *alias == rel || scan.props.iter().any(|(k, _)| k == "Alias") {
        return;
    }
    let suffix = format!(" on {rel}");
    if scan.name.ends_with(&suffix) {
        scan.name = format!("{} {alias}", scan.name);
        scan.props.push(("Alias".into(), alias.clone()));
    }
}

/// `EXPLAIN VERBOSE` of a chain of relations joined by hash and merge
/// joins, in whatever order the plan joins them (RP-966); a pair only
/// where [`attach_verbose_join`] printed nothing, its `Output` then a
/// detail no node here may have. Each node prints what `create_plan` gives it:
///
/// - the top join the query's target list, and any other its
///   `build_joinrel_tlist`: its relations' columns in the order the join
///   search first paired them, whichever side the path has outer, each
///   still needed above it. That order is known for a pair and for the
///   first relations of the tree, no other set;
/// - a scan its physical target list (`use_physical_tlist`: a table's
///   columns, or an Index Only Scan's index's), but its `reltarget` under
///   a Hash or a Sort (`CP_SMALL_TLIST`);
/// - a Hash, a Sort or a Materialize its child's. A merge join's
///   Materialize asks nothing of its child (`create_mergejoin_plan` puts
///   it over the finished inner plan).
///
/// Any other plan prints as without VERBOSE.
pub(crate) fn attach_verbose_chain(
    root: &mut PlanNode,
    chain: &Option<secantus_pgplan::ruleutils::VerboseChain>,
) {
    use secantus_pgplan::ruleutils::VerboseChain;
    /// A scan's `Output`; the scan is renamed and its quals prefixed.
    fn scan(n: &mut PlanNode, c: &VerboseChain, small: bool) -> Option<(Vec<usize>, String)> {
        if !is_scan_name(&n.name) || n.name.starts_with("Bitmap ") || !n.children.is_empty() {
            return None;
        }
        let i = c
            .rels
            .iter()
            .position(|r| n.name.ends_with(&format!(" on {}", r.plain)))?;
        let r = &c.rels[i];
        // Its WHERE conjuncts, and nothing else, are its quals.
        let mut printed = Vec::new();
        for (k, v) in &n.details {
            if k != "Filter" && k != "Index Cond" {
                return None;
            }
            // One conjunct may itself be an AND's text, `((a) AND (b))`.
            if r.quals.iter().any(|(bare, _)| bare == v) {
                printed.push(v.clone());
            } else {
                printed.extend(split_conjuncts(v));
            }
        }
        let mut want: Vec<String> = r.quals.iter().map(|(bare, _)| bare.clone()).collect();
        printed.sort_unstable();
        want.sort_unstable();
        if printed != want {
            return None;
        }
        let output = if small {
            let cols: Vec<&str> = r.reltarget.iter().map(|(t, _)| t.as_str()).collect();
            cols.join(", ")
        } else {
            physical_output(n, &r.pkey, &r.columns)?
        };
        let at = n.name.len() - r.plain.len();
        n.name = format!("{}{}", &n.name[..at], r.relation);
        prefix_quals(n, &r.quals);
        Some((vec![i], output))
    }
    fn walk(n: &mut PlanNode, c: &VerboseChain, small: bool) -> Option<(Vec<usize>, String)> {
        let holds = |side: &[usize], all: &[usize]| all.iter().all(|x| side.contains(x));
        let (rels, output) = match n.name.as_str() {
            "Hash" | "Sort" | "Materialize" => {
                let plain = match n.details.as_slice() {
                    [] => n.name != "Sort",
                    [(k, _)] => n.name == "Sort" && k == "Sort Key",
                    _ => false,
                };
                let [child] = n.children.as_mut_slice() else {
                    return None;
                };
                if !plain {
                    return None;
                }
                walk(child, c, n.name != "Materialize")?
            }
            name if name.starts_with("Hash ") || name.starts_with("Merge ") => {
                let (method, kind) = join_type_of(name)?;
                let cond = if method == "Hash Join" {
                    "Hash Cond"
                } else {
                    "Merge Cond"
                };
                if n.details
                    .iter()
                    .any(|(k, _)| k != cond && k != "Inner Unique")
                {
                    return None;
                }
                let [l, r] = n.children.as_mut_slice() else {
                    return None;
                };
                if (method == "Hash Join") != (r.name == "Hash") || l.name == "Hash" {
                    return None;
                }
                let (mut rels, _) = walk(l, c, false)?;
                let (inner, _) = walk(r, c, false)?;
                if inner.iter().any(|x| rels.contains(x)) {
                    return None;
                }
                // The outer join it is, if any (`join_is_legal`).
                let split = c.outer.iter().find_map(|o| {
                    if holds(&rels, &o.left) && holds(&inner, &o.right) {
                        Some(if o.full { "Full" } else { "Left" })
                    } else if holds(&inner, &o.left) && holds(&rels, &o.right) {
                        Some(if o.full { "Full" } else { "Right" })
                    } else {
                        None
                    }
                });
                if split.unwrap_or("Inner") != kind {
                    return None;
                }
                rels.extend(inner);
                rels.sort_unstable();
                let first = rels.iter().copied().eq(0..rels.len());
                if rels.len() > 2 && !first {
                    return None;
                }
                let cols: Vec<&str> = rels
                    .iter()
                    .flat_map(|i| &c.rels[*i].reltarget)
                    .filter(|(_, need)| need.output || !holds(&rels, &need.ec_rels))
                    .map(|(t, _)| t.as_str())
                    .collect();
                let output = cols.join(", ");
                (rels, output)
            }
            _ => scan(n, c, small)?,
        };
        n.details.insert(0, ("Output".into(), output.clone()));
        Some((rels, output))
    }
    let Some(c) = chain else {
        return;
    };
    if c.class_constant {
        if c.rels.len() > 2 {
            attach_verbose_class_chain(root, c);
        }
        return;
    }
    if join_type_of(&root.name).is_none() {
        return;
    }
    let mut drawn = root.clone();
    match walk(&mut drawn, c, false) {
        Some((rels, _)) if rels.len() == c.rels.len() => {}
        _ => return,
    }
    drawn.details[0].1 = c.output.join(", ");
    *root = drawn;
}

/// `EXPLAIN VERBOSE` of a relation joined to a nested two-relation join,
/// `s LEFT JOIN (e JOIN k ON ...) ON true` (RP-1121), as PostgreSQL 15.20
/// prints it: the top join the query's target list; the nested join its
/// join relation's (a join's plan always returns its path target,
/// whatever its parent asks, `create_join_plan`), and so does a
/// Materialize or a Hash over it; the nested join's own nodes as a
/// two-relation join's ([`attach_verbose_join_node`]); the relation's scan
/// its physical target list (`use_physical_tlist`), or under a Hash or a
/// Materialize its `reltarget` (`CP_SMALL_TLIST`). The top join's quals
/// are prefixed already: the range table holds more than one relation.
/// Any other plan prints as without VERBOSE.
pub(crate) fn attach_verbose_nested_join(
    root: &mut PlanNode,
    nested: &Option<secantus_pgplan::ruleutils::VerboseNestedJoin>,
) {
    let Some(v) = nested else {
        return;
    };
    if root.children.len() != 2 {
        return;
    }
    let holds_rel = |n: &PlanNode| {
        let n = match n.children.as_slice() {
            [only] if n.name == "Materialize" => only,
            _ => n,
        };
        is_scan_name(&n.name) && n.name.ends_with(&format!(" on {}", v.rel.plain))
    };
    // Which child is the relation's, and which the pair's.
    let (rel_at, pair_at) = match (v.left, root.name.as_str()) {
        (true, "Nested Loop Left Join" | "Hash Left Join") => (0, 1),
        (true, "Hash Right Join") => (1, 0),
        (false, "Nested Loop") if holds_rel(&root.children[0]) => (0, 1),
        (false, "Nested Loop") => (1, 0),
        _ => return,
    };
    if root
        .details
        .iter()
        .any(|(k, _)| !matches!(k.as_str(), "Inner Unique" | "Hash Cond" | "Join Filter"))
    {
        return;
    }
    // A Hash under a hash join's inner side, a Materialize under a nested
    // loop's: either returns its child's target list.
    let wrapper = if root.name.starts_with("Hash ") {
        "Hash"
    } else {
        "Materialize"
    };
    let wrapped = |n: &PlanNode, at: usize| -> Option<bool> {
        if n.name != wrapper {
            return Some(false);
        }
        (at == 1 && n.details.is_empty() && n.children.len() == 1).then_some(true)
    };
    let mut drawn = root.clone();
    let rel_wrapped = match wrapped(&drawn.children[rel_at], rel_at) {
        Some(w) => w,
        None => return,
    };
    let pair_wrapped = match wrapped(&drawn.children[pair_at], pair_at) {
        Some(w) => w,
        None => return,
    };
    if wrapper == "Hash" && !(rel_wrapped || pair_wrapped) {
        return;
    }
    // The relation's scan: no quals of its own, since the query has no
    // WHERE and the outer ON is the join's.
    {
        let side = &mut drawn.children[rel_at];
        let scan = if rel_wrapped {
            &mut side.children[0]
        } else {
            &mut *side
        };
        let suffix = format!(" on {}", v.rel.plain);
        if !is_scan_name(&scan.name)
            || scan.name.starts_with("Index Only Scan ")
            || !scan.name.ends_with(&suffix)
            || !scan.children.is_empty()
            || !scan.details.is_empty()
        {
            return;
        }
        let cut = scan.name.len() - v.rel.plain.len();
        scan.name = format!("{}{}", &scan.name[..cut], v.rel.relation);
        let out = if rel_wrapped {
            &v.rel.needed
        } else {
            &v.rel.columns
        };
        scan.details.insert(0, ("Output".into(), out.join(", ")));
        if rel_wrapped {
            side.details
                .insert(0, ("Output".into(), v.rel.needed.join(", ")));
        }
    }
    {
        let side = &mut drawn.children[pair_at];
        let pair = if pair_wrapped {
            &mut side.children[0]
        } else {
            &mut *side
        };
        if join_type_of(&pair.name).map(|t| t.1) != Some("Inner") || pair.children.len() != 2 {
            return;
        }
        // A scan the preserved row parameterizes (`param_pair_loop`): its
        // `Index Cond` is no WHERE of the pair's, and prints its column
        // prefixed.
        let param = take_param_cond(pair);
        attach_verbose_join_node(pair, &v.pair);
        if pair.details.first().map(|(k, _)| k.as_str()) != Some("Output") {
            return;
        }
        if let Some((alias, cond)) = param {
            let Some(scan) = param_leaf(pair) else {
                return;
            };
            let Some(body) = cond.strip_prefix('(') else {
                return;
            };
            let at = scan.details.len().min(1);
            scan.details
                .insert(at, ("Index Cond".into(), format!("({alias}.{body}")));
        }
        if pair_wrapped {
            side.details
                .insert(0, ("Output".into(), v.pair.output.join(", ")));
        }
    }
    drawn
        .details
        .insert(0, ("Output".into(), v.output.join(", ")));
    *root = drawn;
}

pub(crate) fn is_scan_name(name: &str) -> bool {
    name.starts_with("Seq Scan on ")
        || name.starts_with("CTE Scan on ")
        || name.starts_with("Function Scan on ")
        || name.starts_with("Bitmap Heap Scan on ")
        || name.starts_with("Index Scan using ")
        || name.starts_with("Index Only Scan using ")
        || name.starts_with("Index Scan Backward using ")
        || name.starts_with("Index Only Scan Backward using ")
}

#[cfg(test)]
mod bitmap_scan_tests {
    use super::*;

    /// A BitmapOr's arms each take their own conjuncts on their index as
    /// `Index Cond`; an arm holding a clause no index serves leaves the
    /// whole `OR` a `Filter` and the heap rechecks only the index
    /// conditions, as PostgreSQL 15.19 prints `where (a = 5 and b = 'v1')
    /// or a = 6` (RP-378).
    #[test]
    fn a_bitmap_or_puts_each_arms_conditions_on_its_index_scan() {
        let mut heap = PlanNode::new("Bitmap Heap Scan on k");
        let mut or = PlanNode::new("BitmapOr");
        or.children
            .push(bitmap_index_scan("k_pkey", (0.0, 4.28, 1.0, 0)));
        or.children
            .push(bitmap_index_scan("k_pkey", (0.0, 4.28, 1.0, 0)));
        heap.children.push(or);
        let text = "(((a = 5) AND (b = 'v1'::text)) OR (a = 6))".to_string();
        let quals = vec![(text.clone(), None)];
        let arms = vec![(
            text.clone(),
            vec![
                vec![
                    ("(a = 5)".to_string(), Some("a".to_string())),
                    ("(b = 'v1'::text)".to_string(), Some("b".to_string())),
                ],
                vec![("(a = 6)".to_string(), Some("a".to_string()))],
            ],
        )];
        attach_scan_quals(&mut heap, &quals, &[], &arms, &|_| vec!["a".into()]);
        assert_eq!(
            heap.details,
            vec![
                (
                    "Recheck Cond".to_string(),
                    "((a = 5) OR (a = 6))".to_string()
                ),
                ("Filter".to_string(), text),
            ]
        );
        let conds: Vec<&str> = heap.children[0]
            .children
            .iter()
            .map(|c| c.details[0].1.as_str())
            .collect();
        assert_eq!(conds, ["(a = 5)", "(a = 6)"]);
    }

    /// A partial index's scan neither seeks nor checks the clauses its
    /// predicate is (`check_index_predicates`); a bitmap heap scan over it
    /// rechecks the predicate after its index quals (RP-1412).
    #[test]
    fn a_partial_index_scan_leaves_out_its_predicate() {
        let mut scan = PlanNode::new("Index Scan using q_part on q");
        scan.props.push(("Index Name".into(), "q_part".into()));
        scan.index_predicate = vec!["(b = 'v3'::text)".into()];
        let quals = vec![
            ("(a < 100)".to_string(), Some("a".to_string())),
            ("(b = 'v3'::text)".to_string(), None),
        ];
        let columns = |_: &str| vec!["a".to_string(), "c".to_string()];
        attach_scan_quals(&mut scan, &quals, &[], &Vec::new(), &columns);
        assert_eq!(
            scan.details,
            vec![("Index Cond".to_string(), "(a < 100)".to_string())]
        );
        let mut heap = PlanNode::new("Bitmap Heap Scan on q");
        heap.children
            .push(bitmap_index_scan("q_part", (0.0, 4.22, 10.0, 0)));
        heap.index_predicate = vec!["(b = 'v3'::text)".into()];
        attach_scan_quals(&mut heap, &quals, &[], &Vec::new(), &columns);
        assert_eq!(
            heap.details,
            vec![(
                "Recheck Cond".to_string(),
                "((a < 100) AND (b = 'v3'::text))".to_string()
            )]
        );
        assert_eq!(
            heap.children[0].details,
            vec![("Index Cond".to_string(), "(a < 100)".to_string())]
        );
    }

    /// A Bitmap Heap Scan rechecks its index quals and its Bitmap Index
    /// Scan holds them as its Index Cond; a qual on another column stays
    /// the heap's Filter (RP-338).
    #[test]
    fn a_bitmap_heap_scan_splits_its_quals_as_postgresql_does() {
        let mut heap = PlanNode::new("Bitmap Heap Scan on pg_class");
        heap.children.push(bitmap_index_scan(
            "pg_class_relname_nsp_index",
            (0.0, 4.28, 1.0, 0),
        ));
        let quals = vec![
            (
                "(relname = 'pg_class'::name)".to_string(),
                Some("relname".to_string()),
            ),
            (
                "(relkind = 'r'::\"char\")".to_string(),
                Some("relkind".to_string()),
            ),
        ];
        attach_scan_quals(&mut heap, &quals, &[], &Vec::new(), &|_| {
            vec!["relname".into(), "relnamespace".into()]
        });
        assert_eq!(
            heap.details,
            vec![
                (
                    "Recheck Cond".to_string(),
                    "(relname = 'pg_class'::name)".to_string()
                ),
                (
                    "Filter".to_string(),
                    "(relkind = 'r'::\"char\")".to_string()
                ),
            ]
        );
        assert_eq!(
            heap.children[0].details,
            vec![(
                "Index Cond".to_string(),
                "(relname = 'pg_class'::name)".to_string()
            )]
        );
        assert!(heap.children[0]
            .props
            .iter()
            .all(|(k, _)| k != "Relation Name"));
    }
}

#[cfg(test)]
mod heap_fetches_tests {
    use super::*;

    fn options(format: &str) -> ExplainOptions {
        ExplainOptions {
            analyze: true,
            verbose: false,
            verbose_scan: None,
            verbose_agg: None,
            from_less_agg_output: None,
            from_less_agg_input: None,
            having_filter: None,
            having_ops: None,
            having_selectivity: None,
            from_less_agg_tlist: None,
            verbose_join: None,
            verbose_chain: None,
            verbose_nested: None,
            scan_alias: None,
            costs: false,
            timing: false,
            summary: false,
            format: format.into(),
            scan_quals: Vec::new(),
            scan_qual_ranks: Vec::new(),
            scan_or_arms: Vec::new(),
            scan_in_lengths: Vec::new(),
            scan_array_quals: None,
            scan_patterns: Vec::new(),
            bpchar_bounds: Vec::new(),
            scan_expr_quals: None,
            join_expr_quals: Vec::new(),
            join_on_expr_quals: Vec::new(),
            scan_array_cmp_filter: None,
            setop_quals: Vec::new(),
            join_conds: Vec::new(),
            join_cond_splits: Vec::new(),
            join_where: Vec::new(),
            join_or_arms: Vec::new(),
            class_ranks: Vec::new(),
            subquery_quals: Vec::new(),
            one_time_false: 0,
            gating_qual: None,
            nullable_gate: None,
            dummy_sides: Vec::new(),
            dummy_relation: false,
            semi_join: None,
            join_removals: Vec::new(),
            barrier_join: None,
            barrier_read: None,
            joins_removed: false,
            removed_reads: Vec::new(),
            init_plans: Vec::new(),
            target_init_plans: Vec::new(),
            analyzed: None,
            modify_table: None,
            sort_keys: None,
            series_scan: None,
            series_qual: None,
            cte_scan_qual: None,
            project_set_result: None,
            function_scan: None,
            function_scan_call: None,
            function_scan_where: None,
            function_scan_builtin: None,
        }
    }

    fn index_only_scan() -> PlanNode {
        let mut n = PlanNode::new("Index Only Scan using i on pg_attribute");
        n.details
            .push(("Index Cond".into(), "(attrelid = '1259'::oid)".into()));
        n.heap_fetches = Some(0);
        n
    }

    #[test]
    fn heap_fetches_follow_the_quals_under_analyze() {
        // PostgreSQL 15.19 (RP-360).
        let n = index_only_scan();
        assert_eq!(
            render_text(&n, &(&options("text")).into(), Some(39)),
            vec![
                "Index Only Scan using i on pg_attribute (actual rows=39 loops=1)",
                "  Index Cond: (attrelid = '1259'::oid)",
                "  Heap Fetches: 0",
            ]
        );
        assert_eq!(render_text(&n, &(&options("text")).into(), None).len(), 2);
        // The structured formats: the actuals after the costs, then the
        // quals, the recheck count and the fetches.
        let json = render_json(&n, &(&options("json")).into(), Some(39));
        let at = |k: &str| json.find(k).unwrap_or_else(|| panic!("{k} in {json}"));
        assert!(at("\"Actual Loops\"") < at("\"Index Cond\""));
        assert!(at("\"Index Cond\"") < at("\"Rows Removed by Index Recheck\": 0"));
        assert!(at("\"Rows Removed by Index Recheck\"") < at("\"Heap Fetches\": 0"));
    }

    #[test]
    fn an_index_scans_filter_count_follows_its_filter() {
        // PostgreSQL 15.19 (RP-384): text prints a non-zero count only;
        // the structured formats print both counts, each after its qual.
        let mut n = PlanNode::new("Index Scan using k_pkey on k");
        n.details.push(("Index Cond".into(), "(a < 30)".into()));
        n.details.push(("Filter".into(), "(b = 'v5'::text)".into()));
        n.removed_by_filter = Some(26);
        assert_eq!(
            render_text(&n, &(&options("text")).into(), Some(3)),
            vec![
                "Index Scan using k_pkey on k (actual rows=3 loops=1)",
                "  Index Cond: (a < 30)",
                "  Filter: (b = 'v5'::text)",
                "  Rows Removed by Filter: 26",
            ]
        );
        assert_eq!(render_text(&n, &(&options("text")).into(), None).len(), 3);
        n.removed_by_filter = Some(0);
        assert_eq!(
            render_text(&n, &(&options("text")).into(), Some(3)).len(),
            3
        );
        let json = render_json(&n, &(&options("json")).into(), Some(3));
        let at = |k: &str| json.find(k).unwrap_or_else(|| panic!("{k} in {json}"));
        assert!(at("\"Index Cond\"") < at("\"Rows Removed by Index Recheck\": 0"));
        assert!(at("\"Rows Removed by Index Recheck\"") < at("\"Filter\""));
        assert!(at("\"Filter\"") < at("\"Rows Removed by Filter\": 0"));
    }

    #[test]
    fn a_backward_index_scan_is_an_index_scan_of_that_direction() {
        // PostgreSQL 15.20 (RP-1099): the structured formats name the node
        // by its scan, and print the direction as a field of its own.
        for (name, kind) in [
            ("Index Scan Backward using k_pkey on k", "Index Scan"),
            (
                "Index Only Scan Backward using k_pkey on k",
                "Index Only Scan",
            ),
        ] {
            let json = render_json(&PlanNode::new(name), &(&options("json")).into(), None);
            assert!(
                json.contains(&format!("\"Node Type\": \"{kind}\"")),
                "{json}"
            );
            assert!(json.contains("\"Scan Direction\": \"Backward\""), "{json}");
        }
        let json = render_json(
            &PlanNode::new("Index Scan using k_pkey on k"),
            &(&options("json")).into(),
            None,
        );
        assert!(json.contains("\"Scan Direction\": \"Forward\""), "{json}");
    }
}

#[cfg(test)]
mod join_where_tests {
    use super::*;

    /// `Hash Join` over e's scan, which keeps a residual's placeholder, and
    /// a hashed scan of s.
    fn joined() -> PlanNode {
        let mut e = PlanNode::new("Seq Scan on e");
        e.props.push(("Relation Name".into(), "e".into()));
        e.details.push(("Filter".into(), FILTER_PLACEHOLDER.into()));
        let mut s = PlanNode::new("Seq Scan on s");
        s.props.push(("Relation Name".into(), "s".into()));
        let mut root = PlanNode::new("Hash Join");
        root.details
            .push(("Hash Cond".into(), "(e.a = s.a)".into()));
        root.children.push(e);
        root.children.push(PlanNode::over("Hash", s));
        root
    }

    #[test]
    fn a_join_scans_where_replaces_the_placeholder() {
        // PostgreSQL 15.19 (RP-405): `... where e.a + 1 > 996` is the one
        // `Filter: ((a + 1) > 996)` on e's scan.
        let mut root = joined();
        let quals = vec![(
            "((a + 1) > 996)".to_string(),
            Some("e".to_string()),
            None,
            vec!["e".to_string()],
            None,
        )];
        attach_join_where(&mut root, &quals, &[], &|_| Vec::new());
        assert_eq!(
            root.children[0].details,
            vec![("Filter".to_string(), "((a + 1) > 996)".to_string())]
        );
    }

    #[test]
    fn a_where_over_two_tables_filters_the_lowest_join_holding_them() {
        // PostgreSQL 15.19 (RP-919): `from e, e e2, e e3 where e.a < e2.a
        // and e2.a < e3.a` puts each conjunct on the first join of its
        // two tables: the lower join's, and the top's.
        let scan = |alias: &str| {
            let mut n = PlanNode::new(format!("Seq Scan on e {alias}"));
            n.props.push(("Relation Name".into(), "e".into()));
            n.props.push(("Alias".into(), alias.into()));
            n
        };
        let mut lower = PlanNode::new("Nested Loop");
        lower.children = vec![scan("e"), scan("e2")];
        let mut root = PlanNode::new("Nested Loop");
        root.children = vec![lower, PlanNode::over("Materialize", scan("e3"))];
        let q = |text: &str, rels: &[&str]| {
            (
                text.to_string(),
                None,
                None,
                rels.iter().map(|r| r.to_string()).collect(),
                None,
            )
        };
        let quals = vec![
            q("(e.a < e2.a)", &["e", "e2"]),
            q("(e2.a < e3.a)", &["e2", "e3"]),
        ];
        attach_join_where(&mut root, &quals, &[], &|_| Vec::new());
        assert_eq!(
            root.details,
            vec![("Join Filter".to_string(), "(e2.a < e3.a)".to_string())]
        );
        assert_eq!(
            root.children[0].details,
            vec![("Join Filter".to_string(), "(e.a < e2.a)".to_string())]
        );
    }

    #[test]
    fn a_conjunct_left_on_the_join_keeps_the_placeholder() {
        // A conjunct over both sides is the join's; the scan's placeholder
        // stands until something prints the scan's own.
        let mut root = joined();
        let quals = vec![(
            "((e.a + s.a) > 3)".to_string(),
            None,
            None,
            vec!["e".to_string(), "s".to_string()],
            None,
        )];
        attach_join_where(&mut root, &quals, &[], &|_| Vec::new());
        assert_eq!(
            root.details.last(),
            Some(&("Join Filter".to_string(), "((e.a + s.a) > 3)".to_string()))
        );
        assert_eq!(root.children[0].details.len(), 1);
    }
}

#[cfg(test)]
mod placed_join_cond_tests {
    use super::placed_join_cond;

    fn conds() -> Vec<String> {
        vec![
            "(e.a < e3.a)".into(),
            "(e3.a > zs.a)".into(),
            "((e4.a < zs.a) AND (e4.a > e.a))".into(),
        ]
    }

    #[test]
    fn a_whole_on_prints_as_written() {
        assert_eq!(placed_join_cond(&conds(), &[(0, 0, 1)]), "(e.a < e3.a)");
        assert_eq!(
            placed_join_cond(&conds(), &[(2, 0, 2), (2, 1, 2)]),
            "((e4.a < zs.a) AND (e4.a > e.a))"
        );
    }

    #[test]
    fn a_split_on_prints_each_clause_where_it_lands() {
        assert_eq!(placed_join_cond(&conds(), &[(2, 0, 2)]), "(e4.a < zs.a)");
        assert_eq!(
            placed_join_cond(&conds(), &[(1, 0, 1), (2, 1, 2)]),
            "((e3.a > zs.a) AND (e4.a > e.a))"
        );
        assert_eq!(placed_join_cond(&conds(), &[]), "");
    }
}

#[cfg(test)]
mod merge_chain_joins_tests {
    use super::{
        merge_chain_joins, number_cte_relations, qualify_keys_by_scan, requalified,
        select_list_computed, ChainMerge, ChainMerges, ChainNest, MergeInput, PlanNode,
    };

    /// The chain `reorder_three_table_chain` draws: `e` against a Hash of
    /// the pair `k`, `s`, each join a Hash Join.
    fn chain() -> PlanNode {
        let mut pair = PlanNode::new("Hash Join");
        pair.children.push(PlanNode::new("Seq Scan on k"));
        pair.children
            .push(PlanNode::over("Hash", PlanNode::new("Seq Scan on s")));
        let mut top = PlanNode::new("Hash Join");
        top.children.push(PlanNode::new("Seq Scan on e"));
        top.children.push(PlanNode::over("Hash", pair));
        top
    }

    /// The first join a merge join, the top one a hash join.
    fn first(outer: MergeInput, inner: MergeInput, material: bool) -> ChainMerges {
        ChainMerges {
            first: Some(ChainMerge {
                outer,
                inner,
                material,
            }),
            top: None,
            first_nest: None,
            top_nest: None,
            scans: Vec::new(),
        }
    }

    fn names(n: &PlanNode, depth: usize, out: &mut Vec<String>) {
        out.push(format!("{}{}", "  ".repeat(depth), n.name));
        for (k, v) in &n.details {
            out.push(format!("{}  {k}: {v}", "  ".repeat(depth)));
        }
        for c in &n.children {
            names(c, depth + 1, out);
        }
    }

    #[test]
    fn the_pair_under_the_hash_is_the_merge_join() {
        let mut tree = chain();
        let m = first(
            MergeInput::Index("k_pkey".into(), true),
            MergeInput::Sort("s.a".into()),
            false,
        );
        assert!(merge_chain_joins(&mut tree, &m));
        let mut got = Vec::new();
        names(&tree, 0, &mut got);
        assert_eq!(
            got,
            [
                "Hash Join",
                "  Seq Scan on e",
                "  Hash",
                "    Merge Join",
                "      Index Only Scan using k_pkey on k",
                "      Sort",
                "        Sort Key: s.a",
                "        Seq Scan on s",
            ]
        );
    }

    #[test]
    fn a_pair_is_a_nested_loop_over_a_memoized_probe() {
        let mut tree = chain();
        let m = ChainMerges {
            first: None,
            top: None,
            first_nest: Some(ChainNest::Probe {
                index: "s_a".into(),
                only: true,
                recheck: None,
                cond: "(a = k.a)".into(),
                cache_key: Some("k.a".into()),
            }),
            top_nest: Some(ChainNest::Whole { material: true }),
            scans: Vec::new(),
        };
        assert!(merge_chain_joins(&mut tree, &m));
        let mut got = Vec::new();
        names(&tree, 0, &mut got);
        assert_eq!(
            got,
            [
                "Nested Loop",
                "  Seq Scan on e",
                "  Materialize",
                "    Nested Loop",
                "      Seq Scan on k",
                "      Memoize",
                "        Cache Key: k.a",
                "        Cache Mode: logical",
                "        Index Only Scan using s_a on s",
                "          Index Cond: (a = k.a)",
            ]
        );
    }

    #[test]
    fn a_left_join_probes_a_bitmap_heap_scan() {
        let mut tree = chain();
        tree.children[1].children[0].name = "Hash Left Join".into();
        let m = ChainMerges {
            first: None,
            top: None,
            first_nest: Some(ChainNest::Probe {
                index: "s_a".into(),
                only: false,
                recheck: Some("(k.a = a)".into()),
                cond: "(a = k.a)".into(),
                cache_key: None,
            }),
            top_nest: None,
            scans: Vec::new(),
        };
        assert!(merge_chain_joins(&mut tree, &m));
        let mut got = Vec::new();
        names(&tree, 0, &mut got);
        assert_eq!(
            got[2..],
            [
                "  Hash",
                "    Nested Loop Left Join",
                "      Seq Scan on k",
                "      Bitmap Heap Scan on s",
                "        Recheck Cond: (k.a = a)",
                "        Bitmap Index Scan on s_a",
                "          Index Cond: (a = k.a)",
            ]
        );
    }

    #[test]
    fn a_materialized_inner_and_a_left_join() {
        let mut tree = chain();
        tree.children[1].children[0].name = "Hash Left Join".into();
        let m = first(
            MergeInput::Sort("k.a".into()),
            MergeInput::Index("s_a".into(), false),
            true,
        );
        assert!(merge_chain_joins(&mut tree, &m));
        let mut got = Vec::new();
        names(&tree.children[1].children[0], 0, &mut got);
        assert_eq!(
            got,
            [
                "Merge Left Join",
                "  Sort",
                "    Sort Key: k.a",
                "    Seq Scan on k",
                "  Materialize",
                "    Index Scan using s_a on s",
            ]
        );
    }

    /// Both joins merges: the top one reads the first, already in its
    /// key's order, as its inner, which it must materialise.
    #[test]
    fn a_merge_join_over_the_pair_in_order() {
        let mut tree = chain();
        let m = ChainMerges {
            top: Some(ChainMerge {
                outer: MergeInput::Sort("e.a".into()),
                inner: MergeInput::InOrder,
                material: true,
            }),
            ..first(
                MergeInput::Index("k_pkey".into(), true),
                MergeInput::Sort("s.a".into()),
                false,
            )
        };
        assert!(merge_chain_joins(&mut tree, &m));
        let mut got = Vec::new();
        names(&tree, 0, &mut got);
        assert_eq!(
            got,
            [
                "Merge Join",
                "  Sort",
                "    Sort Key: e.a",
                "    Seq Scan on e",
                "  Materialize",
                "    Merge Join",
                "      Index Only Scan using k_pkey on k",
                "      Sort",
                "        Sort Key: s.a",
                "        Seq Scan on s",
            ]
        );
    }

    #[test]
    fn another_shape_is_left_alone() {
        let mut tree = PlanNode::new("Hash Join");
        tree.children.push(PlanNode::new("Seq Scan on e"));
        tree.children
            .push(PlanNode::over("Hash", PlanNode::new("Seq Scan on k")));
        let mut before = Vec::new();
        names(&tree, 0, &mut before);
        let m = first(
            MergeInput::Sort("e.a".into()),
            MergeInput::Sort("k.a".into()),
            false,
        );
        assert!(!merge_chain_joins(&mut tree, &m));
        let mut after = Vec::new();
        names(&tree, 0, &mut after);
        assert_eq!(after, before);
    }

    /// A select list's InitPlan ran where the node computing the list
    /// returned a row (RP-1742): the statement's own rows, or under a Limit
    /// its input's, an OFFSET's skipped rows among them; never where the
    /// Limit never ran its input. PostgreSQL 15.20: `select a, (select 1)
    /// from e where a < 0` and `... limit 0` never execute it, `... offset
    /// 2000` does.
    #[test]
    fn a_select_list_initplan_runs_where_the_list_was_computed() {
        let scan = |rows: Option<usize>, loops: Option<usize>| {
            let mut n = PlanNode::new("Seq Scan on e");
            n.actual_rows = rows;
            n.actual_loops = loops;
            n
        };
        assert!(select_list_computed(&scan(None, None), 2));
        assert!(!select_list_computed(&scan(None, None), 0));
        assert!(select_list_computed(
            &PlanNode::over("Sort", scan(None, None)),
            2
        ));
        // OFFSET 2000 over 1,000 rows: the scan computed them all.
        assert!(select_list_computed(
            &PlanNode::over("Limit", scan(Some(1000), None)),
            0
        ));
        // LIMIT 0: the scan never ran.
        assert!(!select_list_computed(
            &PlanNode::over("Limit", scan(None, Some(0))),
            0
        ));
        assert!(!select_list_computed(
            &PlanNode::over("Limit", scan(Some(0), None)),
            0
        ));
    }

    /// A plan with a CTE that is not inlined prefixes every Sort Key and
    /// Group Key by the one scan below its node (RP-1331). PostgreSQL
    /// 15.20: `Sort Key: x.a DESC, x.b` over `CTE Scan on c x`, and `Sort
    /// Key: kk.b` over `Seq Scan on k kk` in `CTE c`; a join's keys, and a
    /// computed key, are qualified where they are drawn.
    #[test]
    fn a_plan_with_a_cte_prefixes_its_keys_by_the_scan_below() {
        let sort = |key: &str, child: PlanNode| {
            let mut n = PlanNode::over("Sort", child);
            n.details.push(("Sort Key".into(), key.into()));
            n
        };
        let key = |n: &PlanNode| n.details[0].1.clone();
        let mut tree = PlanNode::over("Limit", sort("a DESC, b", PlanNode::new("CTE Scan on c x")));
        let mut body = sort("b", PlanNode::new("Seq Scan on k kk"));
        body.subplan_name = Some("CTE c".into());
        let mut group = PlanNode::over("HashAggregate", PlanNode::new("Seq Scan on k"));
        group.details.push(("Group Key".into(), "b".into()));
        tree.init_plans.push(body);
        tree.init_plans.push(group);
        qualify_keys_by_scan(&mut tree);
        assert_eq!(key(&tree.children[0]), "x.a DESC, x.b");
        assert_eq!(key(&tree.init_plans[0]), "kk.b");
        assert_eq!(key(&tree.init_plans[1]), "k.b");
        // An index scan names its relation after the index.
        let mut ix = sort("b", PlanNode::new("Index Scan using k_pkey on k"));
        qualify_keys_by_scan(&mut ix);
        assert_eq!(key(&ix), "k.b");
        // A computed key and a join's are left as drawn.
        let mut join = PlanNode::over("Hash Join", PlanNode::new("Seq Scan on e"));
        join.children.push(PlanNode::new("CTE Scan on c"));
        for (text, child) in [
            ("((a + 1))", PlanNode::new("CTE Scan on c")),
            ("e.a", join.clone()),
            ("a", join),
            ("a", PlanNode::new("Result")),
        ] {
            let mut n = sort(text, child);
            qualify_keys_by_scan(&mut n);
            assert_eq!(key(&n), text);
        }
    }

    /// A CTE's relations are named after the query's own (RP-1737).
    /// PostgreSQL 15.20: `Seq Scan on k k_1` in `CTE c` under a query
    /// scanning `k`, its Sort Key `k_1.b`; a CTE scanning `k kk` beside a
    /// query's `kk` is `k kk_1`, the next `k` after `k_1` is `k_2`, and a
    /// name the query does not use is left as it is.
    #[test]
    fn a_ctes_relations_are_numbered_after_the_querys() {
        let rel = |name: &str, table: &str| {
            let mut n = PlanNode::new(name);
            n.props.push(("Relation Name".into(), table.into()));
            n
        };
        let mut tree = PlanNode::over("Hash Join", rel("Seq Scan on k", "k"));
        tree.children.push(rel("Seq Scan on k kk", "k"));
        tree.children[1].props.push(("Alias".into(), "kk".into()));
        let mut sort = PlanNode::over("Sort", rel("Seq Scan on k", "k"));
        sort.details
            .push(("Sort Key".into(), "k.b, 'k.x'::text, kk.b".into()));
        let mut second = rel("Seq Scan on k", "k");
        second.subplan_name = Some("CTE d".into());
        let mut aliased = rel("Seq Scan on k kk", "k");
        aliased.props.push(("Alias".into(), "kk".into()));
        aliased.subplan_name = Some("CTE e".into());
        let mut other = rel("Seq Scan on u", "u");
        other.subplan_name = Some("CTE f".into());
        let mut ctes = vec![sort, second, aliased, other];
        number_cte_relations(&tree, &mut ctes);
        assert_eq!(ctes[0].children[0].name, "Seq Scan on k k_1");
        assert_eq!(ctes[0].details[0].1, "k_1.b, 'k.x'::text, kk.b");
        assert_eq!(ctes[1].name, "Seq Scan on k k_2");
        assert_eq!(ctes[2].name, "Seq Scan on k kk_1");
        assert!(ctes[2].props.contains(&("Alias".into(), "kk_1".into())));
        assert_eq!(ctes[3].name, "Seq Scan on u");
        assert_eq!(requalified("(k.a = kk.a)", "k", "k_1"), "(k_1.a = kk.a)");
    }
}

#[cfg(test)]
mod rp1070_commuted_expression_keys {
    use super::*;

    /// An expression index's condition written constant first prints with
    /// the expression on the left, its operator commuted (RP-1070).
    #[test]
    fn a_constant_first_is_commuted_onto_the_right() {
        let f = "__sqlexpr_i";
        assert_eq!(
            index_key_left("('x1'::text = lower(t))", f),
            "(lower(t) = 'x1'::text)"
        );
        assert_eq!(index_key_left("(10 < (a + 1))", f), "((a + 1) > 10)");
        assert_eq!(
            index_key_left("('a = b'''::character varying <= lower(t))", f),
            "(lower(t) >= 'a = b'''::character varying)"
        );
        // Already the expression first, and an IN list: as written.
        assert_eq!(
            index_key_left("(lower(t) = 'x1'::text)", f),
            "(lower(t) = 'x1'::text)"
        );
        assert_eq!(
            index_key_left("(lower(t) = ANY ('{x1,x2}'::text[]))", f),
            "(lower(t) = ANY ('{x1,x2}'::text[]))"
        );
    }
}

#[cfg(test)]
mod lock_rows_tests {
    use super::*;

    fn priced(name: &str, e: crate::scan_estimate::Estimate) -> PlanNode {
        let mut n = PlanNode::new(name);
        n.estimate = Some(e);
        n
    }

    /// PostgreSQL 15.20's `explain select a from e order by a limit 5 for
    /// update` (RP-1748): the LockRows between the Limit and the Sort, a
    /// `cpu_tuple_cost` a row over it, every node 6 bytes wider for the
    /// scan's `ctid`, and the Limit priced over the LockRows.
    #[test]
    fn a_lock_rows_goes_below_the_limit() {
        let mut sort = priced("Sort", (31.61, 34.11, 1000.0, 4));
        sort.children
            .push(priced("Seq Scan on e", (0.0, 15.0, 1000.0, 4)));
        let mut root = priced("Limit", (31.61, 31.62, 5.0, 4));
        root.children.push(sort);
        draw_lock_rows(&mut root, (0, Some(5)), false, None, None);
        let lock = &root.children[0];
        assert_eq!(lock.name, "LockRows");
        let (s, t, r, w) = lock.estimate.unwrap();
        assert_eq!(
            (format!("{s:.2}..{t:.2}"), r, w),
            ("31.61..44.11".into(), 1000.0, 10)
        );
        assert_eq!(lock.children[0].name, "Sort");
        assert_eq!(lock.children[0].estimate.unwrap().3, 10);
        assert_eq!(lock.children[0].children[0].estimate.unwrap().3, 10);
        let (s, t, _, w) = root.estimate.unwrap();
        assert_eq!((format!("{s:.2}..{t:.2}"), w), ("31.61..31.67".into(), 10));
    }

    /// A plan that scans no table has no row marks: no LockRows.
    #[test]
    fn no_relation_no_lock_rows() {
        let mut root = priced("Result", (0.0, 0.01, 1.0, 4));
        draw_lock_rows(&mut root, (0, None), false, None, None);
        assert_eq!(root.name, "Result");
        assert!(root.children.is_empty());
        assert_eq!(root.estimate.unwrap().3, 4);
    }

    /// The scan's InitPlan moves up to the LockRows, its cost with it
    /// (`SS_charge_for_initplans` charges the top node alone).
    #[test]
    fn the_init_plans_move_to_the_lock_rows() {
        let mut scan = priced("Seq Scan on e", (0.01, 17.51, 1.0, 4));
        let mut init = priced("Result", (0.0, 0.01, 1.0, 4));
        init.subplan_name = Some("InitPlan 1 (returns $0)".into());
        scan.init_plans.push(init);
        draw_lock_rows(&mut scan, (0, None), false, Some(1), None);
        assert_eq!(scan.name, "LockRows");
        assert_eq!(scan.init_plans.len(), 1);
        let (s, t, _, _) = scan.estimate.unwrap();
        assert_eq!(format!("{s:.2}..{t:.2}"), "0.01..17.52");
        let child = &scan.children[0];
        assert!(child.init_plans.is_empty());
        let (s, t, _, w) = child.estimate.unwrap();
        assert_eq!((format!("{s:.2}..{t:.2}"), w), ("0.00..17.50".into(), 10));
        assert_eq!(child.actual_rows, Some(1));
    }
}
