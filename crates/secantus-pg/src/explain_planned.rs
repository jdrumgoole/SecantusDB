//! `SECANTUS_PG_PLANNER=auto|new`: the EXPLAIN of a statement the planner
//! port takes ([`secantus_pgplan::optimizer::routes`]) prints the port's
//! plan (`tasks/plan-pg-planner-port.md`, PR 4). The plan's nodes are
//! drawn as [`PlanNode`]s, as `ExplainNode` labels them, and the quals,
//! sort keys, alias and VERBOSE lists are put on them by the same
//! functions that put them on the old planner's tree, from the analysed
//! statement's printed clauses: the two cannot print a clause two ways.
//!
//! What the drawing does not model yet leaves the statement to the old
//! planner, in either mode: a statement is routed here only where every
//! fact the old path draws for it is one this drawing draws too.

use secantus_pgplan::optimizer::pathnodes::{Plan, PlanCosts, ScanDirection};
use secantus_pgplan::optimizer::planner::{self, Planned};
use secantus_pgplan::optimizer::{self, PlannerMode};
use secantus_pgplan::{ExplainOptions, Select, Statement};

use crate::explain::{self, PlanNode};
use crate::planner_catalog::ServerCatalog;
use crate::PgHandler;

thread_local! {
    /// How many EXPLAINs are running on this thread: the old planner runs
    /// one inside another for some statements (a `security_barrier` view
    /// read alone, its subquery rewritten), and draws the inner one's tree
    /// into its own. Only the statement the client sent is routed.
    static DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Held for the whole of one EXPLAIN ([`DEPTH`]).
pub(crate) struct Explaining(());

impl Explaining {
    pub(crate) fn enter() -> Self {
        DEPTH.with(|d| d.set(d.get() + 1));
        Explaining(())
    }
}

impl Drop for Explaining {
    fn drop(&mut self) {
        DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// Why the old planner draws a routed statement's EXPLAIN: a fact of the
/// analysed statement that this drawing does not put on the port's plan.
fn undrawn(options: &ExplainOptions) -> Option<&'static str> {
    let o = options;
    [
        (o.analyze, "ANALYZE"),
        (DEPTH.with(|d| d.get()) > 1, "an EXPLAIN inside another"),
        (o.scan_array_quals.is_some(), "an array qual"),
        // A WHERE that lowers whole with its array comparisons as filters
        // is planned as that filter (`plan_explain`, RP-1815); one with a
        // conjunct that lowers no way is not.
        (
            o.scan_array_cmp_filter
                .as_ref()
                .is_some_and(|(_, whole)| !*whole),
            "an array comparison beside a conjunct no filter lowers",
        ),
        (!o.bpchar_bounds.is_empty(), "a bpchar bound"),
        (!o.subquery_quals.is_empty(), "a subquery qual"),
        (o.nullable_gate.is_some(), "a nullable side's gate"),
        (!o.dummy_sides.is_empty(), "a dummy join side"),
        (o.dummy_relation, "a dummy relation"),
        (o.modify_table.is_some(), "a ModifyTable"),
        (o.project_set_result.is_some(), "a ProjectSet"),
        (
            o.series_scan.is_some() || o.series_qual.is_some(),
            "a series",
        ),
        (o.cte_scan_qual.is_some(), "a CTE scan"),
        (
            o.function_scan.is_some()
                || o.function_scan_call.is_some()
                || o.function_scan_where.is_some(),
            "a Function Scan",
        ),
        (o.semi_join.is_some(), "a semi join"),
        (
            !o.join_removals.is_empty() || o.joins_removed,
            "a removed join",
        ),
        (!o.removed_reads.is_empty(), "a removed join's reads"),
        (
            o.barrier_join.is_some() || o.barrier_read.is_some(),
            "a security barrier",
        ),
        (!o.init_plans.is_empty(), "an InitPlan"),
        (!o.target_init_plans.is_empty(), "a select list InitPlan"),
        (o.verbose_agg.is_some(), "an aggregate's VERBOSE lists"),
        (o.verbose_join.is_some(), "a join's VERBOSE lists"),
        (o.verbose_chain.is_some(), "a join chain's VERBOSE lists"),
        (o.verbose_nested.is_some(), "a nested join's VERBOSE lists"),
        (o.from_less_agg_input.is_some(), "a FROM-less aggregate"),
        (
            explain::tree_capture_pending() || explain::cte_plans_pending(),
            "a plan another EXPLAIN draws",
        ),
    ]
    .into_iter()
    .find_map(|(undrawn, what)| undrawn.then_some(what))
}

fn estimate(c: &PlanCosts) -> crate::scan_estimate::Estimate {
    (c.startup, c.total, c.rows, c.width)
}

/// The port's `plan` as the old planner's tree draws the same nodes:
/// `table` is the relation's storage key, which [`explain::name_relations`]
/// names; `sort_key` the text of the Sort's keys. `None` for a node the
/// drawing does not have yet.
fn draw(planned: &Planned, plan: &Plan, table: &str, sort_key: &str) -> Option<PlanNode> {
    let index = |i: usize| planned.index_name(i).map(str::to_string);
    let mut node = match plan {
        Plan::SeqScan { .. } => {
            let mut n = PlanNode::new(format!("Seq Scan on {table}"));
            n.props.push(("Relation Name".into(), table.to_string()));
            n
        }
        Plan::IndexScan {
            index: i,
            direction,
            index_only,
            ..
        } => {
            let name = index(*i)?;
            let kind = if *index_only {
                "Index Only Scan"
            } else {
                "Index Scan"
            };
            let back = if *direction == ScanDirection::Backward {
                " Backward"
            } else {
                ""
            };
            let mut n = PlanNode::new(format!("{kind}{back} using {name} on {table}"));
            n.props.push(("Index Name".into(), name));
            n.props.push(("Relation Name".into(), table.to_string()));
            n
        }
        Plan::BitmapHeapScan { bitmap, .. } => {
            let mut n = PlanNode::over(
                format!("Bitmap Heap Scan on {table}"),
                draw(planned, bitmap, table, sort_key)?,
            );
            n.props.push(("Relation Name".into(), table.to_string()));
            n
        }
        Plan::BitmapIndexScan {
            costs, index: i, ..
        } => {
            return Some(explain::bitmap_index_scan(&index(*i)?, estimate(costs)));
        }
        Plan::BitmapOr { inputs, .. } => {
            let mut n = PlanNode::new("BitmapOr");
            for input in inputs {
                n.children.push(draw(planned, input, table, sort_key)?);
            }
            n
        }
        // Its arms' quals are not drawn yet.
        Plan::BitmapAnd { .. } | Plan::IncrementalSort { .. } => return None,
        Plan::Sort { input, .. } => {
            let mut n = PlanNode::over("Sort", draw(planned, input, table, sort_key)?);
            n.details.push(("Sort Key".into(), sort_key.to_string()));
            n
        }
        Plan::Limit { input, .. } => {
            PlanNode::over("Limit", draw(planned, input, table, sort_key)?)
        }
        Plan::Result {
            one_time_filter,
            one_time_false,
            input,
            ..
        } => {
            if !one_time_filter.is_empty() || !one_time_false {
                return None;
            }
            let mut n = PlanNode::new("Result");
            if let Some(input) = input {
                n.children.push(draw(planned, input, table, sort_key)?);
            }
            n
        }
    };
    let costs = match plan {
        Plan::SeqScan { costs, .. }
        | Plan::IndexScan { costs, .. }
        | Plan::BitmapHeapScan { costs, .. }
        | Plan::BitmapIndexScan { costs, .. }
        | Plan::BitmapAnd { costs, .. }
        | Plan::BitmapOr { costs, .. }
        | Plan::Sort { costs, .. }
        | Plan::IncrementalSort { costs, .. }
        | Plan::Limit { costs, .. }
        | Plan::Result { costs, .. } => costs,
    };
    node.estimate = Some(estimate(costs));
    Some(node)
}

impl PgHandler {
    /// Under `auto` or `new`, the port's plan of the EXPLAINed `inner`,
    /// drawn with its quals, sort keys and VERBOSE lists, ready for the
    /// relations to be named and the tree printed; `None` where the old
    /// planner draws it. Under `new`, a statement the port routes but
    /// declines is an error, which is how the port's coverage is counted.
    pub(crate) fn explain_planned(
        &self,
        inner: &Statement,
        options: &ExplainOptions,
    ) -> pgwire::error::PgWireResult<Option<PlanNode>> {
        let mode = crate::planner_diff::mode();
        if !matches!(mode, PlannerMode::Auto | PlannerMode::New) {
            return Ok(None);
        }
        let Statement::Select(select) = inner else {
            return Ok(None);
        };
        let exprs_cover = options.scan_expr_quals.is_some();
        if optimizer::routes_with(select, true, options.analyze, exprs_cover).is_err()
            || undrawn(options).is_some()
        {
            return Ok(None);
        }
        let planned = match planner::plan_select(
            select,
            planner::Analysed {
                one_time_false: options.one_time_false,
                dummy_relation: options.dummy_relation,
                in_lengths: &options.scan_in_lengths,
                expr_quals: options.scan_expr_quals.as_deref(),
                gating_cost: options.gating_qual.as_ref().map(|(_, cost)| *cost),
            },
            &ServerCatalog::new(self),
            &|field: &str, regex: &str, insensitive: bool, negated: bool| {
                options
                    .scan_patterns
                    .iter()
                    .find(|p| {
                        p.field == field
                            && p.regex == regex
                            && p.insensitive == insensitive
                            && p.negated == negated
                    })
                    .map(|p| (p.pattern.clone(), p.insensitive, p.is_regex))
            },
        ) {
            Ok(planned) => planned,
            Err(decline) if mode == PlannerMode::New => {
                return Err(Self::err(&secantus_pgplan::Error::Unsupported(format!(
                    "the new planner declined this statement: {decline:?}"
                ))));
            }
            Err(_) => return Ok(None),
        };
        // The executor reads the table with the scan it plans from the
        // statement alone (`client_scan`), which knows no IN list's NULLs
        // and no pattern: where that plan reads it another way, the old
        // planner draws this EXPLAIN, and EXPLAIN and the rows returned
        // cannot be two answers (RP-1120).
        let executed = if select.residual.is_some() {
            // The executor plans no residual (`routes_for_executor`): it
            // reads the table as the old planner picks from the lowered
            // filter alone.
            self.executor_scan(&select.table, &select.filter)
                .as_ref()
                .and_then(priced_scan_of)
        } else {
            self.plan_for_executor(select).as_ref().and_then(scan_of)
        };
        if executed != scan_of(&planned) {
            return Ok(None);
        }
        // Each ORDER BY key as the analysis printed it.
        let written: Vec<String> = match &options.sort_keys {
            Some(keys) if keys.len() == select.order.len() => keys.clone(),
            _ => select
                .order
                .iter()
                .map(|k| explain::order_key_text(select, k))
                .collect(),
        };
        let Some(mut tree) = draw_planned(&planned, &written, options) else {
            return Ok(None);
        };
        // The old path's own steps, in its order.
        let relations = self.index_relations();
        // An index over a column's sort key under its nondeterministic
        // collation is the column's, as the port plans it (RP-1838).
        let index_columns = |name: &str| match self.collated_index_column(&relations, name) {
            Some(column) => vec![column],
            None => self.index_columns_of(&relations, name),
        };
        explain::attach_scan_quals(
            &mut tree,
            &options.scan_quals,
            &options.scan_qual_ranks,
            &options.scan_or_arms,
            &index_columns,
        );
        explain::attach_scan_alias(&mut tree, &options.scan_alias);
        // A key a WHERE constant fixed is no Sort Key, but VERBOSE still
        // prints it as a resjunk entry of the scan's target list (RP-1348).
        let fixed = planned.info.order_kept.len() < select.order.len();
        explain::attach_verbose(
            &mut tree,
            &options.verbose_scan,
            fixed.then_some(written.as_slice()),
        );
        explain::number_query_relations(&mut tree);
        Ok(Some(tree))
    }
}

/// The port's plan as a tree, its Sort Key the ORDER BY's keys the
/// planner kept, from `written`, each key as the analysis printed it.
fn draw_planned(
    planned: &Planned,
    written: &[String],
    options: &ExplainOptions,
) -> Option<PlanNode> {
    let table = planned.rel()?.table.clone();
    let kept: Vec<&str> = planned
        .info
        .order_kept
        .iter()
        .map(|&at| written.get(at).map(String::as_str))
        .collect::<Option<_>>()?;
    let mut tree = draw(planned, &planned.plan, &table, &kept.join(", "))?;
    // A gate of several `false`s prints them ANDed (`gate_scan`).
    if options.one_time_false > 0 {
        let gate = find_result(&mut tree)?;
        let filter = if options.one_time_false == 1 {
            "false".to_string()
        } else {
            format!("({})", vec!["false"; options.one_time_false].join(" AND "))
        };
        gate.details.push(("One-Time Filter".into(), filter));
    }
    // The WHERE's pseudoconstant conjuncts (RP-2138), as the analysis
    // printed them.
    if let Some((filter, _)) = &options.gating_qual {
        if options.one_time_false > 0 {
            return None;
        }
        let gate = find_result(&mut tree)?;
        gate.details
            .push(("One-Time Filter".into(), filter.clone()));
    }
    Some(tree)
}

/// How a plan reads its one relation, which is what decides the order its
/// rows come back in.
#[derive(Debug, PartialEq)]
enum ScanOf {
    Seq,
    /// A plain or index-only scan of the named index, in its order.
    Index {
        name: String,
        backward: bool,
    },
    /// A bitmap heap scan, its first index's name: heap order.
    Bitmap(String),
}

fn scan_of(planned: &Planned) -> Option<ScanOf> {
    fn walk(planned: &Planned, plan: &Plan) -> Option<ScanOf> {
        match plan {
            Plan::SeqScan { .. } => Some(ScanOf::Seq),
            Plan::IndexScan {
                index, direction, ..
            } => Some(ScanOf::Index {
                name: planned.index_name(*index)?.to_string(),
                backward: *direction == ScanDirection::Backward,
            }),
            Plan::BitmapHeapScan { bitmap, .. } => {
                let mut b = bitmap.as_ref();
                loop {
                    match b {
                        Plan::BitmapIndexScan { index, .. } => {
                            return Some(ScanOf::Bitmap(planned.index_name(*index)?.to_string()));
                        }
                        Plan::BitmapAnd { inputs, .. } | Plan::BitmapOr { inputs, .. } => {
                            b = inputs.first()?;
                        }
                        _ => return None,
                    }
                }
            }
            Plan::BitmapIndexScan { .. } | Plan::BitmapAnd { .. } | Plan::BitmapOr { .. } => None,
            Plan::Sort { input, .. }
            | Plan::IncrementalSort { input, .. }
            | Plan::Limit { input, .. } => walk(planned, input),
            Plan::Result { input, .. } => walk(planned, input.as_deref()?),
        }
    }
    walk(planned, &planned.plan)
}

thread_local! {
    /// The SELECT the client sent, while it runs, where the port routes
    /// it: the executor reads its table with the scan the port plans.
    static CLIENT_SELECT: std::cell::RefCell<Option<Select>> =
        const { std::cell::RefCell::new(None) };
    /// How many statements are running on this thread, one inside another.
    static STATEMENT_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Held while one statement runs ([`PgHandler::enter_statement`]).
pub(crate) struct Statementing(());

impl Drop for Statementing {
    fn drop(&mut self) {
        let depth = STATEMENT_DEPTH.with(|d| {
            d.set(d.get().saturating_sub(1));
            d.get()
        });
        if depth == 0 {
            CLIENT_SELECT.with(|c| c.borrow_mut().take());
        }
    }
}

impl PgHandler {
    /// Enter `stmt`: where it is the outermost statement, a SELECT the
    /// port routes, it is kept for [`Self::client_scan`] until it ends.
    pub(crate) fn enter_statement(&self, stmt: &Statement) -> Statementing {
        let depth = STATEMENT_DEPTH.with(|d| {
            d.set(d.get() + 1);
            d.get()
        });
        if depth == 1 {
            let routed = match stmt {
                Statement::Select(sel) if Self::routes_for_executor(sel) => Some(sel.clone()),
                _ => None,
            };
            CLIENT_SELECT.with(|c| *c.borrow_mut() = routed);
        }
        Statementing(())
    }

    fn routes_for_executor(sel: &Select) -> bool {
        matches!(
            crate::planner_diff::mode(),
            PlannerMode::Auto | PlannerMode::New
        ) && optimizer::routes(sel, true, false).is_ok()
    }

    /// The port's plan of `select` from the statement alone, as the
    /// executor plans it: no analysis' facts (an IN list's NULLs, a
    /// pattern) beside it.
    fn plan_for_executor(&self, select: &Select) -> Option<Planned> {
        planner::plan_select(
            select,
            planner::Analysed::default(),
            &ServerCatalog::new(self),
            &|_: &str, _: &str, _: bool, _: bool| None,
        )
        .ok()
    }

    /// The scan the executor reads `table` through `filter` with, where
    /// they are the routed SELECT the client sent (`select`, or the one
    /// [`Self::enter_statement`] kept): the port plan's scan, as the
    /// executor's scans are named. `None` leaves the choice to the old
    /// planner's [`Self::executor_scan`] (a plan the port declines, a
    /// backward scan, an index other than a B-tree).
    pub(crate) fn client_scan(
        &self,
        table: &str,
        filter: &bson::Document,
        select: Option<&Select>,
    ) -> Option<crate::serializable::PricedScan> {
        use crate::serializable::{PricedScan, ScanIndex};
        let kept = match select {
            Some(sel) if STATEMENT_DEPTH.with(|d| d.get()) == 0 => {
                Self::routes_for_executor(sel).then(|| sel.clone())
            }
            _ => CLIENT_SELECT.with(|c| c.borrow().clone()),
        }?;
        if kept.table != table || kept.filter != *filter {
            return None;
        }
        let planned = self.plan_for_executor(&kept)?;
        let btree = |name: &str| {
            self.btree_shapes(table)
                .into_iter()
                .find(|s| s.name == name)
                .map(ScanIndex::Btree)
        };
        match scan_of(&planned)? {
            ScanOf::Seq => Some(PricedScan::Seq),
            ScanOf::Index {
                name,
                backward: false,
            } => btree(&name).map(PricedScan::Index),
            ScanOf::Index { backward: true, .. } => None,
            ScanOf::Bitmap(name) => btree(&name).map(PricedScan::Bitmap),
        }
    }
}

/// How the old executor's `scan` reads its relation, as [`scan_of`] names a
/// plan's; `None` for a scan no port plan draws (a hash index, an access
/// method's).
fn priced_scan_of(scan: &crate::serializable::PricedScan) -> Option<ScanOf> {
    use crate::serializable::{PricedScan, ScanIndex};
    match scan {
        PricedScan::Seq => Some(ScanOf::Seq),
        PricedScan::Index(ScanIndex::Btree(shape)) => Some(ScanOf::Index {
            name: shape.name.clone(),
            backward: false,
        }),
        PricedScan::Bitmap(ScanIndex::Btree(shape)) => Some(ScanOf::Bitmap(shape.name.clone())),
        _ => None,
    }
}

/// The gating Result of a drawn plan.
fn find_result(n: &mut PlanNode) -> Option<&mut PlanNode> {
    if n.name == "Result" {
        return Some(n);
    }
    n.children.iter_mut().find_map(find_result)
}
