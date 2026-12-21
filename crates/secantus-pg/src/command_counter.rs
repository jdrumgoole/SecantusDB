//! The command counter as DDL moves it (RP-1419).
//!
//! PostgreSQL stamps every catalog change with the transaction's current
//! command id, which marks it used (`GetCurrentCommandId(true)`), and
//! `CommandCounterIncrement` moves to the next one only when the current
//! one was used. So what a statement leaves the counter at is not a number
//! of its own: it is the changes and increments its steps make, in the
//! order tablecmds.c, heap.c, index.c and dependency.c make them. The
//! routines here replay that order for the statements whose steps this
//! server performs as one write: [`PgHandler::catalog_write`] is a change,
//! [`PgHandler::cci`] an increment, and the statement's own closing
//! increment (`heap::counts_its_steps`) ends it.
//!
//! Each sequence was measured on PostgreSQL 15.20 as the `cmin` of a row
//! written next in the block (`tests/backlog/test_rp_found_rp1230.py`).

use bson::Bson;
use pgwire::error::PgWireResult;
use secantus_pgcatalog::{Column, TableDef};

use crate::{partition, xids, PgHandler};

thread_local! {
    /// Set while a command hands a write of its own to the executor as a
    /// statement (a MERGE's row, the rows of a partition a TRUNCATE or
    /// DROP removes): that statement takes no command id of its own. The
    /// statements its triggers run do.
    static HELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f`, whose first statement is part of the running command.
pub(crate) fn held<T>(f: impl FnOnce() -> T) -> T {
    HELD.with(|h| h.set(true));
    let out = f();
    HELD.with(|h| h.set(false));
    out
}

/// Is the statement starting now part of the command that ran it? Asked
/// once: what that statement goes on to run is not.
pub(crate) fn take_held() -> bool {
    HELD.with(|h| h.replace(false))
}

/// Has the column a `pg_attrdef` row: a default or a generation
/// expression (an identity column has neither).
fn has_default(c: &Column) -> bool {
    c.extra.get_str("generated").is_ok() || PgHandler::default_expression(c) != Bson::Null
}

impl PgHandler {
    fn counter_pid(&self) -> i32 {
        self.backend_pid.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A catalog change, stamped with the current command id.
    pub(crate) fn catalog_write(&self) {
        xids::use_command(&self.storage, self.counter_pid());
    }

    /// `CommandCounterIncrement`.
    pub(crate) fn cci(&self) {
        if xids::increment_command(&self.storage, self.counter_pid()) {
            self.command_advances
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.closing_command
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// `n` catalog changes, each made visible before the next.
    pub(crate) fn catalog_steps(&self, n: usize) {
        for _ in 0..n {
            self.catalog_write();
            self.cci();
        }
    }

    /// The tables `def` takes columns from: its INHERITS parents and the
    /// table it is a partition of.
    fn step_parents(&self, def: &TableDef) -> Vec<TableDef> {
        let mut names = Self::inherited_parents(def);
        names.extend(partition::parent_of(def).map(str::to_string));
        names.iter().filter_map(|n| self.lookup(n)).collect()
    }

    /// Is `table` marked `relhastriggers`: a trigger of its own, or a
    /// FOREIGN KEY on either side (its RI triggers). `but` is the table
    /// being made, whose constraints are not there yet.
    fn rel_has_triggers(&self, table: &str, but: &str) -> PgWireResult<bool> {
        if self.has_triggers(table)? {
            return Ok(true);
        }
        let defs = self.shared_table_defs()?;
        Ok(defs.iter().any(|d| {
            d.name != but
                && d.foreign_keys
                    .iter()
                    .any(|k| d.name == table || k.ref_table == table)
        }))
    }

    /// The session's first temp relation makes its temp namespace and
    /// that namespace's toast one (`InitTempTableNamespace`).
    pub(crate) fn temp_namespace_steps(&self) {
        self.catalog_steps(2);
    }

    /// CREATE TABLE, as `transformCreateStmt` orders its statements and
    /// `DefineRelation` its steps.
    pub(crate) fn create_table_steps(&self, def: &TableDef) -> PgWireResult<()> {
        let parents = self.step_parents(def);
        let partition_of = partition::parent_of(def).map(str::to_string);
        let partitioned = partition::is_partitioned(def);
        let inherited_default = |c: &Column| {
            parents.iter().any(|p| {
                p.column(&c.name).is_some_and(|pc| {
                    has_default(pc)
                        && Self::default_expression(pc) == Self::default_expression(c)
                        && pc.extra.get_str("generated").ok() == c.extra.get_str("generated").ok()
                })
            })
        };
        let inherited_check = |name: &str| {
            parents
                .iter()
                .any(|p| p.check_constraints.iter().any(|k| k.name == name))
        };
        let defaults: Vec<&Column> = def.columns.iter().filter(|c| has_default(c)).collect();
        let cooked = defaults.iter().any(|c| inherited_default(c))
            || parents.iter().any(|p| !p.check_constraints.is_empty());
        let raw_defaults = defaults.iter().any(|c| !inherited_default(c));
        let raw_checks = def
            .check_constraints
            .iter()
            .any(|k| !inherited_check(&k.name));
        let sequences = def.columns.iter().filter(|c| c.sequence.is_some()).count();
        let own_indexes = usize::from(!secantus_pgplan::ordered_pk_columns(def).is_empty())
            + def.unique_constraints.len();
        // The indexes a partition is given are its parent's (`DefineIndex`
        // for each, inside `DefineRelation`).
        let cloned = match &partition_of {
            Some(parent) => self
                .index_relations()
                .iter()
                .filter(|ix| ix.table.name == *parent)
                .count()
                .max(own_indexes),
            None => 0,
        };

        // Each serial or identity column's CREATE SEQUENCE goes first: the
        // relation, then its `pg_sequence` row.
        self.debug_serial_sequences("CREATE TABLE", &def.name, &def.columns);
        self.catalog_steps(2 * sequences);
        // `heap_create_with_catalog`; `StoreConstraints` makes the relation
        // visible before it stores what the parents gave.
        self.catalog_write();
        if cooked {
            self.cci();
            self.catalog_write();
        }
        self.cci();
        if raw_defaults {
            self.catalog_write();
        }
        self.cci();
        if partition_of.is_some() {
            // `StorePartitionBound`.
            self.catalog_steps(1);
        }
        if !parents.is_empty() {
            // `StoreCatalogInheritance`.
            self.catalog_write();
        }
        if partitioned {
            // `StorePartitionKey`.
            self.catalog_steps(1);
        }
        // `index_create`, then `index_build`.
        self.catalog_steps(2 * cloned);
        if raw_checks {
            self.catalog_write();
        }
        self.cci();
        // `create_toast_table`: its heap, its index (two), and the link
        // from the table's `pg_class` row.
        if Self::toast_relid(def).is_some() && !partitioned {
            self.catalog_steps(4);
            if self.debug_reaches_client(crate::client_messages::DEBUG1) {
                self.debug_toast_index_built(def);
            }
        }
        // Each sequence's ALTER SEQUENCE ... OWNED BY.
        self.catalog_steps(sequences);
        if partition_of.is_none() {
            self.catalog_steps(2 * own_indexes);
            self.debug_indexes_made(&def.name, &[], Some("CREATE TABLE /"));
        }
        // Each FOREIGN KEY: its constraint, then its four RI triggers, the
        // last of which the next change shares a command id with. The first
        // trigger on a table that had none also sets `relhastriggers`, a
        // step of its own (the new table's is within its constraint's).
        let mut marked: Vec<&str> = Vec::new();
        for fk in &def.foreign_keys {
            self.catalog_steps(1);
            if fk.ref_table != def.name
                && !marked.contains(&fk.ref_table.as_str())
                && !self.rel_has_triggers(&fk.ref_table, &def.name)?
            {
                self.catalog_steps(1);
            }
            marked.push(&fk.ref_table);
            self.catalog_steps(3);
            self.catalog_write();
        }
        Ok(())
    }

    /// DROP TABLE of `def`: `deleteOneObject` increments the counter after
    /// each object `findDependentObjects` gave it.
    pub(crate) fn drop_table_steps(&self, def: &TableDef) -> PgWireResult<()> {
        // The relation, its row type and that type's array.
        let mut objects = 3;
        objects += def.columns.iter().filter(|c| has_default(c)).count();
        objects += def.columns.iter().filter(|c| c.sequence.is_some()).count();
        objects += def.check_constraints.len();
        // A constraint and its four RI triggers.
        objects += 5 * def.foreign_keys.len();
        objects += self
            .trigger_docs()?
            .iter()
            .filter(|d| d.get_str("table") == Ok(def.name.as_str()))
            .count();
        // An index, and the constraint it belongs to.
        for ix in self.index_relations() {
            if ix.table.name != def.name {
                continue;
            }
            let bare = ix.name.rsplit('.').next().unwrap_or(&ix.name);
            let constraint =
                ix.primary || ix.exclusion || def.unique_constraints.iter().any(|u| u.name == bare);
            objects += if constraint { 2 } else { 1 };
        }
        // The toast table and its index.
        if Self::toast_relid(def).is_some() {
            objects += 2;
        }
        self.catalog_steps(objects);
        Ok(())
    }

    /// TRUNCATE of `def` (`ExecuteTruncateGuts`). A table this
    /// subtransaction made or already truncated is emptied in place, and
    /// only its indexes are rebuilt (`heap_truncate_one_rel`); any other
    /// takes a new relfilenode, as its toast table does, and
    /// `reindex_relation` rebuilds each index in two steps.
    pub(crate) fn truncate_steps(&self, def: &TableDef, in_place: bool) {
        let toast = Self::toast_relid(def).is_some();
        let indexes = self
            .index_relations()
            .iter()
            .filter(|ix| ix.table.name == def.name)
            .count()
            + usize::from(toast);
        if in_place {
            self.catalog_steps(indexes);
        } else {
            self.catalog_steps(1 + usize::from(toast) + 2 * indexes);
        }
    }
}
