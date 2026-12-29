//! `ALTER ... RENAME` for the objects that are not a table, view or column:
//! indexes, constraints, sequences, triggers, rules, types (with their
//! attributes), domains and schemas. Each rewrites the catalog rows that
//! name the object, and the rows and indexes that store data under it.
//! A renamed column's references in its table's indexes are renamed here
//! too.

use bson::{Bson, Document};
use pgwire::api::results::{Response, Tag};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};
use secantus_pgcatalog::{TableDef, SEQUENCE_COLLECTION};

use crate::drop_kind::RelKind;
use crate::{triggers::TRIGGER_COLLECTION, PgHandler};

fn error(code: &str, message: String) -> PgWireError {
    PgWireError::UserError(Box::new(ErrorInfo::new(
        "ERROR".into(),
        code.into(),
        message,
    )))
}

fn done(tag: &str) -> PgWireResult<Vec<Response>> {
    Ok(vec![Response::Execution(Tag::new(tag))])
}

impl PgHandler {
    /// `ALTER <kind> ... RENAME ...`.
    pub(crate) fn rename_object(
        &self,
        kind: &str,
        target: &str,
        sub: &str,
        to: &str,
        missing_ok: bool,
        written: &str,
    ) -> PgWireResult<Vec<Response>> {
        match kind {
            "index" => self.rename_index(target, to, missing_ok),
            "constraint" => self.rename_constraint(target, sub, to, missing_ok),
            "sequence" => self.rename_sequence(target, to, missing_ok),
            "trigger" => self.rename_trigger(target, sub, to),
            "rule" => self.rename_rule(target, sub, to),
            _ => self.rename_type_object(kind, target, sub, to, missing_ok, written),
        }
    }

    /// The relation-name check every relation rename shares: 42P07 when the
    /// new name is taken by any relation.
    fn relation_name_free(&self, to: &str) -> PgWireResult<()> {
        let taken = self.lookup(to).is_some()
            || self.views()?.iter().any(|(n, _)| n == to)
            || self.index_relations().iter().any(|ix| ix.is_named(to))
            || self.sequence_doc(to)?.is_some();
        if taken {
            return Err(error(
                "42P07",
                format!(
                    "relation \"{}\" already exists",
                    secantus_pgplan::schemas::relname_of(to)
                ),
            ));
        }
        Ok(())
    }

    /// RENAME COLUMN reaches `def`'s own constraints. PostgreSQL's hold
    /// attnums (`conkey`, `confkey`, `indkey`), so each follows the rename;
    /// the ones kept here are names. One left behind named no column, and a
    /// FOREIGN KEY whose column is not found is not checked.
    pub(crate) fn rename_column_in_constraints(def: &mut TableDef, old: &str, new: &str) {
        let rename = |columns: &mut Vec<String>| {
            for c in columns.iter_mut().filter(|c| *c == old) {
                *c = new.to_string();
            }
        };
        for u in &mut def.unique_constraints {
            rename(&mut u.columns);
        }
        for fk in &mut def.foreign_keys {
            rename(&mut fk.columns);
        }
        for key in ["pk_column_order", "pk_include"] {
            if let Ok(columns) = def.extra.get_array_mut(key) {
                for c in columns.iter_mut().filter(|c| c.as_str() == Some(old)) {
                    *c = Bson::String(new.to_string());
                }
            }
        }
        let table = def.name.clone();
        Self::rename_referenced_column(def, &table, old, new);
    }

    /// The FOREIGN KEYs of `def` that reference column `old` of `table`
    /// reference it as `new`; whether any did.
    fn rename_referenced_column(def: &mut TableDef, table: &str, old: &str, new: &str) -> bool {
        let mut changed = false;
        for fk in def.foreign_keys.iter_mut().filter(|f| f.ref_table == table) {
            for c in fk.ref_columns.iter_mut().filter(|c| *c == old) {
                *c = new.to_string();
                changed = true;
            }
        }
        changed
    }

    /// The other tables' FOREIGN KEYs that reference column `old` of
    /// `table` follow its rename.
    pub(crate) fn rename_column_in_references(
        &self,
        table: &str,
        old: &str,
        new: &str,
    ) -> PgWireResult<()> {
        let defs: Vec<TableDef> = self
            .shared_table_defs()?
            .iter()
            .filter(|d| d.name != table)
            .filter(|d| d.foreign_keys.iter().any(|f| f.ref_table == table))
            .map(|d| TableDef::clone(d))
            .collect();
        for mut def in defs {
            if Self::rename_referenced_column(&mut def, table, old, new) {
                self.rewrite_catalog(&def.name.clone(), &def)?;
            }
        }
        Ok(())
    }

    /// RENAME COLUMN reaches the table's indexes. PostgreSQL's index holds
    /// the column's attnum, so its keys, expressions and predicate follow
    /// the rename; the ones kept here are SQL text, and each that names the
    /// column is renamed in place (RP-1054). `fields` is the row field the
    /// rename moved, `(from, to)`, `None` for a PRIMARY KEY column (stored
    /// as `_id` whatever it is called): a storage index keyed on that field
    /// is built again over the new one, or it would key no row, and a
    /// UNIQUE one would enforce nothing.
    pub(crate) fn rename_column_in_indexes(
        &self,
        table: &str,
        old: &str,
        new: &str,
        fields: Option<(&str, &str)>,
    ) -> PgWireResult<()> {
        let indexes = self
            .storage
            .list_indexes(self.db(), table)
            .map_err(|e| Self::storage_err("could not read the indexes", e))?;
        let rename = |text: &str, key: bool| {
            secantus_pgplan::rename_column_in_index_text(text, table, old, new, key)
                .map_err(|e| Self::err(&e))
        };
        for ix in indexes {
            let Ok(name) = ix.get_str("name") else {
                continue;
            };
            let opt = |k: &str| {
                ix.get(k).cloned().or_else(|| {
                    ix.get_document("options")
                        .ok()
                        .and_then(|o| o.get(k).cloned())
                })
            };
            let mut changes = Document::new();
            for (k, key) in [("sqlExpressions", false), ("sqlKeys", true)] {
                let Some(Bson::Array(texts)) = opt(k) else {
                    continue;
                };
                let mut renamed = Vec::with_capacity(texts.len());
                for t in &texts {
                    renamed.push(match t {
                        Bson::String(s) => Bson::String(rename(s, key)?),
                        other => other.clone(),
                    });
                }
                if renamed != texts {
                    changes.insert(k, renamed);
                }
            }
            if let Some(Bson::String(pred)) = opt("sqlPredicate") {
                let renamed = rename(&pred, false)?;
                if renamed != pred {
                    changes.insert("sqlPredicate", renamed);
                }
            }
            if let Some(Bson::Array(include)) = opt("include") {
                let renamed: Vec<Bson> = include
                    .iter()
                    .map(|c| match c {
                        Bson::String(s) if s == old => Bson::String(new.to_string()),
                        other => other.clone(),
                    })
                    .collect();
                if renamed != include {
                    changes.insert("include", renamed);
                }
            }
            // A key or partial filter over the moved field: the storage
            // index is built again over the new one.
            let key = ix.get_document("key").cloned().unwrap_or_default();
            let filter = opt("partialFilterExpression");
            let moved = fields.filter(|(from, _)| {
                key.contains_key(*from)
                    || filter.as_ref().is_some_and(|f| bson_names_field(f, from))
            });
            if let Some((from, to)) = moved {
                let mut options = ix.clone();
                for k in ["name", "key", "v", "ns"] {
                    options.remove(k);
                }
                for (k, v) in changes {
                    options.insert(k, v);
                }
                if let Some(f) = filter {
                    options.insert("partialFilterExpression", rename_field_in_bson(f, from, to));
                }
                if let Some(Bson::Array(tail)) = options.get_mut(secantus_storage::KEY_TAIL_OPT) {
                    let (old, new) = (
                        secantus_pgcatalog::companion_field(from),
                        secantus_pgcatalog::companion_field(to),
                    );
                    for f in tail.iter_mut().filter(|f| f.as_str() == Some(&old)) {
                        *f = Bson::String(new.clone());
                    }
                }
                let mut key_spec = Document::new();
                for (k, v) in key {
                    key_spec.insert(if k == from { to.to_string() } else { k }, v);
                }
                self.atomically(|| {
                    self.storage
                        .drop_index(self.db(), table, name)
                        .map_err(|e| Self::storage_err("could not alter the index", e))?;
                    self.build_index("could not alter the index", table, &options, || {
                        self.storage
                            .create_index(self.db(), table, name, &key_spec, &options)
                    })
                })?;
                continue;
            }
            if changes.is_empty() {
                continue;
            }
            self.storage
                .set_index_options(self.db(), table, name, &changes)
                .map_err(|e| Self::storage_err("could not alter the index", e))?;
        }
        Ok(())
    }

    /// `ALTER INDEX i RENAME TO j`. A storage index is renamed by building
    /// it again under the new name and dropping the old one; an index that
    /// backs a UNIQUE / PRIMARY KEY constraint renames the constraint too,
    /// as PostgreSQL's does.
    pub(crate) fn rename_index(
        &self,
        index: &str,
        to: &str,
        missing_ok: bool,
    ) -> PgWireResult<Vec<Response>> {
        // The target may arrive schema-qualified, written so or resolved
        // through the search path; the index's own name is the bare part.
        let (schema, bare) = secantus_pgplan::schemas::split_key(index);
        let bare = bare.as_str();
        let qualified = index.contains('.');
        let Some(ix) = self.index_relations().into_iter().find(|ix| {
            ix.name == bare
                && (!qualified || secantus_pgplan::schemas::split_key(&ix.table.name).0 == schema)
        }) else {
            if missing_ok {
                self.notice(
                    "00000",
                    format!(
                        "relation \"{}\" does not exist, skipping",
                        secantus_pgplan::schemas::relname_of(index)
                    ),
                    None,
                );
                return done("ALTER INDEX");
            }
            return Err(error(
                "42P01",
                format!("relation \"{index}\" does not exist"),
            ));
        };
        self.relation_name_free(&secantus_pgplan::schemas::relation_key(&ix.schema(), to))?;
        let mut def = TableDef::clone(&ix.table);
        let table = def.name.clone();
        if ix.primary {
            // The primary key's storage index is the `_id` one; only its
            // name (the constraint's) is recorded.
            def.extra.insert("pk_name", to);
            self.rewrite_catalog(&table, &def)?;
            return done("ALTER INDEX");
        }
        let stored = self
            .storage
            .list_indexes(self.db(), &table)
            .map_err(|e| Self::storage_err("could not read the indexes", e))?
            .into_iter()
            .find(|d| d.get_str("name") == Ok(bare));
        if let Some(stored) = stored {
            let key = stored.get_document("key").cloned().unwrap_or_default();
            let mut options = stored.clone();
            for k in ["name", "key", "v", "ns"] {
                options.remove(k);
            }
            let mut key_spec = key.clone();
            // An expression index keeps its computed key in a hidden field
            // named after the index: that field moves with the name.
            if stored.contains_key("sqlExpressions") {
                let (old_field, new_field) = (
                    Self::expression_index_field(bare),
                    Self::expression_index_field(to),
                );
                self.rewrite_rows(&table, |d| {
                    if let Some(v) = d.remove(&old_field) {
                        d.insert(new_field.clone(), v);
                    }
                    Ok(())
                })?;
                key_spec = Document::new();
                for (k, v) in key.iter() {
                    let k = if *k == old_field {
                        new_field.clone()
                    } else {
                        k.clone()
                    };
                    key_spec.insert(k, v.clone());
                }
                options.insert(
                    "partialFilterExpression",
                    bson::doc! { new_field.clone(): { "$exists": true } },
                );
            }
            self.build_index("could not rename the index", &table, &options, || {
                self.storage
                    .create_index(self.db(), &table, to, &key_spec, &options)
            })?;
            self.storage
                .drop_index(self.db(), &table, bare)
                .map_err(|e| Self::storage_err("could not rename the index", e))?;
            self.index_catalog_written();
        }
        if let Some(u) = def.unique_constraints.iter_mut().find(|u| u.name == bare) {
            u.name = to.to_string();
            self.rewrite_catalog(&table, &def)?;
        }
        done("ALTER INDEX")
    }

    /// `ALTER INDEX [IF EXISTS] i SET (...)` / `RESET (...)`: the index's
    /// `pg_class.reloptions`, each value checked against its access method
    /// (`index_reloptions`). Kept with the storage index, inside the user's
    /// transaction. It changes no index already built, as in PostgreSQL,
    /// where only a REINDEX reads them.
    pub(crate) fn alter_index_options(
        &self,
        index: &str,
        changes: &[(bool, String, Option<String>)],
        missing_ok: bool,
    ) -> PgWireResult<Vec<Response>> {
        let (schema, bare) = secantus_pgplan::schemas::split_key(index);
        let qualified = index.contains('.');
        let found = self.index_relations().into_iter().find(|ix| {
            ix.name == bare
                && (!qualified || secantus_pgplan::schemas::split_key(&ix.table.name).0 == schema)
        });
        let Some(ix) = found else {
            if self.lookup(index).is_some() {
                return Err(error("42809", format!("\"{bare}\" is not an index")));
            }
            if missing_ok {
                self.notice(
                    "00000",
                    format!("relation \"{bare}\" does not exist, skipping"),
                    None,
                );
                return done("ALTER INDEX");
            }
            return Err(error(
                "42P01",
                format!("relation \"{index}\" does not exist"),
            ));
        };
        let table = ix.table.name.clone();
        let apply = |method: &str, mut options: Vec<String>| -> PgWireResult<Vec<String>> {
            for (reset, name, value) in changes {
                if !reset {
                    secantus_pgplan::check_index_reloption(method, name, value.as_deref())
                        .map_err(|e| Self::err(&e))?;
                }
                options.retain(|o| o.split('=').next() != Some(name.as_str()));
                if !reset {
                    options.push(format!(
                        "{name}={}",
                        value.clone().unwrap_or_else(|| "true".into())
                    ));
                }
            }
            Ok(options)
        };
        // A constraint's index keeps its options with the constraint, in
        // the table's catalog entry.
        let mut def = TableDef::clone(&ix.table);
        if ix.primary {
            let current = def
                .extra
                .get_array("pk_reloptions")
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let options = apply("btree", current)?;
            if options.is_empty() {
                def.extra.remove("pk_reloptions");
            } else {
                def.extra.insert("pk_reloptions", options);
            }
            self.rewrite_catalog(&table, &def)?;
            return done("ALTER INDEX");
        }
        if let Some(u) = def
            .unique_constraints
            .iter_mut()
            .find(|u| u.name == ix.name)
        {
            let method = u.exclusion_method.clone().unwrap_or_else(|| "btree".into());
            u.reloptions = apply(&method, std::mem::take(&mut u.reloptions))?;
            self.rewrite_catalog(&table, &def)?;
            return done("ALTER INDEX");
        }
        let stored = self
            .storage
            .list_indexes(self.db(), &table)
            .ok()
            .and_then(|l| {
                l.into_iter()
                    .find(|d| d.get_str("name") == Ok(ix.name.as_str()))
            });
        let Some(stored) = stored else {
            return Err(error(
                "42P01",
                format!("relation \"{bare}\" does not exist"),
            ));
        };
        let opt = |k: &str| {
            stored.get(k).cloned().or_else(|| {
                stored
                    .get_document("options")
                    .ok()
                    .and_then(|o| o.get(k).cloned())
            })
        };
        let method = opt("sqlMethod")
            .and_then(|m| m.as_str().map(str::to_string))
            .unwrap_or_else(|| "btree".into());
        let current: Vec<String> = match opt("sqlReloptions") {
            Some(Bson::Array(a)) => a
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        };
        let options = apply(&method, current)?;
        let list: Vec<Bson> = options.into_iter().map(Bson::String).collect();
        self.storage
            .set_index_options(
                self.db(),
                &table,
                &ix.name,
                &bson::doc! { "sqlReloptions": list },
            )
            .map_err(|e| Self::storage_err("could not alter the index", e))?;
        self.index_catalog_written();
        done("ALTER INDEX")
    }

    /// `ALTER TABLE t RENAME CONSTRAINT c TO d`: a CHECK, FOREIGN KEY, UNIQUE
    /// or PRIMARY KEY (whose index takes the new name as well).
    fn rename_constraint(
        &self,
        table: &str,
        name: &str,
        to: &str,
        missing_ok: bool,
    ) -> PgWireResult<Vec<Response>> {
        let Some(mut def) = self.lookup(table) else {
            if missing_ok {
                self.notice(
                    "00000",
                    format!(
                        "relation \"{}\" does not exist, skipping",
                        secantus_pgplan::schemas::relname_of(table)
                    ),
                    None,
                );
                return done("ALTER TABLE");
            }
            return Err(error(
                "42P01",
                format!("relation \"{table}\" does not exist"),
            ));
        };
        let taken = def.check_constraints.iter().any(|c| c.name == to)
            || def.unique_constraints.iter().any(|u| u.name == to)
            || def.foreign_keys.iter().any(|f| f.name == to);
        if taken {
            return Err(error(
                "42710",
                format!("constraint \"{to}\" for relation \"{table}\" already exists"),
            ));
        }
        let pk_name = def
            .extra
            .get_str("pk_name")
            .map(str::to_string)
            .unwrap_or_else(|_| format!("{}_pkey", secantus_pgplan::schemas::split_key(table).1));
        if let Some(c) = def.check_constraints.iter_mut().find(|c| c.name == name) {
            c.name = to.to_string();
        } else if let Some(f) = def.foreign_keys.iter_mut().find(|f| f.name == name) {
            f.name = to.to_string();
        } else if def.unique_constraints.iter().any(|u| u.name == name) {
            // The constraint's index carries its name: rename them together.
            return self
                .rename_index(name, to, false)
                .map(|_| vec![Response::Execution(Tag::new("ALTER TABLE"))]);
        } else if name == pk_name && def.columns.iter().any(|c| c.pk) {
            def.extra.insert("pk_name", to);
        } else {
            return Err(error(
                "42704",
                format!("constraint \"{name}\" for table \"{table}\" does not exist"),
            ));
        }
        self.rewrite_catalog(table, &def)?;
        done("ALTER TABLE")
    }

    /// `ALTER SEQUENCE s RENAME TO t`, and every column drawing on it.
    pub(crate) fn rename_sequence(
        &self,
        name: &str,
        to: &str,
        missing_ok: bool,
    ) -> PgWireResult<Vec<Response>> {
        let Some(mut doc) = self.sequence_doc(name)? else {
            if missing_ok {
                self.notice(
                    "00000",
                    format!(
                        "relation \"{}\" does not exist, skipping",
                        secantus_pgplan::schemas::relname_of(name)
                    ),
                    None,
                );
                return done("ALTER SEQUENCE");
            }
            return Err(error(
                "42P01",
                format!("relation \"{name}\" does not exist"),
            ));
        };
        self.relation_name_free(to)?;
        self.note_txn_sequence(name);
        self.note_txn_sequence(to);
        self.storage
            .delete_matching(
                self.db(),
                SEQUENCE_COLLECTION,
                &bson::doc! {"_id": name},
                0,
                &secantus_core::vars::Vars::new(),
                None,
            )
            .map_err(|e| Self::storage_err("could not rename the sequence", e))?;
        // The catalog row only: the sequence's own relation is named by its
        // oid, so it stays where it is, as a rename keeps a relation's file.
        doc.insert("_id", to);
        self.insert_sequence_catalog(&doc, "could not rename the sequence")?;
        for mut def in self.all_table_defs()? {
            let mut changed = false;
            for c in &mut def.columns {
                if c.sequence.as_deref() == Some(name) {
                    c.sequence = Some(to.to_string());
                    changed = true;
                }
            }
            if changed {
                self.rewrite_catalog(&def.name.clone(), &def)?;
            }
        }
        self.rewrite_stored_sql(&|sql| {
            secantus_pgplan::stored_names::relation_moved(sql, name, to)
        })?;
        done("ALTER SEQUENCE")
    }

    /// Every stored expression that names a renamed or moved object by its
    /// text -- a column's default or generation expression, a CHECK, a
    /// view's query -- after `moved` rewrote it. PostgreSQL's node trees
    /// name it by oid, which a rename keeps.
    pub(crate) fn rewrite_stored_sql(
        &self,
        moved: &dyn Fn(&str) -> Option<String>,
    ) -> PgWireResult<()> {
        for mut def in self.all_table_defs()? {
            let mut changed = false;
            for c in &mut def.columns {
                for key in ["default_expr", "default_sql", "generated"] {
                    if let Some(new) = c.extra.get_str(key).ok().and_then(moved) {
                        c.extra.insert(key, new);
                        changed = true;
                    }
                }
            }
            for check in &mut def.check_constraints {
                if let Some(new) = moved(&check.expression) {
                    check.expression = new;
                    changed = true;
                }
            }
            if changed {
                self.rewrite_catalog(&def.name.clone(), &def)?;
            }
        }
        for coll in [Self::VIEW_COLLECTION, Self::MATVIEW_COLLECTION] {
            for d in self.type_catalog_docs(coll)?.iter() {
                let Some(new) = d.get_str("definition").ok().and_then(moved) else {
                    continue;
                };
                let id = d.get_str("_id").unwrap_or_default().to_string();
                let mut doc = Document::clone(d);
                doc.insert("definition", new);
                self.delete_type_doc(coll, &id)?;
                self.insert_type_doc(coll, &id, doc)?;
            }
        }
        Ok(())
    }

    /// `ALTER TRIGGER t ON tab RENAME TO u`.
    fn rename_trigger(&self, table: &str, name: &str, to: &str) -> PgWireResult<Vec<Response>> {
        // `renametrig` finds the relation before the trigger.
        if self.rule_relation_kind(table)?.is_none() {
            return Err(Self::relation_missing(table));
        }
        let (old, new) = (format!("{table}::{name}"), format!("{table}::{to}"));
        let table = secantus_pgplan::schemas::relname_of(table);
        let docs = self.type_catalog_docs(TRIGGER_COLLECTION)?;
        if docs.iter().any(|d| d.get_str("_id") == Ok(new.as_str())) {
            return Err(error(
                "42710",
                format!("trigger \"{to}\" for relation \"{table}\" already exists"),
            ));
        }
        let Some(mut doc) = docs
            .iter()
            .find(|d| d.get_str("_id") == Ok(old.as_str()))
            .map(|d| Document::clone(d))
        else {
            return Err(error(
                "42704",
                format!("trigger \"{name}\" for table \"{table}\" does not exist"),
            ));
        };
        self.delete_type_doc(TRIGGER_COLLECTION, &old)?;
        doc.insert("_id", new.as_str());
        doc.insert("name", to);
        self.insert_type_doc(TRIGGER_COLLECTION, &new, doc)?;
        done("ALTER TRIGGER")
    }

    /// `ALTER RULE r ON tab RENAME TO s`.
    fn rename_rule(&self, table: &str, name: &str, to: &str) -> PgWireResult<Vec<Response>> {
        // `RangeVarCallbackForRenameRule`: the relation, before the rule.
        let Some(kind) = self.rule_relation_kind(table)? else {
            secantus_pgplan::set_error_unpositioned();
            return Err(Self::relation_missing(table));
        };
        let bare = table.rsplit('.').next().unwrap_or(table);
        Self::require_rule_relkind(bare, kind, &[RelKind::Table, RelKind::View])?;
        self.refuse_system_catalog(table)?;
        let (old, new) = (format!("{table}/{name}"), format!("{table}/{to}"));
        let docs = self.type_catalog_docs(crate::rules::RULE_COLLECTION)?;
        let Some(mut doc) = docs
            .iter()
            .find(|d| d.get_str("_id") == Ok(old.as_str()))
            .map(|d| Document::clone(d))
        else {
            return Err(error(
                "42704",
                format!("rule \"{name}\" for relation \"{table}\" does not exist"),
            ));
        };
        if docs.iter().any(|d| d.get_str("_id") == Ok(new.as_str())) {
            return Err(error(
                "42710",
                format!("rule \"{to}\" for relation \"{table}\" already exists"),
            ));
        }
        self.delete_type_doc(crate::rules::RULE_COLLECTION, &old)?;
        doc.insert("_id", new.as_str());
        doc.insert("name", to);
        self.insert_type_doc(crate::rules::RULE_COLLECTION, &new, doc)?;
        done("ALTER RULE")
    }

    /// A range's multirange keeps its name and schema when the range is
    /// renamed or moved (PostgreSQL 15.20): a row from before they were
    /// recorded gets the ones it was made with, from the range's old name
    /// and schema, before either changes.
    fn keep_range_multirange(doc: &mut Document, schema: &str, bare: &str) {
        if !doc.contains_key("multirange") {
            doc.insert("multirange", Self::derived_multirange_name(bare));
        }
        if !doc.contains_key("multirange_schema") {
            doc.insert("multirange_schema", schema);
        }
        // So do its constructors and its multirange's.
        if !doc.contains_key("constructor_schema") {
            doc.insert("constructor_schema", schema);
        }
        if !doc.contains_key("constructor") {
            doc.insert("constructor", bare);
        }
        if !doc.contains_key("multirange_constructor") {
            let m = doc.get_str("multirange").unwrap_or_default().to_string();
            doc.insert("multirange_constructor", m);
        }
    }

    /// The row of the range whose multirange is `target` (a catalog key):
    /// a multirange has no row of its own, its name and schema are its
    /// range's.
    pub(crate) fn multirange_owner(&self, target: &str) -> PgWireResult<Option<Document>> {
        let Some(owner) = self
            .user_ranges()?
            .into_iter()
            .find(|r| Self::type_resolution(&r.multirange_schema, &r.multirange) == target)
        else {
            return Ok(None);
        };
        let key = Self::type_resolution(&owner.schema, &owner.name);
        Ok(self
            .type_catalog_docs(Self::RANGE_COLLECTION)?
            .iter()
            .find(|d| d.get_str("_id") == Ok(key.as_str()))
            .map(|d| {
                let mut doc = Document::clone(d);
                doc.insert("multirange", owner.multirange.as_str());
                doc.insert("multirange_schema", owner.multirange_schema.as_str());
                doc.insert("constructor_schema", owner.constructor_schema.as_str());
                doc.insert("constructor", owner.constructor.as_str());
                doc.insert(
                    "multirange_constructor",
                    owner.multirange_constructor.as_str(),
                );
                doc
            }))
    }

    /// `ALTER TYPE m RENAME TO n` of a range's multirange
    /// (`RenameType`, 15.20): the range keeps its name.
    fn rename_multirange(
        &self,
        mut doc: Document,
        target: &str,
        to: &str,
    ) -> PgWireResult<Vec<Response>> {
        let schema = doc
            .get_str("multirange_schema")
            .unwrap_or("public")
            .to_string();
        let to = secantus_pgplan::pgtypes::user_type_key(to);
        if (schema == "pg_catalog" && secantus_pgplan::pgtypes::oid_of_name(&to).is_some())
            || self.type_name_held(&schema, &to)?.is_some()
        {
            return Err(Self::type_exists(&to));
        }
        doc.insert("multirange", to.as_str());
        let key = doc.get_str("_id").unwrap_or_default().to_string();
        self.delete_type_doc(Self::RANGE_COLLECTION, &key)?;
        self.insert_type_doc(Self::RANGE_COLLECTION, &key, doc)?;
        self.retarget_type_references(target, &Self::type_resolution(&schema, &to))?;
        done("ALTER TYPE")
    }

    /// `ALTER TYPE m SET SCHEMA s` of a range's multirange: it moves
    /// alone, the range stays (`AlterTypeNamespace`, 15.20).
    fn move_multirange(&self, mut doc: Document, target: &str, schema: &str) -> PgWireResult<()> {
        let name = doc.get_str("multirange").unwrap_or_default().to_string();
        let new_key = Self::type_resolution(schema, &name);
        if new_key == target {
            return Ok(());
        }
        if self.type_name_held(schema, &name)?.is_some() {
            return Err(error(
                "42710",
                format!(
                    "type \"{}\" already exists in schema \"{schema}\"",
                    secantus_pgplan::pgtypes::user_type_catalog_name(&name)
                ),
            ));
        }
        doc.insert("multirange_schema", schema);
        let key = doc.get_str("_id").unwrap_or_default().to_string();
        self.delete_type_doc(Self::RANGE_COLLECTION, &key)?;
        self.insert_type_doc(Self::RANGE_COLLECTION, &key, doc)?;
        self.retarget_type_references(target, &new_key)
    }

    /// The type catalogs a user type lives in.
    pub(crate) fn type_collections() -> [&'static str; 5] {
        [
            Self::ENUM_COLLECTION,
            Self::COMPOSITE_COLLECTION,
            Self::RANGE_COLLECTION,
            Self::BASE_TYPE_COLLECTION,
            Self::DOMAIN_COLLECTION,
        ]
    }

    /// Types, attributes, domains and schemas.
    fn rename_type_object(
        &self,
        kind: &str,
        target: &str,
        sub: &str,
        to: &str,
        missing_ok: bool,
        written: &str,
    ) -> PgWireResult<Vec<Response>> {
        match kind {
            "type" | "domain" => self.rename_type(kind, target, to, missing_ok, written),
            "attribute" => self.rename_attribute(target, sub, to),
            "domain constraint" => self.rename_domain_constraint(target, sub, to),
            "schema" => self.rename_schema(target, to),
            other => Err(error(
                "0A000",
                format!("ALTER {} ... RENAME", other.to_uppercase()),
            )),
        }
    }

    /// Every stored reference to type `old` (its catalog key) moved to
    /// `new`: table columns (and their arrays), composite fields, domain
    /// bases, range subtypes and routine signatures.
    fn retarget_type_references(&self, old: &str, new: &str) -> PgWireResult<()> {
        let (old_array, new_array) = (format!("{old}[]"), format!("{new}[]"));
        let moved = |t: &str| -> Option<String> {
            if t == old {
                Some(new.to_string())
            } else if t == old_array {
                Some(new_array.clone())
            } else {
                None
            }
        };
        for mut def in self.all_table_defs()? {
            let mut changed = false;
            for c in &mut def.columns {
                if let Some(t) = moved(&c.pg_type) {
                    c.pg_type = t;
                    changed = true;
                }
                let keys: Vec<String> = c.extra.keys().cloned().collect();
                for k in keys {
                    if let Some(t) = c.extra.get_str(&k).ok().and_then(moved) {
                        c.extra.insert(k, t);
                        changed = true;
                    }
                }
            }
            if changed {
                self.rewrite_catalog(&def.name.clone(), &def)?;
            }
        }
        let retag = |v: &mut Bson| -> bool {
            match v {
                Bson::String(t) => match moved(t) {
                    Some(n) => {
                        *t = n;
                        true
                    }
                    None => false,
                },
                _ => false,
            }
        };
        for coll in [
            Self::COMPOSITE_COLLECTION,
            Self::DOMAIN_COLLECTION,
            Self::RANGE_COLLECTION,
            Self::FUNCTION_COLLECTION,
        ] {
            let docs = if coll == Self::FUNCTION_COLLECTION {
                self.type_catalog_docs_raw(coll)?
            } else {
                self.type_catalog_docs(coll)?
            };
            for d in docs.iter() {
                let mut doc = Document::clone(d);
                let mut changed = false;
                for key in ["base_tag", "subtype", "return_tag"] {
                    if let Some(v) = doc.get_mut(key) {
                        changed |= retag(v);
                    }
                }
                for key in ["fields", "param_types"] {
                    if let Some(Bson::Array(items)) = doc.get_mut(key) {
                        for item in items.iter_mut() {
                            match item {
                                // A composite field: `[name, type, null]`.
                                Bson::Array(f) if f.len() > 1 => changed |= retag(&mut f[1]),
                                other => changed |= retag(other),
                            }
                        }
                    }
                }
                if let Some(Bson::Array(cols)) = doc.get_mut("table_columns") {
                    for c in cols.iter_mut() {
                        if let Bson::Document(c) = c {
                            if let Some(v) = c.get_mut("type_tag") {
                                changed |= retag(v);
                            }
                        }
                    }
                }
                if changed {
                    // A function names its types by oid in `pg_proc`, which
                    // a type rename does not rewrite: its row keeps its
                    // stamp, and a compiled function its label (RP-1051).
                    let id = doc.get_str("_id").unwrap_or_default().to_string();
                    self.delete_type_doc(coll, &id)?;
                    self.reinsert_type_doc(coll, &id, doc)?;
                }
            }
        }
        Ok(())
    }

    /// `ALTER TYPE t RENAME TO u` / `ALTER DOMAIN d RENAME TO e`.
    fn rename_type(
        &self,
        kind: &str,
        target: &str,
        to: &str,
        missing_ok: bool,
        written: &str,
    ) -> PgWireResult<Vec<Response>> {
        let tag = if kind == "domain" {
            "ALTER DOMAIN"
        } else {
            "ALTER TYPE"
        };
        let collections: Vec<&'static str> = if kind == "domain" {
            vec![Self::DOMAIN_COLLECTION]
        } else {
            Self::type_collections().to_vec()
        };
        let mut found = None;
        for coll in &collections {
            if let Some(d) = self
                .type_catalog_docs(coll)?
                .iter()
                .find(|d| d.get_str("_id") == Ok(target))
            {
                found = Some((*coll, Document::clone(d)));
                break;
            }
        }
        if found.is_none() && kind == "type" {
            if let Some(doc) = self.multirange_owner(target)? {
                return self.rename_multirange(doc, target, to);
            }
        }
        let Some((coll, mut doc)) = found else {
            if missing_ok {
                self.notice(
                    "00000",
                    format!(
                        "type \"{}\" does not exist, skipping",
                        Self::written_type_name(target, written)
                    ),
                    None,
                );
                return done(tag);
            }
            return Err(error(
                "42704",
                format!(
                    "type \"{}\" does not exist",
                    Self::written_type_name(target, written)
                ),
            ));
        };
        let old_bare = target.rsplit('.').next().unwrap_or(target).to_string();
        let new_key = match target.rsplit_once('.') {
            Some((schema, _)) => format!("{schema}.{to}"),
            None => to.to_string(),
        };
        if secantus_pgplan::pgtypes::oid_of_name(to).is_some() {
            return Err(Self::type_exists(to));
        }
        if coll == Self::COMPOSITE_COLLECTION {
            // A composite is renamed as the relation it is.
            self.check_relation_rename(&new_key)?;
        } else {
            let (schema, bare) = secantus_pgplan::schemas::split_key(&new_key);
            if self.type_name_held(&schema, &bare)?.is_some() {
                return Err(Self::type_exists(to));
            }
        }
        if coll == Self::RANGE_COLLECTION {
            let (schema, _) = secantus_pgplan::schemas::split_key(target);
            Self::keep_range_multirange(&mut doc, &schema, &old_bare);
        }
        doc.insert("_id", new_key.as_str());
        // A name field holds either the bare name (an enum's `enum`) or
        // the whole catalog key (a domain's `domain`, `s.d` outside
        // `public`); each keeps its form under the new name.
        for key in ["enum", "composite", "range", "domain", "name", "type"] {
            if doc.get_str(key) == Ok(target) {
                doc.insert(key, new_key.as_str());
            } else if doc.get_str(key) == Ok(old_bare.as_str()) {
                doc.insert(key, to);
            }
        }
        self.delete_type_doc(coll, target)?;
        self.insert_type_doc(coll, &new_key, doc)?;
        self.retarget_type_references(target, &new_key)?;
        done(tag)
    }

    /// `ALTER TYPE | DOMAIN t SET SCHEMA s` and `ALTER EXTENSION e SET
    /// SCHEMA s`. A type moves under its new key and every reference with
    /// it, as a rename moves it; an extension moves its types and records
    /// the schema. Messages measured on PostgreSQL 15.19.
    pub(crate) fn set_object_schema(
        &self,
        kind: &str,
        target: &str,
        schema: &str,
        written: &str,
    ) -> PgWireResult<Vec<Response>> {
        if schema != "pg_catalog" && !self.namespaces().iter().any(|(n, _)| n == schema) {
            return Err(error(
                "3F000",
                format!("schema \"{schema}\" does not exist"),
            ));
        }
        if kind == "extension" {
            let Some(mut ext) = self
                .type_catalog_docs(Self::EXTENSION_COLLECTION)?
                .iter()
                .find(|d| d.get_str("_id") == Ok(target))
                .map(|d| Document::clone(d))
            else {
                if target == "plpgsql" {
                    return Err(error(
                        "0A000",
                        format!("extension \"{target}\" does not support SET SCHEMA"),
                    ));
                }
                return Err(error(
                    "42704",
                    format!("extension \"{target}\" does not exist"),
                ));
            };
            if !ext.get_bool("relocatable").unwrap_or(false) {
                return Err(error(
                    "0A000",
                    format!("extension \"{target}\" does not support SET SCHEMA"),
                ));
            }
            let owned: Vec<Document> = self
                .type_catalog_docs(Self::BASE_TYPE_COLLECTION)?
                .iter()
                .filter(|d| d.get_str("extension") == Ok(target))
                .map(|d| Document::clone(d))
                .collect();
            for doc in owned {
                self.move_type(Self::BASE_TYPE_COLLECTION, doc, schema)?;
            }
            ext.insert("schema", schema);
            self.delete_type_doc(Self::EXTENSION_COLLECTION, target)?;
            self.insert_type_doc(Self::EXTENSION_COLLECTION, target, ext)?;
            return done("ALTER EXTENSION");
        }
        let tag = if kind == "domain" {
            "ALTER DOMAIN"
        } else {
            "ALTER TYPE"
        };
        let collections: Vec<&'static str> = if kind == "domain" {
            vec![Self::DOMAIN_COLLECTION]
        } else {
            Self::type_collections().to_vec()
        };
        for coll in collections {
            if let Some(d) = self
                .type_catalog_docs(coll)?
                .iter()
                .find(|d| d.get_str("_id") == Ok(target))
                .map(|d| Document::clone(d))
            {
                self.move_type(coll, d, schema)?;
                return done(tag);
            }
        }
        if kind == "type" {
            if let Some(doc) = self.multirange_owner(target)? {
                self.move_multirange(doc, target, schema)?;
                return done(tag);
            }
        }
        Err(error(
            "42704",
            format!(
                "type \"{}\" does not exist",
                Self::written_type_name(target, written)
            ),
        ))
    }

    /// A missing type as its error names it: as the statement wrote it
    /// (`public.nosuch`, `s.nosuch`), as PostgreSQL echoes it.
    fn written_type_name(target: &str, written: &str) -> String {
        if written.is_empty() {
            secantus_pgplan::pgtypes::user_type_catalog_name(target).to_string()
        } else {
            written.to_string()
        }
    }

    /// Move a user type's catalog row `doc` (of `coll`) into `schema`,
    /// retargeting every reference to its new key. A move to the schema it
    /// is in does nothing, as on PostgreSQL.
    fn move_type(&self, coll: &'static str, mut doc: Document, schema: &str) -> PgWireResult<()> {
        let old_key = doc.get_str("_id").unwrap_or_default().to_string();
        // An enum's or base type's row records its schema; a domain's is
        // the prefix of its key.
        let old_schema = doc
            .get_str("schema")
            .map(str::to_string)
            .unwrap_or_else(|_| {
                old_key
                    .rsplit_once('.')
                    .filter(|(s, _)| self.namespaces().iter().any(|(n, _)| n == s))
                    .map_or_else(|| "public".to_string(), |(s, _)| s.to_string())
            });
        let bare = old_key
            .strip_prefix(&format!("{old_schema}."))
            .unwrap_or(&old_key)
            .to_string();
        let new_key = Self::type_resolution(schema, &bare);
        if new_key == old_key {
            return Ok(());
        }
        let shown = secantus_pgplan::pgtypes::user_type_catalog_name(&bare);
        if self.type_name_held(schema, &bare)?.is_some() {
            return Err(error(
                "42710",
                format!("type \"{shown}\" already exists in schema \"{schema}\""),
            ));
        }
        // A composite moves as the relation it is
        // (`AlterRelationNamespaceInternal`).
        if coll == Self::COMPOSITE_COLLECTION && self.relation_exists_in(schema, shown)? {
            return Err(error(
                "42P07",
                format!("relation \"{shown}\" already exists in schema \"{schema}\""),
            ));
        }
        if coll == Self::RANGE_COLLECTION {
            Self::keep_range_multirange(&mut doc, &old_schema, &bare);
        }
        doc.insert("_id", new_key.as_str());
        if doc.contains_key("schema") {
            doc.insert("schema", schema);
        }
        for key in ["enum", "composite", "range", "domain", "name", "type"] {
            if doc.get_str(key) == Ok(old_key.as_str()) {
                doc.insert(key, new_key.as_str());
            }
        }
        self.delete_type_doc(coll, &old_key)?;
        self.insert_type_doc(coll, &new_key, doc)?;
        self.retarget_type_references(&old_key, &new_key)
    }

    /// `ALTER TYPE t RENAME ATTRIBUTE a TO b` on a composite type.
    pub(crate) fn rename_attribute(
        &self,
        target: &str,
        attr: &str,
        to: &str,
    ) -> PgWireResult<Vec<Response>> {
        // `renameatt` takes any relation's name, whichever statement named
        // it: a table's or a view's attribute is its column.
        if matches!(
            self.relation_kind(target)?,
            Some(
                crate::drop_kind::RelKind::Table
                    | crate::drop_kind::RelKind::View
                    | crate::drop_kind::RelKind::MatView
                    | crate::drop_kind::RelKind::ForeignTable
            )
        ) {
            let q = secantus_pgplan::scalar::quote_identifier;
            self.internal_sql(&format!(
                "ALTER TABLE {} RENAME COLUMN {} TO {}",
                secantus_pgplan::schemas::key_sql(target),
                q(attr),
                q(to)
            ))?;
            return done("ALTER TYPE");
        }
        // A composite type's attributes are its relation's columns, found
        // as a relation is (`renameatt`), not as a type.
        let missing = || {
            error(
                "42P01",
                format!(
                    "relation \"{}\" does not exist",
                    secantus_pgplan::pgtypes::user_type_catalog_name(target)
                ),
            )
        };
        let Some(mut doc) = self
            .type_catalog_docs(Self::COMPOSITE_COLLECTION)?
            .iter()
            .find(|d| d.get_str("_id") == Ok(target))
            .map(|d| Document::clone(d))
        else {
            return Err(missing());
        };
        let Some(Bson::Array(fields)) = doc.get_mut("fields") else {
            return Err(missing());
        };
        let name_of = |f: &Bson| match f {
            Bson::Array(f) => f.first().and_then(Bson::as_str).map(str::to_string),
            _ => None,
        };
        if fields.iter().any(|f| name_of(f).as_deref() == Some(to)) {
            return Err(error(
                "42701",
                format!("column \"{to}\" of relation \"{target}\" already exists"),
            ));
        }
        let Some(field) = fields
            .iter_mut()
            .find(|f| name_of(f).as_deref() == Some(attr))
        else {
            return Err(error("42703", format!("column \"{attr}\" does not exist")));
        };
        if let Bson::Array(f) = field {
            f[0] = Bson::String(to.to_string());
        }
        self.delete_type_doc(Self::COMPOSITE_COLLECTION, target)?;
        self.insert_type_doc(Self::COMPOSITE_COLLECTION, target, doc)?;
        done("ALTER TYPE")
    }

    /// `ALTER DOMAIN d RENAME CONSTRAINT c TO k`.
    fn rename_domain_constraint(
        &self,
        domain: &str,
        name: &str,
        to: &str,
    ) -> PgWireResult<Vec<Response>> {
        let Some(mut doc) = self
            .type_catalog_docs(Self::DOMAIN_COLLECTION)?
            .iter()
            .find(|d| d.get_str("_id") == Ok(domain))
            .map(|d| Document::clone(d))
        else {
            return Err(error(
                "42704",
                format!(
                    "type \"{}\" does not exist",
                    secantus_pgplan::pgtypes::user_type_catalog_name(domain)
                ),
            ));
        };
        let Some(Bson::Array(checks)) = doc.get_mut("checks") else {
            return Err(error(
                "42704",
                format!("constraint \"{name}\" for domain {domain} does not exist"),
            ));
        };
        let named =
            |c: &Bson, n: &str| matches!(c, Bson::Document(d) if d.get_str("name") == Ok(n));
        if checks.iter().any(|c| named(c, to)) {
            return Err(error(
                "42710",
                format!("constraint \"{to}\" for domain {domain} already exists"),
            ));
        }
        let Some(Bson::Document(check)) = checks.iter_mut().find(|c| named(c, name)) else {
            return Err(error(
                "42704",
                format!("constraint \"{name}\" for domain {domain} does not exist"),
            ));
        };
        check.insert("name", to);
        self.delete_type_doc(Self::DOMAIN_COLLECTION, domain)?;
        self.insert_type_doc(Self::DOMAIN_COLLECTION, domain, doc)?;
        done("ALTER DOMAIN")
    }

    /// `ALTER SCHEMA s RENAME TO t`: the schema row, and every type and
    /// routine recorded in it.
    fn rename_schema(&self, name: &str, to: &str) -> PgWireResult<Vec<Response>> {
        if !self.namespaces().iter().any(|(n, _)| n == name) {
            return Err(error("3F000", format!("schema \"{name}\" does not exist")));
        }
        if self.namespaces().iter().any(|(n, _)| n == to) {
            return Err(error("42P06", format!("schema \"{to}\" already exists")));
        }
        if matches!(
            name,
            "public" | "pg_catalog" | "information_schema" | "pg_toast"
        ) {
            return Err(error("42939", format!("unacceptable schema name \"{to}\"")));
        }
        if let Some(mut doc) = self
            .type_catalog_docs(Self::SCHEMA_COLLECTION)?
            .iter()
            .find(|d| d.get_str("_id") == Ok(name))
            .map(|d| Document::clone(d))
        {
            doc.insert("_id", to);
            self.delete_type_doc(Self::SCHEMA_COLLECTION, name)?;
            self.insert_type_doc(Self::SCHEMA_COLLECTION, to, doc)?;
        }
        let prefix = format!("{name}.");
        for coll in Self::type_collections() {
            for d in self.type_catalog_docs(coll)?.iter() {
                if d.get_str("schema") != Ok(name) {
                    continue;
                }
                let id = d.get_str("_id").unwrap_or_default().to_string();
                let new_id = match id.strip_prefix(&prefix) {
                    Some(bare) => format!("{to}.{bare}"),
                    None => id.clone(),
                };
                let mut doc = Document::clone(d);
                doc.insert("schema", to);
                doc.insert("_id", new_id.as_str());
                self.delete_type_doc(coll, &id)?;
                self.insert_type_doc(coll, &new_id, doc)?;
                if new_id != id {
                    self.retarget_type_references(&id, &new_id)?;
                }
            }
        }
        for d in self
            .type_catalog_docs_raw(Self::FUNCTION_COLLECTION)?
            .iter()
        {
            if d.get_str("schema") == Ok(name) {
                let mut doc = Document::clone(d);
                doc.insert("schema", to);
                let id = doc.get_str("_id").unwrap_or_default().to_string();
                // `pronamespace` is the schema's oid, which a rename keeps:
                // the `pg_proc` row is not rewritten (RP-1051).
                self.delete_type_doc(Self::FUNCTION_COLLECTION, &id)?;
                self.reinsert_type_doc(Self::FUNCTION_COLLECTION, &id, doc)?;
            }
        }
        done("ALTER SCHEMA")
    }
}

/// A storage filter names `field` as a path of its own (`{x: {$gt: 0}}`,
/// inside `$and`).
fn bson_names_field(filter: &Bson, field: &str) -> bool {
    match filter {
        Bson::Document(d) => d
            .iter()
            .any(|(k, v)| k == field || bson_names_field(v, field)),
        Bson::Array(a) => a.iter().any(|v| bson_names_field(v, field)),
        _ => false,
    }
}

/// A storage filter with its path `from` renamed to `to`.
pub(crate) fn rename_field_in_bson(filter: Bson, from: &str, to: &str) -> Bson {
    match filter {
        Bson::Document(d) => Bson::Document(
            d.into_iter()
                .map(|(k, v)| {
                    let k = if k == from { to.to_string() } else { k };
                    (k, rename_field_in_bson(v, from, to))
                })
                .collect(),
        ),
        Bson::Array(a) => Bson::Array(
            a.into_iter()
                .map(|v| rename_field_in_bson(v, from, to))
                .collect(),
        ),
        other => other,
    }
}
