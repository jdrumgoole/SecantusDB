//! Who may change a relation (RP-1655).
//!
//! PostgreSQL 15's `pg_class_ownercheck` (aclchk.c): the current user owns a
//! relation when it is a superuser or `has_privs_of_role` of the relation's
//! owner -- the owner, or a member that inherits it. A statement that needs
//! the owner refuses anyone else with `aclcheck_error(ACLCHECK_NOT_OWNER,
//! objtype, name)`: 42501 `must be owner of <word> <name>`. The word is
//! `get_relkind_objtype`'s for the relation (`table`, `view`, `materialized
//! view`, `index`, `sequence`, `foreign table`) where the check is a
//! `RangeVarCallback*` or `DefineQueryRewrite`; it is `relation` where
//! `check_object_ownership` asks for something that hangs off a relation (a
//! column, a constraint, a rule, a trigger, a policy). The name is the
//! relation's own (`rv->relname`, `RelationGetRelationName`), never its
//! schema.
//!
//! Each statement's check sits at PostgreSQL's point in it, which
//! [`PgHandler::check_owner_for`] follows: the relation is looked up first
//! (a missing one is the statement's own 42P01, or its IF EXISTS notice);
//! a DROP checks the kind (`DropErrorMsgWrongType`) before the owner, and
//! lets the owner of the relation's schema through
//! (`RangeVarCallbackForDropRelation`); an ALTER checks the owner first, so
//! `ALTER TABLE v ...` on a view is `must be owner of view v` before
//! anything says it is a view. Measured, all 75 statements of
//! `tests/backlog/test_rp_owner_checks.py`, against PostgreSQL 15.20.

use super::drop_kind::RelKind;
use super::*;

impl RelKind {
    /// `get_relkind_objtype`, as `aclcheck_error`'s not-owner message
    /// names it.
    pub(crate) fn objtype_word(self) -> &'static str {
        match self {
            RelKind::Table => "table",
            RelKind::Sequence => "sequence",
            RelKind::View => "view",
            RelKind::MatView => "materialized view",
            RelKind::Index => "index",
            RelKind::CompositeType => "type",
            RelKind::ForeignTable => "foreign table",
        }
    }
}

/// `aclcheck_error(ACLCHECK_NOT_OWNER, ...)`.
pub(crate) fn not_owner(word: &str, name: &str) -> PgWireError {
    PgWireError::UserError(Box::new(ErrorInfo::new(
        "ERROR".into(),
        "42501".into(), // insufficient_privilege
        format!(
            "must be owner of {word} {}",
            secantus_pgplan::schemas::relname_of(name)
        ),
    )))
}

impl PgHandler {
    /// `has_privs_of_role(GetUserId(), owner)`, with `superuser_arg`'s
    /// bypass first, as `pg_class_ownercheck` and its siblings ask it.
    pub(crate) fn current_role_owns(&self, owner: &str) -> bool {
        let role = self.current_role_name();
        self.is_superuser(&role) || self.role_is_member(&role, owner)
    }

    /// The role that owns relation `key` of `kind`, as `pg_class.relowner`
    /// reports it: a table's or materialized view's recorded owner, an
    /// index's table's, a view's or sequence's own, a composite type's
    /// type's.
    pub(crate) fn relation_owner_of(&self, key: &str, kind: RelKind) -> PgWireResult<String> {
        let recorded = match kind {
            RelKind::Table | RelKind::MatView | RelKind::ForeignTable => {
                return Ok(match self.lookup(key) {
                    Some(def) => self.table_owner(&def),
                    None => self.session_user_name(),
                })
            }
            RelKind::Index => {
                return Ok(match self.find_index_by_name(key)? {
                    Some((def, _)) => self.table_owner(&def),
                    None => self.session_user_name(),
                })
            }
            RelKind::View => self
                .view_doc(key)
                .and_then(|d| d.get_str("owner").ok().map(str::to_string)),
            RelKind::Sequence => self
                .sequence_doc(key)?
                .and_then(|d| d.get_str("owner").ok().map(str::to_string)),
            RelKind::CompositeType => {
                let bare = key.strip_prefix("public.").unwrap_or(key);
                self.type_owner_oids()
                    .into_iter()
                    .find(|(name, _)| name == bare)
                    .and_then(|(_, oid)| {
                        self.roles_shared()
                            .ok()?
                            .iter()
                            .find(|r| r.oid == oid)
                            .map(|r| r.name.clone())
                    })
            }
        };
        Ok(recorded.unwrap_or_else(|| self.session_user_name()))
    }

    /// `pg_class_ownercheck` on relation `key` of `kind`, refused as `word`
    /// (`relation` for `check_object_ownership`'s rule, trigger, policy,
    /// constraint and column).
    pub(crate) fn check_relation_owner_as(
        &self,
        key: &str,
        kind: RelKind,
        word: &str,
    ) -> PgWireResult<()> {
        let owner = self.relation_owner_of(key, kind)?;
        if self.current_role_owns(&owner) {
            return Ok(());
        }
        Err(not_owner(word, key))
    }

    /// `RangeVarCallbackForDropRelation`'s owner test, after its kind test:
    /// the relation's owner, or the owner of the schema it is in
    /// (`pg_namespace_ownercheck`), may drop it.
    pub(crate) fn check_drop_owner(&self, key: &str, kind: RelKind) -> PgWireResult<()> {
        let owner = self.relation_owner_of(key, kind)?;
        if self.current_role_owns(&owner) {
            return Ok(());
        }
        let (schema, _) = secantus_pgplan::schemas::split_key(key);
        let schema_owner = self.schema_owner(&schema);
        if self.current_role_owns(&schema_owner) {
            return Ok(());
        }
        Err(not_owner(kind.objtype_word(), key))
    }

    /// `pg_statistics_object_ownercheck` on a found statistics object's
    /// recorded owner, refused with the name as written
    /// (`NameListToString(defnames)`).
    pub(crate) fn check_statistics_owner(&self, doc: &Document, written: &str) -> PgWireResult<()> {
        let owner = doc
            .get_str("owner")
            .map(str::to_string)
            .unwrap_or_else(|_| self.session_user_name());
        if self.current_role_owns(&owner) {
            return Ok(());
        }
        Err(PgWireError::UserError(Box::new(ErrorInfo::new(
            "ERROR".into(),
            "42501".into(),
            format!("must be owner of statistics object {written}"),
        ))))
    }

    /// `pg_database_ownercheck(MyDatabaseId, GetUserId())`.
    pub(crate) fn current_role_owns_database(&self) -> bool {
        let owner = self.databases.all(&self.storage).ok().and_then(|ds| {
            ds.into_iter()
                .find(|d| d.name == self.db())
                .map(|d| d.owner)
        });
        match owner {
            Some(owner) => self.current_role_owns(&owner),
            None => self.is_superuser(&self.current_role_name()),
        }
    }

    /// `vacuum_is_relation_owner`: may the current role VACUUM / ANALYZE
    /// relation `relname`? Its owner, a superuser, or -- for a relation that
    /// is not shared -- the database's owner may; anyone else is told, with
    /// a WARNING, that the relation is skipped.
    fn vacuum_may(
        &self,
        relname: &str,
        owns: bool,
        shared: bool,
        in_pg_catalog: bool,
        vacuum: bool,
        db_owner: bool,
    ) -> bool {
        if owns || (db_owner && !shared) {
            return true;
        }
        let verb = if vacuum { "vacuum" } else { "analyze" };
        let who = if shared {
            "only superuser"
        } else if in_pg_catalog {
            "only superuser or database owner"
        } else {
            "only table or database owner"
        };
        self.warning(
            "01000",
            format!("skipping \"{relname}\" --- {who} can {verb} it"),
        );
        false
    }

    /// The relations a VACUUM / ANALYZE naming `tables` keeps: each the
    /// current role may process, the others skipped with their WARNING
    /// (`vacuum_is_relation_owner` from `expand_vacuum_rel`).
    pub(crate) fn vacuum_owned_named(
        &self,
        vacuum: bool,
        tables: &[(String, Vec<String>)],
    ) -> PgWireResult<Vec<(String, Vec<String>)>> {
        let db_owner = self.current_role_owns_database();
        let mut kept = Vec::with_capacity(tables.len());
        for (t, columns) in tables {
            let kind = self.relation_kind(t)?.unwrap_or(RelKind::Table);
            let owns = self.current_role_owns(&self.relation_owner_of(t, kind)?);
            let bare = secantus_pgplan::schemas::relname_of(t);
            if self.vacuum_may(&bare, owns, false, false, vacuum, db_owner) {
                kept.push((t.clone(), columns.clone()));
            }
        }
        Ok(kept)
    }

    /// A database-wide VACUUM / ANALYZE (`get_all_vacuum_rels`): every
    /// `pg_class` row, in its heap order, is asked `vacuum_is_relation_owner`
    /// before its kind is, so each relation the role may not process --
    /// catalogs, TOAST tables, indexes and views among them -- is one
    /// WARNING. True when the role may process every user table (a
    /// superuser, or the database's owner); otherwise it may process only
    /// those it owns.
    pub(crate) fn vacuum_all_warnings(&self, vacuum: bool) -> bool {
        let role = self.current_role_name();
        if self.is_superuser(&role) {
            return true;
        }
        let db_owner = self.current_role_owns_database();
        let Some(def) = Self::virtual_table("pg_class") else {
            return db_owner;
        };
        let f = |name: &str| def.field_of(name);
        let (Some(name_f), Some(owner_f), Some(shared_f), Some(nsp_f)) = (
            f("relname"),
            f("relowner"),
            f("relisshared"),
            f("relnamespace"),
        ) else {
            return db_owner;
        };
        let roles = self.roles_shared().ok();
        const PG_CATALOG_NAMESPACE: i64 = 11;
        for row in self
            .virtual_rows("pg_class", &Document::new())
            .unwrap_or_default()
        {
            let relname = row.get_str(&name_f).unwrap_or_default();
            let owner_oid = row.get(&owner_f).and_then(crate::bson_i64).unwrap_or(10);
            let owner = roles.as_ref().and_then(|rs| {
                rs.iter()
                    .find(|r| r.oid == owner_oid)
                    .map(|r| r.name.clone())
            });
            let owns = owner.is_some_and(|o| self.current_role_owns(&o));
            let shared = row.get_bool(&shared_f).unwrap_or(false);
            let catalog = row.get(&nsp_f).and_then(crate::bson_i64) == Some(PG_CATALOG_NAMESPACE);
            self.vacuum_may(relname, owns, shared, catalog, vacuum, db_owner);
        }
        db_owner
    }

    /// The ownership PostgreSQL checks while it looks a utility statement's
    /// target up, before the statement is analysed (RP-1655): so a role that
    /// does not own it is refused ahead of anything the statement itself is
    /// refused for, here or by the planner. A target that is not there is
    /// left to the statement's own error.
    pub(crate) fn check_lookup_owner(&self, sql: &str) -> PgWireResult<()> {
        use secantus_pgplan::privileges::OwnerTarget as T;
        if self.is_superuser(&self.current_role_name()) {
            return Ok(());
        }
        match secantus_pgplan::privileges::sql_owner_target(sql) {
            Some(T::Relation(key)) => self.check_owns_relation(&key, None),
            Some(T::RelationOf(key, object)) => {
                let rule = format!("{key}/{object}");
                let policy = format!("{key}\0{object}");
                let found = self
                    .rule_docs()
                    .iter()
                    .any(|d| d.get_str("_id") == Ok(rule.as_str()))
                    || self
                        .policy_docs()
                        .iter()
                        .any(|d| d.get_str("_id") == Ok(policy.as_str()));
                if found {
                    self.check_owns_relation(&key, Some("relation"))
                } else {
                    Ok(())
                }
            }
            Some(T::Statistics(name)) => {
                match self.catalog_doc(crate::catalog_objects::STATISTICS_COLLECTION, &name) {
                    Some(doc) => self.check_statistics_owner(&doc, &name),
                    None => Ok(()),
                }
            }
            None => Ok(()),
        }
    }

    /// The owner check of a statement that names an existing relation by
    /// `key` (`RangeVarCallbackOwnsRelation`,
    /// `RangeVarCallbackForAlterRelation`, `DefineQueryRewrite` and the
    /// rename callbacks): nothing when no relation has the name -- the
    /// statement reports that itself, in its own words, and an IF EXISTS
    /// skips it -- else the relation's word, or `word` when given.
    pub(crate) fn check_owns_relation(&self, key: &str, word: Option<&str>) -> PgWireResult<()> {
        let kind = if self.find_index_by_name(key)?.is_some() && self.lookup(key).is_none() {
            Some(RelKind::Index)
        } else {
            self.relation_kind(key)?
        };
        match kind {
            None => Ok(()),
            Some(kind) => {
                self.check_relation_owner_as(key, kind, word.unwrap_or(kind.objtype_word()))
            }
        }
    }

    /// The owner check of the statements whose check is a lookup callback
    /// PostgreSQL runs before the statement's own work: each named
    /// relation, in the order written. A DROP is checked by
    /// `check_drop_kinds`, after each name's kind; GRANT, LOCK and CREATE
    /// TRIGGER are privilege checks, made where those statements run.
    pub(crate) fn check_owner_for(&self, stmt: &Statement) -> PgWireResult<()> {
        self.check_relation_owner_for(stmt)?;
        self.refuse_catalog_ddl(stmt)
    }

    /// The `!allowSystemTableMods && IsSystemClass(...)` test PostgreSQL
    /// makes after the owner test, in `RangeVarCallbackForAlterRelation`,
    /// `RangeVarCallbackForDropRelation`, `truncate_check_rel`,
    /// `DefineIndex`, `RangeVarCallbackForPolicy` and `CreateStatistics`:
    /// 42501 `permission denied: "pg_class" is a system catalog`, for a
    /// superuser too (RP-1656).
    fn refuse_catalog_ddl(&self, stmt: &Statement) -> PgWireResult<()> {
        match stmt {
            Statement::AlterTable { table, .. }
            | Statement::RenameTable { table, .. }
            | Statement::RenameColumn { table, .. } => self.refuse_system_catalog(table),
            Statement::CreateIndex(ci) => self.refuse_system_catalog(&ci.table),
            Statement::Policy(
                secantus_pgplan::PolicyChange::Create { table, .. }
                | secantus_pgplan::PolicyChange::Alter { table, .. },
            ) => self.refuse_system_catalog(table),
            Statement::Catalog(secantus_pgplan::catalog_stmts::CatalogOp::CreateStatistics {
                table,
                ..
            }) => self.refuse_system_catalog(table),
            Statement::Truncate { tables, .. } => self.refuse_catalogs_in_order(tables),
            Statement::DropTable(d) => self.refuse_catalogs_in_order(&d.tables),
            _ => Ok(()),
        }
    }

    /// Name by name, as PostgreSQL opens them: a catalog is refused unless
    /// an earlier name is one the statement's own lookup reports first.
    fn refuse_catalogs_in_order(&self, names: &[String]) -> PgWireResult<()> {
        for name in names {
            self.refuse_system_catalog(name)?;
            if self.relation_kind(name)?.is_none() {
                break;
            }
        }
        Ok(())
    }

    fn check_relation_owner_for(&self, stmt: &Statement) -> PgWireResult<()> {
        match stmt {
            Statement::AlterTable { table, .. }
            | Statement::RenameTable { table, .. }
            | Statement::RenameColumn { table, .. }
            | Statement::CreateRule { table, .. } => self.check_owns_relation(table, None),
            Statement::AlterView { view, .. }
            | Statement::RenameView { view, .. }
            | Statement::RenameViewColumn { view, .. } => self.check_owns_relation(view, None),
            Statement::RenameMatView { matview, .. } => self.check_owns_relation(matview, None),
            Statement::AlterIndexOptions { index, .. } => self.check_owns_relation(index, None),
            Statement::AlterSequence { name, .. } | Statement::AlterSequenceOwner { name, .. } => {
                self.check_owns_relation(name, None)
            }
            Statement::RenameObject { kind, target, .. }
                if matches!(
                    kind.as_str(),
                    "index" | "constraint" | "sequence" | "trigger" | "rule"
                ) =>
            {
                self.check_owns_relation(target, None)
            }
            Statement::CreateIndex(ci) => self.check_owns_relation(&ci.table, None),
            // `RangeVarCallbackForPolicy`: the owner before the policy is
            // looked for. DROP POLICY / RULE / TRIGGER find the object first
            // and are checked where they drop it (`check_object_ownership`).
            Statement::Policy(
                secantus_pgplan::PolicyChange::Create { table, .. }
                | secantus_pgplan::PolicyChange::Alter { table, .. },
            ) => self.check_owns_relation(table, None),
            Statement::RefreshMatView { name, .. } => self.check_owns_relation(name, None),
            // `AlterTableNamespace`: `RangeVarCallbackForAlterRelation`.
            Statement::SetRelationSchema { relation, .. } => {
                self.check_owns_relation(relation, None)
            }
            Statement::Cluster {
                table: Some(table), ..
            } => self.check_owns_relation(table, None),
            _ => Ok(()),
        }
    }
}
