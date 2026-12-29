//! `ALTER TABLE | VIEW | SEQUENCE | MATERIALIZED VIEW | FOREIGN TABLE ...
//! SET SCHEMA` (RP-1376), and the relation rename it shares with `ALTER
//! TABLE ... RENAME TO`.
//!
//! A relation outside `public` is keyed `schema.name` (`schemas.rs`), so a
//! move to another schema is a rename of its key, checked as PostgreSQL's
//! `AlterTableNamespace` checks it: the relation is found and its kind
//! matched to the statement's, an owned sequence refused, then the target
//! schema found, then each name the move takes into it -- the relation's,
//! its row type's, its indexes' and its owned sequences' -- checked free
//! there (`AlterRelationNamespaceInternal`, `AlterTypeNamespaceInternal`,
//! `AlterIndexNamespaces`, `AlterSeqNamespaces`), all before anything moves.
//!
//! PostgreSQL keeps everything that hangs off a relation by its oid, so a
//! rename or a move carries it along. Here what is keyed by the relation's
//! name is rewritten to the new key: its catalog row and row type, its
//! rows' collection, the views that read it, its grants, partitions,
//! inheritance children, triggers, rules, statistics objects, the foreign
//! keys that reference it and the sequences it owns (RP-1850).

use super::*;
use crate::drop_kind::RelKind;
use secantus_pgplan::schemas;
use secantus_pgplan::RelationSchemaKind as K;

fn error(code: &str, message: String, hint: Option<&str>) -> PgWireError {
    let mut info = ErrorInfo::new("ERROR".into(), code.into(), message);
    info.hint = hint.map(str::to_string);
    PgWireError::UserError(Box::new(info))
}

impl PgHandler {
    /// The key a relation keyed `relation` has once moved into `schema`.
    pub(crate) fn moved_relation_key(relation: &str, schema: &str) -> String {
        schemas::relation_key(schema, &schemas::relname_of(relation))
    }

    /// The sequences a column of `table` owns (`OWNED BY table.column`):
    /// their keys, and the column each is owned by.
    fn owned_sequences(&self, table: &str) -> PgWireResult<Vec<(String, String)>> {
        let prefix = format!("{table}.");
        Ok(self
            .all_sequence_docs()?
            .iter()
            .filter_map(|d| {
                let owner = d.get_str("owned_by").ok()?;
                let column = owner.strip_prefix(&prefix).filter(|c| !c.contains('.'))?;
                Some((d.get_str("_id").ok()?.to_string(), column.to_string()))
            })
            .collect())
    }

    /// `AlterTableNamespace`.
    pub(crate) fn set_relation_schema(
        &self,
        kind: K,
        relation: &str,
        schema: &str,
        missing_ok: bool,
    ) -> PgWireResult<Vec<Response>> {
        let done = || Ok(vec![Response::Execution(Tag::new(kind.tag()))]);
        let bare = schemas::relname_of(relation);
        // `RangeVarGetRelidExtended`.
        let Some(found) = self.relation_kind(relation)? else {
            let mut skipped = bare.clone();
            if let Some((missing, name)) = schemas::missing_schema_of(relation) {
                if !missing_ok {
                    return Err(error(
                        "3F000",
                        format!("schema \"{missing}\" does not exist"),
                        None,
                    ));
                }
                skipped = name.to_string();
            }
            if missing_ok {
                // `AlterTableNamespace` names `relation->relname`.
                self.notice(
                    "00000",
                    format!("relation \"{skipped}\" does not exist, skipping"),
                    None,
                );
                return done();
            }
            return Err(error(
                "42P01",
                format!("relation \"{relation}\" does not exist"),
                None,
            ));
        };
        // `RangeVarCallbackForAlterRelation`: the statement's kind against
        // the relation's.
        let wanted = match kind {
            K::Table => None,
            K::View => Some(RelKind::View),
            K::Sequence => Some(RelKind::Sequence),
            K::MatView => Some(RelKind::MatView),
            K::ForeignTable => Some(RelKind::ForeignTable),
        };
        if let Some(wanted) = wanted.filter(|w| *w != found) {
            return Err(error("42809", wanted.nota_msg(&bare), None));
        }
        match found {
            RelKind::CompositeType => {
                return Err(error(
                    "42809",
                    format!("\"{bare}\" is a composite type"),
                    Some("Use ALTER TYPE instead."),
                ));
            }
            RelKind::Index => {
                return Err(error(
                    "42809",
                    format!("cannot change schema of index \"{bare}\""),
                    Some("Change the schema of the table instead."),
                ));
            }
            _ => {}
        }
        // A sequence a column owns moves only with its table.
        if found == RelKind::Sequence {
            let owner = self
                .sequence_doc(relation)?
                .and_then(|d| d.get_str("owned_by").ok().map(str::to_string))
                .and_then(|o| o.rsplit_once('.').map(|(t, _)| t.to_string()))
                .filter(|t| !t.is_empty());
            if let Some(table) = owner {
                let mut info = ErrorInfo::new(
                    "ERROR".into(),
                    "0A000".into(),
                    "cannot move an owned sequence into another schema".into(),
                );
                info.detail = Some(format!(
                    "Sequence \"{bare}\" is linked to table \"{}\".",
                    schemas::relname_of(&table)
                ));
                return Err(PgWireError::UserError(Box::new(info)));
            }
        }
        // `RangeVarGetAndCheckCreationNamespace`, then `CheckSetNamespace`.
        let target = schema;
        if target != "pg_temp" && !self.namespaces().iter().any(|(n, _)| n == target) {
            return Err(error(
                "3F000",
                format!("schema \"{target}\" does not exist"),
                None,
            ));
        }
        let (old_schema, _) = schemas::split_key(relation);
        let is_temp = |s: &str| s == "pg_temp" || s.starts_with("pg_temp_");
        if is_temp(target) || is_temp(&old_schema) {
            return Err(error(
                "0A000",
                "cannot move objects into or out of temporary schemas".into(),
                None,
            ));
        }
        // `CheckSetNamespace`'s TOAST check; `pg_catalog` and
        // `information_schema` take a relation like any other schema.
        if target == "pg_toast" || old_schema == "pg_toast" {
            return Err(error(
                "0A000",
                "cannot move objects into or out of TOAST schema".into(),
                None,
            ));
        }
        // A move to the schema it is in moves nothing.
        if old_schema == target {
            return done();
        }
        let new_key = schemas::relation_key(target, &bare);
        let taken = |name: &str| -> PgWireResult<()> {
            if self.relation_exists_in(target, name)?
                || self
                    .sequence_doc(&schemas::relation_key(target, name))?
                    .is_some()
            {
                return Err(error(
                    "42P07",
                    format!("relation \"{name}\" already exists in schema \"{target}\""),
                    None,
                ));
            }
            Ok(())
        };
        taken(&bare)?;
        // Its row type (a sequence has none).
        if found != RelKind::Sequence && self.type_name_held(target, &bare)?.is_some() {
            return Err(error(
                "42710",
                format!("type \"{bare}\" already exists in schema \"{target}\""),
                None,
            ));
        }
        let mut sequences = Vec::new();
        if matches!(
            found,
            RelKind::Table | RelKind::MatView | RelKind::ForeignTable
        ) {
            if let Some(def) = self.lookup(relation) {
                for ix in self.index_relations_of(&Arc::new(def)) {
                    taken(&schemas::relname_of(&ix.name))?;
                }
            }
            for (seq, _) in self.owned_sequences(relation)? {
                let seq_bare = schemas::relname_of(&seq);
                taken(&seq_bare)?;
                sequences.push((seq, schemas::relation_key(target, &seq_bare)));
            }
        }
        match found {
            RelKind::View => {
                self.rename_view(relation, &new_key, false, kind == K::Table)?;
            }
            RelKind::Sequence => {
                self.rename_sequence(relation, &new_key, false)?;
            }
            RelKind::MatView => {
                self.execute(
                    Statement::RenameMatView {
                        matview: relation.to_string(),
                        to: new_key.clone(),
                        missing_ok: false,
                    },
                    0,
                )?;
            }
            _ => {
                let Some(def) = self.lookup(relation) else {
                    return Err(error(
                        "42P01",
                        format!("relation \"{relation}\" does not exist"),
                        None,
                    ));
                };
                self.rename_table_to(relation, def, &new_key)?;
            }
        }
        for (seq, to) in sequences {
            self.rename_sequence(&seq, &to, false)?;
        }
        done()
    }

    /// Rename table `table` (whose definition is `def`) to the key `to`,
    /// checked free already: `RenameRelationInternal`, and what PostgreSQL
    /// keeps by the table's oid, rewritten to its new name.
    pub(crate) fn rename_table_to(
        &self,
        table: &str,
        mut def: TableDef,
        to: &str,
    ) -> PgWireResult<()> {
        let to = to.to_string();
        self.storage
            .rename_collection(self.db(), table, self.db(), &to, false)
            .map_err(|e| Self::storage_err("could not rename the table", e))?;
        // The catalog row is KEYED by the table name, so the rename is
        // a delete plus an insert rather than an update in place. Its
        // row type -- which `pg_class` and regclass read the relation's
        // name and oid from -- follows, as `RenameRelation` renames it.
        self.delete_catalog(table)?;
        self.rename_row_type(table, &to)?;
        // The table as it stood: its indexes and TOAST table keep
        // their oids, as `RenameRelation` renames in place.
        let before = def.clone();
        // A primary key named for the table keeps the name it was
        // made with: the constraint and its index are not renamed.
        if def.columns.iter().any(|c| c.pk) && def.extra.get_str("pk_name").is_err() {
            def.extra.insert("pk_name", pk_constraint_name(&before));
        }
        def.name = to.clone();
        // A foreign key of the table's own that references it.
        for fk in &mut def.foreign_keys {
            if fk.ref_table == table {
                fk.ref_table = to.clone();
            }
        }
        self.rewrite_catalog_from(&to, &def, Some(&before))?;
        self.note_uncommitted(table, None);
        // Views reading the table follow the rename, and so do its
        // grants.
        self.rename_relation_in_views(table, &to)?;
        self.rewrite_stored_sql(&|sql| {
            secantus_pgplan::stored_names::relation_moved(sql, table, &to)
        })?;
        self.move_grants(table, &to)?;
        // Its partitions and inheritance children follow the new name, and
        // so do the foreign keys of other tables that reference it.
        for mut child in self.all_table_defs()? {
            if child.name == to {
                continue;
            }
            let mut changed = false;
            if child.extra.get_str("partition_of") == Ok(table) {
                child.extra.insert("partition_of", to.as_str());
                changed = true;
            }
            if let Ok(parents) = child.extra.get_array("inherits") {
                if parents.iter().any(|p| p.as_str() == Some(table)) {
                    let parents: Vec<Bson> = parents
                        .iter()
                        .map(|p| match p.as_str() {
                            Some(p) if p == table => Bson::String(to.clone()),
                            _ => p.clone(),
                        })
                        .collect();
                    child.extra.insert("inherits", parents);
                    changed = true;
                }
            }
            for fk in &mut child.foreign_keys {
                if fk.ref_table == table {
                    fk.ref_table = to.clone();
                    changed = true;
                }
            }
            if changed {
                self.rewrite_catalog(&child.name.clone(), &child)?;
            }
        }
        // Its triggers and rules, keyed by the table's name.
        for mut t in self.trigger_docs()? {
            if t.get_str("table") == Ok(table) {
                let id = t.get_str("_id").unwrap_or_default().to_string();
                let new_id = id.replacen(table, &to, 1);
                t.insert("table", to.as_str());
                t.insert("_id", new_id.clone());
                self.delete_type_doc(triggers::TRIGGER_COLLECTION, &id)?;
                self.insert_type_doc(triggers::TRIGGER_COLLECTION, &new_id, t)?;
            }
        }
        for mut r in self.rule_docs() {
            if r.get_str("table") == Ok(table) {
                let id = r.get_str("_id").unwrap_or_default().to_string();
                let new_id = id.replacen(table, &to, 1);
                r.insert("table", to.as_str());
                r.insert("_id", new_id.clone());
                self.delete_type_doc(rules::RULE_COLLECTION, &id)?;
                self.insert_type_doc(rules::RULE_COLLECTION, &new_id, r)?;
            }
        }
        // Its policies and row-security flags.
        self.move_table_policies(table, Some(&to))?;
        // Its statistics objects.
        for mut s in self.catalog_docs(catalog_objects::STATISTICS_COLLECTION) {
            if s.get_str("table") == Ok(table) {
                let id = s.get_str("_id").unwrap_or_default().to_string();
                s.insert("table", to.as_str());
                self.put(catalog_objects::STATISTICS_COLLECTION, &id, s)?;
            }
        }
        // The sequences its columns own stay owned by it.
        for (seq, column) in self.owned_sequences(table)? {
            self.note_txn_sequence(&seq);
            self.storage
                .update_matching(
                    self.db(),
                    SEQUENCE_COLLECTION,
                    &bson::doc! { "_id": &seq },
                    &bson::doc! { "$set": { "owned_by": format!("{to}.{column}") } },
                    false,
                    false,
                    &[],
                    &secantus_core::vars::Vars::new(),
                    None,
                    None,
                    false,
                )
                .map_err(|e| Self::storage_err("could not record the sequence owner", e))?;
        }
        Ok(())
    }
}
