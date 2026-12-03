//! One name space for a schema's types, whatever their kind.
//!
//! PostgreSQL keeps every type in `pg_type`, whose unique index is on
//! `(typname, typnamespace)`: an enum, a composite, a domain, a range, its
//! multirange, a base type (a shell included) and each relation's row type
//! share their schema's names. Here each kind has a catalog of its own, so
//! the index's answer is asked of all of them in one place (RP-1220).
//!
//! An array type never holds a name: PostgreSQL moves one out of a new
//! type's way (`moveArrayTypeName`), and this server works the array names
//! out from the types there are.

use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};
use secantus_pgplan::{pgtypes, schemas};

use crate::{PgHandler, RoleInfo};

/// What holds a type name.
pub(crate) enum TypeNameHeld {
    /// A shell, by its catalog key and oid: `TypeCreate` completes it in
    /// place, and every other use of the name is refused.
    Shell { key: String, oid: i64 },
    /// A type of any kind that is more than a shell.
    Defined,
}

/// A shell to complete: its catalog key and its oid, which the new type takes.
pub(crate) type Shell = Option<(String, i64)>;

fn duplicate(message: String) -> ErrorInfo {
    ErrorInfo::new("ERROR".into(), "42710".into(), message)
}

impl PgHandler {
    /// The type named `name` in `schema`, as the `TYPENAMENSP` syscache finds
    /// it. `name` may be a type's key (`"int"`, see `user_type_key`) or a
    /// relation's plain name.
    pub(crate) fn type_name_held(
        &self,
        schema: &str,
        name: &str,
    ) -> PgWireResult<Option<TypeNameHeld>> {
        let name = pgtypes::user_type_catalog_name(name);
        if schema == "pg_catalog" && pgtypes::catalog_holds_type(name) {
            return Ok(Some(TypeNameHeld::Defined));
        }
        // A catalog row's `_id` is the type's key or, for a relation's row
        // type and a domain, the relation-style one.
        let mut keys = Vec::with_capacity(4);
        for n in [name.to_string(), pgtypes::user_type_key(name)] {
            for key in [
                Self::type_resolution(schema, &n),
                schemas::relation_key(schema, &n),
            ] {
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
        // Each catalog is `_id`-sorted, so a CREATE does not slow down as
        // the schema grows (RP-928).
        for coll in Self::type_collections()
            .into_iter()
            .chain([Self::VIEW_COLLECTION])
        {
            let docs = self.type_catalog_docs(coll)?;
            for key in &keys {
                let found = docs
                    .binary_search_by(|d| d.get_str("_id").unwrap_or_default().cmp(key))
                    .ok()
                    .map(|at| &docs[at]);
                let Some(doc) = found else { continue };
                if coll == Self::BASE_TYPE_COLLECTION && !doc.get_bool("defined").unwrap_or(false) {
                    let oid = doc
                        .get_i64("oid")
                        .or_else(|_| doc.get_i32("oid").map(i64::from))
                        .unwrap_or(0);
                    return Ok(Some(TypeNameHeld::Shell {
                        key: key.clone(),
                        oid,
                    }));
                }
                return Ok(Some(TypeNameHeld::Defined));
            }
        }
        let bare = pgtypes::user_type_catalog_name(name);
        let multirange = self.user_ranges()?.iter().any(|r| {
            r.multirange_schema == schema && pgtypes::user_type_catalog_name(&r.multirange) == bare
        });
        Ok(multirange.then_some(TypeNameHeld::Defined))
    }

    /// The names of the user types `pg_catalog` holds, each range's
    /// multirange among them. Every type catalog is `_id`-sorted, so a
    /// catalog with none there costs a search of each.
    pub(crate) fn catalog_user_types(&self) -> PgWireResult<std::collections::HashSet<String>> {
        const PREFIX: &str = "pg_catalog.";
        let mut out = std::collections::HashSet::new();
        for coll in Self::type_collections() {
            let docs = self.type_catalog_docs(coll)?;
            let id = |d: &bson::Document| d.get_str("_id").unwrap_or_default().to_string();
            let from = docs.partition_point(|d| id(d).as_str() < PREFIX);
            for d in &docs[from..] {
                let key = id(d);
                let Some(name) = key.strip_prefix(PREFIX) else {
                    break;
                };
                out.insert(pgtypes::user_type_catalog_name(name).to_string());
            }
        }
        // A multirange is in the schema its range's row names, which need not
        // be the range's.
        for r in self.user_ranges()? {
            if r.multirange_schema == "pg_catalog" {
                out.insert(pgtypes::user_type_catalog_name(&r.multirange).to_string());
            }
        }
        Ok(out)
    }

    /// `heap_create`: no relation is made in `pg_catalog`, whoever asks
    /// (`allow_system_table_mods` is off). Checked after the name is known
    /// to be free.
    pub(crate) fn refuse_catalog_relation(schema: &str, name: &str) -> PgWireResult<()> {
        if schema != "pg_catalog" {
            return Ok(());
        }
        let mut info = ErrorInfo::new(
            "ERROR".into(),
            "42501".into(),
            format!("permission denied to create \"{schema}.{name}\""),
        );
        info.detail = Some("System catalog modifications are currently disallowed.".into());
        Err(PgWireError::UserError(Box::new(info)))
    }

    /// A new type's name is free, or a shell's (returned, for
    /// [`Self::complete_shell`]): the check `DefineEnum`, `DefineDomain`,
    /// `DefineRange` and `DefineCompositeType` each open with.
    pub(crate) fn check_new_type_name(&self, schema: &str, name: &str) -> PgWireResult<Shell> {
        match self.type_name_held(schema, name)? {
            None => Ok(None),
            Some(TypeNameHeld::Shell { key, oid }) => Ok(Some((key, oid))),
            Some(TypeNameHeld::Defined) => Err(Self::type_exists(name)),
        }
    }

    /// 42710 `type "t" already exists`.
    pub(crate) fn type_exists(name: &str) -> PgWireError {
        PgWireError::UserError(Box::new(duplicate(format!(
            "type \"{}\" already exists",
            pgtypes::user_type_catalog_name(name)
        ))))
    }

    /// The type a new range makes beside itself needs its name free too
    /// (`makeMultirangeTypeName`), a shell's included.
    pub(crate) fn check_multirange_name(&self, schema: &str, range: &str) -> PgWireResult<()> {
        let range = pgtypes::user_type_catalog_name(range);
        let multirange = secantus_pgplan::range::multirange_name_for(range);
        if self.type_name_held(schema, &multirange)?.is_none() {
            return Ok(());
        }
        let mut info = duplicate(format!("type \"{multirange}\" already exists"));
        info.detail = Some(format!(
            "Failed while creating a multirange type for type \"{range}\"."
        ));
        info.hint = Some(
            "You can manually specify a multirange type name using the \
             \"multirange_type_name\" attribute."
                .into(),
        );
        Err(PgWireError::UserError(Box::new(info)))
    }

    /// A multirange named by `multirange_type_name` (`DefineRange`, 15.20):
    /// a defined type of the name is 42710 `type "m" already exists`, with
    /// none of the derived name's detail; a shell is `TypeCreate`'s internal
    /// error, as it cannot take the multirange's preassigned oid; and the
    /// range's own name, which `DefineRange` cannot yet see, fails on
    /// `pg_type`'s unique index.
    pub(crate) fn check_named_multirange(
        &self,
        range_schema: &str,
        range: &str,
        schema: &str,
        name: &str,
    ) -> PgWireResult<()> {
        let bare = pgtypes::user_type_catalog_name(name);
        if schema == range_schema && bare == pgtypes::user_type_catalog_name(range) {
            let mut info = ErrorInfo::new(
                "ERROR".into(),
                "23505".into(),
                "duplicate key value violates unique constraint \"pg_type_typname_nsp_index\""
                    .into(),
            );
            info.detail = Some(format!(
                "Key (typname, typnamespace)=({bare}, {}) already exists.",
                self.namespace_oid(schema)
            ));
            info.schema = Some("pg_catalog".into());
            info.table = Some("pg_type".into());
            info.constraint = Some("pg_type_typname_nsp_index".into());
            return Err(PgWireError::UserError(Box::new(info)));
        }
        let builtin = schema == "pg_catalog" && pgtypes::oid_of_name(bare).is_some();
        match self.type_name_held(schema, name)? {
            None if !builtin => Ok(()),
            Some(TypeNameHeld::Shell { .. }) => {
                Err(PgWireError::UserError(Box::new(ErrorInfo::new(
                    "ERROR".into(),
                    "XX000".into(),
                    "cannot assign new OID to existing shell type".into(),
                ))))
            }
            _ => Err(PgWireError::UserError(Box::new(duplicate(format!(
                "type \"{bare}\" already exists"
            ))))),
        }
    }

    /// A new relation's name (its catalog key) is free as a type's, or a
    /// shell's: `heap_create_with_catalog` checks it for every kind of
    /// relation, a sequence (which makes no type) included. That no relation
    /// has the name is checked first, by the caller.
    pub(crate) fn check_new_relation_type_name(&self, key: &str) -> PgWireResult<Shell> {
        let (schema, name) = schemas::split_key(key);
        match self.type_name_held(&schema, &name)? {
            None => {
                Self::refuse_catalog_relation(&schema, &name)?;
                Ok(None)
            }
            Some(TypeNameHeld::Shell { key, oid }) => {
                Self::refuse_catalog_relation(&schema, &name)?;
                Ok(Some((key, oid)))
            }
            Some(TypeNameHeld::Defined) => {
                let mut info = duplicate(format!("type \"{name}\" already exists"));
                info.hint = Some(
                    "A relation has an associated type of the same name, so you must \
                     use a name that doesn't conflict with any existing type."
                        .into(),
                );
                Err(PgWireError::UserError(Box::new(info)))
            }
        }
    }

    /// The oid for a new type: the shell's it completes, whose row goes, or a
    /// fresh one.
    pub(crate) fn complete_shell(
        &self,
        shell: Shell,
        mint: impl FnOnce() -> PgWireResult<i64>,
    ) -> PgWireResult<i64> {
        match self.take_shell(shell)? {
            Some(oid) => Ok(oid),
            None => mint(),
        }
    }

    /// Drop the row of the shell a new type completes, returning its oid.
    /// `TypeCreate` completes only the creating role's own shell, a
    /// superuser's being no exception. Called once nothing else can refuse
    /// the statement, and before anything of the new type is written.
    pub(crate) fn take_shell(&self, shell: Shell) -> PgWireResult<Option<i64>> {
        let Some((key, oid)) = shell else {
            return Ok(None);
        };
        let recorded = key.strip_prefix("public.").unwrap_or(&key);
        let owner = self
            .type_owner_oids()
            .into_iter()
            .find(|(name, _)| name == recorded)
            .map_or(RoleInfo::BOOTSTRAP_OID, |(_, oid)| oid);
        let role = self.current_role_name();
        let creator = self
            .roles_shared()?
            .iter()
            .find(|r| r.name == role)
            .map_or(RoleInfo::BOOTSTRAP_OID, |r| r.oid);
        if owner != creator {
            return Err(Self::user_error(
                "42501",
                format!(
                    "must be owner of type {}",
                    pgtypes::user_type_catalog_name(&schemas::split_key(&key).1)
                ),
            ));
        }
        self.delete_type_doc(Self::BASE_TYPE_COLLECTION, &key)?;
        Ok(Some(oid))
    }

    /// `RenameRelationInternal` for a relation with a row type: `key` is free
    /// as a relation's name (42P07), then as a type's (42710, a shell's
    /// included).
    pub(crate) fn check_relation_rename(&self, key: &str) -> PgWireResult<()> {
        let (schema, name) = schemas::split_key(key);
        if self.relation_exists_in(&schema, &name)? {
            return Err(Self::user_error(
                "42P07",
                format!("relation \"{name}\" already exists"),
            ));
        }
        match self.type_name_held(&schema, &name)? {
            None => Ok(()),
            Some(_) => Err(Self::type_exists(&name)),
        }
    }
}
