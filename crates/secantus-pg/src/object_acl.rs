//! Privileges on schemas, sequences and functions: what `GRANT` / `REVOKE`
//! record, what `has_schema_privilege` / `has_sequence_privilege` /
//! `has_function_privilege` / `has_column_privilege` answer, and the schema
//! `USAGE` check a statement passes before its tables are checked.
//!
//! One document per object whose ACL a GRANT or REVOKE has touched, in
//! `__sql_object_acl__`: `{_id: "<kind>\0<name>", kind, name, grants:
//! [{grantee, privileges, option_privileges}]}`. No document is PostgreSQL's
//! DEFAULT ACL for the kind -- `PUBLIC` holds `USAGE` on schema `public` and
//! `EXECUTE` on every function, and nobody but the owner holds anything else
//! (measured on PostgreSQL 15). The owner holds every privilege regardless.
//! The Python server keeps no such state, so this shape is this server's own.
//!
//! A function is keyed by its catalog key (`name/nargs`, or
//! `name/nargs/types` for a second overload at one arity), so a GRANT on one
//! overload leaves the others alone, as PostgreSQL's per-signature ACL does.
//! A built-in, which has no catalog document, is keyed by its signature
//! (`name(types)`).

use bson::{Bson, Document};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};

use crate::acl::{self, AclItem};
use crate::grant_checks::GrantObject;
use crate::{decode_doc, PgHandler};

pub(crate) const OBJECT_ACL_COLLECTION: &str = "__sql_object_acl__";

/// The privileges an object of `kind` can hold, in PostgreSQL's order.
fn kind_privileges(kind: &str) -> &'static [&'static str] {
    match kind {
        "schema" => &["USAGE", "CREATE"],
        "sequence" => &["USAGE", "SELECT", "UPDATE"],
        "type" | "language" => &["USAGE"],
        // `ACL_ALL_RIGHTS_DATABASE`, in `ACL_ALL_RIGHTS_STR` order (`CTc`).
        "database" => &["CREATE", "TEMPORARY", "CONNECT"],
        _ => &["EXECUTE"],
    }
}

/// The ACL key kind for a GRANT's object kind (`procedure` and `routine`
/// are functions here).
pub(crate) fn acl_kind(kind: &str) -> Option<&'static str> {
    match kind {
        "schema" => Some("schema"),
        "sequence" => Some("sequence"),
        "function" | "procedure" | "routine" => Some("function"),
        "type" | "domain" => Some("type"),
        "language" => Some("language"),
        "database" => Some("database"),
        _ => None,
    }
}

/// Split `f(t1,t2)` into `("f", Some(["t1", "t2"]))`, `f` into
/// `("f", None)`, splitting arguments at top-level commas only.
fn split_signature(text: &str) -> (String, Option<Vec<String>>) {
    let Some((name, rest)) = text.split_once('(') else {
        return (text.trim().to_string(), None);
    };
    let inner = rest.strip_suffix(')').unwrap_or(rest);
    let mut args = Vec::new();
    let (mut depth, mut current) = (0usize, String::new());
    for c in inner.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                args.push(std::mem::take(&mut current).trim().to_string());
                continue;
            }
            _ => {}
        }
        current.push(c);
    }
    if !current.trim().is_empty() {
        args.push(current.trim().to_string());
    }
    (name.trim().to_string(), Some(args))
}

fn strings(d: &Document, key: &str) -> Vec<String> {
    d.get_array(key)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

impl PgHandler {
    /// The ACL document of `(kind, name)`, when a GRANT / REVOKE made one.
    fn object_acl_doc(&self, kind: &str, name: &str) -> Option<Document> {
        self.storage
            .find_matching(
                self.db(),
                OBJECT_ACL_COLLECTION,
                &bson::doc! {"_id": format!("{kind}\0{name}")},
            )
            .ok()?
            .first()
            .and_then(|b| decode_doc(b).ok())
    }

    /// The names of the objects of `kind` with a recorded ACL.
    pub(crate) fn names_with_acl(&self, kind: &str) -> std::collections::HashSet<String> {
        self.storage
            .find_matching(self.db(), OBJECT_ACL_COLLECTION, &bson::doc! {})
            .unwrap_or_default()
            .iter()
            .filter_map(|b| decode_doc(b).ok())
            .filter_map(|d| {
                let (k, name) = d.get_str("_id").ok()?.split_once('\0')?;
                (k == kind).then(|| name.to_string())
            })
            .collect()
    }

    /// `(grantee, privileges, option_privileges)` of an object: its recorded
    /// ACL, else the kind's default.
    fn object_grants(&self, kind: &str, name: &str) -> Vec<(String, Vec<String>, Vec<String>)> {
        if let Some(d) = self.object_acl_doc(kind, name) {
            return d
                .get_array("grants")
                .map(|a| {
                    a.iter()
                        .filter_map(|g| g.as_document())
                        .map(|g| {
                            (
                                g.get_str("grantee").unwrap_or_default().to_string(),
                                strings(g, "privileges"),
                                strings(g, "option_privileges"),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
        }
        match (kind, name) {
            ("schema", "public") => vec![("PUBLIC".into(), vec!["USAGE".into()], vec![])],
            // A built-in PostgreSQL ships revoked from PUBLIC starts with its
            // predefined roles' grants only (`restricted_builtins`).
            ("function", key) if Self::restricted_builtins().iter().any(|(k, _)| k == key) => {
                Self::restricted_builtins()
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, roles)| {
                        roles
                            .iter()
                            .map(|r| (r.clone(), vec!["EXECUTE".into()], vec![]))
                            .collect()
                    })
                    .unwrap_or_default()
            }
            // `acldefault`: PUBLIC's EXECUTE, then the owner's.
            ("function", key) => vec![
                ("PUBLIC".into(), vec!["EXECUTE".into()], vec![]),
                (
                    self.object_owner("function", key),
                    vec!["EXECUTE".into()],
                    vec![],
                ),
            ],
            // `acldefault(OBJECT_TYPE / OBJECT_LANGUAGE)`: PUBLIC's USAGE,
            // then the owner's.
            ("type" | "language", _) => vec![
                ("PUBLIC".into(), vec!["USAGE".into()], vec![]),
                (self.object_owner(kind, name), vec!["USAGE".into()], vec![]),
            ],
            // `acldefault(OBJECT_DATABASE)`: PUBLIC's TEMPORARY and CONNECT,
            // then the owner's every right.
            ("database", _) => vec![
                (
                    "PUBLIC".into(),
                    vec!["TEMPORARY".into(), "CONNECT".into()],
                    vec![],
                ),
                (
                    self.object_owner(kind, name),
                    kind_privileges("database")
                        .iter()
                        .map(|p| p.to_string())
                        .collect(),
                    vec![],
                ),
            ],
            _ => Vec::new(),
        }
    }

    /// The `typacl` / `lanacl` / `datacl` of a type, language or database:
    /// NULL (the default) until a GRANT or REVOKE records one, then every
    /// item in the ACL's order, as `aclitemout` prints it.
    pub(crate) fn kind_acl(&self, kind: &str, name: &str) -> Bson {
        if self.object_acl_doc(kind, name).is_none() {
            return Bson::Null;
        }
        let quoted = |n: &str| {
            if n.eq_ignore_ascii_case("PUBLIC") {
                String::new()
            } else {
                secantus_pgplan::scalar::quote_identifier(n)
            }
        };
        let letter = |p: &str| match p {
            "USAGE" => 'U',
            "CREATE" => 'C',
            "TEMPORARY" => 'T',
            _ => 'c',
        };
        Bson::Array(
            self.object_acl_items(kind, name)
                .into_iter()
                .filter(|i| !i.privs.is_empty())
                .map(|i| {
                    let mut letters = String::new();
                    for p in acl::ordered(&i.privs, kind_privileges(kind)) {
                        letters.push(letter(p));
                        if i.goptions.contains(&p) {
                            letters.push('*');
                        }
                    }
                    Bson::String(format!(
                        "{}={letters}/{}",
                        quoted(&i.grantee),
                        quoted(&i.grantor)
                    ))
                })
                .collect(),
        )
    }

    /// The bootstrap superuser's name (oid 10), owner of what initdb makes.
    pub(crate) fn bootstrap_superuser(&self) -> String {
        self.roles()
            .ok()
            .and_then(|rs| rs.into_iter().find(|r| r.oid == 10).map(|r| r.name))
            .unwrap_or_else(Self::bootstrap_role_name)
    }

    /// The row of `catalog` whose `column` is `name`, if it lists one,
    /// keyed by column name (only `lanpltrusted` is carried).
    fn acl_catalog_row(&self, catalog: &str, column: &str, name: &str) -> Option<Document> {
        let def = Self::virtual_table(catalog)?;
        let f = def.field_of(column)?;
        let rows = self.virtual_rows(catalog, &Document::new())?;
        let row = rows.into_iter().find(|r| r.get_str(&f) == Ok(name))?;
        let mut out = Document::new();
        if let Some(v) = def
            .field_of("lanpltrusted")
            .and_then(|k| row.get(&k).cloned())
        {
            out.insert("lanpltrusted", v);
        }
        Some(out)
    }

    /// The grantor of each of [`Self::object_grants`]' entries, in order: the
    /// one recorded, else the object's owner.
    pub(crate) fn object_grantors(&self, kind: &str, name: &str) -> Vec<String> {
        let owner = self.object_owner(kind, name);
        let recorded: Vec<Option<String>> = self
            .object_acl_doc(kind, name)
            .and_then(|d| d.get_array("grants").ok().cloned())
            .map(|a| {
                a.iter()
                    .filter_map(|g| g.as_document())
                    .map(|g| g.get_str("grantor").ok().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        (0..self.object_grants(kind, name).len())
            .map(|i| {
                recorded
                    .get(i)
                    .cloned()
                    .flatten()
                    .unwrap_or_else(|| owner.clone())
            })
            .collect()
    }

    /// `(kind, name)`'s ACL as aclitems.
    pub(crate) fn object_acl_items(&self, kind: &str, name: &str) -> Vec<AclItem> {
        let all = kind_privileges(kind);
        self.object_grants(kind, name)
            .into_iter()
            .zip(self.object_grantors(kind, name))
            .map(|((grantee, privs, options), grantor)| AclItem {
                grantee,
                grantor,
                privs: privs.iter().filter_map(|p| acl::intern(p, all)).collect(),
                goptions: options.iter().filter_map(|p| acl::intern(p, all)).collect(),
            })
            .collect()
    }

    /// A schema's `nspacl`: initdb's for the built-in schemas until a GRANT or
    /// REVOKE records one, NULL (the default) for any other until then; a
    /// recorded one is the owner's `UC` and each grantee's privileges, granted
    /// by the owner.
    pub(crate) fn schema_acl(&self, name: &str, owner: &str) -> Bson {
        let item = |grantee: &str,
                    privs: &[String],
                    options: &[String],
                    grantor: &str|
         -> Option<String> {
            let mut letters = String::new();
            for (word, letter) in [("USAGE", 'U'), ("CREATE", 'C')] {
                if privs.iter().any(|p| p == word) {
                    letters.push(letter);
                    if options.iter().any(|p| p == word) {
                        letters.push('*');
                    }
                }
            }
            (!letters.is_empty()).then(|| {
                let grantee = if grantee.eq_ignore_ascii_case("PUBLIC") {
                    ""
                } else {
                    grantee
                };
                format!("{grantee}={letters}/{grantor}")
            })
        };
        let Some(_) = self.object_acl_doc("schema", name) else {
            return match name {
                "public" | "pg_catalog" | "information_schema" => Bson::Array(vec![
                    Bson::String(format!("{owner}=UC/{owner}")),
                    Bson::String(format!("=U/{owner}")),
                ]),
                _ => Bson::Null,
            };
        };
        let mut items = vec![Bson::String(format!("{owner}=UC/{owner}"))];
        let grantors = self.object_grantors("schema", name);
        for ((grantee, privs, options), grantor) in
            self.object_grants("schema", name).into_iter().zip(grantors)
        {
            if grantee == owner && grantor == owner {
                continue;
            }
            if let Some(i) = item(&grantee, &privs, &options, &grantor) {
                items.push(Bson::String(i));
            }
        }
        Bson::Array(items)
    }

    /// A routine's `proacl`: NULL (the default, `=X/owner,owner=X/owner`)
    /// until a GRANT or REVOKE records one, then the owner's EXECUTE after
    /// PUBLIC's while PUBLIC still holds the default's grant, and every
    /// other grantee in the order it was granted.
    pub(crate) fn function_acl(&self, key: &str, owner: &str) -> Bson {
        if self.object_acl_doc("function", key).is_none() {
            return Bson::Null;
        }
        let quoted = |n: &str| {
            if n.eq_ignore_ascii_case("PUBLIC") {
                String::new()
            } else {
                secantus_pgplan::scalar::quote_identifier(n)
            }
        };
        let owner_q = quoted(owner);
        let grants = self.object_grants("function", key);
        let grantors = self.object_grantors("function", key);
        let item =
            |grantee: &str, privs: &[String], options: &[String], grantor: &str| -> Option<Bson> {
                privs.iter().any(|p| p == "EXECUTE").then(|| {
                    let star = if options.iter().any(|p| p == "EXECUTE") {
                        "*"
                    } else {
                        ""
                    };
                    Bson::String(format!("{}=X{star}/{}", quoted(grantee), quoted(grantor)))
                })
            };
        // In the ACL's own order; one recorded before the owner's entry was
        // kept shows the owner where `acldefault` puts it.
        let mut items: Vec<Bson> = grants
            .iter()
            .zip(grantors.iter())
            .filter_map(|((grantee, privs, options), grantor)| {
                item(grantee, privs, options, grantor)
            })
            .collect();
        if !grants.iter().any(|(g, _, _)| g == owner) {
            let public_first = grants
                .first()
                .is_some_and(|(g, _, _)| g.eq_ignore_ascii_case("PUBLIC"));
            let at = usize::from(public_first).min(items.len());
            items.insert(at, Bson::String(format!("{owner_q}=X/{owner_q}")));
        }
        Bson::Array(items)
    }

    /// A sequence's `relacl`: NULL (the default) until a GRANT or REVOKE
    /// records one, then the owner's `rwU` and each grantee's privileges,
    /// granted by the owner, in `ACL_ALL_RIGHTS_STR` order.
    pub(crate) fn sequence_acl(&self, name: &str, owner: &str) -> Bson {
        if self.object_acl_doc("sequence", name).is_none() {
            return Bson::Null;
        }
        let quoted = |n: &str| {
            if n.eq_ignore_ascii_case("PUBLIC") {
                String::new()
            } else {
                secantus_pgplan::scalar::quote_identifier(n)
            }
        };
        let owner_q = quoted(owner);
        let mut items = vec![Bson::String(format!("{owner_q}=rwU/{owner_q}"))];
        let grantors = self.object_grantors("sequence", name);
        for ((grantee, privs, options), grantor) in self
            .object_grants("sequence", name)
            .into_iter()
            .zip(grantors)
        {
            if grantee == owner && grantor == owner {
                continue;
            }
            let mut letters = String::new();
            for (word, letter) in [("SELECT", 'r'), ("UPDATE", 'w'), ("USAGE", 'U')] {
                if privs.iter().any(|p| p == word) {
                    letters.push(letter);
                    if options.iter().any(|p| p == word) {
                        letters.push('*');
                    }
                }
            }
            if !letters.is_empty() {
                items.push(Bson::String(format!(
                    "{}={letters}/{}",
                    quoted(&grantee),
                    quoted(&grantor)
                )));
            }
        }
        Bson::Array(items)
    }

    /// The owner a schema's catalog row names (`nspowner`): the one CREATE
    /// SCHEMA (or ALTER SCHEMA ... OWNER TO) recorded, else `pg_database_owner`
    /// for `public` (since PostgreSQL 15) and the bootstrap superuser for
    /// the schemas initdb makes.
    pub(crate) fn schema_owner(&self, name: &str) -> String {
        self.schema_owner_name(name).unwrap_or_else(|| {
            if name == "public" {
                "pg_database_owner".to_string()
            } else {
                Self::bootstrap_role_name()
            }
        })
    }

    /// The owner CREATE SCHEMA or ALTER SCHEMA recorded for a schema, if
    /// any ([`Self::schema_owner`] has the built-in schemas' too).
    pub(crate) fn schema_owner_name(&self, name: &str) -> Option<String> {
        self.type_catalog_docs(Self::SCHEMA_COLLECTION)
            .ok()
            .and_then(|docs| {
                docs.iter()
                    .find(|d| d.get_str("_id") == Ok(name))
                    .and_then(|d| d.get_str("owner").ok().map(str::to_string))
            })
    }

    /// The owner of `(kind, name)`: recorded on a schema / sequence /
    /// function at CREATE; the login role for one made before that was.
    fn object_owner(&self, kind: &str, name: &str) -> String {
        let recorded = match kind {
            "schema" => Some(self.schema_owner(name)),
            "language" => Some(self.bootstrap_superuser()),
            "type" => Some(
                self.storage
                    .find_matching(
                        self.db(),
                        Self::TYPE_OWNER_COLLECTION,
                        &bson::doc! {"_id": name},
                    )
                    .ok()
                    .and_then(|v| v.first().and_then(|b| decode_doc(b).ok()))
                    .and_then(|d| d.get_str("owner").ok().map(str::to_string))
                    .unwrap_or_else(|| self.bootstrap_superuser()),
            ),
            "database" => Some(
                self.databases
                    .all(&self.storage)
                    .unwrap_or_default()
                    .into_iter()
                    .find(|d| d.name == name)
                    .map(|d| d.owner)
                    .filter(|o| !o.is_empty())
                    .unwrap_or_else(|| self.bootstrap_superuser()),
            ),
            "sequence" => self
                .sequence_doc(name)
                .ok()
                .flatten()
                .and_then(|d| d.get_str("owner").ok().map(str::to_string)),
            _ => self
                .type_catalog_docs(Self::FUNCTION_COLLECTION)
                .ok()
                .and_then(|docs| {
                    docs.iter()
                        .find(|d| d.get_str("_id") == Ok(name))
                        .and_then(|d| d.get_str("owner").ok().map(str::to_string))
                }),
        };
        recorded.unwrap_or_else(|| self.session_user_name())
    }

    /// Does `role` hold `privilege` on `(kind, name)`: a superuser, the
    /// owner (or a member of the owning role), or a grant to it, a role it
    /// is in, or PUBLIC.
    pub(crate) fn object_privilege_held(
        &self,
        role: &str,
        kind: &str,
        name: &str,
        privilege: &str,
        with_option: bool,
    ) -> bool {
        if self.is_superuser(role) {
            return true;
        }
        let owner = self.object_owner(kind, name);
        if self.role_is_member(role, &owner) {
            return true;
        }
        self.object_grants(kind, name)
            .iter()
            .any(|(grantee, privs, options)| {
                let list = if with_option { options } else { privs };
                (grantee.eq_ignore_ascii_case("PUBLIC") || self.role_is_member(role, grantee))
                    && list.iter().any(|p| p == privilege)
            })
    }

    /// `GRANT` / `REVOKE` on schemas, sequences and functions.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn grant_object(
        &self,
        is_grant: bool,
        privileges: &[String],
        kind: &'static str,
        written_kind: &str,
        objects: &[String],
        grantees: &[String],
        grant_option: bool,
        cascade: bool,
    ) -> PgWireResult<()> {
        let all = kind_privileges(kind);
        // A name that is no privilege at all is the grammar's error; one
        // that is, but not for this kind of object, is 0LP01.
        const KNOWN: [&str; 13] = [
            "SELECT",
            "INSERT",
            "UPDATE",
            "DELETE",
            "TRUNCATE",
            "REFERENCES",
            "TRIGGER",
            "USAGE",
            "CREATE",
            "CONNECT",
            "TEMPORARY",
            "TEMP",
            "EXECUTE",
        ];
        if let Some(p) = privileges
            .iter()
            .find(|p| *p != "ALL" && !KNOWN.contains(&p.as_str()))
        {
            return Err(Self::user_error(
                "42601",
                format!("unrecognized privilege type \"{}\"", p.to_ascii_lowercase()),
            ));
        }
        // `TEMP` is `TEMPORARY`'s other spelling.
        let privileges: Vec<String> = privileges
            .iter()
            .map(|p| {
                if p == "TEMP" {
                    "TEMPORARY".to_string()
                } else {
                    p.clone()
                }
            })
            .collect();
        let privileges = &privileges[..];
        let all_privs = privileges.is_empty() || privileges.iter().any(|p| p == "ALL");
        let requested: Vec<&'static str> =
            if privileges.is_empty() || privileges.iter().any(|p| p == "ALL") {
                all.to_vec()
            } else {
                let mut out = Vec::new();
                for p in privileges {
                    match all.iter().find(|a| **a == p.as_str()) {
                        Some(a) => out.push(*a),
                        None => {
                            return Err(Self::user_error(
                                "0LP01",
                                format!("invalid privilege type {p} for {written_kind}"),
                            ))
                        }
                    }
                }
                out
            };
        for object in objects {
            let name = match kind {
                "schema" => {
                    if !secantus_pgplan::schemas::schema_exists(object) {
                        return Err(Self::user_error(
                            "3F000",
                            format!("schema \"{object}\" does not exist"),
                        ));
                    }
                    object.clone()
                }
                // Already the catalog key: the planner resolved the RangeVar.
                // `objectNamesToOids` opens it (`RangeVarGetRelid`):
                // a missing name is 42P01, another kind 42809.
                "sequence" => {
                    if self.sequence_doc(object)?.is_none() {
                        let shown = secantus_pgplan::schemas::relname_of(object);
                        if self.relation_kind(object)?.is_some() {
                            return Err(Self::user_error(
                                "42809",
                                format!("\"{shown}\" is not a sequence"),
                            ));
                        }
                        return Err(Self::user_error(
                            "42P01",
                            format!("relation \"{shown}\" does not exist"),
                        ));
                    }
                    object.clone()
                }
                "type" => {
                    if self.acl_catalog_row("pg_type", "typname", object).is_none() {
                        return Err(Self::user_error(
                            "42704",
                            format!("type \"{object}\" does not exist"),
                        ));
                    }
                    object.clone()
                }
                "language" => {
                    let Some(row) = self.acl_catalog_row("pg_language", "lanname", object) else {
                        return Err(Self::user_error(
                            "42704",
                            format!("language \"{object}\" does not exist"),
                        ));
                    };
                    // `ExecGrant_Language`: an untrusted language has no ACL.
                    if row.get_bool("lanpltrusted") == Ok(false) {
                        let mut info = ErrorInfo::new(
                            "ERROR".into(),
                            "42809".into(),
                            format!("language \"{object}\" is not trusted"),
                        );
                        info.detail = Some(
                            "GRANT and REVOKE are not allowed on untrusted languages, \
                             because only superusers can use untrusted languages."
                                .into(),
                        );
                        return Err(PgWireError::UserError(Box::new(info)));
                    }
                    object.clone()
                }
                "database" => {
                    if !self
                        .databases
                        .all(&self.storage)
                        .unwrap_or_default()
                        .iter()
                        .any(|d| d.name == *object)
                    {
                        return Err(Self::user_error(
                            "3D000",
                            format!("database \"{object}\" does not exist"),
                        ));
                    }
                    object.clone()
                }
                _ => {
                    let key = self.function_acl_key(object, written_kind)?;
                    self.check_routine_kind(&key, written_kind)?;
                    key
                }
            };
            // `ExecGrant_Function` / `_Namespace` / `_Relation` (RP-1655):
            // only what the grantor `select_best_grantor` picks holds grant
            // options for is granted or revoked, on that grantor's items.
            let owner = self.object_owner(kind, &name);
            let mut acl = self.object_acl_items(kind, &name);
            let (grantor, avail) = self.best_grantor(&requested, &acl, &owner);
            let me = self.current_role_name();
            let holds_any = !avail.is_empty()
                || all
                    .iter()
                    .any(|p| self.object_privilege_held(&me, kind, &name, p, false));
            let shown = match kind {
                "schema" | "type" | "language" | "database" => name.clone(),
                "sequence" => secantus_pgplan::schemas::relname_of(&name),
                _ => {
                    let proname = name.split(['/', '(']).next().unwrap_or_default();
                    secantus_pgplan::schemas::split_key(proname).1
                }
            };
            let word = match kind {
                "schema" => "schema",
                "type" => "type",
                "language" => "language",
                "database" => "database",
                "sequence" => "sequence",
                _ => "function",
            };
            let wanted = self.restrict_grant(
                is_grant,
                &avail,
                all_privs,
                &requested,
                holds_any,
                GrantObject::Object { word, name: &shown },
            )?;
            let has_privs = |m: &str, r: &str| self.has_privs(m, r);
            acl::merge_acl_with_grant(
                &mut acl,
                is_grant,
                grant_option,
                cascade,
                grantees,
                &wanted,
                &grantor,
                &owner,
                &has_privs,
            )?;
            let grants: Vec<Bson> = acl
                .iter()
                .map(|i| {
                    let list = |ps: &[&'static str]| -> Vec<Bson> {
                        acl::ordered(ps, all)
                            .into_iter()
                            .map(|p| Bson::String(p.to_string()))
                            .collect()
                    };
                    let mut d = bson::doc! {
                        "grantee": &i.grantee,
                        "privileges": list(&i.privs),
                        "option_privileges": list(&i.goptions),
                    };
                    if i.grantor != owner {
                        d.insert("grantor", &i.grantor);
                    }
                    Bson::Document(d)
                })
                .collect();
            let id = format!("{kind}\0{name}");
            self.put_comment_doc(
                OBJECT_ACL_COLLECTION,
                &id,
                Some(bson::doc! {"_id": &id, "kind": kind, "name": &name, "grants": grants}),
            )?;
        }
        Ok(())
    }

    /// `LookupFuncWithArgs`' kind check: `ON FUNCTION` names no procedure
    /// and `ON PROCEDURE` no function (42809).
    pub(crate) fn check_routine_kind(&self, key: &str, written_kind: &str) -> PgWireResult<()> {
        let Some(f) = self.functions()?.into_iter().find(|f| f.key == key) else {
            return Ok(());
        };
        let wrong = match written_kind {
            "function" if f.is_procedure => "function",
            "procedure" if !f.is_procedure => "procedure",
            _ => return Ok(()),
        };
        let args: Vec<String> = f
            .param_types
            .iter()
            .map(|t| self.display_type_name(t))
            .collect();
        Err(Self::user_error(
            "42809",
            format!("{}({}) is not a {wrong}", f.name, args.join(", ")),
        ))
    }

    /// A signature as text (`'s.f(integer, text)'`) in the planner's
    /// normal form (`f(int4,text)`), read through GRANT's own parse.
    fn normalized_signature(text: &str) -> PgWireResult<String> {
        let sql = format!("GRANT EXECUTE ON FUNCTION {text} TO PUBLIC");
        match secantus_pgplan::plan(&sql, &|_| None) {
            Ok(secantus_pgplan::Statement::Grant { objects, .. }) if objects.len() == 1 => {
                Ok(objects[0].clone())
            }
            _ => Err(Self::user_error(
                "42601",
                format!("invalid function signature \"{text}\""),
            )),
        }
    }

    /// The ACL key of the routine a GRANT or COMMENT of `kind` (`function`,
    /// `procedure` or `routine`) names (`f(int4)`, or bare `f` when it is
    /// the only one of that name and kind): its catalog key, found as
    /// PostgreSQL's `LookupFuncWithArgs` finds it. A bare name looks among
    /// the statement's kind only (RP-514, as DROP and ALTER do since
    /// RP-508): the other kind is missing (42883), and more than one of the
    /// kind is 42725. A signature looks among every routine, and the caller's
    /// `check_routine_kind` reports the wrong kind (42809); a missing one is
    /// 42883 `procedure ... does not exist` for PROCEDURE, `function ...`
    /// otherwise. A built-in has no catalog document and is keyed
    /// `name(types)`.
    pub(crate) fn function_acl_key(&self, signature: &str, kind: &str) -> PgWireResult<String> {
        // Already a catalog key (`ON ALL FUNCTIONS IN SCHEMA` expanded it).
        if let Some(key) = signature.strip_prefix('\0') {
            return Ok(key.to_string());
        }
        let (name, args) = split_signature(signature);
        self.require_routine_schema(&name)?;
        let functions = self.functions()?;
        // A built-in is looked up among its own `pg_proc` overloads, as any
        // routine is (`LookupFuncWithArgs`; RP-519). Every one is a function.
        let builtins = if secantus_pgplan::is_known_function(&name) {
            secantus_pgplan::builtin_overloads(&name)
        } else {
            Vec::new()
        };
        let builtin_key = |types: &[String]| format!("{name}({})", types.join(","));
        match args {
            Some(types) => {
                let candidates = Self::routines_named(&functions, &name);
                if let Some(f) = candidates.iter().find(|f| f.param_types == types) {
                    return Ok(f.key.clone());
                }
                let shown: Vec<String> = types
                    .iter()
                    .map(|t| secantus_pgplan::display_type(t))
                    .collect();
                if candidates.is_empty() && builtins.contains(&types) {
                    if kind == "procedure" {
                        return Err(Self::user_error(
                            "42809",
                            format!("{name}({}) is not a procedure", shown.join(", ")),
                        ));
                    }
                    // Keyed by the full signature, so `abs(int4)` and
                    // `abs(numeric)` hold separate grants as in PostgreSQL.
                    return Ok(builtin_key(&types));
                }
                let noun = if kind == "procedure" {
                    "procedure"
                } else {
                    "function"
                };
                Err(Self::user_error(
                    "42883",
                    format!("{noun} {name}({}) does not exist", shown.join(", ")),
                ))
            }
            None => {
                let users = Self::routines_of_kind(&functions, &name, kind);
                let builtins: &[Vec<String>] = if kind == "procedure" { &[] } else { &builtins };
                match (users.as_slice(), builtins) {
                    ([one], []) => Ok(one.key.clone()),
                    ([], [one]) => Ok(builtin_key(one)),
                    _ => Err(Self::routine_lookup_error(
                        kind,
                        &name,
                        users.len() + builtins.len(),
                    )),
                }
            }
        }
    }

    /// `EXECUTE` on a user function at its call: 42501 `permission denied
    /// for function f` otherwise.
    pub(crate) fn check_function_execute(&self, key: &str, name: &str) -> PgWireResult<()> {
        let role = self.current_role_name();
        if self.object_privilege_held(&role, "function", key, "EXECUTE", false) {
            return Ok(());
        }
        Err(Self::user_error(
            "42501",
            format!("permission denied for function {name}"),
        ))
    }

    /// `EXECUTE` on every built-in `sql` calls, by the overload chosen at
    /// each call (PostgreSQL refuses `abs(-1)` once `REVOKE EXECUTE ON
    /// FUNCTION abs(int) FROM PUBLIC` leaves the role no grant). Only a
    /// built-in a GRANT / REVOKE has touched can be refused, so nothing is
    /// walked while none has; a call whose overload is not determined here
    /// is not checked.
    ///
    /// The calls PostgreSQL's rewriter adds to the statement are checked
    /// too, for the same role (`ExecInitFunc` checks the CALLER even inside
    /// a view, unlike the view's relations): each view's definition the
    /// statement reaches, and each column DEFAULT an INSERT fills (RP-004).
    pub(crate) fn check_builtin_execute(&self, role: &str, sql: &str) -> PgWireResult<()> {
        if self.is_superuser(role) {
            return Ok(());
        }
        let has_touched = self
            .storage
            .find_matching(
                self.db(),
                OBJECT_ACL_COLLECTION,
                &bson::doc! {"kind": "function"},
            )
            .unwrap_or_default()
            .iter()
            .filter_map(|b| decode_doc(b).ok())
            .any(|d| d.get_str("name").is_ok_and(|n| n.contains('(')));
        if !has_touched && !Self::mentions_restricted_builtin(sql) {
            return Ok(());
        }
        let views = self.views()?;
        let rules = if self.any_rules() {
            self.enabled_rules()
        } else {
            Vec::new()
        };
        let lookup = |n: &str| self.lookup(n);
        let mut pending = vec![(sql.to_string(), 0usize)];
        while let Some((text, depth)) = pending.pop() {
            self.check_builtin_calls(role, &text)?;
            if depth >= 16 {
                continue;
            }
            for (relation, privilege) in secantus_pgplan::privileges::sql_relations(&text) {
                if let Some((_, definition)) = views.iter().find(|(n, _)| *n == relation) {
                    pending.push((definition.clone(), depth + 1));
                }
                // A rule's actions join the statement on the event it fires on.
                for rule in rules
                    .iter()
                    .filter(|r| r.table == relation && r.event == privilege)
                {
                    for action in &rule.actions {
                        pending.push((action.clone(), depth + 1));
                    }
                }
            }
            let columns =
                |t: &str| lookup(t).map(|d| d.columns.iter().map(|c| c.name.clone()).collect());
            for (table, defaulted) in
                secantus_pgplan::privileges::insert_defaulted_columns(&text, &columns)
            {
                let Some(def) = lookup(&table) else {
                    continue;
                };

                for c in def.columns.iter().filter(|c| defaulted.contains(&c.name)) {
                    // A constant default is stored folded, beside the text
                    // it was written as, which PostgreSQL still runs.
                    if let Some(expr) = c.default_expr().or(c.default_sql()) {
                        self.check_builtin_calls(role, &format!("select {expr}"))?;
                    }
                }
            }
        }
        Ok(())
    }

    /// The built-ins PostgreSQL ships with EXECUTE revoked from PUBLIC
    /// (`restricted_builtins.tsv`): `(signature, the predefined roles that
    /// may call it)`. A role needs one of those, or a GRANT, as for a
    /// built-in a REVOKE has touched.
    fn restricted_builtins() -> &'static [(String, Vec<String>)] {
        static T: std::sync::OnceLock<Vec<(String, Vec<String>)>> = std::sync::OnceLock::new();
        T.get_or_init(|| {
            include_str!("restricted_builtins.tsv")
                .lines()
                .filter(|l| !l.starts_with('#') && !l.is_empty())
                .map(|l| {
                    let (key, roles) = l.split_once('\t').unwrap_or((l, ""));
                    let roles = roles
                        .split(',')
                        .filter(|r| !r.is_empty())
                        .map(str::to_string)
                        .collect();
                    (key.to_string(), roles)
                })
                .collect()
        })
    }

    /// Does `sql` name one of the restricted built-ins? (A cheap screen, so
    /// the calls are only resolved when it might.)
    fn mentions_restricted_builtin(sql: &str) -> bool {
        let lower = sql.to_ascii_lowercase();
        Self::restricted_builtins()
            .iter()
            .any(|(k, _)| lower.contains(k.split('(').next().unwrap_or(k)))
    }

    /// `check_builtin_execute` for the calls written in `sql` itself.
    fn check_builtin_calls(&self, role: &str, sql: &str) -> PgWireResult<()> {
        if self.is_superuser(role) {
            return Ok(());
        }
        let touched: Vec<String> = self
            .storage
            .find_matching(
                self.db(),
                OBJECT_ACL_COLLECTION,
                &bson::doc! {"kind": "function"},
            )
            .unwrap_or_default()
            .iter()
            .filter_map(|b| decode_doc(b).ok())
            .filter_map(|d| d.get_str("name").ok().map(str::to_string))
            .filter(|n| n.contains('('))
            .collect();
        if touched.is_empty() && !Self::mentions_restricted_builtin(sql) {
            return Ok(());
        }
        let lookup = |n: &str| self.lookup(n);
        for (name, chosen) in secantus_pgplan::privileges::builtin_calls(sql, &lookup) {
            let Some(args) = chosen else {
                // The overload is not determined here; every overload of a
                // restricted name is restricted (15.19), so the name settles
                // it: one of their predefined roles, or a GRANT on one.
                let prefix = format!("{name}(");
                let overloads: Vec<&(String, Vec<String>)> = Self::restricted_builtins()
                    .iter()
                    .filter(|(k, _)| k.starts_with(&prefix))
                    .collect();
                if !overloads.is_empty() {
                    let held = overloads.iter().any(|(key, roles)| {
                        roles.iter().any(|g| self.role_is_member(role, g))
                            || self
                                .object_grants("function", key)
                                .iter()
                                .any(|(g, privs, _)| {
                                    (g.eq_ignore_ascii_case("PUBLIC")
                                        || self.role_is_member(role, g))
                                        && privs.iter().any(|p| p == "EXECUTE")
                                })
                    });
                    if !held {
                        return Err(Self::user_error(
                            "42501",
                            format!("permission denied for function {name}"),
                        ));
                    }
                }
                continue;
            };
            let key = format!("{name}({})", args.join(","));
            if !touched.contains(&key) {
                // Untouched, a restricted built-in is the bootstrap
                // superuser's and its predefined roles' only (15.19).
                if let Some((_, roles)) =
                    Self::restricted_builtins().iter().find(|(k, _)| *k == key)
                {
                    if !roles.iter().any(|g| self.role_is_member(role, g)) {
                        return Err(Self::user_error(
                            "42501",
                            format!("permission denied for function {name}"),
                        ));
                    }
                }
                continue;
            }
            // A built-in belongs to the bootstrap superuser, so only a grant
            // (to the role, a role it is in, or PUBLIC) lets a role call it.
            let held = self
                .object_grants("function", &key)
                .iter()
                .any(|(g, privs, _)| {
                    (g.eq_ignore_ascii_case("PUBLIC") || self.role_is_member(role, g))
                        && privs.iter().any(|p| p == "EXECUTE")
                });
            if !held {
                return Err(Self::user_error(
                    "42501",
                    format!("permission denied for function {name}"),
                ));
            }
        }
        Ok(())
    }

    /// A sequence function's privilege: any of `privileges` on `name`
    /// (`nextval` takes USAGE or UPDATE, `currval` USAGE or SELECT, `setval`
    /// UPDATE), else 42501 `permission denied for sequence q`.
    pub(crate) fn check_sequence_privilege(
        &self,
        name: &str,
        privileges: &[&str],
    ) -> PgWireResult<()> {
        let role = self.current_role_name();
        if self.is_superuser(&role) || self.sequence_doc(name)?.is_none() {
            return Ok(());
        }
        if privileges
            .iter()
            .any(|p| self.object_privilege_held(&role, "sequence", name, p, false))
        {
            return Ok(());
        }
        Err(Self::user_error(
            "42501",
            format!(
                "permission denied for sequence {}",
                secantus_pgplan::schemas::split_key(name).1
            ),
        ))
    }

    /// The schemas `role` holds no `USAGE` on, which PostgreSQL leaves off
    /// its active search path. None for a superuser.
    pub(crate) fn unusable_schemas(&self, role: &str) -> Vec<String> {
        if self.is_superuser(role) {
            return Vec::new();
        }
        self.namespaces()
            .into_iter()
            .map(|(n, _)| n)
            .filter(|n| !matches!(n.as_str(), "pg_catalog" | "information_schema" | "pg_toast"))
            .filter(|n| !n.starts_with("pg_temp"))
            .filter(|n| !self.object_privilege_held(role, "schema", n, "USAGE", false))
            .collect()
    }

    /// Schema `CREATE` for every schema a CREATE statement makes something
    /// in: 42501 `permission denied for schema s` otherwise, at CREATE
    /// TABLE's relation name (the only kind PostgreSQL positions).
    pub(crate) fn check_schema_create(&self, role: &str, sql: &str) -> PgWireResult<()> {
        if self.is_superuser(role) {
            return Ok(());
        }
        for (schema, at) in secantus_pgplan::privileges::sql_creation_schemas(sql) {
            if !secantus_pgplan::schemas::schema_exists(&schema) {
                continue;
            }
            if !self.object_privilege_held(role, "schema", &schema, "USAGE", false)
                || !self.object_privilege_held(role, "schema", &schema, "CREATE", false)
            {
                let mut e =
                    Self::user_error("42501", format!("permission denied for schema {schema}"));
                // A byte offset into `sql`; the wire position counts
                // characters from 1.
                if let (Some(at), PgWireError::UserError(info)) = (at, &mut e) {
                    if let Some(head) = sql.get(..at) {
                        info.position = Some((head.chars().count() + 1).to_string());
                    }
                }
                return Err(e);
            }
        }
        Ok(())
    }

    /// A dropped object's ACL goes with it.
    pub(crate) fn drop_object_acl(&self, kind: &str, name: &str) -> PgWireResult<()> {
        if self.object_acl_doc(kind, name).is_some() {
            self.put_comment_doc(OBJECT_ACL_COLLECTION, &format!("{kind}\0{name}"), None)?;
        }
        Ok(())
    }

    /// Schema `USAGE` for every user schema a relation key names: 42501
    /// `permission denied for schema s` otherwise, as PostgreSQL answers
    /// while resolving the name -- before any table privilege is checked.
    pub(crate) fn check_schema_usage(&self, role: &str, relation: &str) -> PgWireResult<()> {
        let (schema, _) = secantus_pgplan::schemas::split_key(relation);
        if schema == "public" || schema.starts_with("pg_temp") {
            return Ok(());
        }
        if self.object_privilege_held(role, "schema", &schema, "USAGE", false) {
            return Ok(());
        }
        Err(Self::user_error(
            "42501",
            format!("permission denied for schema {schema}"),
        ))
    }

    /// `has_schema_privilege` / `has_sequence_privilege` /
    /// `has_function_privilege` / `has_column_privilege`, reached through the
    /// planner's executor hook (a table already resolved to its catalog key).
    pub(crate) fn has_object_privilege_call(
        &self,
        name: &str,
        args: &[Bson],
    ) -> PgWireResult<Bson> {
        if args.contains(&Bson::Null) {
            return Ok(Bson::Null);
        }
        let text = |v: &Bson| secantus_pgplan::value_text(v);
        let explicit_role = match name {
            "has_column_privilege" => args.len() == 4,
            _ => args.len() == 3,
        };
        let (role, rest) = if explicit_role {
            let r = text(&args[0]);
            // `get_role_oid_or_public`: `public` is PUBLIC.
            if r != "public" && self.role(&r)?.is_none() && r != self.session_user_name() {
                return Err(Self::user_error(
                    "42704",
                    format!("role \"{r}\" does not exist"),
                ));
            }
            (r, &args[1..])
        } else {
            (self.current_role_name(), args)
        };
        let privileges = text(rest.last().expect("has_*_privilege takes arguments"));
        // `(privilege, with grant option, as written)`.
        let wanted: Vec<(String, bool, String)> = privileges
            .split(',')
            .map(|written| {
                let written = written.trim();
                let p = written.to_ascii_uppercase();
                match p.strip_suffix(" WITH GRANT OPTION") {
                    Some(base) => (base.trim().to_string(), true, written.to_string()),
                    None => (p, false, written.to_string()),
                }
            })
            .collect();
        let held = |kind: &str, object: &str| -> PgWireResult<bool> {
            let all = kind_privileges(kind);
            for (p, _, written) in &wanted {
                if !all.contains(&p.as_str()) {
                    return Err(Self::user_error(
                        "22023",
                        format!("unrecognized privilege type: \"{written}\""),
                    ));
                }
            }
            Ok(wanted
                .iter()
                .any(|(p, o, _)| self.object_privilege_held(&role, kind, object, p, *o)))
        };
        let answer = match name {
            "has_schema_privilege" => {
                // By oid (`has_schema_privilege(2200, 'USAGE')`): the schema
                // with that oid, and NULL for an oid naming none (15.19).
                let by_oid = match &rest[0] {
                    Bson::Int32(o) => Some(i64::from(*o)),
                    Bson::Int64(o) => Some(*o),
                    other => secantus_pgplan::regobj::from_bson(other)
                        .map(|(_, o)| o)
                        .or_else(|| {
                            // A `regnamespace` reaches here as its oid's digits.
                            let t = text(other);
                            (!t.is_empty()
                                && t.bytes().all(|b| b.is_ascii_digit())
                                && !secantus_pgplan::schemas::schema_exists(&t))
                            .then(|| t.parse().ok())
                            .flatten()
                        }),
                };
                let schema = match by_oid {
                    Some(oid) => match self.namespaces().into_iter().find(|(_, o)| *o == oid) {
                        Some((n, _)) => n,
                        None => return Ok(Bson::Null),
                    },
                    None => text(&rest[0]),
                };
                if !secantus_pgplan::schemas::schema_exists(&schema) {
                    return Err(Self::user_error(
                        "3F000",
                        format!("schema \"{schema}\" does not exist"),
                    ));
                }
                held("schema", &schema)?
            }
            "has_sequence_privilege" => {
                let key = Self::relation_text_key(&text(&rest[0]));
                if self.sequence_doc(&key)?.is_none()
                    && (self.lookup(&key).is_some() || self.view_doc(&key).is_some())
                {
                    return Err(Self::user_error(
                        "42809",
                        format!("\"{}\" is not a sequence", text(&rest[0])),
                    ));
                }
                if self.sequence_doc(&key)?.is_none() {
                    return Err(Self::user_error(
                        "42P01",
                        format!("relation \"{}\" does not exist", text(&rest[0])),
                    ));
                }
                held("sequence", &key)?
            }
            "has_function_privilege" => {
                let mut written = text(&rest[0]);
                // A function by oid -- an oid argument, or digits, which
                // `regprocedurein` reads as one.
                let by_oid = match &rest[0] {
                    Bson::Int64(o) => Some(*o),
                    Bson::Int32(o) => Some(i64::from(*o)),
                    Bson::String(t) if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) => {
                        t.parse().ok()
                    }
                    _ => None,
                };
                if let Some(oid) = by_oid {
                    let user = self
                        .functions()
                        .unwrap_or_default()
                        .into_iter()
                        .find(|f| self.function_oid(&f.key) == oid);
                    match user {
                        Some(f) => written = format!("{}({})", f.name, f.param_types.join(",")),
                        // A built-in: EXECUTE is PUBLIC's from initdb.
                        None if self.is_builtin_function_oid(oid) => {
                            let all = kind_privileges("function");
                            if let Some((_, _, w)) =
                                wanted.iter().find(|(p, _, _)| !all.contains(&p.as_str()))
                            {
                                return Err(Self::user_error(
                                    "22023",
                                    format!("unrecognized privilege type: \"{w}\""),
                                ));
                            }
                            return Ok(Bson::Boolean(true));
                        }
                        // No such function: NULL, as PostgreSQL answers.
                        None => return Ok(Bson::Null),
                    }
                }
                if !written.contains('(') {
                    return Err(Self::user_error(
                        "22P02",
                        "expected a left parenthesis".into(),
                    ));
                }
                let key = self
                    .function_acl_key(&Self::normalized_signature(&written)?, "function")
                    .map_err(|_| {
                        Self::user_error("42883", format!("function \"{written}\" does not exist"))
                    })?;
                held("function", &key)?
            }
            _ => {
                // has_column_privilege: the table privilege, or the
                // column's own grant.
                let table = text(&rest[0]);
                let column = match &rest[1] {
                    Bson::String(c) => c.clone(),
                    other => {
                        let n = secantus_pgplan::value_text(other)
                            .parse::<usize>()
                            .unwrap_or(0);
                        self.lookup(&table)
                            .and_then(|d| d.columns.get(n.wrapping_sub(1)).map(|c| c.name.clone()))
                            .unwrap_or_default()
                    }
                };
                if let Some(def) = self.lookup(&table) {
                    if def.column(&column).is_none() {
                        return Err(Self::user_error(
                            "42703",
                            format!("column \"{column}\" of relation \"{table}\" does not exist"),
                        ));
                    }
                }
                wanted.iter().any(|(p, o, _)| {
                    self.privilege_held(&role, &table, p, "table", *o)
                        || (!*o
                            && self.column_grant_docs(&table).iter().any(|g| {
                                let grantee = g.get_str("grantee").unwrap_or_default();
                                g.get_str("column") == Ok(column.as_str())
                                    && (grantee.eq_ignore_ascii_case("PUBLIC")
                                        || self.role_is_member(&role, grantee))
                                    && g.get_array("privileges").is_ok_and(|ps| {
                                        ps.iter().any(|x| x.as_str() == Some(p.as_str()))
                                    })
                            }))
                })
            }
        };
        Ok(Bson::Boolean(answer))
    }

    /// `information_schema.role_table_grants` (and, with `PUBLIC` grants
    /// kept, `table_privileges`): every table privilege, the owner's own
    /// included, whose grantor or grantee is a role the current role is in.
    pub(crate) fn table_grant_rows(&self, include_public: bool) -> Vec<[String; 7]> {
        let me = self.current_role_name();
        let mut out = Vec::new();
        let Ok(defs) = self.shared_table_defs() else {
            return out;
        };
        for def in defs.iter().filter(|d| !d.temp) {
            let owner = self.table_owner(def);
            let (schema, table) = secantus_pgplan::schemas::split_key(&def.name);
            let owner_privs: Vec<String> = self
                .grant_docs_in(Self::RELATION_ACL_COLLECTION, &def.name)
                .first()
                .map(|d| strings(d, "owner_privs"))
                .unwrap_or_else(|| {
                    Self::TABLE_PRIVILEGES
                        .iter()
                        .map(|p| p.to_string())
                        .collect()
                });
            let mut rows: Vec<(String, String, bool)> = owner_privs
                .into_iter()
                .map(|p| (owner.clone(), p, true))
                .collect();
            for g in self.grant_docs_in(Self::GRANT_COLLECTION, &def.name) {
                let grantee = g.get_str("grantee").unwrap_or_default().to_string();
                let options = strings(&g, "option_privileges");
                for p in strings(&g, "privileges") {
                    let grantable = options.contains(&p);
                    rows.push((grantee.clone(), p, grantable));
                }
            }
            for (grantee, privilege, grantable) in rows {
                let visible = self.role_is_member(&me, &owner)
                    || self.role_is_member(&me, &grantee)
                    || (include_public && grantee.eq_ignore_ascii_case("PUBLIC"));
                if !visible {
                    continue;
                }
                let hierarchy = if privilege == "SELECT" { "YES" } else { "NO" };
                out.push([
                    owner.clone(),
                    grantee,
                    schema.clone(),
                    table.clone(),
                    privilege,
                    if grantable { "YES" } else { "NO" }.to_string(),
                    hierarchy.to_string(),
                ]);
            }
        }
        out
    }
}
