//! What `EXPLAIN` prints of a plain aggregate whose every aggregate is a
//! `min` or a `max` (RP-1494): PostgreSQL 15's `preprocess_minmax_aggregates`
//! (`planagg.c`).
//!
//! For each distinct `min(col)` / `max(col)`, `build_minmax_path` plans the
//! query again as `SELECT col FROM t WHERE <quals> AND col IS NOT NULL
//! ORDER BY col [DESC] LIMIT 1` (the null test `lcons`ed onto the quals),
//! and takes `get_cheapest_fractional_path_for_pathkeys` over the paths
//! already in that order, for the fraction `1 / rows` of the scan's rows:
//! an index scan read forwards for a `min`, backwards for a `max`. Its
//! cost is that path's startup plus that share of the rest.
//! `create_minmaxagg_path` adds the costs up, plus a `cpu_tuple_cost` for
//! the one row, and competes with the plain Aggregate in `add_path`; where
//! it wins, `create_minmaxagg_plan` draws a Result over one InitPlan per
//! aggregate, each a Limit over its scan, numbered after the statement's
//! other InitPlans, the second copy of the relation aliased `t_1`
//! (`select_rtable_names_for_explain`).

use super::*;
use secantus_pgplan::costsize::CPU_TUPLE_COST;
use secantus_pgplan::{AggFunc, OutputCol};

thread_local! {
    /// How many output Params the min/max paths built so far took
    /// (RP-2073): `preprocess_minmax_aggregates` makes one for each
    /// aggregate once every one has its path, before the path competes
    /// with the plain Aggregate, so a min/max path that loses still moves
    /// the Params numbered after it.
    static MINMAX_PARAMS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// [`MINMAX_PARAMS`]: a count only ever added to, read before and after
/// drawing a plan.
pub(crate) fn minmax_params() -> usize {
    MINMAX_PARAMS.with(std::cell::Cell::get)
}

/// What a plain aggregate of `min`, `max` and `count` over one relation's
/// scan is priced as.
pub(crate) enum MinMaxPlan {
    /// The Result over the InitPlans, which replaces the Aggregate.
    InitPlans(Box<explain::PlanNode>),
    /// The plain Aggregate over the scan, which wins or is the only path:
    /// the scan's estimate and path, and the Aggregate's estimate.
    Plain(Estimate, Option<ScanIndex>, Estimate),
}

/// The relation a plain aggregate reads, its WHERE, its scan node, and
/// the stored field of each aggregate's argument.
type Source<'a> = (
    &'a str,
    &'a Document,
    &'a explain::PlanNode,
    Box<dyn Fn(&str) -> Option<String>>,
);

impl PgHandler {
    /// [`MinMaxPlan`] for `tree`, an Aggregate over one relation's scan
    /// for `agg`, whose WHERE is `quals` as EXPLAIN prints them, each with
    /// the column an index could take it on. `params` are the InitPlans
    /// the WHERE compares with, already on `tree`, where the executor runs
    /// the WHERE as a FROM subquery under the Aggregate; `alias` the
    /// relation's, where the statement names one. `None` where either
    /// path is not modelled: the tree is then left as it is.
    pub(crate) fn minmax_agg_plan(
        &self,
        agg: &secantus_pgplan::Aggregate,
        tree: &explain::PlanNode,
        quals: &[(String, Option<String>)],
        params: &[secantus_pgplan::InitPlan],
        alias: Option<&str>,
        index_columns: &dyn Fn(&str) -> Vec<String>,
    ) -> Option<MinMaxPlan> {
        // `find_minmax_aggs_walker`: no FILTER, no ORDER BY, one argument,
        // a column here; and the query's own shape (no GROUP BY, HAVING
        // not modelled).
        let plain = !agg.items.is_empty()
            && agg.group_by.is_empty()
            && agg.grouping_sets.is_none()
            && agg.groupings.is_empty()
            && agg.having.is_none()
            && agg.exprs.is_empty()
            && agg.order.is_empty()
            && agg.limit.is_none()
            && agg.offset == 0
            && !agg.with_ties
            && !agg.distinct
            && agg.series.is_none()
            && agg.join.is_none()
            && agg.items.len() == agg.select.len()
            && agg
                .select
                .iter()
                .enumerate()
                .all(|(i, (_, c))| *c == OutputCol::Agg(i))
            && agg.items.iter().all(|it| {
                it.expr.is_none()
                    && it.expr2.is_none()
                    && it.field2.is_none()
                    && !it.distinct
                    && it.filter.is_none()
                    && it.order.is_empty()
            });
        // With no `min` or `max` there is only the plain Aggregate, priced
        // here where no other path did (`sum`, `avg`: RP-2145).
        if !plain
            || (!agg
                .items
                .iter()
                .any(|it| matches!(it.func, AggFunc::Min | AggFunc::Max))
                && tree.estimate.is_some())
        {
            return None;
        }
        // The relation, its WHERE and its scan node: the Aggregate's own,
        // or its merged FROM subquery's under an InitPlan (RP-440).
        let (table, filter, scan, field_of): Source<'_> = match agg.sub.as_deref() {
            None if params.is_empty() && tree.init_plans.is_empty() => {
                let [scan] = tree.children.as_slice() else {
                    return None;
                };
                if !scan.children.is_empty() || !explain::is_relation_scan(&scan.name) {
                    return None;
                }
                (
                    &agg.table,
                    &agg.filter,
                    scan,
                    Box::new(|f: &str| Some(f.to_string())),
                )
            }
            Some(sub) if !params.is_empty() && agg.filter.is_empty() => {
                let Statement::Select(sel) = sub.plan.as_ref() else {
                    return None;
                };
                let simple = sub.alias == sel.table
                    && sel.sub.is_none()
                    && sel.series.is_none()
                    && sel.join.is_none()
                    && sel.windows.is_empty()
                    && sel.order.is_empty()
                    && sel.limit.is_none()
                    && sel.offset == 0
                    && matches!(sel.distinct, secantus_pgplan::Distinct::None);
                let [subquery] = tree.children.as_slice() else {
                    return None;
                };
                let [scan] = subquery.children.as_slice() else {
                    return None;
                };
                if !simple
                    || subquery.name != format!("Subquery Scan on {}", sel.table)
                    || !scan.children.is_empty()
                    || scan.name != format!("Seq Scan on {}", sel.table)
                {
                    return None;
                }
                let columns = sel.columns.clone();
                (
                    &sel.table,
                    &sel.filter,
                    scan,
                    Box::new(move |f: &str| {
                        columns
                            .iter()
                            .find(|(out, _)| out == f)
                            .map(|(_, field)| field.clone())
                    }),
                )
            }
            _ => return None,
        };
        // A scan the plan names by an alias is not modelled.
        if !scan.name.ends_with(&format!(" on {table}"))
            || scan.props.iter().any(|(k, v)| k == "Alias" && v != table)
        {
            return None;
        }
        let def = self.lookup(table)?;
        // Each item's stored field, and the distinct calls in their order
        // (`find_minmax_aggs_walker` shares a repeated one).
        let mut fields: Vec<String> = Vec::new();
        let mut calls: Vec<(AggFunc, String)> = Vec::new();
        for it in &agg.items {
            let Some(f) = it.field.as_deref() else {
                continue;
            };
            let f = field_of(f)?;
            if !fields.contains(&f) {
                fields.push(f.clone());
            }
            if matches!(it.func, AggFunc::Min | AggFunc::Max)
                && !calls.contains(&(it.func, f.clone()))
            {
                calls.push((it.func, f));
            }
        }
        let clause = agg_clause_costs_of(&agg.items)?;
        let init_cost: f64 = tree
            .init_plans
            .iter()
            .map(|n| n.estimate.map(|e| e.1))
            .sum::<Option<f64>>()?;
        // The plain Aggregate over the cheapest scan (`cost_agg`,
        // AGG_PLAIN).
        let plain_scan = if params.is_empty() {
            self.upper_scan(table, filter, &fields, &PathWant::default())
                .map(|(e, index, _)| (e, index))
        } else {
            match self.init_plan_scan_path(
                table,
                filter,
                params,
                &fields,
                &[],
                &PathWant::default(),
            ) {
                Some(((e, index, _), false)) => Some((e, index)),
                _ => None,
            }
        };
        let plain = plain_scan.map(|(scan, index)| {
            let (s, t, r, w) = plain_agg_estimate_of(scan, &clause);
            (scan, index, (s + init_cost, t + init_cost, r, w))
        });
        // Every aggregate a `min` or `max` of a column some B-tree could
        // return in order; where one is not, only the plain Aggregate.
        let relations = self.planner_index_relations();
        let own: Vec<_> = relations.iter().filter(|r| r.table.name == table).collect();
        let held = |f: &str| {
            own.iter().any(|r| {
                r.keys
                    .iter()
                    .filter_map(|k| usize::try_from(*k).ok()?.checked_sub(1))
                    .filter_map(|i| r.table.columns.get(i))
                    .any(|c| c.field() == f)
            })
        };
        let expression_keys = own.iter().any(|r| r.keys.contains(&0));
        let all_minmax = agg
            .items
            .iter()
            .all(|it| matches!(it.func, AggFunc::Min | AggFunc::Max));
        if !all_minmax || (!expression_keys && calls.iter().any(|(_, f)| !held(f))) {
            // An InitPlan's plain Aggregate is `init_plan_count_agg`'s.
            if !params.is_empty() {
                return None;
            }
            let (scan, index, estimate) = plain?;
            return Some(MinMaxPlan::Plain(scan, index, estimate));
        }
        // Each call's InitPlan, numbered after the statement's own.
        // After the subplans numbered before this statement's own: a
        // select-list InitPlan's earlier siblings (RP-2073).
        let first = secantus_pgplan::subplan_base() + tree.init_plans.len();
        let mut inits = Vec::with_capacity(calls.len());
        let mut cost = 0.0;
        for (i, (func, f)) in calls.iter().enumerate() {
            let column = def.columns.iter().find(|c| c.field() == *f)?;
            let not_null = format!(
                "({} IS NOT NULL)",
                secantus_pgplan::scalar::quote_identifier(&column.name)
            );
            // "User might have had that in WHERE already."
            let written = quals.iter().any(|(text, _)| *text == not_null);
            let mut guard = Document::new();
            guard.insert(f.clone(), bson::doc! { "$ne": Bson::Null });
            let filter = match (written, filter.is_empty()) {
                (true, _) => filter.clone(),
                (false, true) => guard,
                (false, false) => bson::doc! {
                    "$and": [Bson::Document(guard), Bson::Document(filter.clone())]
                },
            };
            let want = PathWant {
                limit: Some(1.0),
                order: vec![f.clone()],
                floor: false,
                // The `IS NOT NULL` it adds leaves no NULL to place.
                any_nulls: true,
            };
            let one = std::slice::from_ref(f);
            let (estimate, ordered) = if params.is_empty() {
                let (estimate, _, ordered) = self.upper_scan(table, &filter, one, &want)?;
                (estimate, ordered)
            } else {
                let ((estimate, _, ordered), floor) =
                    self.init_plan_scan_path(table, &filter, params, one, &[], &want)?;
                if floor {
                    return None;
                }
                (estimate, ordered)
            };
            let (_, _, rows, width) = estimate;
            let fraction = if rows > 1.0 { 1.0 / rows } else { 1.0 };
            let fractional = |(s, t): (f64, f64)| s + fraction * (t - s);
            // `compare_fractional_path_costs`; the first of equals.
            let ((startup, total), path) = ordered
                .iter()
                .min_by(|a, b| fractional(a.0).total_cmp(&fractional(b.0)))?;
            // The index read forwards where its first key runs the way
            // the aggregate wants it, backwards otherwise
            // (`build_minmax_path`'s pathkey against the index's).
            let descending = self.index_lead_descending(table, &path.name)?;
            let backward = (*func == AggFunc::Max) != descending;
            cost += fractional((*startup, *total));
            let mut node = scan.clone();
            node.details.clear();
            node.props.retain(|(k, _)| k != "Alias");
            explain::scan_path_node(&mut node, Some(path.clone()), table);
            if backward {
                node.name = node
                    .name
                    .replacen(" Scan using ", " Scan Backward using ", 1);
            }
            // Each copy of the relation its own name, the first the
            // alias the statement gave it.
            let base = alias.unwrap_or(table);
            let named = if i == 0 {
                base.to_string()
            } else {
                format!("{base}_{i}")
            };
            if named != table {
                node.name = format!("{} {}", node.name, explain::display_alias(&named));
                node.props.push(("Alias".into(), named));
            }
            let mut node_quals = Vec::with_capacity(quals.len() + 1);
            if !written {
                node_quals.push((not_null, Some(column.name.clone())));
            }
            node_quals.extend(quals.iter().cloned());
            explain::quals_on_scan(&mut node, &node_quals, index_columns);
            let scanned = (*startup, *total, rows, width);
            node.estimate = Some(scanned);
            let mut limit = explain::PlanNode::over("Limit", node);
            limit.estimate = Some(limit_estimate(scanned, 0, 1));
            let n = first + i;
            limit.subplan_name = Some(format!("InitPlan {} (returns ${n})", n + 1));
            inits.push(limit);
        }
        // Each aggregate's output Param, whichever path wins.
        MINMAX_PARAMS.with(|c| c.set(c.get() + calls.len()));
        // `create_minmaxagg_path`, and the InitPlans' cost on the top node
        // (`SS_charge_for_initplans`).
        let startup = cost + init_cost;
        let minmax = (startup, startup + CPU_TUPLE_COST, 1.0, clause.width);
        // `add_path`'s fuzz: within 1% either may be kept, so neither is
        // priced.
        if let Some((scan, index, p)) = plain {
            if costsize::fuzzily_cheaper((p.0, p.1), (minmax.0, minmax.1)) && params.is_empty() {
                return Some(MinMaxPlan::Plain(scan, index, p));
            }
            if !costsize::fuzzily_cheaper((minmax.0, minmax.1), (p.0, p.1)) {
                return None;
            }
        }
        let mut result = explain::PlanNode::new("Result");
        result.estimate = Some(minmax);
        result.init_plans = tree.init_plans.clone();
        result.init_plans.extend(inits);
        Some(MinMaxPlan::InitPlans(Box::new(result)))
    }

    /// Whether `index` on `table` sorts its first key descending (`DESC`,
    /// its `indoption`), by its type's default operator class; `None` for
    /// an index of another class, whose order a `min` or `max` does not
    /// read. Its NULLS ordering does not matter: the scan's `IS NOT NULL`
    /// leaves no NULL to place.
    fn index_lead_descending(&self, table: &str, index: &str) -> Option<bool> {
        // A primary key's is the storage's own `_id` index, ascending.
        if self
            .planner_index_relations()
            .iter()
            .any(|r| r.table.name == table && r.name == index && r.primary)
        {
            return Some(false);
        }
        let stored = self.storage.list_indexes(self.db(), table).ok()?;
        let d = stored
            .into_iter()
            .find(|d| d.get_str("name") == Ok(index))?;
        let default_class = d
            .get_array("sqlOpclasses")
            .ok()
            .and_then(|a| a.first())
            .is_none_or(|v| crate::bson_i64(v).unwrap_or(0) == 0);
        if !default_class {
            return None;
        }
        let shape = self
            .btree_shapes(table)
            .into_iter()
            .find(|s| s.name == index)?;
        Some(shape.descending(0))
    }
}
