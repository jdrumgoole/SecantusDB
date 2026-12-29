//! The server's side of the planner port's `get_relation_info`
//! ([`secantus_pgplan::optimizer::plancat::PlannerCatalog`]): a table's size,
//! its columns' statistics and its indexes, read from the store and the
//! catalog the old planner reads, so both planners start from one picture.

use bson::Document;
use secantus_pgplan::optimizer::plancat::{
    ColumnInfo, Decline, IndexColumn, IndexKind, IndexOptInfo, PlannerCatalog, PlannerSettings,
    RelationInfo,
};

use crate::PgHandler;

/// The planner's catalog over one connection's view of the store.
pub(crate) struct ServerCatalog<'a> {
    handler: &'a PgHandler,
}

impl<'a> ServerCatalog<'a> {
    pub(crate) fn new(handler: &'a PgHandler) -> Self {
        Self { handler }
    }
}

impl PlannerCatalog for ServerCatalog<'_> {
    fn relation_info(&self, table: &str) -> Result<RelationInfo, Decline> {
        let h = self.handler;
        // Only a plain user table: one the SQL catalog defines (not a
        // system catalog, nor a view), with no partitions or inheritance
        // children to expand, and no row-level security to add quals.
        let defs = h
            .shared_table_defs()
            .map_err(|e| Decline::Unmodelled(format!("catalog read failed: {e:?}")))?;
        let Some(def) = defs.iter().find(|d| d.name == table) else {
            return Err(Decline::NotPlainTable);
        };
        if crate::partition::is_partitioned(def)
            || defs.iter().any(|d| {
                d.extra
                    .get_array("inherits")
                    .is_ok_and(|a| a.iter().any(|p| p.as_str() == Some(table)))
            })
            || h.rls_enabled_docs()
                .iter()
                .any(|d| d.get_str("_id") == Ok(table))
        {
            return Err(Decline::NotPlainTable);
        }
        let counted: std::cell::OnceCell<Option<usize>> = std::cell::OnceCell::new();
        let count = || {
            *counted.get_or_init(|| {
                h.storage
                    .count_matching(h.db(), table, &Document::new(), None)
                    .ok()
            })
        };
        let pt = h.planner_table_lazy(table, &count).ok_or_else(|| {
            Decline::Unmodelled("its size or statistics (estimate_rel_size)".into())
        })?;
        let columns = pt
            .def
            .columns
            .iter()
            .map(|c| {
                let field = c.field();
                let analyzed = pt.analyzed.as_ref().and_then(|a| a.get(&field)?.as_ref());
                let entry = pt.analyzed.as_ref().and_then(|a| a.get(&field));
                ColumnInfo {
                    unique: pt.unique.contains(&field),
                    facts: h.column_facts(c),
                    collation: h.column_locale_collation(c),
                    unmodelled: matches!(entry, Some(None)),
                    stats: analyzed.map(|a| a.stats),
                    slots: analyzed.and_then(|a| a.slots.clone()),
                    avg_width: PgHandler::column_avg_width(c, analyzed),
                    pg_type: c.pg_type.clone(),
                    field,
                }
            })
            .collect();
        Ok(RelationInfo {
            pages: pt.pages,
            tuples: pt.tuples,
            allvisfrac: pt.allvisfrac,
            columns,
            indexes: self.indexes(table, &pt, &count)?,
        })
    }

    fn actual_range(&self, table: &str, field: &str) -> Option<(Vec<u8>, Vec<u8>)> {
        let def = self.handler.lookup(table)?;
        let c = def.columns.iter().find(|c| c.field() == field)?;
        self.handler.actual_range(table, c)
    }

    fn stats_key(&self, pg_type: &str, value: &bson::Bson) -> Option<Vec<u8>> {
        PgHandler::stats_key(pg_type.trim_start_matches("pg_catalog."), value)
    }

    fn written_bound(
        &self,
        table: &str,
        field: &str,
        op: secantus_pgplan::colstats::Op,
        key: &[u8],
    ) -> Option<Vec<u8>> {
        crate::scan_estimate::explain_bpchar_bound(table, field, op, key)
    }

    fn settings(&self) -> PlannerSettings {
        let on = |name: &str| !self.handler.setting_is(name, "off");
        PlannerSettings {
            enable_seqscan: on("enable_seqscan"),
            enable_indexscan: on("enable_indexscan"),
            enable_indexonlyscan: on("enable_indexonlyscan"),
            enable_bitmapscan: on("enable_bitmapscan"),
            enable_sort: on("enable_sort"),
            enable_incremental_sort: on("enable_incremental_sort"),
            work_mem_kb: self.handler.kb_setting("work_mem", 4096),
        }
    }
}

impl ServerCatalog<'_> {
    /// Each ready index as `get_relation_info` lists it: a B-tree with its
    /// model's pages and root level, a hash index with its metapage's
    /// pages. Any other index (GIN, GiST, BRIN, SP-GiST, one keyed on an
    /// expression) declines the table, since its paths are not built yet.
    fn indexes(
        &self,
        table: &str,
        pt: &crate::PlannerTable,
        count: &dyn Fn() -> Option<usize>,
    ) -> Result<Vec<IndexOptInfo>, Decline> {
        let h = self.handler;
        let btrees = h.btree_shapes(table);
        let hashes = h.hash_shapes(table);
        let stored = h.storage.list_indexes(h.db(), table).unwrap_or_default();
        let predicate_of = |name: &str| {
            stored
                .iter()
                .find(|d| d.get_str("name") == Ok(name))
                .and_then(|d| {
                    d.get_str("sqlPredicate")
                        .ok()
                        .or_else(|| d.get_document("options").ok()?.get_str("sqlPredicate").ok())
                })
                .map(str::to_string)
        };
        let expressions_of = |name: &str| -> Vec<String> {
            stored
                .iter()
                .find(|d| d.get_str("name") == Ok(name))
                .map(crate::stored_expressions)
                .unwrap_or_default()
        };
        let tuples = pt.tuples;
        let mut out = Vec::new();
        for ix in h.table_index_relations_of(table) {
            if !ix.ready {
                continue;
            }
            // An index over a column under a nondeterministic collation is
            // stored over its sort key (`__coll_key`), which the storage
            // index compares; PostgreSQL's is the column's, read under its
            // collation (RP-1838).
            let collated = (ix.keys.len() == 1)
                .then(|| crate::collated_key_column(&pt.def, &expressions_of(&ix.name)))
                .flatten()
                .map(|c| c.field());
            if ix.keys.contains(&0) && collated.is_none() {
                return Err(Decline::UnsupportedIndex(ix.name));
            }
            if let Some(shape) = btrees.iter().find(|s| s.oid == ix.oid) {
                let (pages, height) = match h.with_btree(table, shape, |t| (t.pages(), t.height()))
                {
                    Ok((p, height)) => (f64::from(p), height),
                    Err(_) => {
                        let rows = count().ok_or_else(|| {
                            Decline::Unmodelled(format!("the size of index {}", ix.name))
                        })?;
                        let width = shape
                            .key_fields()
                            .iter()
                            .map(|f| PgHandler::column_width(&pt.def, f))
                            .sum();
                        secantus_pgplan::costsize::btree_size(rows as u64, width)
                    }
                };
                out.push(IndexOptInfo {
                    name: shape.name.clone(),
                    kind: IndexKind::Btree,
                    columns: shape
                        .key_fields()
                        .iter()
                        .enumerate()
                        .map(|(i, f)| IndexColumn {
                            field: collated.clone().unwrap_or_else(|| f.clone()),
                            descending: shape.descending(i),
                            nulls_first: shape.nulls_first(i),
                        })
                        .collect(),
                    include: shape.include_fields().to_vec(),
                    unique: shape.is_unique(),
                    pages,
                    tuples,
                    tree_height: height,
                    predicate: predicate_of(&shape.name),
                });
            } else if let Some(shape) = hashes.iter().find(|s| s.oid == ix.oid) {
                let pages = h.with_hash_meta(table, shape, |m| m.pages());
                out.push(IndexOptInfo {
                    name: shape.name.clone(),
                    kind: IndexKind::Hash,
                    columns: vec![IndexColumn {
                        field: shape.field.clone(),
                        descending: false,
                        nulls_first: false,
                    }],
                    include: Vec::new(),
                    unique: false,
                    pages,
                    tuples,
                    tree_height: 0,
                    predicate: predicate_of(&shape.name),
                });
            } else {
                return Err(Decline::UnsupportedIndex(ix.name));
            }
        }
        Ok(out)
    }
}

impl PgHandler {
    /// `c`'s least and greatest stats keys among `table`'s rows now
    /// (`get_actual_variable_range`; the caller asks only for a column a
    /// B-tree leads with, whose keys order as its comparison does).
    pub(crate) fn actual_range(
        &self,
        table: &str,
        c: &secantus_pgcatalog::Column,
    ) -> Option<(Vec<u8>, Vec<u8>)> {
        let base = c.pg_type.trim_start_matches("pg_catalog.");
        if let Some(ends) = self.column_ends(table, c) {
            let (low, high) = ends?;
            return Some((Self::stats_key(base, &low)?, Self::stats_key(base, &high)?));
        }
        // No index tells (a NaN, a `numeric` past Decimal128): a small
        // table's rows do. For a large one the statistics' own ends stand,
        // as they do where PostgreSQL's look at the index gives up.
        const SMALL: usize = 10_000;
        self.storage
            .collection_count_at_most(self.db(), table, SMALL)
            .ok()??;
        let field = c.field();
        let mut keys: Vec<Vec<u8>> = self
            .table_docs(table)
            .ok()?
            .iter()
            .filter_map(|d| Self::stats_key(base, d.get(&field)?))
            .collect();
        // Under a locale collation the B-tree's ends are its least and
        // greatest in the collation's order (RP-1806).
        Self::sort_keys_under(self.column_locale_collation(c).as_deref(), &mut keys)?;
        Some((keys.first()?.clone(), keys.last()?.clone()))
    }
}
