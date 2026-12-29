//! `ALTER DATABASE d SET name = value`: a GUC default that every NEW session
//! of `d` starts with (PostgreSQL's `pg_db_role_setting`), never applied to
//! a session already open. Stored where the Python server keeps it --
//! `__sql_db_settings__`, one `{_id: <guc>, value: <text>}` per setting --
//! so either server reads what the other wrote.
//!
//! Also `pg_settings`, the view a client (pgjdbc's
//! `getDefaultTransactionIsolation`) reads a setting through.

use super::*;

impl PgHandler {
    pub(crate) const DB_SETTINGS_COLLECTION: &'static str = "__sql_db_settings__";

    /// `ALTER ROLE ... SET` defaults: one `{_id, role, database, name,
    /// value}` per setting, `role` / `database` empty for ALL. Kept in the
    /// cluster's registry, as `pg_db_role_setting` is shared.
    pub(crate) const ROLE_SETTINGS_COLLECTION: &'static str = "__sql_role_settings__";

    /// The defaults a NEW session of this database and login role starts
    /// with, by GUC name, each overriding the one before and each with the
    /// source of its layer: the configuration file's (as this session last
    /// read it), then `process_settings`' order -- every role's, the
    /// database's, the role's, the role's in this database.
    pub(crate) fn db_setting_layers(&self) -> Vec<(String, String, GucSource)> {
        let role = self.session_user_name();
        let db = self.db().to_string();
        let roles = self.role_setting_docs();
        let of = |r: &str, d: &str| -> Vec<(String, String)> {
            roles
                .iter()
                .filter(|(dr, dd, _, _)| dr == r && dd == d)
                .map(|(_, _, n, v)| (n.clone(), v.clone()))
                .collect()
        };
        let file: Vec<(String, String)> = self
            .file_settings_in_force()
            .into_iter()
            .map(|e| (canonical_setting(&e.name), e.value))
            .collect();
        let mut out: std::collections::BTreeMap<String, (String, GucSource)> =
            std::collections::BTreeMap::new();
        for (layer, source) in [
            (file, GucSource::ConfigFile),
            (of("", ""), GucSource::Global),
            (self.db_setting_defaults_of(&db), GucSource::Database),
            (of(&role, ""), GucSource::User),
            (of(&role, &db), GucSource::DatabaseUser),
        ] {
            for (name, value) in layer {
                out.insert(name, (value, source));
            }
        }
        out.into_iter().map(|(n, (v, s))| (n, v, s)).collect()
    }

    /// Every `ALTER ROLE ... SET` default: `(role, database, name, value)`.
    pub(crate) fn role_setting_docs(&self) -> Vec<(String, String, String, String)> {
        let Ok(docs) = self.storage.find_matching(
            DatabaseRegistry::NAMESPACE,
            Self::ROLE_SETTINGS_COLLECTION,
            &Document::new(),
        ) else {
            return Vec::new();
        };
        let mut out: Vec<_> = docs
            .iter()
            .filter_map(|b| decode_doc(b).ok())
            .filter_map(|d| {
                Some((
                    d.get_str("role").ok()?.to_string(),
                    d.get_str("database").ok()?.to_string(),
                    d.get_str("name").ok()?.to_string(),
                    d.get_str("value").ok()?.to_string(),
                ))
            })
            .collect();
        out.sort();
        out
    }

    /// Forget the `ALTER ROLE ... SET` defaults `filter` matches.
    pub(crate) fn drop_role_settings(&self, filter: Document) -> PgWireResult<()> {
        let err = |e| Self::storage_err("could not drop the role settings", e);
        let ns = DatabaseRegistry::NAMESPACE;
        if self
            .storage
            .collection_exists(ns, Self::ROLE_SETTINGS_COLLECTION)
            .map_err(err)?
        {
            self.storage
                .delete_matching(
                    ns,
                    Self::ROLE_SETTINGS_COLLECTION,
                    &filter,
                    0,
                    &secantus_core::vars::Vars::new(),
                    None,
                )
                .map_err(err)?;
        }
        Ok(())
    }

    /// `ALTER ROLE r [IN DATABASE d] SET / RESET`.
    pub(crate) fn alter_role_set(
        &self,
        role: Option<&str>,
        database: Option<&str>,
        name: Option<String>,
        value: Option<String>,
    ) -> PgWireResult<Vec<Response>> {
        let role = match role {
            None => String::new(),
            Some(r) => {
                let r = self.grantee_name(r)?;
                if self.role(&r)?.is_none() && r != self.session_user_name() {
                    return Err(Self::user_error(
                        "42704",
                        format!("role \"{r}\" does not exist"),
                    ));
                }
                r
            }
        };
        let database = match database {
            None => String::new(),
            Some(d) => {
                if d != self.db() && self.databases.lookup(&self.storage, d)?.is_none() {
                    return Err(Self::user_error(
                        "3D000",
                        format!("database \"{d}\" does not exist"),
                    ));
                }
                d.to_string()
            }
        };
        if let (Some(n), Some(_)) = (name.as_deref(), value.as_ref()) {
            self.check_setting_known(n)?;
        }
        let key = name.as_deref().map(canonical_setting);
        if let Some(msg) = key.as_deref().and_then(super::setting_change_refusal) {
            return Err(Self::user_error("55P02", msg));
        }
        let err = |e| Self::storage_err("could not record the role setting", e);
        let ns = DatabaseRegistry::NAMESPACE;
        if !self
            .storage
            .collection_exists(ns, Self::ROLE_SETTINGS_COLLECTION)
            .map_err(err)?
        {
            self.storage
                .create_collection(ns, Self::ROLE_SETTINGS_COLLECTION)
                .map_err(err)?;
        }
        let mut filter = bson::doc! {"role": &role, "database": &database};
        if let Some(k) = &key {
            filter.insert("name", k.as_str());
        }
        self.storage
            .delete_matching(
                ns,
                Self::ROLE_SETTINGS_COLLECTION,
                &filter,
                0,
                &secantus_core::vars::Vars::new(),
                None,
            )
            .map_err(err)?;
        if let (Some(key), Some(value)) = (key, value) {
            let doc = bson::doc! {
                "_id": format!("{role}\u{1f}{database}\u{1f}{key}"),
                "role": &role,
                "database": &database,
                "name": &key,
                "value": &value,
            };
            let bytes = encode_doc(&doc)
                .map_err(|e| Self::storage_err("could not encode the role setting", e))?;
            self.storage
                .insert(ns, Self::ROLE_SETTINGS_COLLECTION, vec![bytes], true)
                .map_err(err)?;
        }
        Ok(vec![Response::Execution(Tag::new("ALTER ROLE"))])
    }

    /// Database `db`'s `ALTER DATABASE ... SET` defaults, sorted by name.
    pub(crate) fn db_setting_defaults_of(&self, db: &str) -> Vec<(String, String)> {
        let Ok(docs) =
            self.storage
                .find_matching(db, Self::DB_SETTINGS_COLLECTION, &Document::new())
        else {
            return Vec::new();
        };
        let mut out: Vec<(String, String)> = docs
            .iter()
            .filter_map(|b| decode_doc(b).ok())
            .filter_map(|d| {
                Some((
                    d.get_str("_id").ok()?.to_string(),
                    d.get_str("value").ok()?.to_string(),
                ))
            })
            .collect();
        out.sort();
        out
    }

    fn remove_db_setting(&self, name: Option<&str>) -> PgWireResult<()> {
        let filter = match name {
            Some(n) => bson::doc! {"_id": n},
            None => Document::new(),
        };
        let exists = self
            .storage
            .collection_exists(self.db(), Self::DB_SETTINGS_COLLECTION)
            .map_err(|e| Self::storage_err("could not change the database setting", e))?;
        if !exists {
            return Ok(());
        }
        self.storage
            .delete_matching(
                self.db(),
                Self::DB_SETTINGS_COLLECTION,
                &filter,
                0,
                &secantus_core::vars::Vars::new(),
                None,
            )
            .map_err(|e| Self::storage_err("could not change the database setting", e))?;
        Ok(())
    }

    pub(crate) fn alter_database_set(
        &self,
        database: &str,
        name: Option<String>,
        value: Option<String>,
    ) -> PgWireResult<Vec<Response>> {
        if database != self.db() && self.databases.lookup(&self.storage, database)?.is_none() {
            return Err(Self::user_error(
                "3D000",
                format!("database \"{database}\" does not exist"),
            ));
        }
        if database != self.db() {
            // Another database's store is not this session's to write.
            return Err(Self::user_error(
                "0A000",
                "ALTER DATABASE SET for a database other than the current one is not supported"
                    .into(),
            ));
        }
        // A value names a parameter PostgreSQL must know (42704 otherwise);
        // RESET of an unknown name is accepted (measured on 15.19).
        if let (Some(n), Some(_)) = (name.as_deref(), value.as_ref()) {
            self.check_setting_known(n)?;
        }
        let key = name.as_deref().map(canonical_setting);
        if let Some(msg) = key.as_deref().and_then(super::setting_change_refusal) {
            return Err(Self::user_error("55P02", msg));
        }
        self.remove_db_setting(key.as_deref())?;
        if let (Some(key), Some(value)) = (key, value) {
            let bytes = encode_doc(&bson::doc! {"_id": &key, "value": &value})
                .map_err(|e| Self::storage_err("could not encode the database setting", e))?;
            self.insert_checked(
                Self::DB_SETTINGS_COLLECTION,
                vec![bytes],
                "could not record the database setting",
            )?;
        }
        Ok(vec![Response::Execution(Tag::new("ALTER DATABASE"))])
    }

    /// The value `RESET name` returns to, and its source (PostgreSQL's
    /// `reset_val` and `reset_source`): what the startup packet set, else
    /// the highest default layer's, else the built-in default.
    pub(crate) fn reset_entry(&self, key: &str) -> Option<(String, GucSource)> {
        // The server's own: its boot value, from where it set it.
        if TRANSACTION_GUCS.contains(&key) {
            return self
                .server_defaults()
                .get(key)
                .map(|v| (v.clone(), GucSource::Override));
        }
        // One a restart alone changes resets to what it runs with.
        if matches!(alter_system::context_of(key), "postmaster" | "internal") {
            if let Some(entry) = self
                .settings
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry_of(key)
            {
                return Some(entry);
            }
        }
        let client = self
            .client_settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone());
        if let Some(v) = client {
            return Some((v, GucSource::Client));
        }
        if let Some((_, v, source)) = self
            .db_setting_layers()
            .into_iter()
            .find(|(k, _, _)| k == key)
        {
            let v = self.canonical_setting_value(key, &v).unwrap_or(v);
            return Some((v, source));
        }
        self.server_defaults()
            .get(key)
            .cloned()
            .or_else(|| self.extension_setting(key).map(|s| s.show.to_string()))
            .map(|v| (v, GucSource::Default))
    }

    /// The value `RESET name` returns to.
    pub(crate) fn reset_value(&self, key: &str) -> Option<String> {
        self.reset_entry(key).map(|(v, _)| v)
    }

    /// `pg_settings`: one row per setting this session knows.
    pub(crate) fn pg_settings_rows(&self, def: &TableDef) -> Vec<Document> {
        let field = |c: &str| def.field_of(c).expect("column");
        let defaults = self.server_defaults();
        let settings = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let pending = self
            .pending_restart
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        // `sourcefile` and `sourceline` are a superuser's, or a member's of
        // pg_read_all_settings.
        let me = self.current_role_name();
        let sees_files = self.is_superuser(&me) || self.role_is_member(&me, "pg_read_all_settings");
        let of_extensions: Vec<String> = pg15_settings::extension_settings()
            .filter(|n| self.extension_setting(n).is_some())
            .map(str::to_string)
            .collect();
        let mut names: Vec<&String> = defaults
            .keys()
            .chain(settings.keys())
            .chain(&of_extensions)
            .collect();
        names.sort_by_key(|n| n.to_ascii_lowercase());
        names.dedup();
        names
            .into_iter()
            .filter(|n| {
                (!n.contains('.') || of_extensions.contains(n))
                    && !HIDDEN_SETTINGS.contains(&n.as_str())
                    && self.may_read_setting(n)
            })
            .map(|name| {
                let pg = pg15_settings::pg15_setting(name)
                    .or_else(|| pg15_settings::extension_setting(name).map(|(_, s)| s));
                let setting = settings
                    .get(name)
                    .or_else(|| defaults.get(name))
                    .cloned()
                    .unwrap_or_else(|| pg.map_or_else(String::new, |p| p.show.to_string()));
                let boot = defaults.get(name).cloned();
                let source = settings.source_of(name);
                // PostgreSQL 15's row, where it has one: a value still at
                // its default reads in the row's own unit (`work_mem` is
                // `4096` kB, where SHOW says `4MB`).
                let raw = |v: &str| -> String {
                    match pg {
                        Some(p) if p.show == v => p.setting.to_string(),
                        Some(p) => in_unit(v, p.unit, p.vartype).unwrap_or_else(|| v.to_string()),
                        None => v.to_string(),
                    }
                };
                let mut d = Document::new();
                d.insert(field("name"), name.as_str());
                d.insert(field("setting"), raw(&setting));
                d.insert(field("source"), source.name());
                if source == GucSource::ConfigFile && sees_files {
                    if let Some((file, line)) = self.config_line_of(name) {
                        d.insert(field("sourcefile"), &*file);
                        d.insert(field("sourceline"), line);
                    }
                }
                let internal = is_internal_setting(name);
                match pg {
                    Some(p) => {
                        let opt = |v: &str| {
                            if v.is_empty() {
                                Bson::Null
                            } else {
                                Bson::String(v.to_string())
                            }
                        };
                        d.insert(field("unit"), opt(p.unit));
                        d.insert(field("category"), p.category);
                        d.insert(field("short_desc"), p.short_desc);
                        if let Some(extra) = crate::pg15_settings::extra_desc(p.name) {
                            d.insert(field("extra_desc"), extra);
                        }
                        d.insert(field("context"), p.context);
                        d.insert(field("vartype"), p.vartype);
                        d.insert(field("min_val"), opt(p.min_val));
                        d.insert(field("max_val"), opt(p.max_val));
                        if p.vartype == "enum" {
                            let vals: Vec<Bson> = p
                                .enumvals
                                .split(',')
                                .map(|v| Bson::String(v.into()))
                                .collect();
                            d.insert(field("enumvals"), vals);
                        }
                    }
                    None => {
                        d.insert(field("context"), if internal { "internal" } else { "user" });
                        d.insert(
                            field("vartype"),
                            if setting == "on" || setting == "off" {
                                "bool"
                            } else if internal && setting.parse::<i64>().is_ok() {
                                "integer"
                            } else {
                                "string"
                            },
                        );
                    }
                }
                // With no default of the server's own, PostgreSQL's boot
                // value (`port` is 5432 whatever the server listens on).
                let boot = boot.or_else(|| {
                    pg.map(|p| p.boot_val)
                        .filter(|b| !b.is_empty())
                        .map(str::to_string)
                });
                if let Some(b) = boot {
                    let b = match pg {
                        Some(p) if p.show == b => p.boot_val.to_string(),
                        _ => b,
                    };
                    d.insert(field("boot_val"), b);
                }
                if let Some(r) = self.reset_value(name) {
                    d.insert(field("reset_val"), raw(&r));
                }
                d.insert(field("pending_restart"), pending.contains(name.as_str()));
                d
            })
            .collect()
    }
}

/// A unit's size in its family's base (bytes, or microseconds), and the
/// family: `parse_int` / `parse_real`'s tables.
fn unit_scale(unit: &str) -> Option<(f64, bool)> {
    Some(match unit {
        "B" => (1.0, true),
        "kB" => (1024.0, true),
        "8kB" => (8192.0, true),
        "MB" => (1024.0 * 1024.0, true),
        "GB" => (1024.0 * 1024.0 * 1024.0, true),
        "TB" => (1024.0 * 1024.0 * 1024.0 * 1024.0, true),
        "us" => (1.0, false),
        "ms" => (1_000.0, false),
        "s" => (1_000_000.0, false),
        "min" => (60_000_000.0, false),
        "h" => (3_600_000_000.0, false),
        "d" => (86_400_000_000.0, false),
        _ => return None,
    })
}

/// A setting's value as `pg_settings.setting` shows it: a number in the
/// parameter's own unit (`work_mem = '8MB'` reads `8192`, its unit being
/// kB), rounded as `parse_int` rounds for an integer.
fn in_unit(value: &str, unit: &str, vartype: &str) -> Option<String> {
    if vartype != "integer" && vartype != "real" {
        return None;
    }
    let (base, memory) = unit_scale(unit)?;
    let v = value.trim();
    let split = v
        .find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E')))
        .unwrap_or(v.len());
    // An exponent's `e` may also open no unit at all; a unit never starts
    // with `e`.
    let (number, suffix) = v.split_at(split);
    let number: f64 = number.trim().parse().ok()?;
    let suffix = suffix.trim();
    let n = if suffix.is_empty() {
        number
    } else {
        let (scale, is_memory) = unit_scale(suffix)?;
        if is_memory != memory {
            return None;
        }
        number * scale / base
    };
    Some(if vartype == "integer" {
        format!("{}", n.round() as i64)
    } else if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    })
}

#[cfg(test)]
mod in_unit_tests {
    use super::in_unit;

    /// PostgreSQL 15.19's `pg_settings.setting` for each value.
    #[test]
    fn values_read_in_the_parameter_unit() {
        assert_eq!(in_unit("8MB", "kB", "integer").as_deref(), Some("8192"));
        assert_eq!(in_unit("70MB", "kB", "integer").as_deref(), Some("71680"));
        assert_eq!(in_unit("9MB", "8kB", "integer").as_deref(), Some("1152"));
        assert_eq!(in_unit("5s", "ms", "integer").as_deref(), Some("5000"));
        assert_eq!(in_unit("1min", "s", "integer").as_deref(), Some("60"));
        assert_eq!(in_unit("4096", "kB", "integer").as_deref(), Some("4096"));
        assert_eq!(in_unit("2ms", "ms", "real").as_deref(), Some("2"));
        assert_eq!(in_unit("on", "", "bool"), None);
    }
}
