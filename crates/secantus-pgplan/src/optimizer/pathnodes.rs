//! The planner's working data, after PostgreSQL 15's `pathnodes.h`:
//! [`PlannerInfo`] for the query, a [`RelOptInfo`] per relation, a
//! [`RestrictInfo`] per qual, [`EquivalenceClass`]es and [`PathKey`]s for
//! what is known equal and how rows are ordered, the [`Path`]s considered,
//! and the [`Plan`] `create_plan` makes of the cheapest.
//!
//! Slice 1 holds what a single-table SELECT needs. Each later slice adds
//! the variants its constructs need, never a second structure beside these.

use super::plancat::{IndexOptInfo, PlannerSettings};

/// A set of relations by range-table index (`Relids`, a `Bitmapset`).
/// Sixty-four relations is past PostgreSQL's own GEQO threshold (12), from
/// which this planner refuses a query rather than search it.
pub type Relids = u64;

/// The single relation `relid` as a [`Relids`].
pub fn relid_set(relid: usize) -> Relids {
    1u64 << relid
}

/// `QualCost`: a qual's cost to set up and to run per row.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct QualCost {
    pub startup: f64,
    pub per_tuple: f64,
}

/// One qual, as `make_restrictinfo` wraps it.
#[derive(Debug, Clone, PartialEq)]
pub struct RestrictInfo {
    /// Its position among the quals as written (`rinfo_serial`), which
    /// orders equal-cost quals.
    pub serial: u32,
    /// How EXPLAIN prints it, unqualified and qualified by the relation.
    pub printed: String,
    pub printed_qualified: String,
    /// The relations it reads (`required_relids`).
    pub required_relids: Relids,
    /// It reads no relation and no volatile function: decided once, before
    /// any scan (a `One-Time Filter`).
    pub pseudoconstant: bool,
    /// `clause_selectivity`'s answer, cached as `norm_selec` is.
    pub norm_selec: Option<f64>,
    /// `cost_qual_eval`'s answer, cached as `eval_cost` is.
    pub eval_cost: QualCost,
    /// The equivalence class it made, for an equality that made one.
    pub left_ec: Option<usize>,
}

/// One member of an equivalence class.
#[derive(Debug, Clone, PartialEq)]
pub enum EcMemberExpr {
    /// A relation's column, by stored field.
    Var { relid: usize, field: String },
    /// A constant, as written.
    Const(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct EcMember {
    pub expr: EcMemberExpr,
    pub relids: Relids,
    pub is_const: bool,
}

/// `EquivalenceClass`: expressions known equal, under one collation and one
/// set of btree operator families.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct EquivalenceClass {
    pub members: Vec<EcMember>,
    pub has_const: bool,
    /// The btree operator families its equality belongs to, by oid.
    pub opfamilies: Vec<u32>,
    pub collation: Option<String>,
    /// The serials of the quals that made it (`ec_sources`).
    pub sources: Vec<u32>,
}

/// A sort direction, as a btree strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    /// `BTLessStrategyNumber`: ascending.
    Less,
    /// `BTGreaterStrategyNumber`: descending.
    Greater,
}

/// `PathKey`: one sort key, as the equivalence class it sorts by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathKey {
    /// Index into [`PlannerInfo::eq_classes`].
    pub eclass: usize,
    pub opfamily: u32,
    pub strategy: Strategy,
    pub nulls_first: bool,
}

/// The fields every path has (`Path` itself).
#[derive(Debug, Clone, PartialEq)]
pub struct PathCommon {
    /// The relation it produces, as [`Relids`].
    pub parent: Relids,
    pub rows: f64,
    pub startup_cost: f64,
    pub total_cost: f64,
    /// How its rows come out ordered.
    pub pathkeys: Vec<PathKey>,
    /// The outer relations a parameterized path needs (`param_info`).
    pub required_outer: Relids,
}

/// An index qual: the qual and the index column it matched
/// (`IndexClause`).
#[derive(Debug, Clone, PartialEq)]
pub struct IndexClause {
    pub rinfo: u32,
    pub indexcol: usize,
}

/// Which way an index is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanDirection {
    Forward,
    Backward,
}

/// A bitmap's tree of index scans (`bitmapqual`).
#[derive(Debug, Clone, PartialEq)]
pub enum BitmapQual {
    Index {
        index: usize,
        clauses: Vec<IndexClause>,
        rows: f64,
        cost: f64,
    },
    And {
        inputs: Vec<BitmapQual>,
        rows: f64,
        cost: f64,
    },
    Or {
        inputs: Vec<BitmapQual>,
        rows: f64,
        cost: f64,
    },
}

/// The paths slice 1 builds.
#[derive(Debug, Clone, PartialEq)]
pub enum Path {
    SeqScan(PathCommon),
    IndexScan {
        common: PathCommon,
        /// Index into the relation's [`RelOptInfo::indexes`].
        index: usize,
        clauses: Vec<IndexClause>,
        direction: ScanDirection,
        index_only: bool,
    },
    BitmapHeapScan {
        common: PathCommon,
        bitmap: BitmapQual,
    },
    Sort {
        common: PathCommon,
        input: Box<Path>,
    },
    IncrementalSort {
        common: PathCommon,
        input: Box<Path>,
        /// The leading pathkeys the input is already sorted by.
        presorted: usize,
    },
    Limit {
        common: PathCommon,
        input: Box<Path>,
        offset: i64,
        count: Option<i64>,
    },
    /// A `Result` with no input: a WHERE proven false before any scan.
    Result {
        common: PathCommon,
        one_time_false: bool,
    },
}

impl Path {
    /// The fields every path has.
    pub fn common(&self) -> &PathCommon {
        match self {
            Path::SeqScan(c) => c,
            Path::IndexScan { common, .. }
            | Path::BitmapHeapScan { common, .. }
            | Path::Sort { common, .. }
            | Path::IncrementalSort { common, .. }
            | Path::Limit { common, .. }
            | Path::Result { common, .. } => common,
        }
    }
}

/// `RelOptInfo` for a base relation.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RelOptInfo {
    pub relid: usize,
    /// The stored table it reads.
    pub table: String,
    /// The rows it is estimated to return, after its quals.
    pub rows: f64,
    /// Its output's average width in bytes (`reltarget->width`).
    pub width: i64,
    pub pages: f64,
    pub tuples: f64,
    pub allvisfrac: f64,
    pub indexes: Vec<IndexOptInfo>,
    /// Its quals, by serial ([`PlannerInfo::quals`]).
    pub baserestrictinfo: Vec<u32>,
    pub baserestrictcost: QualCost,
    pub pathlist: Vec<Path>,
    /// Indexes into `pathlist`.
    pub cheapest_startup: Option<usize>,
    pub cheapest_total: Option<usize>,
}

/// `PlannerInfo`: the query being planned.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PlannerInfo {
    /// By range-table index, from 1 as PostgreSQL's are; 0 is unused.
    pub rels: Vec<Option<RelOptInfo>>,
    /// Every qual, by serial.
    pub quals: Vec<RestrictInfo>,
    pub eq_classes: Vec<EquivalenceClass>,
    /// The ORDER BY, as pathkeys (`query_pathkeys`).
    pub query_pathkeys: Vec<PathKey>,
    /// The place in the ORDER BY of each of [`Self::query_pathkeys`]: the
    /// keys `pathkey_is_redundant` did not drop, which a Sort prints.
    pub order_kept: Vec<usize>,
    /// The fraction of the rows the query is expected to fetch
    /// (`tuple_fraction`): 1 for all, below 1 under a LIMIT.
    pub tuple_fraction: f64,
    /// A LIMIT's count plus offset, where there is one (`limit_tuples`).
    pub limit_tuples: Option<f64>,
    pub settings: PlannerSettings,
    /// A `false` pseudoconstant, from a column `=` two different constants
    /// (`generate_base_implied_equalities_const`): the scan is gated by a
    /// Result whose One-Time Filter is `false`.
    pub one_time_false: bool,
    /// The WHERE's pseudoconstant conjuncts gate the scan (RP-2138): a
    /// Result over it, which the EXPLAIN prints them on.
    pub gated: bool,
}

/// A plan node's estimates, as EXPLAIN prints them.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PlanCosts {
    pub startup: f64,
    pub total: f64,
    pub rows: f64,
    pub width: i64,
}

/// What `create_plan` makes of the cheapest path: what EXPLAIN prints and
/// what the executor follows. The quals are by serial
/// ([`PlannerInfo::quals`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Plan {
    SeqScan {
        costs: PlanCosts,
        relid: usize,
        filter: Vec<u32>,
    },
    IndexScan {
        costs: PlanCosts,
        relid: usize,
        index: usize,
        index_cond: Vec<u32>,
        filter: Vec<u32>,
        direction: ScanDirection,
        index_only: bool,
    },
    BitmapHeapScan {
        costs: PlanCosts,
        relid: usize,
        recheck: Vec<u32>,
        filter: Vec<u32>,
        bitmap: Box<Plan>,
    },
    BitmapIndexScan {
        costs: PlanCosts,
        index: usize,
        index_cond: Vec<u32>,
    },
    BitmapAnd {
        costs: PlanCosts,
        inputs: Vec<Plan>,
    },
    BitmapOr {
        costs: PlanCosts,
        inputs: Vec<Plan>,
    },
    Sort {
        costs: PlanCosts,
        keys: Vec<PathKey>,
        input: Box<Plan>,
    },
    IncrementalSort {
        costs: PlanCosts,
        keys: Vec<PathKey>,
        presorted: usize,
        input: Box<Plan>,
    },
    Limit {
        costs: PlanCosts,
        offset: i64,
        count: Option<i64>,
        input: Box<Plan>,
    },
    /// A Result: gating `input` by its One-Time Filter
    /// (`create_gating_plan`), or with no input.
    Result {
        costs: PlanCosts,
        one_time_filter: Vec<u32>,
        one_time_false: bool,
        input: Option<Box<Plan>>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relation_set_is_one_bit_per_range_table_index() {
        assert_eq!(relid_set(1), 0b10);
        assert_eq!(relid_set(1) | relid_set(3), 0b1010);
    }

    #[test]
    fn every_path_has_its_common_fields() {
        let c = PathCommon {
            parent: relid_set(1),
            rows: 10.0,
            startup_cost: 0.0,
            total_cost: 35.5,
            pathkeys: vec![],
            required_outer: 0,
        };
        let sort = Path::Sort {
            common: PathCommon {
                total_cost: 40.0,
                ..c.clone()
            },
            input: Box::new(Path::SeqScan(c.clone())),
        };
        assert_eq!(sort.common().total_cost, 40.0);
        assert_eq!(Path::SeqScan(c).common().rows, 10.0);
    }

    #[test]
    fn the_settings_default_to_postgresqls() {
        let info = PlannerInfo::default();
        assert!(info.settings.enable_seqscan);
        assert!(info.settings.enable_incremental_sort);
    }
}
