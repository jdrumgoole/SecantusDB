//! `CREATE COLLATION` / `DROP COLLATION`: stored in `__sql_collations__`,
//! installed into the planner (`secantus_pgplan::collation`), which applies
//! them, and listed in `pg_collation`. A column that names a collation
//! depends on it, and so does a table whose partition key does.

use bson::{Bson, Document};
use pgwire::api::results::{Response, Tag};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};
use secantus_pgcatalog::TableDef;
use secantus_pgplan::collation::UserCollation;
use secantus_pgplan::partitions;

use crate::PgHandler;

pub(crate) const COLLATION_COLLECTION: &str = "__sql_collations__";

impl PgHandler {
    /// The database's collations, for the planner.
    pub(crate) fn user_collations(&self) -> Vec<UserCollation> {
        self.type_catalog_docs(COLLATION_COLLECTION)
            .map(|docs| {
                docs.iter()
                    .map(|d| UserCollation {
                        name: d.get_str("_id").unwrap_or_default().to_string(),
                        provider: d
                            .get_str("provider")
                            .ok()
                            .and_then(|p| p.chars().next())
                            .unwrap_or('c'),
                        locale: d.get_str("locale").unwrap_or_default().to_string(),
                        deterministic: d.get_bool("deterministic").unwrap_or(true),
                        oid: d
                            .get_i64("oid")
                            .or_else(|_| d.get_i32("oid").map(i64::from))
                            .unwrap_or(0),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn create_collation(
        &self,
        collation: UserCollation,
        if_not_exists: bool,
    ) -> PgWireResult<Vec<Response>> {
        let tag = || Ok(vec![Response::Execution(Tag::new("CREATE COLLATION"))]);
        let builtin = matches!(
            collation.name.as_str(),
            "C" | "POSIX" | "ucs_basic" | "default"
        ) || collation.name.ends_with("-x-icu");
        if builtin
            || self
                .user_collations()
                .iter()
                .any(|c| c.name == collation.name)
        {
            let message = format!("collation \"{}\" already exists", collation.name);
            if if_not_exists {
                self.notice("42710", format!("{message}, skipping"), None);
                return tag();
            }
            return Err(Self::user_error("42710", message));
        }
        let doc = bson::doc! {
            "_id": &collation.name,
            "provider": collation.provider.to_string(),
            "locale": &collation.locale,
            "deterministic": collation.deterministic,
            "oid": Self::index_oid(&format!("coll:{}", collation.name)),
            "owner": self.current_role_name(),
        };
        self.put(COLLATION_COLLECTION, &collation.name, doc)?;
        tag()
    }

    /// A built-in collation (`pg_catalog`'s): `C`, `POSIX`, `default`,
    /// `ucs_basic`, the libc ones the store imported, and the ICU ones.
    pub(crate) fn builtin_collation(name: &str) -> bool {
        matches!(name, "C" | "POSIX" | "ucs_basic" | "default")
            || secantus_pgplan::collation::system_libc_collations()
                .iter()
                .any(|c| c.name == name)
            || secantus_pgplan::collation::icu_collations().any(|(_, n, _)| n == name)
    }

    fn no_such_collation(name: &str) -> PgWireError {
        Self::user_error(
            "42704",
            format!("collation \"{name}\" for encoding \"UTF8\" does not exist"),
        )
    }

    /// `ALTER COLLATION name RENAME TO new`: the collation keeps its oid,
    /// and every column and partition key that names it follows.
    pub(crate) fn rename_collation(&self, name: &str, to: &str) -> PgWireResult<Vec<Response>> {
        let Some(mut doc) = self
            .type_catalog_docs(COLLATION_COLLECTION)?
            .iter()
            .find(|d| d.get_str("_id") == Ok(name))
            .map(|d| Document::clone(d))
        else {
            return Err(Self::no_such_collation(name));
        };
        if Self::builtin_collation(to) || self.user_collations().iter().any(|c| c.name == to) {
            return Err(Self::user_error(
                "42710",
                format!("collation \"{to}\" already exists in schema \"public\""),
            ));
        }
        for (mut def, column) in self.collation_columns(name)? {
            if let Some(c) = def.columns.iter_mut().find(|c| c.name == column) {
                c.extra.insert("collation", to);
            }
            self.rewrite_catalog(&def.name.clone(), &def)?;
        }
        // Read again: the columns above may be of the same tables.
        for mut def in self.all_table_defs()? {
            if partitions::key_uses_collation(&def, name) {
                partitions::rename_key_collation(&mut def, name, to);
                self.rewrite_catalog(&def.name.clone(), &def)?;
            }
        }
        doc.insert("_id", to);
        self.delete_type_doc(COLLATION_COLLECTION, name)?;
        self.put(COLLATION_COLLECTION, to, doc)?;
        Ok(vec![Response::Execution(Tag::new("ALTER COLLATION"))])
    }

    /// `ALTER COLLATION name REFRESH VERSION`: the collation library here
    /// is the one it was created under, so its version has not changed.
    pub(crate) fn refresh_collation(&self, name: &str) -> PgWireResult<Vec<Response>> {
        if !Self::builtin_collation(name) && !self.user_collations().iter().any(|c| c.name == name)
        {
            return Err(Self::no_such_collation(name));
        }
        self.notice("00000", "version has not changed".into(), None);
        Ok(vec![Response::Execution(Tag::new("ALTER COLLATION"))])
    }

    /// The columns that name collation `name`: `(table, column)`.
    fn collation_columns(&self, name: &str) -> PgWireResult<Vec<(TableDef, String)>> {
        Ok(self
            .all_table_defs()?
            .into_iter()
            .flat_map(|t| {
                t.columns
                    .iter()
                    .filter(|c| c.extra.get_str("collation") == Ok(name))
                    .map(|c| c.name.clone())
                    .collect::<Vec<_>>()
                    .into_iter()
                    .map(move |c| (t.clone(), c))
            })
            .collect())
    }

    pub(crate) fn drop_collations(
        &self,
        names: &[String],
        if_exists: bool,
        cascade: bool,
    ) -> PgWireResult<Vec<Response>> {
        let existing = self.user_collations();
        for name in names {
            if !existing.iter().any(|c| c.name == *name) {
                if if_exists {
                    self.notice(
                        "00000",
                        format!("collation \"{name}\" does not exist, skipping"),
                        None,
                    );
                    continue;
                }
                return Err(Self::user_error(
                    "42704",
                    format!("collation \"{name}\" for encoding \"UTF8\" does not exist"),
                ));
            }
            // A table whose partition key compares under it depends on it as
            // a whole, its own columns not listed apart; `None` is that
            // table. Its partitions go with it.
            let keyed: Vec<String> = self
                .all_table_defs()?
                .iter()
                .filter(|t| partitions::key_uses_collation(t, name))
                .map(|t| t.name.clone())
                .collect();
            let mut dependents: Vec<(TableDef, Option<String>)> = Vec::new();
            for (t, c) in self.collation_columns(name)? {
                if !keyed.contains(&t.name) && !self.partition_under(&t, &keyed) {
                    dependents.push((t, Some(c)));
                }
            }
            for t in self.all_table_defs()? {
                if keyed.contains(&t.name) && !self.partition_under(&t, &keyed) {
                    dependents.push((t, None));
                }
            }
            if !dependents.is_empty() {
                if !cascade {
                    let mut info = ErrorInfo::new(
                        "ERROR".into(),
                        "2BP01".into(),
                        format!("cannot drop collation {name} because other objects depend on it"),
                    );
                    info.detail = Some(
                        dependents
                            .iter()
                            .map(|(t, c)| match c {
                                Some(c) => format!(
                                    "column {c} of table {} depends on collation {name}",
                                    t.name
                                ),
                                None => {
                                    format!("table {} depends on collation {name}", t.name)
                                }
                            })
                            .collect::<Vec<_>>()
                            .join("\n"),
                    );
                    info.hint =
                        Some("Use DROP ... CASCADE to drop the dependent objects too.".into());
                    return Err(PgWireError::UserError(Box::new(info)));
                }
                // A table's columns in reverse order, the tables in order
                // (measured on 15.19), each table's in one ALTER TABLE, as
                // one statement changes a table's definition.
                let mut by_table: Vec<(String, Vec<String>)> = Vec::new();
                let mut tables: Vec<String> = Vec::new();
                for (t, c) in dependents {
                    let Some(c) = c else {
                        tables.push(t.name);
                        continue;
                    };
                    match by_table.iter_mut().find(|(n, _)| *n == t.name) {
                        Some((_, cols)) => cols.insert(0, c),
                        None => by_table.push((t.name.clone(), vec![c])),
                    }
                }
                let descs: Vec<String> =
                    by_table
                        .iter()
                        .flat_map(|(t, cols)| {
                            let shown = secantus_pgplan::schemas::visible_name(t);
                            cols.iter()
                                .map(move |c| format!("column {c} of table {shown}"))
                        })
                        .chain(tables.iter().map(|t| {
                            format!("table {}", secantus_pgplan::schemas::visible_name(t))
                        }))
                        .collect();
                self.cascade_notice(&descs);
                for (table, cols) in by_table {
                    self.execute_inner(
                        secantus_pgplan::Statement::AlterTable {
                            table,
                            missing_ok: false,
                            actions: cols
                                .into_iter()
                                .map(|name| secantus_pgplan::AlterTableAction::DropColumn {
                                    name,
                                    if_exists: true,
                                    cascade: true,
                                })
                                .collect(),
                        },
                        0,
                    )?;
                }
                if !tables.is_empty() {
                    self.execute_inner(
                        secantus_pgplan::Statement::DropTable(secantus_pgplan::DropTable {
                            tables,
                            if_exists: true,
                            cascade: true,
                        }),
                        0,
                    )?;
                }
            }
            self.delete_type_doc(COLLATION_COLLECTION, name)?;
        }
        Ok(vec![Response::Execution(Tag::new("DROP COLLATION"))])
    }

    /// Is `t` a partition, at any depth, of one of `tables`?
    fn partition_under(&self, t: &TableDef, tables: &[String]) -> bool {
        let mut parent = crate::partition::parent_of(t).map(str::to_string);
        while let Some(name) = parent {
            if tables.contains(&name) {
                return true;
            }
            parent = self
                .lookup(&name)
                .and_then(|p| crate::partition::parent_of(&p).map(str::to_string));
        }
        false
    }

    /// `pg_collation`'s rows for the user collations and PostgreSQL 15's ICU
    /// built-ins (`collation::icu_collations`).
    pub(crate) fn user_collation_rows(&self, def: &TableDef) -> Vec<Document> {
        let f = |name: &str| def.field_of(name).expect("column");
        let row =
            |oid: i64, name: &str, provider: char, deterministic: bool, locale: &str, ns: i64| {
                let mut d = Document::new();
                d.insert(f("oid"), Bson::Int64(oid));
                d.insert(f("collname"), name);
                d.insert(f("collnamespace"), Bson::Int64(ns));
                d.insert(f("collowner"), Bson::Int64(10));
                d.insert(f("collprovider"), provider.to_string());
                d.insert(f("collisdeterministic"), deterministic);
                d.insert(
                    f("collencoding"),
                    Bson::Int32(if provider == 'i' { -1 } else { 6 }),
                );
                if provider == 'i' {
                    d.insert(f("collcollate"), Bson::Null);
                    d.insert(f("collctype"), Bson::Null);
                    d.insert(f("colliculocale"), locale);
                } else {
                    d.insert(f("collcollate"), locale);
                    d.insert(f("collctype"), locale);
                    d.insert(f("colliculocale"), Bson::Null);
                }
                // A built-in ICU collation's version is the one recorded
                // with it; a user collation's is not kept.
                d.insert(
                    f("collversion"),
                    if ns == 11 && provider == 'i' {
                        secantus_pgplan::collation::icu_collation_version(name)
                            .map_or(Bson::Null, |v| Bson::String(v.to_string()))
                    } else {
                        Bson::Null
                    },
                );
                d
            };
        let mut rows: Vec<Document> = secantus_pgplan::collation::icu_collations()
            .map(|(oid, name, locale)| row(oid, name, 'i', true, locale, 11))
            .collect();
        for c in self.user_collations() {
            rows.push(row(
                c.oid,
                &c.name,
                c.provider,
                c.deterministic,
                &c.locale,
                Self::PUBLIC_NAMESPACE_OID,
            ));
        }
        rows
    }
}
