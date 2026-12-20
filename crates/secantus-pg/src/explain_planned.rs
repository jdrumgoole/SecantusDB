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
use secantus_pgplan::{ExplainOptions, Statement};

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
        (o.scan_expr_quals.is_some(), "an expression qual"),
        (o.scan_array_cmp_filter.is_some(), "an array comparison"),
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
        if optimizer::routes(select, true, options.analyze).is_err() || undrawn(options).is_some() {
            return Ok(None);
        }
        let planned = match planner::plan_select(
            select,
            planner::Analysed {
                one_time_false: options.one_time_false,
                dummy_relation: options.dummy_relation,
                in_lengths: &options.scan_in_lengths,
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
        let index_columns = |name: &str| self.index_columns_of(&relations, name);
        explain::attach_scan_quals(
            &mut tree,
            &options.scan_quals,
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
    Some(tree)
}

/// The gating Result of a drawn plan.
fn find_result(n: &mut PlanNode) -> Option<&mut PlanNode> {
    if n.name == "Result" {
        return Some(n);
    }
    n.children.iter_mut().find_map(find_result)
}
