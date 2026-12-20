//! What the planner reads about a table, as `plancat.c`'s
//! `get_relation_info` gathers it: its size, its columns' statistics, its
//! indexes, and the planner settings in force.
//!
//! This crate does no I/O, so the server answers through
//! [`PlannerCatalog`]. It is read at execute time, not when a statement is
//! parsed: statistics change, and a cached template must not freeze them.

use crate::colstats::Slots;
use crate::hashagg::ColumnStats;

/// Why a table is not planned here, so its statement falls back to the old
/// planner (or, under `SECANTUS_PG_PLANNER=new`, is an error).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decline {
    /// Not a plain user table: a catalog, a view, a partitioned or
    /// inheritance parent, or one under row-level security.
    NotPlainTable,
    /// Its size or statistics are not modelled yet: VACUUM's estimate, an
    /// ANALYZE over part of the table. The text says which.
    Unmodelled(String),
    /// An index kind slice 1 does not build paths for (GIN, GiST, BRIN, an
    /// expression index). The text names it.
    UnsupportedIndex(String),
}

/// One column of a table, by its stored field.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnInfo {
    pub field: String,
    /// Its declared type, by name.
    pub pg_type: String,
    /// Its average width in bytes (`get_attavgwidth`): ANALYZE's `stawidth`
    /// where it stored one, otherwise `get_typavgwidth` of its type.
    pub avg_width: i64,
    /// `pg_statistic`'s scalars, where ANALYZE recorded them.
    pub stats: Option<ColumnStats>,
    /// Its most common values, histogram and correlation.
    pub slots: Option<Slots>,
    /// The column alone is unique (a single-column unique index or key).
    pub unique: bool,
}

/// An index access method slice 1 builds paths for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexKind {
    Btree,
    Hash,
}

/// One index key column, as `IndexOptInfo` carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexColumn {
    pub field: String,
    /// `DESC`: `reverse_sort` in `IndexOptInfo`.
    pub descending: bool,
    /// `NULLS FIRST`.
    pub nulls_first: bool,
}

/// An index, as `get_relation_info` builds its `IndexOptInfo`.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexOptInfo {
    pub name: String,
    pub kind: IndexKind,
    /// Its key columns, in order.
    pub columns: Vec<IndexColumn>,
    /// `INCLUDE` columns: returned by an index-only scan, never searched.
    pub include: Vec<String>,
    pub unique: bool,
    /// `pages`, `tuples` and the B-tree's `tree_height`.
    pub pages: f64,
    pub tuples: f64,
    pub tree_height: u32,
    /// A partial index's predicate, as the WHERE clause it was written
    /// with; `None` for a full index.
    pub predicate: Option<String>,
}

/// A table as the planner sees it (`RelOptInfo`'s inputs).
#[derive(Debug, Clone, PartialEq)]
pub struct RelationInfo {
    /// `estimate_rel_size`'s pages and tuples.
    pub pages: f64,
    pub tuples: f64,
    /// `relallvisible` over the pages now, at most 1.
    pub allvisfrac: f64,
    pub columns: Vec<ColumnInfo>,
    pub indexes: Vec<IndexOptInfo>,
}

/// The `enable_*` settings path building honours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlannerSettings {
    pub enable_seqscan: bool,
    pub enable_indexscan: bool,
    pub enable_indexonlyscan: bool,
    pub enable_bitmapscan: bool,
    pub enable_sort: bool,
    pub enable_incremental_sort: bool,
}

impl Default for PlannerSettings {
    /// PostgreSQL's defaults: every one on.
    fn default() -> Self {
        Self {
            enable_seqscan: true,
            enable_indexscan: true,
            enable_indexonlyscan: true,
            enable_bitmapscan: true,
            enable_sort: true,
            enable_incremental_sort: true,
        }
    }
}

/// The server's side of `get_relation_info`.
pub trait PlannerCatalog {
    /// The table's size, columns and indexes, or why it is not planned
    /// here.
    fn relation_info(&self, table: &str) -> Result<RelationInfo, Decline>;

    /// `get_actual_variable_range`: a column's current least and greatest
    /// keys, read only when an estimate needs them (it reads an index end).
    fn actual_range(&self, table: &str, field: &str) -> Option<(Vec<u8>, Vec<u8>)>;

    /// The planner settings of the session.
    fn settings(&self) -> PlannerSettings;
}
