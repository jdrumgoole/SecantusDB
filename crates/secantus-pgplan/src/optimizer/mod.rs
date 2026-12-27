//! The planner as a port of PostgreSQL 15's optimizer (decision D1,
//! `tasks/plan-pg-planner-port.md`): Paths built and costed as
//! `allpaths.c`, `indxpath.c`, `costsize.c`, `pathkeys.c` and `equivclass.c`
//! build them, the cheapest kept by `add_path`, made a `Plan` by
//! `create_plan`, and that `Plan` both run and printed by EXPLAIN.
//!
//! Slice 1 takes single-table SELECTs. Until a statement shape is routed
//! here it is planned the old way, and never by both: [`routes`] says which
//! statements this planner takes, and [`PlannerMode`] how the server uses
//! it while the port grows.

pub mod clausesel;
pub mod pathnodes;
pub mod plancat;
pub mod planner;
pub mod predtest;

use crate::{Distinct, Select};

/// How the server uses this planner (`SECANTUS_PG_PLANNER`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlannerMode {
    /// Every statement is planned the old way: the baseline.
    Old,
    /// A statement [`routes`] takes is planned here; one whose table the
    /// catalog declines ([`plancat::Decline`]) falls back to the old way.
    /// The default since the port's EXPLAIN matched the old planner's on
    /// every scenario it routes (PR 4).
    #[default]
    Auto,
    /// As `Auto`, but a decline is an error: what the new planner does not
    /// cover shows up, which is how its coverage is counted.
    New,
    /// Both plan; the old plan runs and the two are recorded side by side,
    /// for comparing against PostgreSQL before anything switches.
    Diff,
}

impl PlannerMode {
    /// The environment variable that chooses the mode.
    pub const VAR: &'static str = "SECANTUS_PG_PLANNER";

    /// `old`, `auto`, `new` or `diff`, case-insensitive; unset or empty
    /// is `Auto`.
    pub fn parse(value: Option<&str>) -> Result<Self, String> {
        let Some(v) = value else {
            return Ok(Self::Auto);
        };
        match v.trim().to_ascii_lowercase().as_str() {
            "old" => Ok(Self::Old),
            "" | "auto" => Ok(Self::Auto),
            "new" => Ok(Self::New),
            "diff" => Ok(Self::Diff),
            other => Err(format!(
                "{}={other:?}: expected old, auto, new or diff",
                Self::VAR
            )),
        }
    }

    /// The mode the environment names, read once by the caller.
    pub fn from_env() -> Result<Self, String> {
        Self::parse(std::env::var(Self::VAR).ok().as_deref())
    }

    /// Whether a statement [`routes`] takes is planned here at all.
    pub fn plans_routed(self) -> bool {
        !matches!(self, Self::Old)
    }
}

/// Why a statement stays with the old planner: the first construct slice 1
/// does not take. Each is a later slice's (the plan's slice table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotRouted {
    /// A FROM-subquery, a set-returning function or a join (slices 3 to 5).
    Source,
    /// Window functions (slice 6).
    Windows,
    /// `DISTINCT` / `DISTINCT ON` (slice 6).
    Distinct,
    /// `FOR UPDATE` and the other locking clauses (slice 6).
    Locking,
    /// `FETCH FIRST ... WITH TIES` (slice 6).
    WithTies,
    /// A computed select-list column.
    ComputedColumn,
    /// An ORDER BY over a computed expression.
    ComputedOrder,
    /// A WHERE that does not lower whole to a filter.
    Residual,
    /// A sub-plan: slice 1 plans top-level statements only.
    NotTopLevel,
    /// `EXPLAIN ANALYZE`, which needs the executor's nodes (slice 2).
    Analyze,
}

/// Whether slice 1 takes this SELECT: one stored table read through a
/// WHERE that lowered whole, its plain columns, ORDER BY over plain
/// columns, LIMIT / OFFSET -- `Ok` -- or the first construct it leaves to
/// the old planner. A table that is not a plain user table (a catalog, a
/// view, a partitioned parent, one with row security) or whose statistics
/// are not modelled is declined later, by the catalog
/// ([`plancat::PlannerCatalog::relation_info`]), since only the server
/// knows that.
pub fn routes(select: &Select, top_level: bool, analyze: bool) -> Result<(), NotRouted> {
    routes_with(select, top_level, analyze, false)
}

/// [`routes`], with a residual WHERE taken where `exprs_cover`: the
/// analysis read each of its conjuncts as an expression clause
/// (`ExplainOptions::scan_expr_quals`), which the planner estimates and
/// costs (`planner::Analysed::expr_quals`). The executor's own plan has
/// no such analysis, so it takes no residual.
pub fn routes_with(
    select: &Select,
    top_level: bool,
    analyze: bool,
    exprs_cover: bool,
) -> Result<(), NotRouted> {
    if select.sub.is_some() || select.series.is_some() || select.join.is_some() {
        return Err(NotRouted::Source);
    }
    if !select.windows.is_empty() {
        return Err(NotRouted::Windows);
    }
    if !matches!(select.distinct, Distinct::None) {
        return Err(NotRouted::Distinct);
    }
    if select.lock.is_some() || !select.lock_clauses.is_empty() {
        return Err(NotRouted::Locking);
    }
    if select.with_ties {
        return Err(NotRouted::WithTies);
    }
    if select.casts.iter().any(Option::is_some) {
        return Err(NotRouted::ComputedColumn);
    }
    // A dropped pseudoconstant key is a computed resjunk entry still
    // (RP-2061), which the path search does not price.
    if select.order.iter().any(|k| k.expr.is_some()) || !select.junk_keys.is_empty() {
        return Err(NotRouted::ComputedOrder);
    }
    if select.residual.is_some() && !exprs_cover {
        return Err(NotRouted::Residual);
    }
    if !top_level {
        return Err(NotRouted::NotTopLevel);
    }
    if analyze {
        return Err(NotRouted::Analyze);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Nulls, OrderKey};
    use bson::doc;

    fn plain() -> Select {
        Select {
            table: "t".into(),
            windows: vec![],
            sub: None,
            series: None,
            join: None,
            columns: vec![("a".into(), "a".into())],
            casts: vec![None],
            filter: doc! {"a": {"$gt": 3}},
            residual: None,
            order: vec![OrderKey {
                junk: false,
                field: "a".into(),
                ascending: true,
                nulls: Nulls::Last,
                jsonb: false,
                bpchar: false,
                expr: None,
            }],
            limit: Some(10),
            offset: 0,
            with_ties: false,
            distinct: Distinct::None,
            lock: None,
            lock_clauses: vec![],
            sort_input: vec![],
            order_targets: vec![],
            junk_keys: vec![],
        }
    }

    #[test]
    fn the_mode_is_old_unless_the_environment_names_another() {
        assert_eq!(PlannerMode::parse(None), Ok(PlannerMode::Auto));
        assert_eq!(PlannerMode::parse(Some("")), Ok(PlannerMode::Auto));
        assert_eq!(PlannerMode::parse(Some("old")), Ok(PlannerMode::Old));
        assert_eq!(PlannerMode::parse(Some(" Auto ")), Ok(PlannerMode::Auto));
        assert_eq!(PlannerMode::parse(Some("NEW")), Ok(PlannerMode::New));
        assert_eq!(PlannerMode::parse(Some("diff")), Ok(PlannerMode::Diff));
        assert!(PlannerMode::parse(Some("fast")).is_err());
        assert!(!PlannerMode::Old.plans_routed());
        assert!(PlannerMode::Diff.plans_routed());
    }

    #[test]
    fn a_plain_single_table_select_routes() {
        assert_eq!(routes(&plain(), true, false), Ok(()));
    }

    #[test]
    fn each_construct_slice_1_leaves_stays_with_the_old_planner() {
        let mut s = plain();
        s.distinct = Distinct::All;
        assert_eq!(routes(&s, true, false), Err(NotRouted::Distinct));

        let mut s = plain();
        s.with_ties = true;
        assert_eq!(routes(&s, true, false), Err(NotRouted::WithTies));

        let mut s = plain();
        s.order[0].expr = Some(crate::ColumnExpr::Const {
            value: bson::Bson::Int32(1),
            result_type: "integer".into(),
        });
        assert_eq!(routes(&s, true, false), Err(NotRouted::ComputedOrder));

        let mut s = plain();
        s.casts = vec![Some(crate::ColumnExpr::Const {
            value: bson::Bson::Int32(1),
            result_type: "integer".into(),
        })];
        assert_eq!(routes(&s, true, false), Err(NotRouted::ComputedColumn));

        let mut s = plain();
        s.residual = Some(crate::ColumnExpr::Const {
            value: bson::Bson::Int32(1),
            result_type: "integer".into(),
        });
        assert_eq!(routes(&s, true, false), Err(NotRouted::Residual));
        assert_eq!(routes_with(&s, true, false, true), Ok(()));

        assert_eq!(routes(&plain(), false, false), Err(NotRouted::NotTopLevel));
        assert_eq!(routes(&plain(), true, true), Err(NotRouted::Analyze));
    }
}
