//! A table another transaction altered after the running transaction's
//! snapshot.
//!
//! PostgreSQL reads a table by its latest definition, whatever the snapshot:
//! `LockRelationOid` takes in the catalog changes others committed, and the
//! snapshot decides only which tuples are visible. An ALTER that leaves the
//! table's file as it is (a rename, a primary key, DROP COLUMN) leaves the
//! tuples an older snapshot sees, whose attributes go by number; a column
//! added since reads as `attmissingval`. One that writes the table again
//! writes tuples of its own transaction, which the older snapshot does not
//! see, so the table reads as empty; TRUNCATE and a new table of the same
//! name likewise. CLUSTER and VACUUM FULL copy the tuples with their xmin.
//!
//! The rows here are documents keyed by column name, with the primary key as
//! `_id`, and a change of either writes them all again: the snapshot holds
//! the old documents, which the new definition does not describe. So the
//! first time a REPEATABLE READ or SERIALIZABLE transaction opens a table,
//! its definition is compared with the snapshot's, and where they differ the
//! rows PostgreSQL would show are kept beside the table, for the
//! transaction's reads to see in place of the old ones
//! ([`secantus_storage::Storage::note_rows_altered`]). The transaction holds
//! a lock on the table from then on, so no later ALTER can follow.

use std::collections::HashMap;
use std::sync::Arc;

use bson::{Bson, Document};
use pgwire::error::PgWireResult;
use secantus_pgcatalog::{is_companion_field, Column, TableDef, CATALOG_COLLECTION};
use secantus_storage::new_table::{as_held, with_compared};

use crate::partition::{is_partitioned, parent_of};
use crate::{decode_doc, encode_doc, PgHandler};

/// `Column::extra`'s record of the value the rows stored before the column
/// was added read as (`pg_attribute.attmissingval`).
pub(crate) const MISSING_KEY: &str = "missing";

/// The tables of one state of the catalog.
struct Catalog {
    tables: HashMap<String, TableDef>,
    /// Their names, by oid.
    names: HashMap<i64, String>,
    /// `PgHandler::tuples_written`.
    written: HashMap<i64, i64>,
}

/// A table with storage, or a partition: its rows are its root's.
struct Leaf {
    oid: i64,
    def: TableDef,
}

/// One column of the table now, and the field the snapshot's rows have it in.
struct Source<'a> {
    column: &'a Column,
    field: Option<String>,
}

impl PgHandler {
    /// Before a statement reads `locks`' tables, which it has just locked:
    /// have the transaction see each one another transaction altered since
    /// its snapshot as PostgreSQL shows it.
    pub(crate) fn read_tables_as_altered(&self, locks: &[(String, i32)]) -> PgWireResult<()> {
        use std::sync::atomic::Ordering::Relaxed;
        // A READ COMMITTED statement's snapshot is later than its locks.
        if locks.is_empty() || !self.in_transaction.load(Relaxed) || self.read_committed_now() {
            return Ok(());
        }
        let run = || -> PgWireResult<()> {
            for (t, _) in locks {
                if t.starts_with("__") || with_compared(|c| c.tables.contains(t)) != Some(false) {
                    continue;
                }
                self.read_table_as_altered(t)?;
                with_compared(|c| c.tables.insert(t.clone()));
            }
            Ok(())
        };
        if self.storage.in_user_txn() {
            return run();
        }
        let mut guard = self.txn.lock().unwrap_or_else(|e| e.into_inner());
        // One yet to take its snapshot sees the tables as they are.
        match guard.as_mut().filter(|h| h.began()) {
            Some(handle) => self
                .storage
                .with_user_transaction(handle, run)
                .map_err(|e| Self::storage_err("could not read the catalog", e))?,
            None => Ok(()),
        }
    }

    /// `read`, a read of the table catalog: the latest committed one's,
    /// whatever the running transaction's snapshot, where that is REPEATABLE
    /// READ's. What the transaction itself changed is in `pending`, but for
    /// a statement still changing it.
    pub(crate) fn read_latest_catalog<T>(&self, read: impl FnOnce() -> T) -> T {
        if self.storage.in_user_txn() && !self.read_committed_now() && !self.in_catalog_statement()
        {
            self.storage.outside_user_transaction(read)
        } else {
            read()
        }
    }

    fn read_table_as_altered(&self, table: &str) -> PgWireResult<()> {
        // A table this transaction altered itself was compared before.
        if self.pending.tables_ref().contains_key(table) {
            return Ok(());
        }
        let changed = |coll: &str| {
            self.storage
                .committed_since_snapshot(self.db(), coll)
                .map_err(|e| Self::storage_err("could not read the catalog", e))
        };
        let expressions = match self.lookup(table) {
            Some(def) => self.expr_indexes(&def)?,
            None => Vec::new(),
        };
        // One made since keeps its keys in fields the snapshot's rows lack.
        let indexed = expressions.iter().any(|ix| !ix.check_only) && {
            let list = || self.storage.list_indexes(self.db(), table);
            let err = |e| Self::storage_err("could not read the indexes", e);
            let then = list().map_err(err)?;
            let now = self.storage.outside_user_transaction(list).map_err(err)?;
            now.iter().any(|ix| !then.contains(ix))
        };
        if !indexed && !changed(CATALOG_COLLECTION)? && !changed(Self::RELFILENODE_COLLECTION)? {
            return Ok(());
        }
        let now = self
            .storage
            .outside_user_transaction(|| self.tables_and_oids())?;
        let Some(def) = now.tables.get(table).filter(|d| !d.temp) else {
            return Ok(());
        };
        let then = self.catalog_then()?;
        let (root, _) = Self::root_and_condition_among(def, &now.tables);
        let leaves = now.leaves(&root);
        if !indexed && same_rows(&root, &leaves, &now, &then) {
            return Ok(());
        }
        let expressions: Vec<_> = expressions
            .into_iter()
            .filter(|ix| !ix.check_only)
            .collect();
        let mut stored: HashMap<String, Vec<Document>> = HashMap::new();
        let mut rows = Vec::new();
        for leaf in &leaves {
            let Some(was) = then.table(leaf.oid) else {
                continue;
            };
            if now.written_in(leaf.oid) != then.written_in(leaf.oid) {
                continue;
            }
            let (old_root, cond) = Self::root_and_condition_among(was, &then.tables);
            if !stored.contains_key(&old_root.name) {
                stored.insert(
                    old_root.name.clone(),
                    as_held(|| self.table_docs(&old_root.name))?,
                );
            }
            let sources = sources(&root, &leaf.def, was, &old_root);
            let keyed = old_root.columns.iter().any(is_keyed);
            for d in &stored[&old_root.name] {
                if let Some(cond) = &cond {
                    if !self.row_satisfies(&old_root, cond, d)? {
                        continue;
                    }
                }
                let mut row = row_now(&root, &sources, d, keyed);
                Self::fill_expr_fields(&expressions, &mut row)?;
                rows.push(
                    encode_doc(&row).map_err(|e| Self::storage_err("could not encode a row", e))?,
                );
            }
        }
        let noted = self
            .storage
            .note_rows_altered(self.db(), &root.name, rows)
            .map_err(|e| Self::storage_err("could not read a table altered since", e))?;
        // The transaction wrote other partitions of the tree first.
        if noted {
            Ok(())
        } else {
            Err(Self::serialization_failure())
        }
    }

    /// The catalog as the running transaction's snapshot sees it.
    fn catalog_then(&self) -> PgWireResult<Arc<Catalog>> {
        let known = with_compared(|c| c.catalog.clone()).flatten();
        if let Some(then) = known.and_then(|c| c.downcast::<Catalog>().ok()) {
            return Ok(then);
        }
        let then = Arc::new(self.tables_and_oids()?);
        with_compared(|c| c.catalog = Some(Arc::clone(&then) as Arc<_>));
        Ok(then)
    }

    /// The tables as the storage reads them here, past every cache.
    fn tables_and_oids(&self) -> PgWireResult<Catalog> {
        let docs = |coll: &str| -> PgWireResult<Vec<Document>> {
            self.storage
                .find_matching(self.db(), coll, &Document::new())
                .map_err(|e| Self::storage_err("could not read the catalog", e))?
                .iter()
                .map(|raw| {
                    decode_doc(raw).map_err(|e| Self::storage_err("could not read the catalog", e))
                })
                .collect()
        };
        let tables: HashMap<String, TableDef> = docs(CATALOG_COLLECTION)?
            .iter()
            .filter_map(TableDef::from_document)
            .map(|def| (def.name.clone(), def))
            .collect();
        let names = docs(Self::COMPOSITE_COLLECTION)?
            .iter()
            .filter(|d| d.get_bool("relation").unwrap_or(false))
            .filter_map(|d| {
                Some((
                    Self::composite_relid(d)?,
                    d.get_str("_id").ok()?.to_string(),
                ))
            })
            .filter(|(_, name)| tables.contains_key(name))
            .collect();
        Ok(Catalog {
            tables,
            names,
            written: self.tuples_written()?,
        })
    }
}

impl Catalog {
    fn table(&self, oid: i64) -> Option<&TableDef> {
        self.names.get(&oid).and_then(|n| self.tables.get(n))
    }

    fn written_in(&self, oid: i64) -> i64 {
        self.written.get(&oid).copied().unwrap_or(oid)
    }

    /// The tables whose rows `root`'s collection holds.
    fn leaves(&self, root: &TableDef) -> Vec<Leaf> {
        let mut out: Vec<Leaf> = self
            .names
            .iter()
            .filter_map(|(oid, name)| Some((*oid, self.tables.get(name)?)))
            .filter(|(_, def)| !is_partitioned(def))
            .filter(|(_, def)| {
                PgHandler::root_and_condition_among(def, &self.tables)
                    .0
                    .name
                    == root.name
            })
            .map(|(oid, def)| Leaf {
                oid,
                def: def.clone(),
            })
            .collect();
        out.sort_by_key(|l| l.oid);
        out
    }
}

/// Is the column's value in `_id`?
fn is_keyed(c: &Column) -> bool {
    let key = c.key_field();
    c.pk && (key == "_id" || key.starts_with("_id."))
}

/// Do the documents the snapshot holds read under the table's definition now
/// as the rows PostgreSQL would show?
fn same_rows(root: &TableDef, leaves: &[Leaf], now: &Catalog, then: &Catalog) -> bool {
    let Some(old_root) = then.tables.get(&root.name) else {
        return false;
    };
    let old_leaves = then.leaves(old_root);
    let same_tables = old_leaves.len() == leaves.len()
        && old_leaves.iter().zip(leaves).all(|(a, b)| {
            a.oid == b.oid
                && now.written_in(b.oid) == then.written_in(a.oid)
                && a.def.extra.get("partition_bound") == b.def.extra.get("partition_bound")
                && parent_of(&a.def) == parent_of(&b.def)
        });
    same_tables
        && root.columns.iter().any(is_keyed) == old_root.columns.iter().any(is_keyed)
        && (0..root.columns.len()).all(|i| {
            let (c, attnum) = (&root.columns[i], root.attnum(i));
            let was = (0..old_root.columns.len()).find(|&j| old_root.attnum(j) == attnum);
            match was.map(|j| &old_root.columns[j]) {
                Some(was) => was.field() == c.field() && was.key_field() == c.key_field(),
                // A field no document has reads as NULL.
                None => {
                    !c.extra.contains_key(MISSING_KEY)
                        && old_root.columns.iter().all(|o| o.field() != c.field())
                }
            }
        })
}

/// Where a row of the partition or table `was`, stored under `old_root`'s
/// fields, has each column of `root`: attributes go by number, in the leaf.
fn sources<'a>(
    root: &'a TableDef,
    leaf: &TableDef,
    was: &TableDef,
    old_root: &TableDef,
) -> Vec<Source<'a>> {
    root.columns
        .iter()
        .map(|column| {
            let attnum = leaf.attnum_of(&column.name);
            let old = (0..was.columns.len())
                .find(|&j| Some(was.attnum(j)) == attnum)
                .and_then(|j| old_root.field_of(&was.columns[j].name));
            Source { column, field: old }
        })
        .collect()
}

/// The row `d` of the snapshot as a document of `root`. `keyed`: its `_id` is
/// a primary key's.
fn row_now(root: &TableDef, sources: &[Source], d: &Document, keyed: bool) -> Document {
    let mut out = Document::new();
    if !root.columns.iter().any(is_keyed) {
        let id = match d.get("_id") {
            Some(id) if !keyed => id.clone(),
            _ => Bson::ObjectId(bson::oid::ObjectId::new()),
        };
        out.insert("_id", id);
    }
    for Source { column, field } in sources {
        let v = match field {
            Some(field) => secantus_pgplan::field_value(d, field),
            None => column.extra.get(MISSING_KEY).cloned().unwrap_or(Bson::Null),
        };
        if is_keyed(column) {
            let key = match &v {
                Bson::String(s) if column.pg_type == "bpchar" => {
                    Bson::String(s.trim_end_matches(' ').to_string())
                }
                v => v.clone(),
            };
            let key = secantus_pgplan::carry_subms(&mut out, &column.key_field(), key);
            out.insert(column.key_field(), key);
            if !column.is_written_bpchar_key() {
                continue;
            }
        }
        let v = secantus_pgplan::carry_subms(&mut out, &column.field(), v);
        out.insert(column.field(), v);
    }
    root.canonical_key_order(&mut out);
    // The tuple header, and the indexed expressions' values.
    for (k, v) in d {
        if k.starts_with("__") && !is_companion_field(k) && !out.contains_key(k) {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}
