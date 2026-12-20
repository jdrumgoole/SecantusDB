//! Who may GRANT or REVOKE a privilege, and the ACLs it changes (RP-1655):
//! PostgreSQL 15's `select_best_grantor` (acl.c), `restrict_and_check_grant`
//! and `ExecGrant_Relation` / `ExecGrant_Attribute` (aclchk.c), over the
//! relation and column grant stores.
//!
//! A GRANT or REVOKE acts as one grantor: the object's owner when the current
//! role is a superuser or the owner (`select_best_grantor`'s first case), and
//! otherwise the role, among the current role and every role whose privileges
//! it has (`roles_is_member_of(ROLERECURSE_PRIVS)`, itself first), that holds
//! grant options for all the privileges asked for -- or, failing that, for
//! the most of them. The owner holds every grant option. Only the privileges
//! the grantor holds grant options for are granted or revoked, and only on
//! the items that grantor granted; a role with no grant option and no
//! privilege at all on the object is refused (42501 `permission denied for
//! <kind> <name>`), and one with some privilege but no option is warned that
//! nothing was granted or revoked.

use bson::{Bson, Document};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};

use crate::acl::{self, AclItem};
use crate::drop_kind::RelKind;
use crate::PgHandler;

/// What `restrict_and_check_grant` names in its error and its warnings.
pub(crate) enum GrantObject<'a> {
    /// A relation, a sequence, a schema, a function...: the word of its
    /// kind (`table`, `sequence`, `schema`, `function`) and its name as
    /// PostgreSQL prints it.
    Object { word: &'a str, name: &'a str },
    /// A column of a relation.
    Column { relation: &'a str, column: &'a str },
}

/// The four privileges a column can hold, in `ACL_ALL_RIGHTS_COLUMN`'s
/// order.
pub(crate) const COLUMN_RIGHTS: [&str; 4] = ["INSERT", "SELECT", "UPDATE", "REFERENCES"];

fn strings(d: &Document, key: &str) -> Vec<String> {
    d.get_array(key)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// An aclitem from a grant document: its grantor is the owner unless the
/// document names another. Its grant options are per privilege; a document
/// written before that list existed has one `grant_option` flag for all.
pub(crate) fn acl_item_of(d: &Document, owner: &str, order: &[&'static str]) -> AclItem {
    let interned = |names: Vec<String>| -> Vec<&'static str> {
        names.iter().filter_map(|n| acl::intern(n, order)).collect()
    };
    let privs = interned(strings(d, "privileges"));
    let goptions = match d.get_array("option_privileges") {
        Ok(_) => interned(strings(d, "option_privileges")),
        Err(_) if d.get_bool("grant_option").unwrap_or(false) => privs.clone(),
        Err(_) => Vec::new(),
    };
    AclItem {
        grantee: d.get_str("grantee").unwrap_or_default().to_string(),
        grantor: d
            .get_str("grantor")
            .map(str::to_string)
            .unwrap_or_else(|_| owner.to_string()),
        privs,
        goptions,
    }
}

/// Fold items of one grantee from one grantor into one (`aclnewowner`'s
/// merge, for a store that recorded the owner's items without a grantor
/// before the owner changed).
fn merged(items: Vec<(Option<String>, AclItem)>) -> Vec<(Option<String>, AclItem)> {
    let mut out: Vec<(Option<String>, AclItem)> = Vec::new();
    for (id, item) in items {
        match out
            .iter_mut()
            .find(|(_, o)| o.grantee == item.grantee && o.grantor == item.grantor)
        {
            Some((_, o)) => {
                for p in item.privs {
                    if !o.privs.contains(&p) {
                        o.privs.push(p);
                    }
                }
                for p in item.goptions {
                    if !o.goptions.contains(&p) {
                        o.goptions.push(p);
                    }
                }
            }
            None => out.push((id, item)),
        }
    }
    out
}

impl PgHandler {
    /// `roles_is_member_of(role, ROLERECURSE_PRIVS)`: `role`, then every
    /// role whose privileges it has, breadth first.
    pub(crate) fn roles_with_privs_of(&self, role: &str) -> Vec<String> {
        let edges = self.role_memberships();
        let mut reached = vec![role.to_string()];
        let mut i = 0;
        while i < reached.len() {
            let current = reached[i].clone();
            for (granted, member, _) in &edges {
                if *member == current
                    && !reached.contains(granted)
                    && self.role_is_member(role, granted)
                {
                    reached.push(granted.clone());
                }
            }
            i += 1;
        }
        reached
    }

    /// `has_privs_of_role`, as the ACL algorithms ask it.
    pub(crate) fn has_privs(&self, member: &str, role: &str) -> bool {
        member == role || self.is_superuser(member) || self.role_is_member(member, role)
    }

    /// `select_best_grantor`: the grantor a GRANT or REVOKE of `needed` by
    /// the current role acts as, and the grant options it holds of them.
    /// `acl` is the object's ACL (for a column, its relation's and its own
    /// concatenated, as `ExecGrant_Attribute` builds it).
    pub(crate) fn best_grantor(
        &self,
        needed: &[&'static str],
        acl: &[AclItem],
        owner: &str,
    ) -> (String, Vec<&'static str>) {
        let me = self.current_role_name();
        if me == owner || self.is_superuser(&me) {
            return (owner.to_string(), needed.to_vec());
        }
        let mut best = (me.clone(), Vec::new());
        for other in self.roles_with_privs_of(&me) {
            let held = acl::options_held_directly(acl, &other, owner, needed);
            if held.len() == needed.len() {
                return (other, held);
            }
            if !held.is_empty() && held.len() > best.1.len() {
                best = (other, held);
            }
        }
        best
    }

    /// `restrict_and_check_grant`: of `privileges`, those the grantor's
    /// `avail` grant options let the statement grant or revoke. With no
    /// grant option at all, a role holding nothing on the object (`holds_any`
    /// false) is refused; otherwise a WARNING says when nothing, or not
    /// everything asked for, was granted or revoked. `all_privs` is a
    /// GRANT / REVOKE ALL, which is not warned about being partial.
    pub(crate) fn restrict_grant(
        &self,
        is_grant: bool,
        avail: &[&'static str],
        all_privs: bool,
        privileges: &[&'static str],
        holds_any: bool,
        object: GrantObject<'_>,
    ) -> PgWireResult<Vec<&'static str>> {
        if avail.is_empty() && !holds_any {
            let message = match &object {
                GrantObject::Object { word, name } => {
                    format!("permission denied for {word} {name}")
                }
                GrantObject::Column { relation, column } => {
                    format!("permission denied for column \"{column}\" of relation \"{relation}\"")
                }
            };
            return Err(PgWireError::UserError(Box::new(ErrorInfo::new(
                "ERROR".into(),
                "42501".into(),
                message,
            ))));
        }
        let granted: Vec<&'static str> = privileges
            .iter()
            .copied()
            .filter(|p| avail.contains(p))
            .collect();
        let what = match &object {
            GrantObject::Object { name, .. } => format!("\"{name}\""),
            GrantObject::Column { relation, column } => {
                format!("column \"{column}\" of relation \"{relation}\"")
            }
        };
        let verb = if is_grant {
            "were granted"
        } else {
            "could be revoked"
        };
        // warning_privilege_not_granted / _not_revoked.
        let sqlstate = if is_grant { "01007" } else { "01006" };
        if granted.is_empty() {
            self.warning(sqlstate, format!("no privileges {verb} for {what}"));
        } else if !all_privs && granted.len() != privileges.len() {
            self.warning(sqlstate, format!("not all privileges {verb} for {what}"));
        }
        Ok(granted)
    }

    /// `pg_class_aclmask(..., ACLMASK_ANY) != 0` over every table privilege
    /// and its grant option: does the current role hold anything on
    /// relation `table`?
    pub(crate) fn holds_any_on_relation(&self, table: &str, kind: RelKind) -> bool {
        let role = self.current_role_name();
        let word = if kind == RelKind::View {
            "view"
        } else {
            "table"
        };
        Self::TABLE_PRIVILEGES
            .iter()
            .any(|p| self.privilege_held(&role, table, p, word, false))
    }

    /// `pg_aclmask(OBJECT_COLUMN, ..., ACLMASK_ANY) != 0`: the relation's
    /// privileges, or the column's own (its owner and a superuser hold
    /// everything).
    pub(crate) fn holds_any_on_column(
        &self,
        table: &str,
        kind: RelKind,
        owner: &str,
        col_acl: &[AclItem],
    ) -> bool {
        let role = self.current_role_name();
        if self.is_superuser(&role) || self.role_is_member(&role, owner) {
            return true;
        }
        self.holds_any_on_relation(table, kind)
            || col_acl.iter().any(|e| {
                !e.privs.is_empty()
                    && (e.grantee.eq_ignore_ascii_case("PUBLIC")
                        || self.role_is_member(&role, &e.grantee))
            })
    }

    /// The columns `expand_all_col_privileges` visits, in attribute-number
    /// order: the system columns (none for a view), then the table's own.
    pub(crate) fn columns_in_attnum_order(&self, table: &str, kind: RelKind) -> Vec<String> {
        let mut out: Vec<String> = if kind == RelKind::View {
            Vec::new()
        } else {
            ["tableoid", "cmax", "xmax", "cmin", "xmin", "ctid"]
                .iter()
                .map(|c| c.to_string())
                .collect()
        };
        match self.lookup(table) {
            Some(def) => out.extend(def.columns.iter().map(|c| c.name.clone())),
            None => {
                // A view's columns are its query's output columns.
                if let Some(doc) = self.view_doc(table) {
                    let definition = doc.get_str("definition").unwrap_or_default().to_string();
                    if let Ok(Some(fields)) = self.describe_fields(&definition, 0, &[]) {
                        out.extend(fields.iter().map(|f| f.name().to_string()));
                    }
                }
            }
        }
        out
    }

    /// A relation's table-level ACL as PostgreSQL holds it, with each item's
    /// document `_id` (none for the owner's own, which the relation-ACL row
    /// keeps): the owner's privileges first -- all of them until a GRANT or
    /// REVOKE recorded what it kept -- then the grants in the order made.
    pub(crate) fn relation_acl_items(
        &self,
        table: &str,
        owner: &str,
    ) -> Vec<(Option<String>, AclItem)> {
        let order = &Self::TABLE_PRIVILEGES;
        let owner_privs: Vec<&'static str> = match self
            .grant_docs_in(Self::RELATION_ACL_COLLECTION, table)
            .first()
        {
            Some(d) => strings(d, "owner_privs")
                .iter()
                .filter_map(|p| acl::intern(p, order))
                .collect(),
            None => order.to_vec(),
        };
        let mut items = Vec::new();
        if !owner_privs.is_empty() {
            items.push((
                None,
                AclItem {
                    grantee: owner.to_string(),
                    grantor: owner.to_string(),
                    privs: owner_privs,
                    goptions: Vec::new(),
                },
            ));
        }
        for d in self.grant_docs_in(Self::GRANT_COLLECTION, table) {
            let item = acl_item_of(&d, owner, order);
            // The owner's own item is the relation-ACL row's.
            if item.grantee == owner && item.grantor == owner {
                continue;
            }
            items.push((d.get_str("_id").ok().map(str::to_string), item));
        }
        merged(items)
    }

    /// Column `column`'s own ACL, with each item's document `_id`.
    pub(crate) fn column_acl_items(
        &self,
        table: &str,
        column: &str,
        owner: &str,
    ) -> Vec<(Option<String>, AclItem)> {
        let items = self
            .column_grant_docs(table)
            .iter()
            .filter(|d| d.get_str("column") == Ok(column))
            .map(|d| {
                (
                    d.get_str("_id").ok().map(str::to_string),
                    acl_item_of(d, owner, &COLUMN_RIGHTS),
                )
            })
            .collect();
        merged(items)
    }

    /// Write `acl` back as the grant store `collection` keeps it: an item
    /// still there is rewritten in place (so the ACL keeps its order, as
    /// `aclupdate` changes an item where it stands), a new one appended, a
    /// gone one deleted. `doc_of` makes an item's document under an `_id`.
    pub(crate) fn store_acl(
        &self,
        collection: &'static str,
        before: &[(Option<String>, AclItem)],
        after: &[AclItem],
        new_id: &dyn Fn(&AclItem) -> String,
        doc_of: &dyn Fn(&str, &AclItem) -> Document,
    ) -> PgWireResult<()> {
        self.ensure_collection(collection)?;
        let same = |a: &AclItem, b: &AclItem| a.grantee == b.grantee && a.grantor == b.grantor;
        for (id, old) in before {
            let Some(id) = id else { continue };
            match after.iter().find(|a| same(a, old)) {
                Some(new) if new == old => {}
                Some(new) => {
                    let bytes = crate::encode_doc(&doc_of(id, new))
                        .map_err(|e| Self::storage_err("could not encode the grant", e))?;
                    self.storage
                        .replace_by_id(self.db(), collection, &Bson::String(id.clone()), &bytes)
                        .map_err(|e| Self::storage_err("could not record the grant", e))?;
                }
                None => self.put_comment_doc(collection, id, None)?,
            }
        }
        for new in after {
            if before
                .iter()
                .any(|(id, old)| id.is_some() && same(old, new))
            {
                continue;
            }
            let id = new_id(new);
            self.put_comment_doc(collection, &id, Some(doc_of(&id, new)))?;
        }
        Ok(())
    }

    /// A grant document: the grantor recorded only when it is not the
    /// object's owner.
    pub(crate) fn grant_doc(
        id: &str,
        item: &AclItem,
        owner: &str,
        order: &[&'static str],
        fields: Document,
    ) -> Document {
        let privs: Vec<Bson> = acl::ordered(&item.privs, order)
            .into_iter()
            .map(|p| Bson::String(p.to_string()))
            .collect();
        let options: Vec<Bson> = acl::ordered(&item.goptions, order)
            .into_iter()
            .map(|p| Bson::String(p.to_string()))
            .collect();
        let mut doc = bson::doc! {"_id": id};
        doc.extend(fields);
        doc.insert("grantee", &item.grantee);
        if item.grantor != owner {
            doc.insert("grantor", &item.grantor);
        }
        doc.insert("grant_option", !options.is_empty());
        doc.insert("privileges", privs);
        doc.insert("option_privileges", options);
        doc
    }

    /// The `_id` of a grant document: the grantor is part of it only when it
    /// is not the owner (so a store written before grantors were kept reads
    /// as the owner's grants).
    pub(crate) fn grant_id(
        prefix: &str,
        item: &AclItem,
        owner: &str,
        suffix: Option<&str>,
    ) -> String {
        let mut id = format!("{prefix}\0{}", item.grantee);
        if let Some(s) = suffix {
            id.push('\0');
            id.push_str(s);
        }
        if item.grantor != owner {
            id.push('\0');
            id.push_str(&item.grantor);
        }
        id
    }

    /// The table-level part of a GRANT / REVOKE on relation `table`
    /// (`ExecGrant_Relation`): the grantor, the privileges it may give or
    /// take, and the ACL changed as `merge_acl_with_grant` changes it.
    /// Returns the relation's ACL as it was, for the columns' grantor.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn grant_on_relation(
        &self,
        table: &str,
        rel_kind: RelKind,
        owner: &str,
        is_grant: bool,
        all_privs: bool,
        wanted: &[&'static str],
        grantees: &[String],
        grant_option: bool,
        cascade: bool,
    ) -> PgWireResult<Vec<AclItem>> {
        let before = self.relation_acl_items(table, owner);
        let old_acl: Vec<AclItem> = before.iter().map(|(_, i)| i.clone()).collect();
        if wanted.is_empty() {
            return Ok(old_acl);
        }
        let (grantor, avail) = self.best_grantor(wanted, &old_acl, owner);
        let name = secantus_pgplan::schemas::relname_of(table);
        let privileges = self.restrict_grant(
            is_grant,
            &avail,
            all_privs,
            wanted,
            !avail.is_empty() || self.holds_any_on_relation(table, rel_kind),
            // `ExecGrant_Relation` names a sequence a sequence and every
            // other relation a table.
            GrantObject::Object {
                word: if rel_kind == RelKind::Sequence {
                    "sequence"
                } else {
                    "table"
                },
                name: &name,
            },
        )?;
        // A catalog's initdb PUBLIC SELECT becomes a recorded grant first.
        self.materialize_catalog_public_select(table)?;
        let before = self.relation_acl_items(table, owner);
        let mut acl: Vec<AclItem> = before.iter().map(|(_, i)| i.clone()).collect();
        let has_privs = |m: &str, r: &str| self.has_privs(m, r);
        acl::merge_acl_with_grant(
            &mut acl,
            is_grant,
            grant_option,
            cascade,
            grantees,
            &privileges,
            &grantor,
            owner,
            &has_privs,
        )?;
        // The owner's own item is the relation-ACL row; it is written even
        // when nothing changed, as PostgreSQL makes a NULL ACL explicit.
        let owner_privs: Vec<Bson> = acl
            .iter()
            .find(|i| i.grantee == owner && i.grantor == owner)
            .map(|i| acl::ordered(&i.privs, &Self::TABLE_PRIVILEGES))
            .unwrap_or_default()
            .into_iter()
            .map(|p| Bson::String(p.to_string()))
            .collect();
        self.ensure_collection(Self::RELATION_ACL_COLLECTION)?;
        self.put_comment_doc(
            Self::RELATION_ACL_COLLECTION,
            table,
            Some(bson::doc! {"_id": table, "owner": owner, "owner_privs": owner_privs}),
        )?;
        let others: Vec<AclItem> = acl
            .into_iter()
            .filter(|i| !(i.grantee == owner && i.grantor == owner))
            .collect();
        let before: Vec<(Option<String>, AclItem)> =
            before.into_iter().filter(|(id, _)| id.is_some()).collect();
        self.store_acl(
            Self::GRANT_COLLECTION,
            &before,
            &others,
            &|item| Self::grant_id(table, item, owner, None),
            &|id, item| {
                Self::grant_doc(
                    id,
                    item,
                    owner,
                    &Self::TABLE_PRIVILEGES,
                    bson::doc! {"table": table},
                )
            },
        )?;
        Ok(old_acl)
    }

    /// The column-level part of a GRANT / REVOKE on relation `table`: the
    /// columns named, and for a REVOKE of a privilege a column can hold every
    /// column (`expand_all_col_privileges`), each in attribute-number order
    /// through `ExecGrant_Attribute`, its grantor chosen over the relation's
    /// ACL as it was and the column's own.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn grant_on_columns(
        &self,
        table: &str,
        rel_kind: RelKind,
        owner: &str,
        old_rel_acl: &[AclItem],
        is_grant: bool,
        table_wanted: &[&'static str],
        column_privileges: &[(String, Vec<String>)],
        grantees: &[String],
        grant_option: bool,
        cascade: bool,
    ) -> PgWireResult<()> {
        let def = self.lookup(table);
        let order = self.columns_in_attnum_order(table, rel_kind);
        let mut wanted: Vec<(String, Vec<&'static str>)> = Vec::new();
        let mut add =
            |col: &str, privilege: &'static str| match wanted.iter_mut().find(|(c, _)| c == col) {
                Some((_, ps)) if !ps.contains(&privilege) => ps.push(privilege),
                Some(_) => {}
                None => wanted.push((col.to_string(), vec![privilege])),
            };
        if !is_grant {
            for col in &order {
                for p in table_wanted.iter().filter(|p| COLUMN_RIGHTS.contains(p)) {
                    add(col, p);
                }
            }
        }
        for (privilege, cols) in column_privileges {
            let Some(privilege) = acl::intern(privilege, &COLUMN_RIGHTS) else {
                return Err(PgWireError::UserError(Box::new(ErrorInfo::new(
                    "ERROR".into(),
                    "0LP01".into(),
                    format!("invalid privilege type {privilege} for column"),
                ))));
            };
            for col in cols {
                if let Some(def) = &def {
                    if def.column(col).is_none() {
                        return Err(PgWireError::UserError(Box::new(ErrorInfo::new(
                            "ERROR".into(),
                            "42703".into(),
                            format!("column \"{col}\" of relation \"{table}\" does not exist"),
                        ))));
                    }
                }
                add(col, privilege);
            }
        }
        wanted.sort_by_key(|(c, _)| order.iter().position(|o| o == c).unwrap_or(usize::MAX));
        let relname = secantus_pgplan::schemas::relname_of(table);
        let has_privs = |m: &str, r: &str| self.has_privs(m, r);
        for (col, privs) in wanted {
            let privs = acl::ordered(&privs, &COLUMN_RIGHTS);
            let before = self.column_acl_items(table, &col, owner);
            let col_acl: Vec<AclItem> = before.iter().map(|(_, i)| i.clone()).collect();
            let merged_acl: Vec<AclItem> =
                old_rel_acl.iter().chain(col_acl.iter()).cloned().collect();
            let (grantor, avail) = self.best_grantor(&privs, &merged_acl, owner);
            let privs = self.restrict_grant(
                is_grant,
                &avail,
                privs.len() == COLUMN_RIGHTS.len(),
                &privs,
                !avail.is_empty() || self.holds_any_on_column(table, rel_kind, owner, &col_acl),
                GrantObject::Column {
                    relation: &relname,
                    column: &col,
                },
            )?;
            let mut acl = col_acl.clone();
            acl::merge_acl_with_grant(
                &mut acl,
                is_grant,
                grant_option,
                cascade,
                grantees,
                &privs,
                &grantor,
                owner,
                &has_privs,
            )?;
            if acl == col_acl {
                continue;
            }
            self.store_acl(
                Self::COLUMN_GRANT_COLLECTION,
                &before,
                &acl,
                &|item| Self::grant_id(table, item, owner, Some(&col)),
                &|id, item| {
                    Self::grant_doc(
                        id,
                        item,
                        owner,
                        &COLUMN_RIGHTS,
                        bson::doc! {"table": table, "column": &col},
                    )
                },
            )?;
        }
        Ok(())
    }
}
