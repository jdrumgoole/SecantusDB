//! What `EXPLAIN` prints of a CTE PostgreSQL does not inline (RP-1330):
//! the plan of its body, priced as the statement it is, and each `CTE
//! Scan` of it, priced from that plan's rows.
//!
//! `SS_process_ctes` plans the body with `subquery_planner` before the
//! outer query; `set_cte_pathlist` takes the plan's rows for the scan's
//! tuples (`set_cte_size_estimates`) and `cost_ctescan` charges a
//! `cpu_tuple_cost` a tuple for the tuplestore and another, with the
//! quals, for the scan. `SS_charge_for_initplans` then adds each CTE
//! plan's total cost to the top node's startup and total.

use super::*;
use secantus_pgplan::costsize::CPU_TUPLE_COST;

/// `cost_ctescan` of a scan with no quals reading `tuples` rows `width`
/// bytes wide.
pub(crate) fn cte_scan_estimate(tuples: f64, width: i64) -> Estimate {
    (0.0, 2.0 * CPU_TUPLE_COST * tuples, tuples, width)
}

/// `cost_ctescan` of a scan reading `tuples` rows `width` bytes wide
/// under quals of `ops` operators keeping `selectivity` of them: the
/// operators a tuple beside the two tuple costs, at no startup cost.
pub(crate) fn filtered_cte_scan_estimate(
    tuples: f64,
    width: i64,
    ops: u32,
    selectivity: f64,
) -> Estimate {
    use secantus_pgplan::costsize::CPU_OPERATOR_COST;
    let per_tuple = 2.0 * CPU_TUPLE_COST + CPU_OPERATOR_COST * f64::from(ops);
    (
        0.0,
        per_tuple * tuples,
        clamp_rows(tuples * selectivity),
        width,
    )
}

/// The estimate of `scan`, a `CTE Scan` leaf, `width` bytes wide: with no
/// detail and no `qual`, or its one Filter and `qual` priced. `None` for
/// any other node, or a CTE whose plan is not priced.
fn cte_leaf_estimate(
    scan: &explain::PlanNode,
    qual: Option<&secantus_pgplan::SeriesQual>,
    width: i64,
) -> Option<Estimate> {
    let id = scan.cte_id?;
    if !scan.children.is_empty() || scan.estimate.is_some() {
        return None;
    }
    let filtered = match scan.details.as_slice() {
        [] => false,
        [(label, _)] if label == "Filter" => true,
        _ => return None,
    };
    let (_, _, rows, _) = explain::cte_plan_estimate(id)?;
    match (filtered, qual) {
        (false, None) => Some(cte_scan_estimate(rows, width)),
        (true, Some(q)) => Some(filtered_cte_scan_estimate(
            rows,
            width,
            q.ops,
            q.selectivity(rows),
        )),
        _ => None,
    }
}

impl PgHandler {
    /// The plan tree an `EXPLAIN` of `sql` draws, priced where its paths
    /// are modelled. `None` when the statement does not plan on its own
    /// (a parameter, a reference to an outer query).
    fn explained_tree(&self, sql: &str) -> Option<explain::PlanNode> {
        let tz = self.session_timezone();
        let run = |stmt: &Statement| self.subquery_rows(stmt);
        let planned = self
            .with_executor_hooks(|| {
                secantus_pgplan::explaining_cte_body(|| {
                    secantus_pgplan::plan_with_session_types_and_subqueries(
                        &format!("explain {sql}"),
                        &|n| self.lookup(n),
                        &[],
                        &[],
                        &tz,
                        Some(&run),
                    )
                })
            })
            .ok()?;
        explain::capturing_tree(|| {
            // A plan that cannot be drawn leaves no tree: the CTE then
            // prints as it did, unpriced.
            drop(self.execute_statement(planned, 0));
        })
    }

    /// Draw and price the plan of each CTE `inner` scans, for the `CTE
    /// Scan`s [`explain::plan_tree`] then draws of it.
    ///
    /// Each body is planned on its own as [`secantus_pgplan::CteScan::sql`]
    /// writes it (RP-1736): a CTE of the statement it reads is in that
    /// SQL's WITH, so its InitPlan, and the charge `SS_charge_for_initplans`
    /// made for it, come off the plan again -- in PostgreSQL it is the
    /// statement's, a CTE Scan of the level above (`ctelevelsup`). A CTE
    /// of the body's own WITH stays under the body's plan, and is no
    /// longer one of the statement's.
    pub(crate) fn price_cte_plans(&self, inner: &Statement) {
        drop(explain::plan_tree(inner, &|_: &str, _: &Document| None));
        let mut plans = explain::set_aside_cte_plans();
        // The CTE Scans of each plan as drawn, of its own WITH's CTEs.
        let mut nested: Vec<Vec<u64>> = Vec::with_capacity(plans.len());
        let mut priced = vec![false; plans.len()];
        for (i, cte) in plans.iter_mut().enumerate() {
            let scans = explain::cte_scans(&cte.plan);
            nested.push(
                scans
                    .iter()
                    .filter(|(_, name)| cte.own.contains(name))
                    .map(|(id, _)| *id)
                    .collect(),
            );
            // A CTE it scans that its SQL does not define (one of a query
            // around the statement) leaves it as drawn, unpriced.
            if cte.sql.is_empty()
                || scans
                    .iter()
                    .any(|(_, name)| !cte.outer.contains(name) && !cte.own.contains(name))
            {
                continue;
            }
            let Some(mut tree) = self.explained_tree(&cte.sql) else {
                continue;
            };
            if !cte.outer.is_empty() {
                let is_outer = |n: &explain::PlanNode| {
                    n.subplan_name
                        .as_deref()
                        .and_then(|s| s.strip_prefix("CTE "))
                        .is_some_and(|name| cte.outer.iter().any(|o| o == name))
                };
                let charged: Option<f64> = tree
                    .init_plans
                    .iter()
                    .filter(|n| is_outer(n))
                    .map(|n| n.estimate.map(|e| e.1))
                    .sum();
                let (Some(charged), Some(e)) = (charged, tree.estimate.as_mut()) else {
                    continue;
                };
                e.0 -= charged;
                e.1 -= charged;
                tree.init_plans.retain(|n| !is_outer(n));
            }
            tree.subplan_name = cte.plan.subplan_name.take();
            cte.plan = tree;
            priced[i] = true;
        }
        // A CTE of a body's own WITH is drawn under that body's plan, once
        // the body is priced: under a CTE so drawn, so are its own.
        let mut dropped: Vec<u64> = Vec::new();
        let mut grew = true;
        while grew {
            grew = false;
            for (i, cte) in plans.iter().enumerate() {
                if priced[i] || dropped.contains(&cte.id) {
                    for id in &nested[i] {
                        if !dropped.contains(id) {
                            dropped.push(*id);
                            grew = true;
                        }
                    }
                }
            }
        }
        plans.retain(|c| !dropped.contains(&c.id));
        explain::restore_cte_plans(plans);
    }

    /// Price a plan over one `CTE Scan` (RP-1330, RP-1735): the scan
    /// alone, under its Filter `qual` (`cost_ctescan` with the quals),
    /// under a Sort of the columns it returns (`cost_sort`), or under a
    /// plain Aggregate (`cost_agg`'s AGG_PLAIN). Its width is the type
    /// average of each column the node above reads (`set_rel_width` has no
    /// statistics for a CTE's outputs). Any other shape stays unpriced.
    pub(crate) fn price_cte_scan(
        &self,
        inner: &Statement,
        qual: Option<&secantus_pgplan::SeriesQual>,
        tree: &mut explain::PlanNode,
    ) {
        if tree.estimate.is_some() {
            return;
        }
        match inner {
            Statement::Select(sel) => self.price_cte_select(sel, qual, tree),
            Statement::Aggregate(agg) => self.price_cte_aggregate(agg, qual, tree),
            _ => {}
        }
    }

    /// [`Self::price_cte_scan`] of a select: the scan, or a Sort over it.
    fn price_cte_select(
        &self,
        sel: &secantus_pgplan::Select,
        qual: Option<&secantus_pgplan::SeriesQual>,
        tree: &mut explain::PlanNode,
    ) {
        let Some(sub) = &sel.sub else {
            return;
        };
        if sel.series.is_some()
            || sel.join.is_some()
            || !sel.windows.is_empty()
            || sel.limit.is_some()
            || sel.offset != 0
            || sel.with_ties
            || !matches!(sel.distinct, secantus_pgplan::Distinct::None)
            || (qual.is_none() && (!sel.filter.is_empty() || sel.residual.is_some()))
        {
            return;
        }
        // The select list's computed entries are the scan's target list,
        // evaluated once an output row (`cost_ctescan`'s `pathtarget`
        // cost), each its type's width; one not priced leaves the scan so.
        let Some((target_cost, mut width, fields)) = target_cost(sel) else {
            return;
        };
        for field in &fields {
            let Some(c) = sub.def.columns.iter().find(|c| &c.field() == field) else {
                return;
            };
            width += type_width(&c.pg_type, c.typmod);
        }
        let sorted = tree.name == "Sort"
            && !sel.order.is_empty()
            && sel
                .order
                .iter()
                .all(|k| k.expr.is_none() && sel.columns.iter().any(|(_, f)| *f == k.field));
        if !(sorted || sel.order.is_empty()) {
            return;
        }
        let scan = if sorted {
            match tree.children.as_mut_slice() {
                [scan] => scan,
                _ => return,
            }
        } else {
            &mut *tree
        };
        let Some((startup, total, rows, width)) = cte_leaf_estimate(scan, qual, width) else {
            return;
        };
        let estimate = (startup, total + target_cost * rows, rows, width);
        scan.estimate = Some(estimate);
        if sorted {
            tree.estimate = Some(sort_estimate(estimate, self.sort_gucs()));
        }
    }

    /// [`Self::price_cte_scan`] of an ungrouped aggregate of plain
    /// columns: the scan returns each column an aggregate reads.
    fn price_cte_aggregate(
        &self,
        agg: &secantus_pgplan::Aggregate,
        qual: Option<&secantus_pgplan::SeriesQual>,
        tree: &mut explain::PlanNode,
    ) {
        let Some(sub) = &agg.sub else {
            return;
        };
        let [scan] = tree.children.as_mut_slice() else {
            return;
        };
        if tree.name != "Aggregate"
            || agg.series.is_some()
            || agg.join.is_some()
            || !agg.group_by.is_empty()
            || agg.grouping_sets.is_some()
            || !agg.groupings.is_empty()
            || agg.having.is_some()
            || !agg.exprs.is_empty()
            || !agg.order.is_empty()
            || agg.limit.is_some()
            || agg.offset != 0
            || agg.with_ties
            || agg.distinct
            || (qual.is_none() && !agg.filter.is_empty())
            || agg.items.len() != agg.select.len()
            || !agg
                .select
                .iter()
                .enumerate()
                .all(|(i, (_, c))| *c == secantus_pgplan::OutputCol::Agg(i))
        {
            return;
        }
        let mut read: Vec<&String> = Vec::new();
        for f in agg.items.iter().filter_map(|it| it.field.as_ref()) {
            if !read.contains(&f) {
                read.push(f);
            }
        }
        let mut width = 0;
        for field in read {
            let Some(c) = sub.def.columns.iter().find(|c| &c.field() == field) else {
                return;
            };
            width += type_width(&c.pg_type, c.typmod);
        }
        let Some(input) = cte_leaf_estimate(scan, qual, width) else {
            return;
        };
        let Some(estimate) = plain_agg_estimate(input, &agg.items) else {
            return;
        };
        scan.estimate = Some(input);
        tree.estimate = Some(estimate);
    }

    /// [`Self::hash_join_estimate`] for a join of joined rows on one
    /// column equality, an ON's or a comma join's WHERE's, with a `CTE
    /// Scan` for one side or both: the hash, merge and nested loop paths
    /// `hash_join_of` weighs, a CTE's side as [`cte_hash_side`] makes it.
    /// `None` for any other shape, and where no side is a CTE's.
    pub(crate) fn cte_join_estimate(&self, sel: &secantus_pgplan::Select) -> Option<JoinEstimate> {
        use secantus_pgplan::joins::{JoinKind, JoinNode};
        use secantus_pgplan::Statement;
        let sub = sel.sub.as_ref()?;
        let Statement::JoinRows(j) = sub.plan.as_ref() else {
            return None;
        };
        if sel.series.is_some()
            || sel.join.is_some()
            || !sel.windows.is_empty()
            || !sel.order.is_empty()
            || sel.limit.is_some()
            || sel.offset != 0
            || !matches!(sel.distinct, secantus_pgplan::Distinct::None)
            || sel.with_ties
            || !sel.filter.is_empty()
            || sel.casts.iter().any(Option::is_some)
            || !j.where_modelled
        {
            return None;
        }
        let JoinNode::Join {
            kind: kind @ (JoinKind::Inner | JoinKind::Left),
            left,
            right,
            on,
            on_other: false,
            on_filters,
            equi,
            merged,
            expr_keys,
            ec: None,
            ..
        } = &j.tree
        else {
            return None;
        };
        let [(left_key, right_key)] = equi.as_slice() else {
            return None;
        };
        if !on_filters.is_empty() || !merged.is_empty() || !expr_keys.is_empty() {
            return None;
        }
        let comma = cte_join_clause(
            *kind,
            on.is_some(),
            (left_key, right_key),
            j.where_filters.len(),
            &j.where_equalities,
            j.where_spans_equality,
        )?;
        if sel.residual.is_some() != comma {
            return None;
        }
        self.cte_join_pick(
            *kind == JoinKind::Left,
            (left, right),
            (left_key, right_key),
            j.project.as_deref(),
            &j.needed,
        )
    }

    /// The order PostgreSQL's plan of `node`, a join with a `CTE Scan` for
    /// a side, puts each side's rows in (RP-1738): the path
    /// [`Self::cte_join_estimate`] weighs and EXPLAIN draws, read off the
    /// join source being read ([`crate::join_search::where_shape`]) rather
    /// than its select. `None` for any shape that leaves unpriced, under a
    /// LIMIT (whose fraction of the rows it does not weigh), and outside a
    /// join source.
    pub(crate) fn cte_general_join_method(
        &self,
        node: &secantus_pgplan::joins::JoinNode,
        limit: Option<usize>,
    ) -> Option<crate::GeneralJoinMethod> {
        use secantus_pgplan::joins::{JoinKind, JoinNode};
        let JoinNode::Join {
            kind: kind @ (JoinKind::Inner | JoinKind::Left),
            left,
            right,
            on,
            on_other: false,
            on_filters,
            equi,
            merged,
            expr_keys,
            ec: None,
            ..
        } = node
        else {
            return None;
        };
        let [(left_key, right_key)] = equi.as_slice() else {
            return None;
        };
        if limit.is_some()
            || !on_filters.is_empty()
            || !merged.is_empty()
            || !expr_keys.is_empty()
            || !(cte_leaf(left) || cte_leaf(right))
        {
            return None;
        }
        let (modelled, filters, equalities, spans_equality) = crate::join_search::where_shape()?;
        if !modelled {
            return None;
        }
        cte_join_clause(
            *kind,
            on.is_some(),
            (left_key, right_key),
            filters,
            &equalities,
            spans_equality,
        )?;
        let project = crate::join_search::projection();
        let needed = crate::join_search::needed_keys()?;
        let left_join = *kind == JoinKind::Left;
        let (a, b, _, pick, _) = self.cte_join_pick(
            left_join,
            (left, right),
            (left_key, right_key),
            project.as_deref(),
            &needed,
        )?;
        Some(crate::GeneralJoinMethod {
            method: picked_method(pick, left_join)?,
            a_key: left_key.clone(),
            b_key: right_key.clone(),
            a_rows: a.2,
            b_rows: b.2,
            more: Vec::new(),
        })
    }

    /// [`Self::narrow_join_method`] for a narrow join with a `CTE Scan`
    /// for a side (RP-1738): the path [`Self::cte_join_select_estimate`]
    /// weighs and EXPLAIN draws, and the field each side's rows are keyed
    /// by on the join's key -- a subquery side's column name, a table's
    /// stored field -- with the left side's estimated rows. `None` for any
    /// shape that leaves unpriced, and under a LIMIT.
    pub(crate) fn cte_narrow_join_method(
        &self,
        join: &secantus_pgplan::JoinSelect,
        limit: Option<usize>,
    ) -> Option<(secantus_pgplan::joincost::JoinMethod, String, String, f64)> {
        let cte = |sub: &Option<Box<secantus_pgplan::Statement>>| {
            matches!(sub.as_deref(), Some(secantus_pgplan::Statement::CteScan(_)))
        };
        if limit.is_some() || !(cte(&join.left_sub) || cte(&join.right_sub)) {
            return None;
        }
        let sel = secantus_pgplan::Select {
            table: String::new(),
            windows: Vec::new(),
            sub: None,
            series: None,
            join: Some(Box::new(join.clone())),
            columns: Vec::new(),
            casts: Vec::new(),
            filter: Document::new(),
            residual: None,
            order: Vec::new(),
            limit: None,
            offset: 0,
            with_ties: false,
            distinct: secantus_pgplan::Distinct::None,
            lock: None,
            lock_clauses: Vec::new(),
            sort_input: Vec::new(),
            order_targets: Vec::new(),
            junk_keys: Vec::new(),
        };
        let (a, _, _, pick, _) = self.cte_join_select_estimate(&sel)?;
        let method = picked_method(pick, join.left_join)?;
        let (on_a, on_b) = join.on.as_ref()?;
        let (lc, rc) = if on_a.0 == join.left.1 {
            (&on_a.1, &on_b.1)
        } else {
            (&on_b.1, &on_a.1)
        };
        let field = |sub: &Option<Box<secantus_pgplan::Statement>>, table: &str, col: &str| {
            if sub.is_some() {
                Some(col.to_string())
            } else {
                self.lookup(table)?.field_of(col)
            }
        };
        Some((
            method,
            field(&join.left_sub, &join.left.0, lc)?,
            field(&join.right_sub, &join.right.0, rc)?,
            a.2,
        ))
    }

    /// The rows the plan of the CTE `c` returns, as its `CTE Scan` reads
    /// them (`set_cte_size_estimates`): the plan EXPLAIN is drawing, or,
    /// outside one, its body planned on its own as
    /// [`Self::price_cte_plans`] plans it, once an execution.
    fn cte_rows(&self, c: &secantus_pgplan::CteScan) -> Option<f64> {
        if explain::cte_plan_drawn(c.id) {
            return explain::cte_plan_estimate(c.id).map(|e| e.2);
        }
        if let Some(rows) = CTE_BODY_ROWS.with(|r| {
            r.borrow()
                .iter()
                .find(|(id, _)| *id == c.id)
                .map(|(_, rows)| *rows)
        }) {
            return rows;
        }
        let rows = if c.sql.is_empty() {
            None
        } else {
            // The body's EXPLAIN draws CTEs of its own: the ones of the
            // statement around it are set aside meanwhile.
            let drawn = explain::set_aside_cte_plans();
            let tree = self.explained_tree(&c.sql);
            explain::restore_cte_plans(drawn);
            tree.and_then(|t| t.estimate).map(|e| e.2)
        };
        CTE_BODY_ROWS.with(|r| {
            let mut r = r.borrow_mut();
            if r.len() >= CTE_BODY_ROWS_KEPT {
                r.remove(0);
            }
            r.push((c.id, rows));
        });
        rows
    }

    /// [`hash_join_of`]'s pick for a join of `sides` on one column
    /// equality of `keys`, a side a `CTE Scan` and the other one too or a
    /// table's scan read whole: the hash, merge and nested loop paths, a
    /// CTE's side as [`cte_hash_side`] makes it. `project` and `needed`
    /// are the join source's (`JoinRows::project`, `JoinRows::needed`).
    fn cte_join_pick(
        &self,
        left_join: bool,
        sides: (
            &secantus_pgplan::joins::JoinNode,
            &secantus_pgplan::joins::JoinNode,
        ),
        keys: (&str, &str),
        project: Option<&std::collections::HashSet<String>>,
        needed_keys: &[String],
    ) -> Option<JoinEstimate> {
        use secantus_pgplan::joins::{JoinNode, JoinRows};
        use secantus_pgplan::Statement;
        let side = |node: &JoinNode, key: &str| -> Option<(HashSide, bool)> {
            let JoinNode::Leaf { plan, def, columns } = node else {
                return None;
            };
            let carried: Vec<&(String, String)> = columns
                .iter()
                .filter(|(k, _)| JoinRows::carries(project, k))
                .collect();
            let needed = |k: &str| project.is_none() || needed_keys.iter().any(|n| n == k);
            let (_, key_field) = columns.iter().find(|(k, _)| k == key)?;
            match plan.as_ref() {
                Statement::CteScan(c) => {
                    let rows = self.cte_rows(c)?;
                    let column = |field: &str| def.columns.iter().find(|c| c.field() == field);
                    let width = |fields: &mut dyn Iterator<Item = &String>| -> Option<i64> {
                        fields
                            .map(|f| column(f).map(|c| type_width(&c.pg_type, c.typmod)))
                            .sum()
                    };
                    let scan_width = width(&mut carried.iter().map(|(_, f)| f))?;
                    let above =
                        width(&mut carried.iter().filter(|(k, _)| needed(k)).map(|(_, f)| f))?;
                    let key_column = column(key_field)?;
                    Some((
                        cte_hash_side(
                            rows,
                            (scan_width, above),
                            key_column.pg_type.clone(),
                            Self::column_collation(key_column),
                        ),
                        true,
                    ))
                }
                // The other side one table's scan, whole.
                Statement::Select(leaf) => {
                    if leaf.table.is_empty()
                        || leaf.sub.is_some()
                        || leaf.series.is_some()
                        || leaf.join.is_some()
                        || !leaf.windows.is_empty()
                        || !leaf.order.is_empty()
                        || leaf.limit.is_some()
                        || leaf.offset != 0
                        || !matches!(leaf.distinct, secantus_pgplan::Distinct::None)
                        || leaf.casts.iter().any(Option::is_some)
                        || leaf.residual.is_some()
                        || !leaf.filter.is_empty()
                    {
                        return None;
                    }
                    let stored = |name: &str| {
                        leaf.columns
                            .iter()
                            .find(|(out, _)| out == name)
                            .map(|(_, f)| f.clone())
                    };
                    // The scan's target list: what the query reads above
                    // the join, in its order, then the join's key.
                    let rank = |k: &str| {
                        needed_keys
                            .iter()
                            .position(|n| n == k)
                            .unwrap_or(usize::MAX)
                    };
                    let mut ordered = carried.clone();
                    ordered.sort_by_key(|(k, _)| rank(k));
                    let read: Vec<String> = ordered
                        .iter()
                        .map(|(_, f)| stored(f))
                        .collect::<Option<_>>()?;
                    let above: Vec<String> = ordered
                        .iter()
                        .filter(|(k, _)| needed(k))
                        .map(|(_, f)| stored(f))
                        .collect::<Option<_>>()?;
                    let field = stored(key_field)?;
                    let mut h = self.hash_side(&leaf.table, &leaf.filter, &field, &read, &above)?;
                    self.mark_key_only(&mut h, read.iter().all(|f| *f == field));
                    Some((h, false))
                }
                _ => None,
            }
        };
        let ((a, a_cte), (b, b_cte)) = (side(sides.0, keys.0)?, side(sides.1, keys.1)?);
        if !(a_cte || b_cte) {
            return None;
        }
        hash_join_of(a, b, &[], left_join, false, JoinFilterCost::default())
    }

    /// [`Self::cte_join_estimate`] for a join planned on the narrow
    /// two-table path (`Select::join`), its ON one column equality and no
    /// WHERE: a side a `CTE Scan`, the other one too or a table's scan.
    pub(crate) fn cte_join_select_estimate(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<JoinEstimate> {
        use secantus_pgplan::Statement;
        let j = sel.join.as_ref()?;
        if sel.sub.is_some()
            || sel.series.is_some()
            || !sel.windows.is_empty()
            || !sel.order.is_empty()
            || sel.limit.is_some()
            || sel.offset != 0
            || !matches!(sel.distinct, secantus_pgplan::Distinct::None)
            || sel.with_ties
            || !sel.filter.is_empty()
            || sel.residual.is_some()
            || !j.filter.is_empty()
            || j.order.is_some()
            || j.exprs.iter().any(Option::is_some)
            || j.left.1 == j.right.1
        {
            return None;
        }
        let (a, b) = j.on.as_ref()?;
        let mut ctes = 0;
        let mut side = |(table, alias): &(String, String),
                        sub: &Option<Box<Statement>>|
         -> Option<HashSide> {
            let key = if a.0 == *alias {
                &a.1
            } else if b.0 == *alias {
                &b.1
            } else {
                return None;
            };
            // What the select list reads of this side, then its key.
            let mut above: Vec<&String> = Vec::new();
            for (_, side, column) in &j.columns {
                if side == alias && !above.contains(&column) {
                    above.push(column);
                }
            }
            let mut read = above.clone();
            if !read.contains(&key) {
                read.push(key);
            }
            match sub.as_deref() {
                Some(Statement::CteScan(c)) => {
                    ctes += 1;
                    let rows = self.cte_rows(c)?;
                    let def = secantus_pgplan::sub_plan_def(&c.plan, &|n| self.lookup(n)).ok()?;
                    let column = |name: &String| def.columns.iter().find(|c| &c.name == name);
                    let width = |names: &[&String]| -> Option<i64> {
                        names
                            .iter()
                            .map(|n| column(n).map(|c| type_width(&c.pg_type, c.typmod)))
                            .sum()
                    };
                    let key_column = column(key)?;
                    Some(cte_hash_side(
                        rows,
                        (width(&read)?, width(&above)?),
                        key_column.pg_type.clone(),
                        Self::column_collation(key_column),
                    ))
                }
                Some(_) => None,
                None => {
                    let count = self
                        .storage
                        .count_matching(self.db(), table, &Document::new(), None)
                        .ok()?;
                    let def = self.planner_table(table, count)?.def;
                    let fields = |names: &[&String]| -> Option<Vec<String>> {
                        names.iter().map(|n| def.field_of(n)).collect()
                    };
                    let field = def.field_of(key)?;
                    let read = fields(&read)?;
                    let mut h =
                        self.hash_side(table, &Document::new(), &field, &read, &fields(&above)?)?;
                    self.mark_key_only(&mut h, read.iter().all(|f| *f == field));
                    Some(h)
                }
            }
        };
        let (left, right) = (side(&j.left, &j.left_sub)?, side(&j.right, &j.right_sub)?);
        if ctes == 0 {
            return None;
        }
        hash_join_of(
            left,
            right,
            &[],
            j.left_join,
            false,
            JoinFilterCost::default(),
        )
    }
}

/// How many CTEs' row estimates [`PgHandler::cte_rows`] keeps.
const CTE_BODY_ROWS_KEPT: usize = 16;

thread_local! {
    /// The rows estimated for the plans of the CTEs executions here read
    /// (RP-1738), by `CteScan::id`: each body is planned once however
    /// many joins read it, and a statement planned again has new ids.
    static CTE_BODY_ROWS: std::cell::RefCell<Vec<(u64, Option<f64>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The method a two-sided join's `pick` runs as, its left side `a` and
/// its right `b`: a pick with the right side outer reads it first, as a
/// right join where the LEFT join keeps the left side. `None` for a
/// parameterized nested loop with the right side outer, which no CTE's
/// side takes (a CTE Scan has no index to probe).
fn picked_method(pick: JoinPick, left_join: bool) -> Option<secantus_pgplan::joincost::JoinMethod> {
    use secantus_pgplan::joincost::JoinMethod;
    Some(match pick {
        JoinPick::Hash { swap: false } => JoinMethod::HashOuterA,
        JoinPick::Hash { swap: true } if left_join => JoinMethod::HashRightB,
        JoinPick::Hash { swap: true } => JoinMethod::HashOuterB,
        JoinPick::Merge {
            b_outer: false,
            plan,
            ..
        } => JoinMethod::MergeOuterA {
            a_by_index: plan.presorted.0,
            b_by_index: plan.presorted.1,
        },
        JoinPick::Merge {
            b_outer: true,
            plan,
            ..
        } if left_join => JoinMethod::MergeRightB {
            a_by_index: plan.presorted.1,
            b_by_index: plan.presorted.0,
        },
        JoinPick::Merge {
            b_outer: true,
            plan,
            ..
        } => JoinMethod::MergeOuterB {
            a_by_index: plan.presorted.1,
            b_by_index: plan.presorted.0,
        },
        // A nested loop over the left side's scan: its rows as read.
        JoinPick::Nest { .. } | JoinPick::NestParam { b_outer: false, .. } => JoinMethod::Other,
        JoinPick::NestParam { .. } => return None,
    })
}

/// `node` is a `CTE Scan`'s leaf.
fn cte_leaf(node: &secantus_pgplan::joins::JoinNode) -> bool {
    matches!(node, secantus_pgplan::joins::JoinNode::Leaf { plan, .. }
        if matches!(plan.as_ref(), secantus_pgplan::Statement::CteScan(_)))
}

/// Whether the join clause on `keys` is one [`PgHandler::cte_join_estimate`]
/// prices, and how: `Some(true)` a comma join's one WHERE equality, which
/// the executor re-checks above the join as the select's residual;
/// `Some(false)` an ON's, with no WHERE over both sides; `None` for any
/// other. The rest are the join source's WHERE (`JoinRows::where_filters`,
/// `where_equalities`, `where_spans_equality`).
fn cte_join_clause(
    kind: secantus_pgplan::joins::JoinKind,
    on: bool,
    keys: (&str, &str),
    where_filters: usize,
    where_equalities: &[(String, String)],
    where_spans_equality: bool,
) -> Option<bool> {
    let (left_key, right_key) = keys;
    let comma = !on
        && kind == secantus_pgplan::joins::JoinKind::Inner
        && where_filters == 1
        && matches!(where_equalities, [(l, r)]
            if (l == left_key && r == right_key) || (l == right_key && r == left_key));
    let on_only = on && where_filters == 0 && !where_spans_equality;
    (comma || on_only).then_some(comma)
}

/// A `CTE Scan` of `rows` rows as a join's side: its scan
/// ([`cte_scan_estimate`]) `widths.0` wide, of which the join passes up
/// `widths.1`, and a key of type `pg_type` with no statistics --
/// `examine_simple_variable` finds none for an `RTE_CTE`, so
/// `get_variable_numdistinct` answers the scan's rows under 200 of them
/// and that default above, `mergejoinscansel` reads it whole, and nothing
/// proves it unique or orders it.
fn cte_hash_side(
    rows: f64,
    widths: (i64, i64),
    pg_type: String,
    collation: Option<String>,
) -> HashSide {
    let (nd, default_nd) = secantus_pgplan::joincost::JoinSide::ndistinct_for(false, rows);
    HashSide {
        scan: cte_scan_estimate(rows, widths.0),
        index: None,
        one_row: false,
        above: widths.1,
        pg_type,
        collation,
        stats: (nd, 0.0, Vec::new()),
        unique: false,
        tuples: rows,
        column: None,
        numeric: false,
        ordered: false,
        key_indexed: false,
        key_index: None,
        key_index_name: None,
        key_ops: 0.0,
        key_expr: false,
        default_nd,
        group_nd: (nd, default_nd),
        no_stats: true,
        key_only_read: false,
        rel_rows: rows,
        // A CTE Scan is parallel-restricted: no partial path (RP-1706).
        partial: crate::parallel_paths::restricted(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cost_ctescan` over 1,000 rows: PostgreSQL 15.20 prints `CTE Scan
    /// on c x  (cost=0.00..20.00 rows=1000 width=4)`.
    #[test]
    fn a_cte_scan_costs_two_tuple_costs_a_row() {
        assert_eq!(cte_scan_estimate(1000.0, 4), (0.0, 20.0, 1000.0, 4));
    }

    /// `cost_ctescan` with one equality over 1,000 rows: PostgreSQL 15.20
    /// prints `CTE Scan on c  (cost=0.00..22.50 rows=5 width=0)` under an
    /// Aggregate, its CTE's plan charged to the top node.
    #[test]
    fn a_filtered_cte_scan_pays_for_its_qual_a_tuple() {
        let (startup, total, rows, width) = filtered_cte_scan_estimate(1000.0, 0, 1, 0.005);
        assert_eq!((startup, rows, width), (0.0, 5.0, 0));
        assert!((total - 22.5).abs() < 1e-9);
    }

    /// A key of a CTE's output has no statistics: its rows under 200 of
    /// them, else the 200 default, and never unique.
    #[test]
    fn a_cte_scans_key_has_the_default_distinct_count() {
        let big = cte_hash_side(1000.0, (36, 32), "int4".into(), None);
        assert_eq!(
            (big.stats.0, big.default_nd, big.unique),
            (200.0, true, false)
        );
        assert_eq!((big.scan.3, big.above, big.no_stats), (36, 32, true));
        let one = cte_hash_side(1.0, (4, 4), "int4".into(), None);
        assert_eq!((one.stats.0, one.default_nd), (1.0, false));
    }
}
