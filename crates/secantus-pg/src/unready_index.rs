//! REINDEX of an index a failed `CREATE INDEX CONCURRENTLY` left (RP-1454).
//!
//! Such an index is committed before it is built, so a build that fails
//! leaves it in the catalog with `indisvalid` and `indisready` false: its
//! name taken, no write maintaining it or checked by it, no plan reading it.
//! Storage keeps it as an index with `ready: false`, built empty
//! (`secantus_storage::INDEX_READY_OPT`).
//!
//! REINDEX is what makes it usable again, as `reindex_index` does: the
//! index is built from the rows as CREATE INDEX builds one, under its own
//! name and oid, and is valid and ready once the build succeeds. A build
//! that fails leaves it as it was. `REINDEX ... CONCURRENTLY` passes over it
//! when it reindexes a table, a schema or a database (a WARNING for each),
//! and for `REINDEX INDEX CONCURRENTLY` builds a new index beside it,
//! `<name>_ccnew`, which a failure leaves not ready too, and which success
//! swaps in under the old name with the new index's oid
//! (`ReindexRelationConcurrently`, measured on PostgreSQL 15.20).
//!
//! REINDEX of an index that is ready corrects its entries from the rows
//! (`reindex_stored`).

use bson::Document;
use pgwire::error::{PgWireError, PgWireResult};
use secantus_pgcatalog::TableDef;

/// PostgreSQL's `NAMEDATALEN - 1`: the longest name `makeObjectName` makes.
const MAX_NAME_BYTES: usize = 63;

impl crate::PgHandler {
    /// REINDEX's work on the indexes a failed CONCURRENTLY build left, for
    /// the statement's scope: the index it names, the table it names, the
    /// tables of the schema, or every table (`REINDEX DATABASE`). `REINDEX
    /// SYSTEM` reaches only the catalogs, which hold none.
    pub(crate) fn reindex_unready(
        &self,
        command: &str,
        tables: &[(String, Vec<String>)],
        indexes: &[String],
        schema: Option<&str>,
        concurrent: bool,
    ) -> PgWireResult<()> {
        for index in indexes {
            let (index_schema, bare) = secantus_pgplan::schemas::split_key(index);
            let Some(ix) = self.index_relations().into_iter().find(|ix| {
                ix.name == bare
                    && secantus_pgplan::schemas::split_key(&ix.table.name).0 == index_schema
            }) else {
                continue;
            };
            if ix.ready {
                continue;
            }
            let Some(stored) = self
                .unready_indexes(&ix.table.name)?
                .into_iter()
                .find(|d| d.get_str("name") == Ok(ix.name.as_str()))
            else {
                continue;
            };
            self.rebuild_unready(&ix.table, &stored, concurrent)?;
        }
        // The tables whose indexes this REINDEX rebuilds, and whether the
        // statement named the one table (whose NOTICE CONCURRENTLY gives).
        let (scope, one_table): (Vec<TableDef>, bool) = match (command, schema) {
            ("REINDEX", _) if !tables.is_empty() => (
                tables.iter().filter_map(|(t, _)| self.lookup(t)).collect(),
                true,
            ),
            ("REINDEX SCHEMA", Some(s)) => (
                self.all_table_defs()?
                    .into_iter()
                    .filter(|d| secantus_pgplan::schemas::split_key(&d.name).0 == s)
                    .collect(),
                false,
            ),
            ("REINDEX DATABASE", _) => (self.all_table_defs()?, false),
            _ => (Vec::new(), false),
        };
        if concurrent {
            for def in &scope {
                let schema = secantus_pgplan::schemas::split_key(&def.name).0;
                for ix in self.unready_indexes(&def.name)? {
                    self.warning(
                        "0A000",
                        format!(
                            "cannot reindex invalid index \"{schema}.{}\" concurrently, skipping",
                            ix.get_str("name").unwrap_or_default()
                        ),
                    );
                }
                if one_table
                    && !self
                        .index_relations()
                        .iter()
                        .any(|ix| ix.table.name == def.name && ix.ready)
                {
                    self.notice(
                        "00000",
                        format!(
                            "table \"{}\" has no indexes that can be reindexed concurrently",
                            secantus_pgplan::schemas::split_key(&def.name).1
                        ),
                        None,
                    );
                }
            }
            return Ok(());
        }
        // One statement: a build that fails takes back the ones before it,
        // as the transaction `reindex_relation` runs in does.
        let mut rebuilt: Vec<(TableDef, Document)> = Vec::new();
        for def in &scope {
            for ix in self.unready_indexes(&def.name)? {
                if let Err(e) = self.rebuild_unready(def, &ix, false) {
                    if !self.storage.in_user_txn() {
                        for (def, ix) in rebuilt.iter().rev() {
                            self.mark_unready(def, ix);
                        }
                    }
                    return Err(e);
                }
                rebuilt.push((def.clone(), ix));
            }
        }
        Ok(())
    }

    /// REINDEX's work on the indexes of `table` that are ready, or on the one
    /// named `only`: each is brought to exactly the entries the rows give it
    /// (`Storage::correct_index`), so one that lost entries finds its rows
    /// again. SHARE on the table, as `reindex_relation` takes, keeps writers
    /// out meanwhile. An expression is computed again for every row, as a
    /// build computes it. A UNIQUE index over rows that share a key is 23505
    /// `could not create unique index`. The rows of every partition are
    /// stored with the root of the partition tree, and so are its indexes:
    /// REINDEX of a partition or of its index corrects all of the root's.
    pub(crate) fn reindex_stored(&self, table: &str, only: Option<&str>) -> PgWireResult<()> {
        let Some(def) = self.lookup(table) else {
            return Ok(());
        };
        self.lock_reached_relation(table, crate::table_locks::SHARE)?;
        if crate::partition::parent_of(&def).is_some() {
            return self.reindex_stored(&self.partition_root(&def).name, None);
        }
        let primary = crate::pk_constraint_name(&def);
        let has_key = def.columns.iter().any(|c| c.pk);
        let mut stored = self
            .storage
            .list_indexes(self.db(), table)
            .map_err(|e| Self::storage_err("could not list the indexes", e))?;
        // A vector index is built again whole (`reindex_vectors`).
        stored.retain(|ix| {
            secantus_storage::index_ready(ix)
                && !ix.contains_key(secantus_storage::vector_index::VECTOR_OPT)
        });
        // A table's indexes in oid order, its key first.
        stored.sort_by_key(|ix| ix.get_i64("sqlOid").unwrap_or(0));
        let mut expressions = false;
        for ix in &stored {
            let name = ix.get_str("name").unwrap_or_default();
            let shown = if name == "_id_" && has_key {
                primary.as_str()
            } else {
                name
            };
            if only.is_some_and(|o| o != shown) {
                continue;
            }
            if ix.contains_key("sqlExpressions") {
                self.check_expr_keys(&def, ix)?;
                expressions = true;
                // The rows take new keys below: what a build would refuse
                // is refused before one is written.
                if ix.get_bool("unique").unwrap_or(false) && self.expr_fields_changed(&def, ix)? {
                    self.check_expression_build(&def, shown, ix)?;
                }
            }
            self.storage
                .correct_index(self.db(), table, name)
                .map_err(|e| {
                    let key = ix.get_document("key").cloned().unwrap_or_default();
                    // The key as its expressions compute it, which only the
                    // check of the rows themselves can print.
                    if matches!(e, secantus_storage::StorageError::DuplicateKey(_))
                        && ix.contains_key("sqlExpressions")
                    {
                        if let Err(e) = self.check_expression_build(&def, shown, ix) {
                            return e;
                        }
                    }
                    Self::index_build_error(&def, shown, &key, e)
                })?;
        }
        if expressions {
            self.refresh_expr_fields(table, &Document::new())?;
        }
        Ok(())
    }

    /// `table`'s indexes a failed CONCURRENTLY build left, as storage lists
    /// them, in oid order.
    fn unready_indexes(&self, table: &str) -> PgWireResult<Vec<Document>> {
        let mut out: Vec<Document> = self
            .storage
            .list_indexes(self.db(), table)
            .map_err(|e| Self::storage_err("could not list the indexes", e))?
            .into_iter()
            .filter(|ix| !secantus_storage::index_ready(ix))
            .collect();
        out.sort_by_key(|ix| ix.get_i64("sqlOid").unwrap_or(0));
        Ok(out)
    }

    /// The options and key a stored index was created with, its
    /// readiness left out.
    pub(crate) fn creation_parts(ix: &Document) -> (String, Document, Document) {
        let name = ix.get_str("name").unwrap_or_default().to_string();
        let key_spec = ix.get_document("key").cloned().unwrap_or_default();
        let mut options = ix.clone();
        for k in ["name", "key", "v", "ns", secantus_storage::INDEX_READY_OPT] {
            options.remove(k);
        }
        (name, key_spec, options)
    }

    /// Build the not-ready index `ix` of `def` from the rows and make it
    /// ready, or leave it as it was and return the build's error.
    /// `concurrent`: `REINDEX INDEX CONCURRENTLY`, whose new index is
    /// `<name>_ccnew` -- the name its errors give, and the index a failure
    /// leaves beside the old one -- and whose success gives the index the
    /// new one's oid.
    fn rebuild_unready(&self, def: &TableDef, ix: &Document, concurrent: bool) -> PgWireResult<()> {
        let (name, key_spec, options) = Self::creation_parts(ix);
        let ccnew = if concurrent {
            Some(self.ccnew_name(def, &name)?)
        } else {
            None
        };
        let shown = ccnew.as_deref().unwrap_or(&name);
        let failed = |e: PgWireError| -> PgWireResult<()> {
            if let Some(cc) = &ccnew {
                self.unready_copy(def, ix, cc)?;
            }
            Err(Self::renamed_build_error(e, &name, shown))
        };
        let expression = options.contains_key("sqlExpressions");
        // The checks the build makes before it writes anything.
        let checked = if expression {
            self.check_expression_build(
                def,
                shown,
                &Self::expression_index_doc(&name, &key_spec, &options),
            )
        } else if let Err(e) = self.check_expr_keys(def, ix) {
            // A plain-column partial index's predicate, for every row
            // (RP-1455).
            Err(e)
        } else if Self::computed_unique(ix) {
            let rows = self.docs_to_index(&def.name)?;
            match self.computed_unique_clash(def, ix, &[], &rows)? {
                Some((_, columns, value)) => Err(Self::build_duplicate(
                    shown,
                    format!("Key ({columns})=({value}) is duplicated."),
                )),
                None => Ok(()),
            }
        } else {
            Ok(())
        };
        if let Err(e) = checked {
            return failed(e);
        }
        let mut built_options = options.clone();
        if concurrent {
            built_options.insert("sqlOid", self.mint_index_oid()?);
        }
        if expression {
            self.fill_unseen_rows_of(
                def,
                &Self::expression_index_doc(&name, &key_spec, &built_options),
            )?;
        }
        self.storage
            .drop_index(self.db(), &def.name, &name)
            .map_err(|e| Self::storage_err("could not drop the index", e))?;
        if expression {
            if let Err(e) =
                self.storage
                    .create_index(self.db(), &def.name, &name, &key_spec, &built_options)
            {
                if !self.storage.in_user_txn() {
                    self.leave_unready_index(&def.name, &name, &key_spec, &options)?;
                }
                return failed(Self::storage_err("could not create the index", e));
            }
            // A key that errors only now, on a row written since the check.
            if let Err(e) = self.refresh_expr_fields(&def.name, &Document::new()) {
                if !self.storage.in_user_txn() {
                    self.undo_expression_build(&def.name, &name, &key_spec, &options, true);
                }
                return failed(e);
            }
        } else if let Err(e) = self.storage_create_index(def, &name, &key_spec, &built_options) {
            if !self.storage.in_user_txn() {
                self.leave_unready_index(&def.name, &name, &key_spec, &options)?;
            }
            return failed(e);
        }
        self.index_catalog_written();
        Ok(())
    }

    /// Put the index `ix` of `def`, rebuilt by this statement, back as it
    /// was: not ready. A failure here is reported beside the statement's
    /// error, which stays its answer.
    fn mark_unready(&self, def: &TableDef, ix: &Document) {
        let (name, key_spec, options) = Self::creation_parts(ix);
        if options.contains_key("sqlExpressions") {
            self.undo_expression_build(&def.name, &name, &key_spec, &options, true);
            return;
        }
        let undone = self
            .storage
            .drop_index(self.db(), &def.name, &name)
            .map_err(|e| Self::storage_err("could not drop the index", e))
            .and_then(|_| self.leave_unready_index(&def.name, &name, &key_spec, &options));
        if let Err(u) = undone {
            eprintln!("secantusd-pg: undoing the rebuild of index \"{name}\": {u}");
        }
    }

    /// A not-ready copy of `ix` named `to`, with an oid of its own: what a
    /// failed `REINDEX INDEX CONCURRENTLY` leaves beside the index. An
    /// expression index's copy keys its own field.
    fn unready_copy(&self, def: &TableDef, ix: &Document, to: &str) -> PgWireResult<()> {
        let (name, mut key_spec, mut options) = Self::creation_parts(ix);
        options.insert("sqlOid", self.mint_index_oid()?);
        if options.contains_key("sqlExpressions") {
            let renamed = crate::expr_index::renamed_fields(&name, to, &key_spec);
            key_spec = crate::expr_index::rename_fields_in(&key_spec, &renamed);
            if let Ok(p) = options.get_document("partialFilterExpression") {
                let p = crate::expr_index::rename_fields_in(p, &renamed);
                options.insert("partialFilterExpression", p);
            }
        }
        self.leave_unready_index(&def.name, to, &key_spec, &options)
    }

    /// The name `ReindexRelationConcurrently` gives the new index:
    /// `ChooseRelationName(name, NULL, "ccnew")` -- `<name>_ccnew`, then
    /// `<name>_ccnew1`, ... until it is free in the table's schema, the
    /// name clipped so the whole fits in 63 bytes (`makeObjectName`).
    fn ccnew_name(&self, def: &TableDef, name: &str) -> PgWireResult<String> {
        let schema = secantus_pgplan::schemas::split_key(&def.name).0;
        for pass in 0.. {
            let label = if pass == 0 {
                "ccnew".to_string()
            } else {
                format!("ccnew{pass}")
            };
            let room = MAX_NAME_BYTES - label.len() - 1;
            let mut cut = name.len().min(room);
            while !name.is_char_boundary(cut) {
                cut -= 1;
            }
            let candidate = format!("{}_{label}", &name[..cut]);
            if !self.relation_exists_in(&schema, &candidate)? {
                return Ok(candidate);
            }
        }
        unreachable!("an unbounded search returns")
    }

    /// 23505 `could not create unique index "<name>"`, with its DETAIL.
    fn build_duplicate(name: &str, detail: String) -> PgWireError {
        let mut info = pgwire::error::ErrorInfo::new(
            "ERROR".into(),
            "23505".into(),
            format!("could not create unique index \"{name}\""),
        );
        info.detail = Some(detail);
        PgWireError::UserError(Box::new(info))
    }

    /// A build's duplicate-key error for index `built`, as the index the
    /// statement reports it under (`shown`) names it.
    fn renamed_build_error(e: PgWireError, built: &str, shown: &str) -> PgWireError {
        match e {
            PgWireError::UserError(mut info)
                if built != shown
                    && info.code == "23505"
                    && info.message == format!("could not create unique index \"{built}\"") =>
            {
                info.message = format!("could not create unique index \"{shown}\"");
                PgWireError::UserError(info)
            }
            e => e,
        }
    }
}
