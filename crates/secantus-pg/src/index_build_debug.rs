//! The DEBUG1 lines PostgreSQL 15 sends as it makes and builds indexes
//! (RP-1420):
//!
//! - `DefineIndex` announces an index a constraint makes: `CREATE TABLE /
//!   PRIMARY KEY will create implicit index "t_pkey" for table "t"` (or
//!   `ALTER TABLE / ADD UNIQUE ...`);
//! - `index_build` names each build: `building index "t_pkey" on table "t"
//!   serially`;
//! - a B-tree's build then says whether deduplication is safe for it
//!   (`_bt_allequalimage` with `debugmessage`): `index "t_pkey" can safely
//!   use deduplication`, or `cannot use deduplication`; an index with
//!   INCLUDE columns returns before the check and says nothing;
//! - `generateSerialExtraStmts` announces the sequence a serial or identity
//!   column makes: `CREATE TABLE will create implicit sequence "t_a_seq"
//!   for serial column "t.a"`.
//!
//! A table's indexes are rebuilt in oid order (`RelationGetIndexList`),
//! its TOAST table's index after them (`reindex_relation`'s
//! `REINDEX_REL_PROCESS_TOAST`, `heap_truncate_one_rel`).

use secantus_pgcatalog::TableDef;
use secantus_pgplan::schemas::relname_of;

use crate::client_messages::DEBUG1;
use crate::{IndexRelation, PgHandler};

impl PgHandler {
    /// `index_build`'s line for `ix`, and a B-tree's deduplication line.
    fn debug_index_built(&self, ix: &IndexRelation) {
        let index = relname_of(&ix.name);
        let table = relname_of(&ix.table.name);
        self.debug(
            DEBUG1,
            format!("building index \"{index}\" on table \"{table}\" serially"),
        );
        if !ix.include.is_empty() {
            return;
        }
        let shape = self
            .btree_shapes(&ix.table.name)
            .into_iter()
            .find(|s| s.oid == ix.oid);
        if let Some(shape) = shape {
            let verdict = if shape.allequalimage() {
                "can safely use deduplication"
            } else {
                "cannot use deduplication"
            };
            self.debug(DEBUG1, format!("index \"{index}\" {verdict}"));
        }
    }

    /// The build of `def`'s TOAST table's index, `pg_toast_<oid>_index`,
    /// a B-tree over `(oid, int4)`, which can use deduplication.
    pub(crate) fn debug_toast_index_built(&self, def: &TableDef) {
        if Self::toast_relid(def).is_none() {
            return;
        }
        let Some(relid) = self.relation_oid(&def.name) else {
            return;
        };
        self.debug(
            DEBUG1,
            format!(
                "building index \"pg_toast_{relid}_index\" on table \"pg_toast_{relid}\" serially"
            ),
        );
        self.debug(
            DEBUG1,
            format!("index \"pg_toast_{relid}_index\" can safely use deduplication"),
        );
    }

    /// `table`'s indexes, oid order: those `only` names (as their keys),
    /// or every one.
    fn debug_indexes_of(&self, table: &str, only: Option<&[String]>) -> Vec<IndexRelation> {
        let mut out: Vec<IndexRelation> = self
            .table_index_relations_of(table)
            .into_iter()
            .filter(|ix| ix.ready && only.is_none_or(|n| n.contains(&ix.name)))
            .collect();
        out.sort_by_key(|ix| ix.oid);
        out
    }

    /// Every index of `table` rebuilt, then its TOAST table's: TRUNCATE,
    /// REINDEX TABLE.
    pub(crate) fn debug_indexes_rebuilt(&self, table: &str) {
        if !self.debug_reaches_client(DEBUG1) {
            return;
        }
        let Some(def) = self.lookup(table) else {
            return;
        };
        // A partitioned table's indexes have no storage to build.
        if crate::partition::is_partitioned(&def) {
            return;
        }
        for ix in self.debug_indexes_of(table, None) {
            self.debug_index_built(&ix);
        }
        self.debug_toast_index_built(&def);
    }

    /// The indexes of `table` a statement made (not among `before`), each
    /// announced first when a constraint made it (`stmt` is `CREATE
    /// TABLE /` or `ALTER TABLE / ADD`), then built. A partitioned table's
    /// own index has no storage and is not built.
    pub(crate) fn debug_indexes_made(&self, table: &str, before: &[String], stmt: Option<&str>) {
        if !self.debug_reaches_client(DEBUG1) {
            return;
        }
        let Some(def) = self.lookup(table) else {
            return;
        };
        let partitioned = crate::partition::is_partitioned(&def);
        let mut made: Vec<IndexRelation> = self
            .debug_indexes_of(table, None)
            .into_iter()
            .filter(|ix| !before.contains(&ix.name) && !before.contains(&relname_of(&ix.name)))
            .collect();
        // `transformIndexConstraints` puts the primary key first.
        made.sort_by_key(|ix| (!ix.primary, ix.oid));
        for ix in &made {
            if let Some(stmt) = stmt {
                let bare = relname_of(&ix.name);
                let kind = if ix.primary {
                    Some("PRIMARY KEY")
                } else {
                    def.unique_constraints
                        .iter()
                        .find(|u| u.name == bare)
                        .map(|u| if u.exclusion { "EXCLUDE" } else { "UNIQUE" })
                        .or(ix.exclusion.then_some("EXCLUDE"))
                };
                if let Some(kind) = kind {
                    self.debug(
                        DEBUG1,
                        format!(
                            "{stmt} {kind} will create implicit index \"{bare}\" for table \"{}\"",
                            relname_of(table)
                        ),
                    );
                }
            }
            if !partitioned {
                self.debug_index_built(ix);
            }
        }
    }

    /// Each serial or identity column's sequence, as `transformCreateStmt`
    /// (`CREATE TABLE`) or `transformAlterTableStmt` (`ALTER TABLE`)
    /// announces it.
    pub(crate) fn debug_serial_sequences<'a>(
        &self,
        stmt: &str,
        table: &str,
        columns: impl IntoIterator<Item = &'a secantus_pgcatalog::Column>,
    ) {
        if !self.debug_reaches_client(DEBUG1) {
            return;
        }
        let table = relname_of(table);
        for c in columns {
            if let Some(seq) = &c.sequence {
                let seq = relname_of(seq);
                self.debug(
                    DEBUG1,
                    format!(
                        "{stmt} will create implicit sequence \"{seq}\" for serial column \"{table}.{}\"",
                        c.name
                    ),
                );
            }
        }
    }
}

impl PgHandler {
    /// REINDEX INDEX: that index's build.
    pub(crate) fn debug_index_rebuilt(&self, table: &str, index: &str) {
        if !self.debug_reaches_client(DEBUG1) {
            return;
        }
        for ix in self.debug_indexes_of(table, Some(&[index.to_string()])) {
            self.debug_index_built(&ix);
        }
    }
}
