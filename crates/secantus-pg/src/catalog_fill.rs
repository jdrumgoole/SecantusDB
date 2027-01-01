//! The catalog columns clients read that the virtual catalogs do not compute
//! one by one -- psql's `\d` alone reads `pg_class.reltoastrelid`,
//! `pg_index.indisvalid`, `pg_attribute.attcollation`, `pg_type.typcollation`
//! and `pg_collation`. Each gets the value PostgreSQL 15 gives such a row,
//! filled in after the catalog's own columns, so a row the builder already
//! set is left alone.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bson::{Bson, Document};
use secantus_pgcatalog::{Column, TableDef};

use crate::{bson_i64, PgHandler, TableDefs};

/// The `default` collation, and the one a `name` column carries (`C`).
const DEFAULT_COLLATION: i64 = 100;
const C_COLLATION: i64 = 950;

/// The extra `(column, type)` pairs each catalog carries.
pub(crate) fn extra_columns(name: &str) -> &'static [(&'static str, &'static str)] {
    match name {
        "pg_class" => &[
            ("reltype", "oid"),
            ("reloftype", "oid"),
            ("relam", "oid"),
            ("relfilenode", "oid"),
            ("reltablespace", "oid"),
            ("relpages", "int4"),
            ("relallvisible", "int4"),
            ("reltoastrelid", "oid"),
            ("relisshared", "bool"),
            ("relchecks", "int2"),
            ("relhasrules", "bool"),
            ("relhastriggers", "bool"),
            ("relhassubclass", "bool"),
            ("relreplident", secantus_pgplan::QUOTED_CHAR),
            ("relispopulated", "bool"),
            ("relrewrite", "oid"),
            ("reloptions", "text[]"),
            ("relacl", "aclitem[]"),
            ("relfrozenxid", "xid"),
            ("relminmxid", "xid"),
        ],
        "pg_index" => &[
            ("indnkeyatts", "int2"),
            ("indisvalid", "bool"),
            ("indisready", "bool"),
            ("indislive", "bool"),
            ("indcheckxmin", "bool"),
            ("indimmediate", "bool"),
            ("indisreplident", "bool"),
            ("indnullsnotdistinct", "bool"),
            ("indexprs", "pg_node_tree"),
            ("indpred", "pg_node_tree"),
            ("indclass", "oidvector"),
            ("indoption", "int2vector"),
            ("indcollation", "oidvector"),
        ],
        "pg_attribute" => &[
            ("attidentity", secantus_pgplan::QUOTED_CHAR),
            ("attcollation", "oid"),
            ("attlen", "int2"),
            ("attndims", "int4"),
            ("attislocal", "bool"),
            ("attinhcount", "int4"),
            ("attstattarget", "int4"),
            ("atthasmissing", "bool"),
            ("attstorage", secantus_pgplan::QUOTED_CHAR),
            ("attcompression", secantus_pgplan::QUOTED_CHAR),
            ("attacl", "aclitem[]"),
            ("attoptions", "text[]"),
            ("attfdwoptions", "text[]"),
            ("attcacheoff", "int4"),
            ("attbyval", "bool"),
            ("attalign", secantus_pgplan::QUOTED_CHAR),
        ],
        "pg_type" => &[
            ("typcollation", "oid"),
            ("typelem", "oid"),
            ("typlen", "int2"),
            ("typbyval", "bool"),
            ("typalign", secantus_pgplan::QUOTED_CHAR),
            ("typstorage", secantus_pgplan::QUOTED_CHAR),
            ("typcategory", secantus_pgplan::QUOTED_CHAR),
            ("typispreferred", "bool"),
            ("typisdefined", "bool"),
            ("typinput", "regproc"),
            ("typoutput", "regproc"),
            ("typreceive", "regproc"),
            ("typsend", "regproc"),
            ("typmodin", "regproc"),
            ("typmodout", "regproc"),
            ("typanalyze", "regproc"),
            ("typsubscript", "regproc"),
            ("typndims", "int4"),
            ("typacl", "aclitem[]"),
            ("typowner", "oid"),
        ],
        "pg_proc" => &[
            ("proparallel", secantus_pgplan::QUOTED_CHAR),
            ("proacl", "aclitem[]"),
            ("procost", "float4"),
            ("prorows", "float4"),
            ("proleakproof", "bool"),
            ("prosupport", "regproc"),
            ("proconfig", "text[]"),
            ("provariadic", "oid"),
            ("prosqlbody", "pg_node_tree"),
            ("proargmodes", "\"char\"[]"),
            ("proallargtypes", "oid[]"),
            ("pronargdefaults", "int2"),
        ],
        "pg_trigger" => &[("tgattr", "int2vector"), ("tgargs", "bytea")],
        "pg_language" => &[
            ("lanowner", "oid"),
            ("lanispl", "bool"),
            ("lanplcallfoid", "oid"),
            ("laninline", "oid"),
            ("lanvalidator", "oid"),
            ("lanacl", "aclitem[]"),
        ],
        "pg_matviews" => &[("hasindexes", "bool")],
        "pg_extension" => &[
            ("extowner", "oid"),
            ("extnamespace", "oid"),
            ("extconfig", "oid[]"),
            ("extcondition", "text[]"),
        ],
        _ => &[],
    }
}

/// `pg_collation`: PostgreSQL's built-in collations, the libc ones the
/// store imported from its host, the ICU ones and the database's own.
pub(crate) fn pg_collation_def() -> TableDef {
    TableDef::new(
        "pg_collation",
        vec![
            Column::new("oid", "oid", false),
            Column::new("collname", "name", false),
            Column::new("collnamespace", "oid", false),
            Column::new("collowner", "oid", false),
            Column::new("collprovider", secantus_pgplan::QUOTED_CHAR, false),
            Column::new("collisdeterministic", "bool", false),
            Column::new("collencoding", "int4", false),
            Column::new("collcollate", "text", false),
            Column::new("collctype", "text", false),
            Column::new("colliculocale", "text", false),
            Column::new("collversion", "text", false),
        ],
    )
}

/// `pg_sequences`: the readable view over `pg_sequence`.
pub(crate) fn pg_sequences_def() -> TableDef {
    TableDef::new(
        "pg_sequences",
        vec![
            Column::new("schemaname", "name", false),
            Column::new("sequencename", "name", false),
            Column::new("sequenceowner", "name", false),
            Column::new("data_type", "regtype", false),
            Column::new("start_value", "int8", false),
            Column::new("min_value", "int8", false),
            Column::new("max_value", "int8", false),
            Column::new("increment_by", "int8", false),
            Column::new("cycle", "bool", false),
            Column::new("cache_size", "int8", false),
            Column::new("last_value", "int8", false),
        ],
    )
}

/// `pg_am`: the access methods.
pub(crate) fn pg_am_def() -> TableDef {
    TableDef::new(
        "pg_am",
        vec![
            Column::new("oid", "oid", false),
            Column::new("amname", "name", false),
            Column::new("amhandler", "regproc", false),
            Column::new("amtype", secantus_pgplan::QUOTED_CHAR, false),
        ],
    )
}

/// `pg_policy`: row-level security policies, as psql's `\d` reads them.
pub(crate) fn pg_policy_def() -> TableDef {
    TableDef::new(
        "pg_policy",
        vec![
            Column::new("oid", "oid", false),
            Column::new("polname", "name", false),
            Column::new("polrelid", "oid", false),
            Column::new("polcmd", secantus_pgplan::QUOTED_CHAR, false),
            Column::new("polpermissive", "bool", false),
            Column::new("polroles", "oid[]", false),
            Column::new("polqual", "pg_node_tree", false),
            Column::new("polwithcheck", "pg_node_tree", false),
        ],
    )
}

/// `pg_depend`: what each object depends on (`PgHandler::pg_depend_rows`).
pub(crate) fn pg_depend_def() -> TableDef {
    TableDef::new(
        "pg_depend",
        vec![
            Column::new("classid", "oid", false),
            Column::new("objid", "oid", false),
            Column::new("objsubid", "int4", false),
            Column::new("refclassid", "oid", false),
            Column::new("refobjid", "oid", false),
            Column::new("refobjsubid", "int4", false),
            Column::new("deptype", secantus_pgplan::QUOTED_CHAR, false),
        ],
    )
}

impl PgHandler {
    /// `(type name, owner oid)` for each type ALTER ... OWNER TO gave one.
    pub(crate) fn type_owner_oids(&self) -> Vec<(String, i64)> {
        let roles = self.roles().unwrap_or_default();
        self.storage
            .find_matching(self.db(), Self::TYPE_OWNER_COLLECTION, &Document::new())
            .unwrap_or_default()
            .iter()
            .filter_map(|b| crate::decode_doc(b).ok())
            .filter_map(|d| {
                let name = d.get_str("_id").ok()?.to_string();
                let owner = d.get_str("owner").ok()?;
                let oid = roles.iter().find(|r| r.name == owner).map_or(10, |r| r.oid);
                Some((name, oid))
            })
            .collect()
    }

    /// `pg_tables`, as `system_views.sql` defines it: `pg_class`'s tables and
    /// partitioned tables, with the names of their schema and tablespace.
    pub(crate) fn pg_tables_rows(&self, def: &TableDef) -> Vec<Document> {
        let read = |table: &str| {
            let def = Self::virtual_table(table);
            let rows = self.virtual_rows(table, &Document::new());
            def.zip(rows)
        };
        let names = |table: &str, column: &str| -> HashMap<i64, String> {
            let Some((def, rows)) = read(table) else {
                return HashMap::new();
            };
            let (Some(oid), Some(name)) = (def.field_of("oid"), def.field_of(column)) else {
                return HashMap::new();
            };
            rows.iter()
                .filter_map(|r| Some((bson_i64(r.get(&oid)?)?, r.get_str(&name).ok()?.to_string())))
                .collect()
        };
        let Some((class, rows)) = read("pg_class") else {
            return Vec::new();
        };
        let schemas = names("pg_namespace", "nspname");
        let spaces = names("pg_tablespace", "spcname");
        let c = |name: &str| class.field_of(name).unwrap_or_default();
        let f = |name: &str| def.field_of(name).unwrap_or_default();
        let (kind, nsp, owner, space) = (
            c("relkind"),
            c("relnamespace"),
            c("relowner"),
            c("reltablespace"),
        );
        let name = |of: &HashMap<i64, String>, v: Option<&Bson>| {
            v.and_then(bson_i64)
                .and_then(|oid| of.get(&oid).cloned())
                .map_or(Bson::Null, Bson::String)
        };
        let copied = [
            ("tablename", "relname"),
            ("hasindexes", "relhasindex"),
            ("hasrules", "relhasrules"),
            ("hastriggers", "relhastriggers"),
            ("rowsecurity", "relrowsecurity"),
        ]
        .map(|(to, from)| (f(to), c(from)));
        rows.iter()
            .filter(|r| matches!(r.get_str(&kind), Ok("r" | "p")))
            .map(|r| {
                let mut d = Document::new();
                d.insert(f("schemaname"), name(&schemas, r.get(&nsp)));
                d.insert(
                    f("tableowner"),
                    secantus_pgplan::regobj::role_name(
                        r.get(&owner).and_then(bson_i64).unwrap_or(10),
                    ),
                );
                d.insert(f("tablespace"), name(&spaces, r.get(&space)));
                for (to, from) in &copied {
                    d.insert(to.clone(), r.get(from).cloned().unwrap_or(Bson::Null));
                }
                d
            })
            .collect()
    }

    /// The owner of each relation's row type, by the type's oid: the
    /// relation's owner, as `pg_class` gives it. `type_owners` is
    /// [`Self::type_owner_oids`], where a standalone composite's is.
    fn row_type_owners(&self, type_owners: &[(String, i64)]) -> HashMap<i64, i64> {
        let roles = self.roles().unwrap_or_default();
        let defs = self.shared_table_defs().unwrap_or_default();
        let tables: HashMap<&str, &TableDef> =
            defs.iter().map(|t| (t.name.as_str(), &**t)).collect();
        let docs = |collection| self.type_catalog_docs(collection).unwrap_or_default();
        let mut out = HashMap::new();
        for d in docs(Self::COMPOSITE_COLLECTION).iter() {
            if let Some(oid) = Self::composite_type_oid(d) {
                let table = |key: &str| tables.get(key).copied();
                out.insert(oid, Self::composite_owner(d, table, &roles, type_owners));
            }
        }
        for d in docs(Self::VIEW_COLLECTION).iter() {
            if let Ok(view) = d.get_str("view").or_else(|_| d.get_str("_id")) {
                let owner = Self::role_oid(&roles, d.get_str("owner").ok());
                out.entry(self.view_type_relid(view)).or_insert(owner);
            }
        }
        out
    }

    /// [`Self::row_type_owners`]' answer for the one type `oid`, found
    /// through the type oid's index and the relation's name rather than by
    /// listing every relation, as PostgreSQL reads one `pg_type` row.
    fn row_type_owner(&self, oid: i64, type_owners: &[(String, i64)]) -> Option<i64> {
        let roles = self.roles().unwrap_or_default();
        let comps = self
            .type_catalog_docs(Self::COMPOSITE_COLLECTION)
            .unwrap_or_default();
        if let Some(d) = self
            .composite_docs_by(&comps, Self::composite_type_oid, oid)
            .last()
        {
            let defs = self.shared_table_defs().unwrap_or_default();
            let table = |key: &str| self.table_def_named(&defs, key).map(|t| &**t);
            return Some(Self::composite_owner(d, table, &roles, type_owners));
        }
        let views = self
            .type_catalog_docs(Self::VIEW_COLLECTION)
            .unwrap_or_default();
        views.iter().find_map(|d| {
            let view = d.get_str("view").or_else(|_| d.get_str("_id")).ok()?;
            (self.view_type_relid(view) == oid)
                .then(|| Self::role_oid(&roles, d.get_str("owner").ok()))
        })
    }

    /// The tables the documents of the grant stores `collections` name.
    fn tables_named_in(&self, collections: &[&'static str]) -> HashSet<String> {
        collections
            .iter()
            .flat_map(|c| {
                // A relation's ACL is kept under its name.
                let field = if *c == Self::RELATION_ACL_COLLECTION {
                    "_id"
                } else {
                    "table"
                };
                self.storage
                    .find_matching(self.db(), c, &Document::new())
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|b| crate::decode_doc(&b).ok())
                    .filter_map(move |d| d.get_str(field).ok().map(str::to_string))
            })
            .collect()
    }

    /// A composite type's oid.
    pub(crate) fn composite_type_oid(d: &Document) -> Option<i64> {
        d.get("oid").and_then(bson_i64)
    }

    /// The oid of the role `owner`, the bootstrap superuser's for none.
    fn role_oid(roles: &[crate::RoleInfo], owner: Option<&str>) -> i64 {
        owner
            .and_then(|o| roles.iter().find(|r| r.name == o))
            .map_or(10, |r| r.oid)
    }

    /// The owner of a composite's document: a relation's row type is the
    /// relation's owner's.
    fn composite_owner<'a>(
        d: &Document,
        table: impl Fn(&str) -> Option<&'a TableDef>,
        roles: &[crate::RoleInfo],
        type_owners: &[(String, i64)],
    ) -> i64 {
        let key = d.get_str("_id").unwrap_or_default();
        if d.get_bool("relation").unwrap_or(false) {
            return Self::role_oid(
                roles,
                table(key).and_then(|t| t.extra.get_str("owner").ok()),
            );
        }
        let bare = secantus_pgplan::schemas::split_type_key(key).1;
        type_owners
            .iter()
            .find(|(n, _)| *n == bare || n == key)
            .map_or(10, |(_, o)| *o)
    }

    /// `pg_depend`'s rows: `initdb`'s (RP-1329), `plpgsql`'s extension
    /// membership among them, then those between relations, as PostgreSQL
    /// records them for user objects (pg_dump reads them to know which
    /// sequence a column owns):
    /// - a sequence OWNED BY a column (`serial`) on that column, `a`; an
    ///   identity column's, `i`;
    /// - a partition on its parent, `a`; an `INHERITS` child on each
    ///   parent, `n`.
    pub(crate) fn pg_depend_rows(&self, def: &TableDef) -> Vec<Document> {
        const PG_CLASS: i64 = 1259;
        let f = |name: &str| def.field_of(name).expect("column");
        let row = |objid: i64, refobjid: i64, refsub: i32, deptype: &str| {
            let mut d = Document::new();
            d.insert(f("classid"), Bson::Int64(PG_CLASS));
            d.insert(f("objid"), Bson::Int64(objid));
            d.insert(f("objsubid"), Bson::Int32(0));
            d.insert(f("refclassid"), Bson::Int64(PG_CLASS));
            d.insert(f("refobjid"), Bson::Int64(refobjid));
            d.insert(f("refobjsubid"), Bson::Int32(refsub));
            d.insert(f("deptype"), deptype);
            d
        };
        let defs = self.shared_table_defs().unwrap_or_default();
        let mut out = self.builtin_catalog_rows("pg_depend", def).to_vec();
        // Sequences owned by a column.
        for s in self.catalog_sequence_docs() {
            let (Ok(seq), Ok(owner)) = (s.get_str("_id"), s.get_str("owned_by")) else {
                continue;
            };
            let Some((table, column)) = owner.rsplit_once('.') else {
                continue;
            };
            let Some(t) = defs.iter().find(|d| d.name == table) else {
                continue;
            };
            let Some(pos) = t.columns.iter().position(|c| c.name == column) else {
                continue;
            };
            let identity = t.columns[pos].identity.is_some();
            if let Some(to) = self.relation_oid(&t.name) {
                out.push(row(
                    self.sequence_relid(seq),
                    to,
                    pos as i32 + 1,
                    if identity { "i" } else { "a" },
                ));
            }
        }
        // Column defaults: each on its column (`a`; a generated column's
        // expression `i`, and on the columns it reads, `n`); a `nextval`
        // default on its sequence and a cast to a user type on the type, `n`.
        for t in defs.iter() {
            let Some(rel) = self.relation_oid(&t.name) else {
                continue;
            };
            for (i, c) in t.columns.iter().enumerate() {
                let attnum = i32::from(t.attnum(i));
                let generated = c.extra.get_str("generated").ok();
                let expr = match generated {
                    Some(g) => g.to_string(),
                    None => match Self::default_expression(c) {
                        Bson::String(e) => e,
                        _ => continue,
                    },
                };
                let ad = Self::attrdef_oid(&t.name, attnum as usize);
                let mut push = |refclass: i64, refobj: i64, refsub: i32, deptype: &str| {
                    let mut d = row(ad, refobj, refsub, deptype);
                    d.insert(f("classid"), Bson::Int64(2604));
                    d.insert(f("refclassid"), Bson::Int64(refclass));
                    out.push(d);
                };
                push(
                    PG_CLASS,
                    rel,
                    attnum,
                    if generated.is_some() { "i" } else { "a" },
                );
                let Ok(scan) = pg_query::scan(&expr) else {
                    continue;
                };
                let toks = scan.tokens;
                let text = |k: usize| &expr[toks[k].start as usize..toks[k].end as usize];
                for k in 0..toks.len() {
                    let ident = toks[k].token == pg_query::protobuf::Token::Ident as i32;
                    if generated.is_some() && ident && (k == 0 || text(k - 1) != "::") {
                        if let Some(p) = t.columns.iter().position(|col| col.name == text(k)) {
                            push(PG_CLASS, rel, p as i32 + 1, "n");
                        }
                    }
                    if toks[k].token == pg_query::protobuf::Token::Sconst as i32
                        && k + 2 < toks.len()
                        && text(k + 1) == "::"
                        && text(k + 2).eq_ignore_ascii_case("regclass")
                    {
                        let lit = text(k);
                        let name = lit[1..lit.len() - 1].to_string();
                        // `'public.s'::regclass` is `public`'s `s`.
                        let name = name
                            .strip_prefix("public.")
                            .map_or(name.clone(), str::to_string);
                        if self
                            .catalog_sequence_docs()
                            .iter()
                            .any(|s| s.get_str("_id") == Ok(name.as_str()))
                        {
                            push(PG_CLASS, self.sequence_relid(&name), 0, "n");
                        }
                    }
                    if ident && k > 0 && text(k - 1) == "::" {
                        if let Some(o) = self.type_oid_by_name(text(k)).filter(|o| *o >= 16384) {
                            push(1247, o, 0, "n");
                        }
                    }
                }
            }
        }
        // Partitions and inheritance children.
        for t in defs.iter() {
            let Some(child) = self.relation_oid(&t.name) else {
                continue;
            };
            if let Some(parent) = crate::partition::parent_of(t).and_then(|p| self.relation_oid(p))
            {
                out.push(row(child, parent, 0, "a"));
            }
            for p in Self::inherited_parents(t) {
                if let Some(parent) = self.relation_oid(&p) {
                    out.push(row(child, parent, 0, "n"));
                }
            }
        }
        // A TOAST table on its table, `i`, as `create_toast_table` records
        // it (RP-1140); its index's rows on its columns are derived from
        // `pg_index` with every other index's (`object_depend_rows`).
        for t in defs.iter() {
            let (Some(toast), Some(table)) = (Self::toast_relid(t), self.relation_oid(&t.name))
            else {
                continue;
            };
            out.push(row(toast, table, 0, "i"));
        }
        // Every other kind of object's.
        out.extend(self.object_depend_rows(def));
        out
    }
}

/// `pg_publication_namespace` (PostgreSQL 15's `FOR TABLES IN SCHEMA`):
/// empty, as no publication here names a schema.
pub(crate) fn pg_publication_namespace_def() -> TableDef {
    TableDef::new(
        "pg_publication_namespace",
        vec![
            Column::new("oid", "oid", false),
            Column::new("pnpubid", "oid", false),
            Column::new("pnnspid", "oid", false),
        ],
    )
}

/// `pg_sequence`: each sequence's parameters, keyed by its relation oid.
pub(crate) fn pg_sequence_def() -> TableDef {
    TableDef::new(
        "pg_sequence",
        vec![
            Column::new("seqrelid", "oid", false),
            Column::new("seqtypid", "oid", false),
            Column::new("seqstart", "int8", false),
            Column::new("seqincrement", "int8", false),
            Column::new("seqmax", "int8", false),
            Column::new("seqmin", "int8", false),
            Column::new("seqcache", "int8", false),
            Column::new("seqcycle", "bool", false),
        ],
    )
}

/// The description `COMMENT ON EXTENSION` gives each extension this server
/// installs, as PostgreSQL's control files do.
pub(crate) fn extension_description(name: &str) -> Option<&'static str> {
    Some(match name {
        "plpgsql" => "PL/pgSQL procedural language",
        "hstore" => "data type for storing sets of (key, value) pairs",
        "vector" => "vector data type and ivfflat and hnsw access methods",
        "pg_trgm" => "text similarity measurement and index searching based on trigrams",
        "pgcrypto" => "cryptographic functions",
        "btree_gist" => "support for indexing common datatypes in GiST",
        "btree_gin" => "support for indexing common datatypes in GIN",
        "uuid-ossp" => "generate universally unique identifiers (UUIDs)",
        "citext" => "data type for case-insensitive character strings",
        "postgis" => "PostGIS geometry and geography spatial types and functions",
        "cube" => "data type for multidimensional cubes",
        "earthdistance" => "calculate great-circle distances on the surface of the Earth",
        "tablefunc" => "functions that manipulate whole tables, including crosstab",
        "unaccent" => "text search dictionary that removes accents",
        "fuzzystrmatch" => "determine similarities and distance between strings",
        _ => return None,
    })
}

/// `pg_description`: the comments `obj_description` / `col_description`
/// read, as a relation (psql joins it).
pub(crate) fn pg_description_def() -> TableDef {
    TableDef::new(
        "pg_description",
        vec![
            Column::new("objoid", "oid", false),
            Column::new("classoid", "oid", false),
            Column::new("objsubid", "int4", false),
            Column::new("description", "text", false),
        ],
    )
}

/// `pg_opclass`, as PostgreSQL 15.19 declares it.
pub(crate) fn pg_opclass_def() -> TableDef {
    TableDef::new(
        "pg_opclass",
        vec![
            Column::new("oid", "oid", false),
            Column::new("opcmethod", "oid", false),
            Column::new("opcname", "name", false),
            Column::new("opcnamespace", "oid", false),
            Column::new("opcowner", "oid", false),
            Column::new("opcfamily", "oid", false),
            Column::new("opcintype", "oid", false),
            Column::new("opcdefault", "bool", false),
            Column::new("opckeytype", "oid", false),
        ],
    )
}

/// The oid of a type's default operator class for an access method
/// (`GetDefaultOpClass`); 0 when it has none.
fn default_class(classes: &[secantus_pgplan::misc_alter::OpClass], am: i64, ty: &str) -> i64 {
    let base = secantus_pgplan::domains::domain_base(ty);
    let ty = base.as_deref().unwrap_or(ty);
    let oid = secantus_pgplan::pgtypes::oid_of_name(ty).unwrap_or(0);
    let of = |oid: i64| {
        classes
            .iter()
            .find(|c| c.default && c.method == am && c.intype == oid)
            .map(|c| c.oid)
    };
    let builtin = || match crate::catalog_reads::default_opclass(oid, am) {
        0 => None,
        class => Some(class),
    };
    // `anyarray`, `anyrange`, `anymultirange`, and for a user's type
    // `anyenum`.
    let polymorphic = || {
        of(if ty.ends_with("[]") {
            2277
        } else if secantus_pgplan::range::is_range_type(ty) {
            3831
        } else if secantus_pgplan::range::is_multirange_type(ty) {
            4537
        } else if builtin_type_facts(oid).is_none() {
            3500
        } else {
            return None;
        })
    };
    of(oid).or_else(builtin).or_else(polymorphic).unwrap_or(0)
}

/// A built-in type's `(typelem, typcollation)` as PostgreSQL 15.19's
/// `pg_type` holds them (`pg15_catalog_rows.txt`).
fn builtin_type_facts(type_oid: i64) -> Option<(i64, i64)> {
    static MAP: std::sync::OnceLock<std::collections::HashMap<i64, (i64, i64)>> =
        std::sync::OnceLock::new();
    MAP.get_or_init(|| {
        crate::system_catalogs::dumped("pg_type")
            .lines()
            .filter_map(|l| {
                let c: Vec<&str> = l.split('\t').collect();
                Some((
                    c.first()?.parse().ok()?,
                    (c.get(13)?.parse().ok()?, c.get(28)?.parse().ok()?),
                ))
            })
            .collect()
    })
    .get(&type_oid)
    .copied()
}

/// A type's collation (`typcollation`): a built-in's as 15.19 records it,
/// a user domain's or its array type's from `domains`, none (0) for the
/// rest.
fn type_collation(type_oid: i64, domains: &HashMap<i64, i64>) -> i64 {
    if let Some((_, coll)) = builtin_type_facts(type_oid) {
        return coll;
    }
    match type_oid {
        25 | 1042 | 1043 => DEFAULT_COLLATION,
        19 => C_COLLATION,
        _ => domains.get(&type_oid).copied().unwrap_or(0),
    }
}

/// The collation `DefineDomain` gives each user domain, and the array type
/// it makes beside it, by oid: the one its COLLATE clause named (RP-782),
/// else its base type's `typcollation` (the domain over a domain its base
/// domain's, a domain over an array its element's).
fn domain_collations(domains: &[secantus_pgplan::domains::Domain]) -> HashMap<i64, i64> {
    fn of(base: &str, domains: &[secantus_pgplan::domains::Domain], depth: u8) -> i64 {
        // Bounded: a catalog cannot hold a cycle, but a bad one must not hang.
        if depth > 32 {
            return 0;
        }
        // An array type's collation is its element's (`_text` 100, `_name` 950).
        if let Some(element) = base.trim().strip_suffix("[]") {
            return of(element, domains, depth + 1);
        }
        if let Some(d) = domains.iter().find(|d| d.name == base) {
            return own(d, domains, depth + 1);
        }
        secantus_pgplan::pgtypes::oid_of_name(base)
            .map_or(0, |oid| type_collation(oid, &HashMap::new()))
    }
    // A domain's COLLATE clause, else its base's collation.
    fn own(
        d: &secantus_pgplan::domains::Domain,
        domains: &[secantus_pgplan::domains::Domain],
        depth: u8,
    ) -> i64 {
        match &d.collation {
            Some(name) => secantus_pgplan::regobj::collation_names()
                .into_iter()
                .find(|(n, _)| n == name)
                .map_or(0, |(_, o)| o),
            None => of(&d.base, domains, depth),
        }
    }
    let mut out = HashMap::new();
    for d in domains {
        let coll = own(d, domains, 0);
        out.insert(d.oid, coll);
        out.insert(d.oid + secantus_pgplan::USER_TYPE_ARRAY_OID_OFFSET, coll);
    }
    out
}

impl PgHandler {
    pub(crate) fn pg_collation_rows(&self, def: &TableDef) -> Vec<Document> {
        let f = |name: &str| def.field_of(name).expect("column");
        [
            (
                DEFAULT_COLLATION,
                "default",
                "d",
                Bson::Null,
                Bson::Null,
                -1,
            ),
            (C_COLLATION, "C", "c", "C".into(), "C".into(), -1),
            (951, "POSIX", "c", "POSIX".into(), "POSIX".into(), -1),
            (
                secantus_pgplan::collation::UCS_BASIC_OID,
                "ucs_basic",
                "c",
                "C".into(),
                "C".into(),
                6,
            ),
        ]
        .into_iter()
        .map(|(oid, name, provider, collate, ctype, encoding)| {
            let mut d = Document::new();
            d.insert(f("oid"), Bson::Int64(oid));
            d.insert(f("collname"), name);
            d.insert(f("collnamespace"), Bson::Int64(11));
            d.insert(f("collowner"), Bson::Int64(10));
            d.insert(f("collprovider"), provider);
            d.insert(f("collisdeterministic"), true);
            d.insert(f("collencoding"), Bson::Int32(encoding));
            d.insert(f("collcollate"), collate);
            d.insert(f("collctype"), ctype);
            d.insert(f("colliculocale"), Bson::Null);
            d.insert(f("collversion"), Bson::Null);
            d
        })
        .chain(
            secantus_pgplan::collation::system_libc_collations()
                .into_iter()
                .map(|c| {
                    let mut d = Document::new();
                    d.insert(f("oid"), Bson::Int64(c.oid));
                    d.insert(f("collname"), c.name);
                    d.insert(f("collnamespace"), Bson::Int64(11));
                    d.insert(f("collowner"), Bson::Int64(10));
                    d.insert(f("collprovider"), "c");
                    d.insert(f("collisdeterministic"), true);
                    d.insert(f("collencoding"), Bson::Int32(c.encoding));
                    d.insert(f("collcollate"), c.locale.clone());
                    d.insert(f("collctype"), c.locale);
                    d.insert(f("colliculocale"), Bson::Null);
                    d.insert(f("collversion"), c.version.map_or(Bson::Null, Bson::String));
                    d
                }),
        )
        .collect()
    }

    pub(crate) fn pg_policy_rows(&self, def: &TableDef) -> Vec<Document> {
        let f = |name: &str| def.field_of(name).expect("column");
        let render = |table: &str, v: Option<&str>| -> Bson {
            match v {
                None => Bson::Null,
                Some(e) => Bson::String(
                    self.lookup(table)
                        .and_then(|t| secantus_pgplan::ruleutils::expr_def(e, &t))
                        .or_else(|| secantus_pgplan::generation_expression(e))
                        .unwrap_or_else(|| e.to_string()),
                ),
            }
        };
        let roles = self.roles().unwrap_or_default();
        self.policy_docs()
            .into_iter()
            .enumerate()
            .map(|(i, p)| {
                let table = p.get_str("table").unwrap_or_default();
                let mut d = Document::new();
                d.insert(f("oid"), Bson::Int64(0x3000_0000 + i as i64));
                d.insert(f("polname"), p.get_str("name").unwrap_or_default());
                d.insert(
                    f("polrelid"),
                    Bson::Int64(self.relation_oid(table).unwrap_or(0)),
                );
                d.insert(
                    f("polcmd"),
                    match p.get_str("command").unwrap_or("ALL") {
                        "SELECT" => "r",
                        "INSERT" => "a",
                        "UPDATE" => "w",
                        "DELETE" => "d",
                        _ => "*",
                    },
                );
                d.insert(f("polpermissive"), p.get_bool("permissive").unwrap_or(true));
                // PUBLIC is role 0.
                let polroles: Vec<Bson> = p
                    .get_array("roles")
                    .map(|a| {
                        a.iter()
                            .map(|r| {
                                let r = r.as_str().unwrap_or_default();
                                Bson::Int64(if r.eq_ignore_ascii_case("public") {
                                    0
                                } else {
                                    roles.iter().find(|x| x.name == r).map_or(0, |x| x.oid)
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_else(|_| vec![Bson::Int64(0)]);
                d.insert(f("polroles"), polroles);
                d.insert(f("polqual"), render(table, p.get_str("using").ok()));
                d.insert(f("polwithcheck"), render(table, p.get_str("check").ok()));
                d
            })
            .collect()
    }

    pub(crate) fn pg_sequence_rows(&self, def: &TableDef) -> Vec<Document> {
        let f = |name: &str| def.field_of(name).expect("column");
        self.catalog_sequence_docs()
            .iter()
            .map(|s| {
                let int = |k: &str, dflt: i64| {
                    s.get_i64(k)
                        .or_else(|_| s.get_i32(k).map(i64::from))
                        .unwrap_or(dflt)
                };
                let name = s.get_str("_id").unwrap_or_default();
                let max = int("max_value", i64::MAX);
                // The sequence's `AS` type; one stored before it was
                // recorded is typed by its bound, as a serial's was.
                let typ = match s.get_str("data_type") {
                    Ok("int2") => 21,
                    Ok("int4") => 23,
                    Ok(_) => 20,
                    Err(_) => {
                        if max == i64::from(i32::MAX) {
                            23
                        } else if max == i64::from(i16::MAX) {
                            21
                        } else {
                            20
                        }
                    }
                };
                let mut d = Document::new();
                d.insert(f("seqrelid"), Bson::Int64(self.sequence_relid(name)));
                d.insert(f("seqtypid"), Bson::Int64(typ));
                d.insert(f("seqstart"), Bson::Int64(int("start", 1)));
                d.insert(f("seqincrement"), Bson::Int64(int("increment", 1)));
                d.insert(f("seqmax"), Bson::Int64(max));
                d.insert(f("seqmin"), Bson::Int64(int("min_value", 1)));
                d.insert(f("seqcache"), Bson::Int64(int("cache", 1)));
                d.insert(f("seqcycle"), s.get_bool("cycle").unwrap_or(false));
                d
            })
            .collect()
    }

    /// `pg_sequences`' rows: each sequence's options, and its `last_value`
    /// only once `nextval` has handed one out (NULL before, as on 15.19).
    pub(crate) fn pg_sequences_rows(&self, def: &TableDef) -> Vec<Document> {
        let f = |name: &str| def.field_of(name).expect("column");
        self.catalog_sequence_docs()
            .iter()
            .map(|s| {
                let int = |k: &str, dflt: i64| {
                    s.get_i64(k)
                        .or_else(|_| s.get_i32(k).map(i64::from))
                        .unwrap_or(dflt)
                };
                let name = s.get_str("_id").unwrap_or_default();
                let (schema, bare) = secantus_pgplan::schemas::split_key(name);
                let typ = match s.get_str("data_type") {
                    Ok("int2") => 21,
                    Ok("int4") => 23,
                    _ => 20,
                };
                let mut d = Document::new();
                d.insert(f("schemaname"), schema.as_str());
                d.insert(f("sequencename"), bare.as_str());
                d.insert(
                    f("sequenceowner"),
                    s.get_str("owner")
                        .map(str::to_string)
                        .unwrap_or_else(|_| secantus_pgplan::regobj::role_name(10)),
                );
                d.insert(f("data_type"), secantus_pgplan::regtype_value(typ));
                d.insert(f("start_value"), Bson::Int64(int("start", 1)));
                d.insert(f("min_value"), Bson::Int64(int("min_value", 1)));
                d.insert(f("max_value"), Bson::Int64(int("max_value", i64::MAX)));
                d.insert(f("increment_by"), Bson::Int64(int("increment", 1)));
                d.insert(f("cycle"), s.get_bool("cycle").unwrap_or(false));
                d.insert(f("cache_size"), Bson::Int64(int("cache", 1)));
                d.insert(
                    f("last_value"),
                    if s.get_bool("is_called").unwrap_or(false) {
                        Bson::Int64(int("last_value", 1))
                    } else {
                        Bson::Null
                    },
                );
                d
            })
            .collect()
    }

    /// Every function's `(oid, pg_get_function_arguments,
    /// pg_get_function_result)` text.
    pub(crate) fn function_sigs(&self) -> Vec<(i64, String, String, String)> {
        self.type_catalog_docs(Self::FUNCTION_COLLECTION)
            .unwrap_or_default()
            .iter()
            .map(|d| {
                let strings = |key: &str| -> Vec<String> {
                    d.get_array(key)
                        .map(|a| {
                            a.iter()
                                .map(|v| v.as_str().unwrap_or_default().to_string())
                                .collect()
                        })
                        .unwrap_or_default()
                };
                let names = strings("params");
                let types = strings("param_types");
                let defaults: Vec<Option<String>> = d
                    .get_array("param_defaults")
                    .map(|a| a.iter().map(|v| v.as_str().map(str::to_string)).collect())
                    .unwrap_or_default();
                let variadic = d.get_bool("variadic").unwrap_or(false);
                let n = types.len();
                // Every declared parameter with its mode, when the document
                // records them: ruleutils' `print_function_arguments` walks
                // `proargmodes`, printing OUT and INOUT ones with their mode
                // and, for a PROCEDURE, an IN one as `IN ` too (so the text
                // cannot be read as DROP PROCEDURE's argument list, where a
                // bare parameter could be OUT). TABLE ones belong to the
                // result, not here. Without modes every parameter is an input.
                let all_names = strings("all_params");
                let all_types = strings("all_param_types");
                let modes = strings("param_modes");
                let is_procedure = d.get_bool("is_procedure").unwrap_or(false);
                let declared: Vec<(String, String, &str)> =
                    if !modes.is_empty() && modes.len() == all_types.len() {
                        modes
                            .iter()
                            .enumerate()
                            .map(|(i, m)| {
                                let name = all_names.get(i).cloned().unwrap_or_default();
                                (name, all_types[i].clone(), m.as_str())
                            })
                            .collect()
                    } else {
                        types
                            .iter()
                            .enumerate()
                            .map(|(i, t)| {
                                let name = names.get(i).cloned().unwrap_or_default();
                                let mode = if variadic && i + 1 == n { "v" } else { "i" };
                                (name, t.clone(), mode)
                            })
                            .collect()
                    };
                // `(with DEFAULTs, without)`: `pg_get_function_arguments`
                // prints a parameter's default as ruleutils does -- a string
                // literal typed, `'x'::text` -- and the identity form omits it.
                // Defaults are by INPUT parameter, as `proargdefaults` is.
                let mut input = 0usize;
                let pairs: Vec<(String, String)> = declared
                    .iter()
                    .filter_map(|(name, t, mode)| {
                        let (prefix, is_input) = match *mode {
                            "o" => ("OUT ", false),
                            "b" => ("INOUT ", true),
                            "v" => ("VARIADIC ", true),
                            "t" => return None,
                            _ if is_procedure => ("IN ", true),
                            _ => ("", true),
                        };
                        let i = input;
                        if is_input {
                            input += 1;
                        }
                        Some((i, is_input, name.as_str(), t, prefix))
                    })
                    .map(|(i, is_input, name, t, prefix)| {
                        let ty = self.display_type_name(t);
                        let bare = if name.is_empty() {
                            format!("{prefix}{ty}")
                        } else {
                            format!(
                                "{prefix}{} {ty}",
                                secantus_pgplan::scalar::quote_identifier(name)
                            )
                        };
                        let default = defaults
                            .get(i)
                            .filter(|_| is_input)
                            .cloned()
                            .flatten()
                            .map_or_else(String::new, |sql| {
                                format!(" DEFAULT {}", default_text(sql, &ty))
                            });
                        (format!("{bare}{default}"), bare)
                    })
                    .collect();
                let args: Vec<String> = pairs.iter().map(|(a, _)| a.clone()).collect();
                let identity: Vec<String> = pairs.iter().map(|(_, b)| b.clone()).collect();
                let ret = d.get_str("return_tag").unwrap_or("void");
                // A procedure has no result type: the empty text reads as
                // `pg_get_function_result`'s NULL.
                let result = if is_procedure {
                    String::new()
                } else if d.get_bool("returns_trigger").unwrap_or(false) {
                    "trigger".to_string()
                } else if d.get_bool("is_table").unwrap_or(false) {
                    let cols: Vec<String> = d
                        .get_array("table_columns")
                        .map(|a| {
                            a.iter()
                                .filter_map(|c| {
                                    let c = c.as_document()?;
                                    Some(format!(
                                        "{} {}",
                                        secantus_pgplan::scalar::quote_identifier(
                                            c.get_str("name").ok()?
                                        ),
                                        self.display_type_name(c.get_str("type_tag").ok()?)
                                    ))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    format!("TABLE({})", cols.join(", "))
                } else if d.get_bool("returns_set").unwrap_or(false) {
                    format!("SETOF {}", self.display_type_name(ret))
                } else {
                    self.display_type_name(ret)
                };
                let oid = self.function_oid(d.get_str("_id").unwrap_or_default());
                (oid, args.join(", "), identity.join(", "), result)
            })
            .collect()
    }

    /// Each function's parameter defaults as `pg_get_function_arg_default`
    /// prints them, by input parameter.
    pub(crate) fn function_arg_defaults(&self) -> Vec<(i64, Vec<Option<String>>)> {
        self.type_catalog_docs(Self::FUNCTION_COLLECTION)
            .unwrap_or_default()
            .iter()
            .map(|d| {
                let types: Vec<String> = d
                    .get_array("param_types")
                    .map(|a| {
                        a.iter()
                            .map(|v| v.as_str().unwrap_or_default().to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                let defaults: Vec<Option<String>> = d
                    .get_array("param_defaults")
                    .map(|a| a.iter().map(|v| v.as_str().map(str::to_string)).collect())
                    .unwrap_or_default();
                let texts = types
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        let ty = self.display_type_name(t);
                        defaults
                            .get(i)
                            .cloned()
                            .flatten()
                            .map(|sql| default_text(sql, &ty))
                    })
                    .collect();
                let oid = self.function_oid(d.get_str("_id").unwrap_or_default());
                (oid, texts)
            })
            .collect()
    }

    pub(crate) fn pg_description_rows(&self, def: &TableDef) -> Vec<Document> {
        let f = |name: &str| def.field_of(name).expect("column");
        let extensions = self.extension_oids();
        let relations: Vec<i64> = self.relations().into_iter().map(|(_, o, _)| o).collect();
        let functions: Vec<i64> = self
            .function_sigs()
            .into_iter()
            .map(|(o, _, _, _)| o)
            .collect();
        let constraints: Vec<i64> = self
            .constraint_comments()
            .into_iter()
            .map(|(o, _)| o)
            .collect();
        let ts_configs: Vec<i64> = self
            .ts_config_comments()
            .into_iter()
            .map(|(o, _)| o)
            .collect();
        let ts_dicts: Vec<i64> = self
            .ts_dict_comments()
            .into_iter()
            .map(|(o, _)| o)
            .collect();
        let conversions: Vec<i64> = self
            .conversion_comments()
            .into_iter()
            .map(|(o, _)| o)
            .collect();
        // Operator classes and families, subscriptions and transforms.
        let rp169: Vec<(i64, i64, String)> = self
            .opclass_comments()
            .into_iter()
            .chain(
                self.subscription_comments()
                    .into_iter()
                    .map(|(o, c)| (crate::subscriptions::PG_SUBSCRIPTION, o, c)),
            )
            .chain(
                self.transform_comments()
                    .into_iter()
                    .map(|(o, c)| (crate::transforms::PG_TRANSFORM, o, c)),
            )
            .collect();
        // A failed read is the statement's error (`virtual_rows_checked`),
        // never rows that silently lack its comments.
        let builtin_relations = self.commented_builtin_relations();
        let comments = self.object_comments().unwrap_or_else(|e| {
            crate::note_catalog_fill_error(e);
            Vec::new()
        });
        comments
            .into_iter()
            .map(|(oid, subid, text)| {
                // The catalog the object lives in, as `pg_description` keys it.
                let classoid =
                    if let Some(c) = crate::system_catalogs::initdb_description_class(oid) {
                        c
                    } else if ts_configs.contains(&oid) {
                        crate::ts_configs::PG_TS_CONFIG
                    } else if ts_dicts.contains(&oid) {
                        crate::ts_dicts::PG_TS_DICT
                    } else if conversions.contains(&oid) {
                        2607 // pg_conversion
                    } else if let Some((c, _, _)) = rp169.iter().find(|(_, o, _)| *o == oid) {
                        *c
                    } else if constraints.contains(&oid) {
                        2606
                    } else if extensions.contains(&oid) {
                        3079
                    } else if relations.contains(&oid) || builtin_relations.contains(&oid) {
                        1259
                    } else if functions.contains(&oid)
                        || crate::catalog_facts::builtin().procs.contains_key(&oid)
                    {
                        1255
                    } else {
                        1247
                    };
                let mut d = Document::new();
                d.insert(f("objoid"), Bson::Int64(oid));
                d.insert(f("classoid"), Bson::Int64(classoid));
                d.insert(f("objsubid"), Bson::Int32(subid));
                d.insert(f("description"), text);
                d
            })
            .chain(self.schema_comments().into_iter().map(|(oid, text)| {
                let mut d = Document::new();
                d.insert(f("objoid"), Bson::Int64(oid));
                d.insert(f("classoid"), Bson::Int64(2615));
                d.insert(f("objsubid"), Bson::Int32(0));
                d.insert(f("description"), text);
                d
            }))
            .collect()
    }

    /// `(namespace oid, comment)` for each schema with one: `initdb`'s on
    /// `public` until a COMMENT replaces or removes it, then COMMENT ON
    /// SCHEMA's.
    fn schema_comments(&self) -> Vec<(i64, String)> {
        let namespaces = self.namespaces();
        let stored: Vec<Document> = self
            .storage
            .find_matching(
                self.db(),
                Self::COMMENT_COLLECTION,
                &bson::doc! {"kind": "schema"},
            )
            .unwrap_or_default()
            .iter()
            .filter_map(|b| crate::decode_doc(b).ok())
            .collect();
        let mut out = Vec::new();
        if !stored.iter().any(|d| d.get_str("name") == Ok("public")) {
            out.push((
                Self::PUBLIC_NAMESPACE_OID,
                "standard public schema".to_string(),
            ));
        }
        for d in &stored {
            let (Ok(name), Ok(text)) = (d.get_str("name"), d.get_str("comment")) else {
                continue;
            };
            if let Some((_, oid)) = namespaces.iter().find(|(n, _)| n == name) {
                out.push((*oid, text.to_string()));
            }
        }
        out
    }

    /// Every function's `(oid, pg_get_functiondef text)`, laid out as
    /// ruleutils lays it out.
    pub(crate) fn function_defs(&self) -> Vec<(i64, String)> {
        let sigs = self.function_sigs();
        self.type_catalog_docs(Self::FUNCTION_COLLECTION)
            .unwrap_or_default()
            .iter()
            .filter_map(|d| {
                let oid = self.function_oid(d.get_str("_id").unwrap_or_default());
                let (_, args, _, result) = sigs.iter().find(|(o, ..)| *o == oid)?;
                // ruleutils' `pg_get_functiondef`: a procedure prints as
                // PROCEDURE, with no RETURNS line, its body quoted
                // `$procedure$`.
                let is_procedure = d.get_bool("is_procedure").unwrap_or(false);
                let (kind, tag) = if is_procedure {
                    ("PROCEDURE", "$procedure$")
                } else {
                    ("FUNCTION", "$function$")
                };
                let mut text = format!(
                    "CREATE OR REPLACE {kind} {}({args})\n",
                    secantus_pgplan::schemas::dotted(
                        d.get_str("schema").unwrap_or("public"),
                        d.get_str("name").unwrap_or_default(),
                    ),
                );
                if !is_procedure {
                    text.push_str(&format!(" RETURNS {result}\n"));
                }
                text.push_str(&format!(
                    " LANGUAGE {}\n",
                    d.get_str("language").unwrap_or("sql")
                ));
                match d.get_str("volatility").unwrap_or("volatile") {
                    "immutable" => text.push_str(" IMMUTABLE\n"),
                    "stable" => text.push_str(" STABLE\n"),
                    _ => {}
                }
                if d.get_bool("strict").unwrap_or(false) {
                    text.push_str(" STRICT\n");
                }
                text.push_str(&format!(
                    "AS {tag}{}{tag}\n",
                    d.get_str("body").unwrap_or_default()
                ));
                Some((oid, text))
            })
            .collect()
    }

    /// `pg_opclass`: PostgreSQL 15.19's operator classes, as dumped, then
    /// the database's.
    pub(crate) fn pg_opclass_rows(&self, def: &TableDef) -> Vec<Document> {
        let mut rows = self.static_rows("pg_opclass", def);
        rows.extend(self.user_opclass_rows("pg_opclass", def));
        rows
    }

    pub(crate) fn pg_am_rows(&self, def: &TableDef) -> Vec<Document> {
        let f = |name: &str| def.field_of(name).expect("column");
        [
            (2, "heap", "heap_tableam_handler", "t"),
            (403, "btree", "bthandler", "i"),
            (405, "hash", "hashhandler", "i"),
            (783, "gist", "gisthandler", "i"),
            (2742, "gin", "ginhandler", "i"),
            (4000, "spgist", "spghandler", "i"),
            (3580, "brin", "brinhandler", "i"),
        ]
        .into_iter()
        .map(|(oid, name, handler, kind)| {
            let mut d = Document::new();
            d.insert(f("oid"), Bson::Int64(oid));
            d.insert(f("amname"), name);
            d.insert(f("amhandler"), self.regproc_bson(handler));
            d.insert(f("amtype"), kind);
            d
        })
        .chain(self.user_access_method_rows(def))
        .collect()
    }

    /// Each index's access method, by its oid (`pg_class.relam`, RP-285);
    /// empty for any catalog but `pg_class`.
    fn index_methods(&self, name: &str) -> HashMap<i64, i64> {
        if name != "pg_class" {
            return HashMap::new();
        }
        // Each table's indexes listed once, not once per index.
        let mut listed: HashMap<String, Vec<Document>> = HashMap::new();
        self.index_relations()
            .into_iter()
            .filter_map(|ix| {
                let stored = listed
                    .entry(ix.table.name.clone())
                    .or_insert_with(|| {
                        self.storage
                            .list_indexes(self.db(), &ix.table.name)
                            .unwrap_or_default()
                    })
                    .iter()
                    .find(|d| d.get_str("name") == Ok(ix.name.as_str()))?;
                let method = stored.get_str("sqlMethod").ok().or_else(|| {
                    stored
                        .get_document("options")
                        .ok()
                        .and_then(|o| o.get_str("sqlMethod").ok())
                });
                Some((
                    ix.oid,
                    secantus_pgplan::misc_alter::method_oid(method.unwrap_or("btree"))?,
                ))
            })
            .collect()
    }

    /// The tables `relids` name, with each one's direct parents (which
    /// `attinhcount` / `attislocal` look up by name), as `(oid, def)` in
    /// `defs`' order -- the entries the every-table list would hold for
    /// them. `None` when a catalog cannot be read.
    fn tables_of_relids<'a>(
        &self,
        defs: &'a TableDefs,
        relids: &[i64],
    ) -> Option<Vec<(i64, &'a TableDef)>> {
        let mut names: Vec<String> = Vec::new();
        for oid in relids.iter().filter(|o| **o != 0) {
            names.extend(self.relation_names_of_oid(*oid)?.0);
        }
        // The definitions `names` holds, in `defs`' order: found through
        // the version's index of their names, as PostgreSQL reads each
        // relation's `pg_class` row by oid, rather than by a walk over every
        // table (RP-1073).
        let index = self.table_names_index(defs);
        let named = |names: &[String]| -> Vec<&'a Arc<TableDef>> {
            if let Some(index) = &index {
                let mut at: Vec<usize> = names.iter().filter_map(|n| index.position(n)).collect();
                at.sort_unstable();
                at.dedup();
                at.into_iter().map(|i| &defs[i]).collect()
            } else {
                defs.iter().filter(|t| names.contains(&t.name)).collect()
            }
        };
        let parents: Vec<String> = named(&names)
            .into_iter()
            .flat_map(|t| {
                let mut p = Self::inherited_parents(t);
                p.extend(crate::partition::parent_of(t).map(str::to_string));
                p
            })
            .collect();
        names.extend(parents);
        Some(
            named(&names)
                .into_iter()
                .filter_map(|t| Some((self.relation_oid(&t.name)?, &**t)))
                .collect(),
        )
    }

    /// Fill the extra columns of `name`'s rows with PostgreSQL's values.
    pub(crate) fn fill_catalog_columns(&self, name: &str, def: &TableDef, rows: &mut [Document]) {
        let extra = extra_columns(name);
        if extra.is_empty() || rows.is_empty() {
            return;
        }
        // Each column's field, named once: a row asks for several per column.
        let fields: HashMap<&str, String> = def
            .columns
            .iter()
            .rev()
            .map(|c| (c.name.as_str(), c.field()))
            .collect();
        let get = |d: &Document, c: &str| fields.get(c).and_then(|f| d.get(f).cloned());
        let int = |v: Option<Bson>| match v {
            Some(Bson::Int32(i)) => i64::from(i),
            Some(Bson::Int64(i)) => i,
            _ => 0,
        };
        let text = |v: Option<Bson>| match v {
            Some(Bson::String(s)) => s,
            _ => String::new(),
        };
        // Per table: (oid, def), for the columns that depend on it.
        let defs = match name {
            "pg_class" | "pg_attribute" => self.shared_table_defs().unwrap_or_default(),
            _ => Arc::default(),
        };
        // Every oid from one map: a lookup per table re-fetched the catalog
        // documents for each (RP-911).
        // `pg_attribute`'s rows of a few relations need those tables and
        // their parents alone, found by oid through the relation index, as
        // PostgreSQL reads `pg_class` by oid for each (RP-911).
        let few = (name == "pg_attribute" && !defs.is_empty())
            .then(|| {
                let mut relids: Vec<i64> = rows.iter().map(|r| int(get(r, "attrelid"))).collect();
                relids.sort_unstable();
                relids.dedup();
                (relids.len() <= 8).then_some(relids)
            })
            .flatten()
            .and_then(|relids| self.tables_of_relids(&defs, &relids));
        let tables: Vec<(i64, &TableDef)> = match few {
            Some(tables) => tables,
            None => {
                let oids = if defs.is_empty() {
                    Arc::default()
                } else {
                    self.relation_oids().unwrap_or_default()
                };
                defs.iter()
                    .filter_map(|t| Some((Self::oid_in(&oids, &t.name)?, &**t)))
                    .collect()
            }
        };
        // By oid, the first of each: every row asks for its relation's
        // several times, and a scan of the list per ask made the fill
        // quadratic in the number of tables (RP-715).
        let mut by_oid: HashMap<i64, &TableDef> = HashMap::with_capacity(tables.len());
        for (oid, t) in &tables {
            by_oid.entry(*oid).or_insert(*t);
        }
        let table_by_oid = |oid: i64| by_oid.get(&oid).copied();
        // Every collation by name, listed once for the rows that need it.
        let collations = std::cell::OnceCell::new();
        let collation_oid = |name: &str| {
            collations
                .get_or_init(secantus_pgplan::regobj::collation_names)
                .iter()
                .find(|(n, _): &&(String, i64)| *n == name)
                .map(|(_, o)| *o)
        };
        // `ALTER TYPE ... OWNER TO`'s owners, by type name.
        let type_owners: Vec<(String, i64)> = if name == "pg_type" {
            self.type_owner_oids()
        } else {
            Vec::new()
        };
        // Every relation's owner, for its row type. Listed when a row first
        // needs it, which a built-in type's never does (RP-715).
        let row_type_owners = std::cell::OnceCell::new();
        // The types a GRANT or REVOKE names, read once for many rows.
        let type_acls = std::cell::OnceCell::new();
        let many = rows.len() > 8;
        let has_type_acl = |type_name: &str| -> bool {
            !many
                || type_acls
                    .get_or_init(|| self.names_with_acl("type"))
                    .contains(type_name)
        };
        // Likewise the tables a column grant, a relation's ACL or a rule
        // names: each was looked for in the store once a row.
        let (column_acls, relation_acls, ruled) = (
            std::cell::OnceCell::new(),
            std::cell::OnceCell::new(),
            std::cell::OnceCell::new(),
        );
        let has_column_acl = |table: &str| -> bool {
            !many
                || column_acls
                    .get_or_init(|| self.tables_named_in(&[Self::COLUMN_GRANT_COLLECTION]))
                    .contains(table)
        };
        let has_relation_acl = |relation: &str| -> bool {
            !many
                || relation_acls
                    .get_or_init(|| {
                        self.tables_named_in(&[
                            Self::GRANT_COLLECTION,
                            Self::RELATION_ACL_COLLECTION,
                        ])
                    })
                    .contains(relation)
        };
        let has_rules = |table: &str| -> bool {
            if !many {
                return self.has_rules(table);
            }
            ruled
                .get_or_init(|| {
                    self.rule_docs()
                        .iter()
                        .filter_map(|d| d.get_str("table").ok().map(str::to_string))
                        .collect::<HashSet<String>>()
                })
                .contains(table)
        };
        // The tables a foreign key references, and those with a trigger.
        let referenced: std::cell::OnceCell<HashSet<&str>> = std::cell::OnceCell::new();
        let triggered: std::cell::OnceCell<HashSet<String>> = std::cell::OnceCell::new();
        // Each index's access method, by its oid: `relam` (RP-285). Read,
        // from every table's index list, when an index's row first needs it.
        let index_methods_once = std::cell::OnceCell::new();
        let index_methods = || -> &std::collections::HashMap<i64, i64> {
            index_methods_once.get_or_init(|| self.index_methods(name))
        };
        // Per index, each key's `(type, options, class, explicit collation)`.
        type IndexKeys = Vec<(i64, Vec<(i64, i32, i64, Option<String>)>)>;
        let index_keys: IndexKeys = if name == "pg_index" {
            let defs: HashMap<i64, String> = self
                .index_defs()
                .into_iter()
                .map(|(oid, def, _)| (oid, def))
                .collect();
            let opclasses = secantus_pgplan::misc_alter::all_opclasses();
            self.index_relations()
                .into_iter()
                .map(|ix| {
                    let stored = self
                        .storage
                        .list_indexes(self.db(), &ix.table.name)
                        .unwrap_or_default()
                        .into_iter()
                        .find(|d| d.get_str("name") == Ok(ix.name.as_str()));
                    // Each key's explicit operator class (0: the type's
                    // default).
                    let classes: Vec<i64> = stored
                        .as_ref()
                        .and_then(|d| d.get_array("sqlOpclasses").ok())
                        .map(|a| a.iter().map(|v| crate::bson_i64(v).unwrap_or(0)).collect())
                        .unwrap_or_default();
                    let expressions: Vec<String> = stored
                        .as_ref()
                        .and_then(|d| d.get_array("sqlExpressions").ok())
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default();
                    let method = stored
                        .as_ref()
                        .and_then(|d| d.get_str("sqlMethod").ok())
                        .unwrap_or("btree");
                    let am = secantus_pgplan::misc_alter::method_oid(method).unwrap_or(0);
                    let texts = defs
                        .get(&ix.oid)
                        .map(|d| secantus_pgplan::index_def_keys(d))
                        .unwrap_or_default();
                    let keys = ix
                        .keys
                        .iter()
                        .enumerate()
                        .map(|(i, k)| {
                            let ty = usize::try_from(*k)
                                .ok()
                                .filter(|k| *k > 0)
                                .and_then(|k| ix.table.columns.get(k - 1))
                                .map(|c| c.pg_type.clone())
                                .or_else(|| {
                                    secantus_pgplan::ruleutils::expr_sql_type(
                                        expressions.get(i)?,
                                        &ix.table,
                                    )
                                })
                                .unwrap_or_default();
                            let text = texts.get(i).map(String::as_str).unwrap_or_default();
                            let text = secantus_pgplan::index_key_text(text);
                            // INDOPTION_DESC and INDOPTION_NULLS_FIRST.
                            let options =
                                i32::from(text.descending) | i32::from(text.nulls_first) << 1;
                            let class = match classes.get(i) {
                                Some(class) if *class != 0 => *class,
                                _ => default_class(&opclasses, am, &ty),
                            };
                            let ty = secantus_pgplan::pgtypes::oid_of_name(&ty).unwrap_or(0);
                            (ty, options, class, text.collation)
                        })
                        .collect();
                    (ix.oid, keys)
                })
                .collect()
        } else {
            Vec::new()
        };
        // Per index: its expressions (the keys with no column) and its WHERE,
        // for `indexprs` / `indpred` as `pg_get_expr` prints them -- NULL
        // when it has none, which is what a client tests.
        struct IndexText {
            oid: i64,
            expressions: Option<String>,
            predicate: Option<String>,
            /// `NULLS NOT DISTINCT`.
            one_null: bool,
        }
        let index_text: Vec<IndexText> = if name == "pg_index" {
            let defs: HashMap<i64, String> = self
                .index_defs()
                .into_iter()
                .map(|(oid, def, _)| (oid, def))
                .collect();
            self.index_relations()
                .into_iter()
                .map(|ix| {
                    let text = defs.get(&ix.oid);
                    let exprs: Vec<String> = text
                        .map(|t| secantus_pgplan::index_def_keys(t))
                        .unwrap_or_default()
                        .iter()
                        .zip(ix.keys.iter())
                        .filter(|(_, k)| **k == 0)
                        .map(|(e, _)| {
                            // An index definition puts an expression that is
                            // no function call in parentheses of its own.
                            let key = secantus_pgplan::index_key_text(e).key;
                            key.strip_prefix('(')
                                .and_then(|k| k.strip_suffix(')'))
                                .unwrap_or(key)
                                .to_string()
                        })
                        .collect();
                    let (head, predicate) = match text.map(|t| t.split_once(" WHERE ")) {
                        Some(Some((head, p))) => (head, Some(p.to_string())),
                        _ => (text.map_or("", String::as_str), None),
                    };
                    let head = head.split(" WITH (").next().unwrap_or_default();
                    IndexText {
                        oid: ix.oid,
                        expressions: (!exprs.is_empty()).then(|| exprs.join(", ")),
                        predicate,
                        one_null: head.ends_with(" NULLS NOT DISTINCT"),
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        // The collation each user domain and its array type carry.
        let domain_colls: HashMap<i64, i64> =
            if matches!(name, "pg_type" | "pg_attribute" | "pg_index") {
                domain_collations(&self.domains().unwrap_or_default())
            } else {
                HashMap::new()
            };
        // Enum types are passed by value (they are oids); attbyval needs it.
        let enum_oids: Vec<i64> = if name == "pg_attribute" {
            self.enums()
                .unwrap_or_default()
                .into_iter()
                .map(|(_, oid, _)| oid)
                .collect()
        } else {
            Vec::new()
        };
        // The base types a user or an extension made, `(oid, typlen,
        // typstorage)`.
        let base_types: Vec<(i64, i32, String)> = if name == "pg_attribute" {
            self.type_catalog_docs(Self::BASE_TYPE_COLLECTION)
                .unwrap_or_default()
                .iter()
                .filter_map(|d| {
                    Some((
                        d.get("oid").and_then(crate::bson_i64)?,
                        d.get_i32("typlen").ok()?,
                        d.get_str("typstorage").ok()?.to_string(),
                    ))
                })
                .collect()
        } else {
            Vec::new()
        };
        let parents: Vec<String> = if name == "pg_class" {
            tables
                .iter()
                .flat_map(|(_, t)| {
                    crate::partition::parent_of(t)
                        .map(str::to_string)
                        .into_iter()
                        .chain(Self::inherited_parents(t))
                })
                .collect()
        } else {
            Vec::new()
        };
        // Each rewritten relation's filenode (RP-1829).
        let filenodes: HashMap<i64, i64> = if name == "pg_class" {
            self.relfilenodes()
        } else {
            HashMap::new()
        };
        let matviews: Vec<(String, bool)> = if name == "pg_class" {
            self.matviews()
                .unwrap_or_default()
                .into_iter()
                .map(|(n, _, populated)| (n, populated))
                .collect()
        } else {
            Vec::new()
        };
        // Each user view's reloptions, by its oid, in the order they were set.
        let view_options: HashMap<i64, Vec<String>> = if name == "pg_class" {
            self.type_catalog_docs(Self::VIEW_COLLECTION)
                .unwrap_or_default()
                .iter()
                .filter_map(|d| {
                    let oid = match d.get("oid") {
                        Some(Bson::Int64(o)) => *o,
                        Some(Bson::Int32(o)) => i64::from(*o),
                        _ => return None,
                    };
                    Some((oid, Self::view_reloptions(d)))
                })
                .collect()
        } else {
            HashMap::new()
        };
        let extra: Vec<(&str, &String)> = extra
            .iter()
            .filter_map(|(c, _)| Some((*c, fields.get(c)?)))
            .collect();
        for row in rows.iter_mut() {
            for (column, f) in &extra {
                if row.contains_key(f) {
                    // A catalog's own row (`catalog_meta`) carries initdb's
                    // filenode; a rewrite since moved it. A mapped
                    // catalog's 0 stays: its move is in the relation map.
                    if (name, *column) == ("pg_class", "relfilenode")
                        && row.get(f).and_then(crate::bson_i64).is_some_and(|n| n != 0)
                    {
                        if let Some(n) = filenodes.get(&int(get(row, "oid"))) {
                            row.insert((*f).clone(), Bson::Int64(*n));
                        }
                    }
                    continue;
                }
                let value: Bson = match (name, *column) {
                    ("pg_class", c) => {
                        let kind = text(get(row, "relkind"));
                        let oid = int(get(row, "oid"));
                        let relname = text(get(row, "relname"));
                        let table = table_by_oid(oid);
                        match c {
                            "relam" => Bson::Int64(match kind.as_str() {
                                "r" | "m" => self.table_relam(table),
                                "t" => 2,
                                "i" | "I" => index_methods().get(&oid).copied().unwrap_or(403),
                                _ => 0,
                            }),
                            "relfilenode" => Bson::Int64(match kind.as_str() {
                                "v" | "p" | "I" | "c" | "f" => 0,
                                _ => filenodes.get(&oid).copied().unwrap_or(oid),
                            }),
                            "relchecks" => {
                                Bson::Int32(table.map_or(0, |t| t.check_constraints.len() as i32))
                            }
                            // A view is its `_RETURN` rule, and a materialized
                            // view has one too.
                            "relhasrules" => Bson::Boolean(
                                matches!(kind.as_str(), "v" | "m") || has_rules(&relname),
                            ),
                            // A FOREIGN KEY is enforced by RI triggers on
                            // BOTH tables, so either side has triggers --
                            // which is what makes psql print its FK footers.
                            "relhastriggers" => Bson::Boolean(table.is_some_and(|t| {
                                !t.foreign_keys.is_empty()
                                    || referenced
                                        .get_or_init(|| {
                                            tables
                                                .iter()
                                                .flat_map(|(_, o)| &o.foreign_keys)
                                                .map(|k| k.ref_table.as_str())
                                                .collect()
                                        })
                                        .contains(t.name.as_str())
                                    || triggered
                                        .get_or_init(|| {
                                            self.trigger_docs()
                                                .unwrap_or_default()
                                                .iter()
                                                .filter_map(|d| d.get_str("table").ok())
                                                .map(str::to_string)
                                                .collect()
                                        })
                                        .contains(&relname)
                            })),
                            "relhassubclass" => Bson::Boolean(parents.contains(&relname)),
                            "relreplident" => {
                                Bson::String(if matches!(kind.as_str(), "r" | "m" | "p") {
                                    "d".into()
                                } else {
                                    "n".into()
                                })
                            }
                            "relispopulated" => Bson::Boolean(
                                matviews
                                    .iter()
                                    .find(|(n, _)| *n == relname)
                                    .is_none_or(|(_, p)| *p),
                            ),
                            "relisshared" => Bson::Boolean(false),
                            "relpages" | "relallvisible" => Bson::Int32(0),
                            // PostgreSQL 15 freezes a relation with storage at
                            // the cluster's xid; one without has 0. Here that
                            // xid is this run's first (`xids::frozen_xid`).
                            "relfrozenxid" | "relminmxid" => {
                                Bson::Int64(match (kind.as_str(), c) {
                                    ("r" | "m" | "t", "relfrozenxid") => {
                                        i64::from(crate::xids::frozen_xid())
                                    }
                                    ("r" | "m" | "t", _) => 1,
                                    _ => 0,
                                })
                            }
                            "relacl" if kind != "S" && !has_relation_acl(&relname) => Bson::Null,
                            "relacl" => self.relation_acl(&relname, &kind),
                            // `system_views.sql` creates these three
                            // `WITH (security_barrier)`.
                            "reloptions"
                                if kind == "v"
                                    && matches!(
                                        relname.as_str(),
                                        "pg_stats" | "pg_stats_ext" | "pg_stats_ext_exprs"
                                    ) =>
                            {
                                Bson::Array(vec![Bson::String("security_barrier=true".into())])
                            }
                            "reloptions" => match view_options.get(&oid) {
                                Some(list) if kind == "v" && !list.is_empty() => Bson::Array(
                                    list.iter().map(|o| Bson::String(o.clone())).collect(),
                                ),
                                _ => Bson::Null,
                            },
                            _ => Bson::Int64(0),
                        }
                    }
                    ("pg_index", c) => match c {
                        "indclass" | "indoption" | "indcollation" => {
                            let oid = int(get(row, "indexrelid"));
                            let keys = index_keys
                                .iter()
                                .find(|(o, _)| *o == oid)
                                .map(|(_, k)| k.clone())
                                .unwrap_or_default();
                            Bson::Array(
                                keys.iter()
                                    .map(|(ty, options, class, collation)| match c {
                                        "indclass" => Bson::Int64(*class),
                                        "indoption" => Bson::Int32(*options),
                                        _ => Bson::Int64(
                                            collation
                                                .as_deref()
                                                .and_then(collation_oid)
                                                .unwrap_or_else(|| {
                                                    type_collation(*ty, &domain_colls)
                                                }),
                                        ),
                                    })
                                    .collect(),
                            )
                        }
                        // The KEY columns, which leave out the INCLUDE ones.
                        "indnkeyatts" => {
                            let oid = int(get(row, "indexrelid"));
                            match index_keys.iter().find(|(o, _)| *o == oid) {
                                Some((_, k)) => Bson::Int32(k.len() as i32),
                                None => get(row, "indnatts").unwrap_or(Bson::Int32(0)),
                            }
                        }
                        "indnullsnotdistinct" => {
                            let oid = int(get(row, "indexrelid"));
                            Bson::Boolean(index_text.iter().any(|t| t.oid == oid && t.one_null))
                        }
                        "indcheckxmin" | "indisreplident" => Bson::Boolean(false),
                        "indexprs" | "indpred" => {
                            let oid = int(get(row, "indexrelid"));
                            index_text
                                .iter()
                                .find(|t| t.oid == oid)
                                .and_then(|t| {
                                    if c == "indexprs" {
                                        t.expressions.clone()
                                    } else {
                                        t.predicate.clone()
                                    }
                                })
                                .map_or(Bson::Null, Bson::String)
                        }
                        _ => Bson::Boolean(true),
                    },
                    ("pg_attribute", c) => {
                        let type_oid = int(get(row, "atttypid"));
                        // One of PostgreSQL's own relations: what 15.19
                        // records, not what the type implies.
                        let system = table_by_oid(int(get(row, "attrelid")))
                            .is_none()
                            .then(|| {
                                crate::catalog_meta::system_attribute_facts(
                                    int(get(row, "attrelid")),
                                    int(get(row, "attnum")),
                                )
                            })
                            .flatten();
                        match c {
                            "attcollation" | "attndims" | "attstorage" if system.is_some() => {
                                let (collation, ndims, storage) = system.unwrap_or_default();
                                match c {
                                    "attcollation" => Bson::Int64(collation),
                                    "attndims" => Bson::Int32(ndims),
                                    _ => Bson::String(storage),
                                }
                            }
                            "attidentity" => {
                                let table = table_by_oid(int(get(row, "attrelid")));
                                let attname = text(get(row, "attname"));
                                let identity = table
                                    .and_then(|t| t.column(&attname))
                                    .and_then(|col| col.identity.clone());
                                Bson::String(match identity.as_deref() {
                                    Some("always") | Some("a") => "a".into(),
                                    Some(_) => "d".into(),
                                    None => String::new(),
                                })
                            }
                            // A column's own COLLATE, else its type's.
                            "attcollation" => {
                                let table = table_by_oid(int(get(row, "attrelid")));
                                let attname = text(get(row, "attname"));
                                let declared =
                                    table.and_then(|t| t.column(&attname)).and_then(|col| {
                                        col.extra.get_str("collation").ok().map(str::to_string)
                                    });
                                match declared {
                                    Some(name) => {
                                        Bson::Int64(collation_oid(&name).unwrap_or_else(|| {
                                            type_collation(type_oid, &domain_colls)
                                        }))
                                    }
                                    None => Bson::Int64(type_collation(type_oid, &domain_colls)),
                                }
                            }
                            // The column type's `typlen` / `typstorage`: a
                            // domain's base type's, an enum's 4 bytes plain.
                            "attlen" | "attstorage" => {
                                let base = secantus_pgplan::domains::domain_name_of_oid(type_oid)
                                    .and_then(|n| secantus_pgplan::domains::domain_base(&n))
                                    .and_then(|b| secantus_pgplan::pgtypes::oid_of_name(&b))
                                    .unwrap_or(type_oid);
                                let column = if c == "attlen" {
                                    "typlen"
                                } else {
                                    "typstorage"
                                };
                                if enum_oids.contains(&base) {
                                    if c == "attlen" {
                                        Bson::Int32(4)
                                    } else {
                                        Bson::String("p".into())
                                    }
                                } else if let Some((_, len, storage)) =
                                    base_types.iter().find(|(o, ..)| *o == base)
                                {
                                    if c == "attlen" {
                                        Bson::Int32(*len)
                                    } else {
                                        Bson::String(storage.clone())
                                    }
                                } else {
                                    crate::pg_type_facts::builtin(base, column).unwrap_or_else(
                                        || {
                                            // A composite, range or other user type: a varlena.
                                            if c == "attlen" {
                                                Bson::Int32(-1)
                                            } else {
                                                Bson::String("x".into())
                                            }
                                        },
                                    )
                                }
                            }
                            "attcompression" => Bson::String(String::new()),
                            "attacl" => match table_by_oid(int(get(row, "attrelid"))) {
                                Some(t) if has_column_acl(&t.name) => {
                                    self.column_acl(t, &text(get(row, "attname")))
                                }
                                Some(_) => Bson::Null,
                                // A system column: initdb's.
                                None => crate::system_catalogs::initial_acl(
                                    1259,
                                    int(get(row, "attrelid")),
                                    i32::try_from(int(get(row, "attnum"))).unwrap_or(0),
                                )
                                .unwrap_or(Bson::Null),
                            },
                            "attoptions" | "attfdwoptions" => Bson::Null,
                            "attndims" => Bson::Int32(0),
                            // An inherited column counts the parents it
                            // comes from, and is not local
                            // (`MergeAttributes`).
                            "attinhcount" | "attislocal" => {
                                let parents = table_by_oid(int(get(row, "attrelid")))
                                    .map(|t| {
                                        let attname = text(get(row, "attname"));
                                        let mut names = Self::inherited_parents(t);
                                        names.extend(
                                            crate::partition::parent_of(t).map(str::to_string),
                                        );
                                        names
                                            .iter()
                                            .filter(|p| {
                                                tables.iter().any(|(_, d)| {
                                                    d.name == **p
                                                        && d.columns
                                                            .iter()
                                                            .any(|col| col.name == attname)
                                                })
                                            })
                                            .count()
                                    })
                                    .unwrap_or(0);
                                // A column the child declares beside a
                                // parent's is merged and still local.
                                let declared = table_by_oid(int(get(row, "attrelid")))
                                    .and_then(|t| t.column(&text(get(row, "attname"))))
                                    .is_some_and(|col| {
                                        col.extra
                                            .get_bool(secantus_pgplan::inherit::LOCAL_KEY)
                                            .unwrap_or(false)
                                    });
                                if c == "attinhcount" {
                                    Bson::Int32(parents as i32)
                                } else {
                                    Bson::Boolean(parents == 0 || declared)
                                }
                            }
                            // A system column's statistics target is 0
                            // (`heap.c`'s `SysAtt`), a user column's -1.
                            "attstattarget" if int(get(row, "attnum")) < 0 => Bson::Int32(0),
                            "attstattarget" | "attcacheoff" => Bson::Int32(-1),
                            "attbyval" | "attalign" => {
                                let col = if c == "attbyval" {
                                    "typbyval"
                                } else {
                                    "typalign"
                                };
                                crate::pg_type_facts::builtin(type_oid, col).unwrap_or_else(|| {
                                    if c == "attbyval" {
                                        Bson::Boolean(enum_oids.contains(&type_oid))
                                    } else {
                                        Bson::String("i".into())
                                    }
                                })
                            }
                            _ => Bson::Boolean(false),
                        }
                    }
                    ("pg_type", "typisdefined") => Bson::Boolean(true),
                    ("pg_type", "typndims") => Bson::Int32(0),
                    ("pg_type", "typacl") => match text(get(row, "typname")) {
                        n if has_type_acl(&n) => self.kind_acl("type", &n),
                        _ => Bson::Null,
                    },
                    // A type's own owner; a relation's row type is the
                    // relation's owner's, an array type its element's.
                    ("pg_type", "typowner") => {
                        let mut name = text(get(row, "typname"));
                        let mut row_type =
                            (int(get(row, "typrelid")) != 0).then(|| int(get(row, "oid")));
                        let element = int(get(row, "typelem"));
                        if element != 0 {
                            if let Some(n) = name.strip_prefix('_') {
                                name = n.to_string();
                                row_type =
                                    (element >= Self::FIRST_USER_TYPE_OID).then_some(element);
                            }
                        }
                        Bson::Int64(
                            type_owners
                                .iter()
                                .find(|(n, _)| *n == name)
                                .map(|(_, o)| *o)
                                .or_else(|| {
                                    // No row type: nothing to read.
                                    let oid = row_type?;
                                    if !many {
                                        return self.row_type_owner(oid, &type_owners);
                                    }
                                    row_type_owners
                                        .get_or_init(|| self.row_type_owners(&type_owners))
                                        .get(&oid)
                                        .copied()
                                })
                                .unwrap_or(10),
                        )
                    }
                    ("pg_type", c) if crate::pg_type_facts::COLUMNS.contains(&c) => {
                        let oid = int(get(row, "oid"));
                        crate::pg_type_facts::builtin(oid, c)
                            .or_else(|| {
                                let kind = text(get(row, "typtype"));
                                let base = int(get(row, "typbasetype"));
                                crate::pg_type_facts::by_kind(&kind, (base > 0).then_some(base), c)
                            })
                            .unwrap_or(Bson::Null)
                    }
                    ("pg_type", "typcollation") => {
                        Bson::Int64(type_collation(int(get(row, "oid")), &domain_colls))
                    }
                    // An array type's element; 0 for any other type.
                    ("pg_type", "typelem") => Bson::Int64(
                        builtin_type_facts(int(get(row, "oid")))
                            .map(|(e, _)| e)
                            .or_else(|| {
                                secantus_pgplan::pgtypes::type_name_of_oid(int(get(row, "oid")))
                                    .and_then(|n| {
                                        n.strip_suffix("[]")
                                            .and_then(secantus_pgplan::pgtypes::oid_of_name)
                                    })
                            })
                            .unwrap_or(0),
                    ),
                    ("pg_proc", c) => match c {
                        "proparallel" => Bson::String("u".into()),
                        "procost" => Bson::Double(100.0),
                        "prorows" => Bson::Double(
                            if matches!(get(row, "proretset"), Some(Bson::Boolean(true))) {
                                1000.0
                            } else {
                                0.0
                            },
                        ),
                        "proleakproof" => Bson::Boolean(false),
                        "prosupport" => self.regproc_bson(""),
                        "provariadic" => Bson::Int64(0),
                        "pronargdefaults" => Bson::Int32(0),
                        _ => Bson::Null,
                    },
                    // A trigger's column list and arguments: empty, as
                    // PostgreSQL stores them for a trigger with neither.
                    ("pg_trigger", "tgattr") => Bson::Array(Vec::new()),
                    ("pg_trigger", "tgargs") => Bson::Binary(bson::Binary {
                        subtype: bson::spec::BinarySubtype::Generic,
                        bytes: Vec::new(),
                    }),
                    ("pg_language", "lanacl") => {
                        self.kind_acl("language", &text(get(row, "lanname")))
                    }
                    // PostgreSQL 15's own values for the languages it ships.
                    ("pg_language", c) => {
                        let lang = text(get(row, "lanname"));
                        let (ispl, call, inline, validator) = match lang.as_str() {
                            "internal" => (false, 0, 0, 2246),
                            "c" => (false, 0, 0, 2247),
                            "sql" => (false, 0, 0, 2248),
                            "plpgsql" => (true, 14032, 14033, 14034),
                            _ => (true, 0, 0, 0),
                        };
                        match c {
                            "lanowner" => Bson::Int64(10),
                            "lanispl" => Bson::Boolean(ispl),
                            "lanplcallfoid" => Bson::Int64(call),
                            "laninline" => Bson::Int64(inline),
                            _ => Bson::Int64(validator),
                        }
                    }
                    ("pg_matviews", c) => get(row, c).unwrap_or(Bson::Boolean(false)),
                    ("pg_extension", c) => match c {
                        "extowner" => Bson::Int64(10),
                        // plpgsql lives in pg_catalog, an installed extension
                        // in the schema it was created in.
                        "extnamespace" => {
                            let name = text(get(row, "extname"));
                            let schema = self
                                .extension_schemas()
                                .into_iter()
                                .find(|(n, _)| *n == name)
                                .map_or_else(|| "public".to_string(), |(_, s)| s);
                            Bson::Int64(self.namespace_oid(&schema))
                        }
                        _ => Bson::Null,
                    },
                    _ => continue,
                };
                row.insert((*f).clone(), value);
            }
        }
    }
}

/// A parameter default as ruleutils prints it: a string literal typed
/// (`'x'::text`), an expression as `pg_get_expr` gives it.
fn default_text(sql: String, ty: &str) -> String {
    if sql.starts_with('\'') && sql.ends_with('\'') {
        format!("{sql}::{ty}")
    } else {
        secantus_pgplan::generation_expression(&sql).unwrap_or(sql)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use secantus_pgplan::domains::Domain;

    fn domain(name: &str, oid: i64, base: &str) -> Domain {
        Domain {
            name: name.into(),
            oid,
            base: base.into(),
            typmod: -1,
            not_null: false,
            checks: Vec::new(),
            not_valid: Vec::new(),
            default_sql: None,
            collation: None,
        }
    }

    // `DefineDomain` gives a domain, and the array type beside it, its base
    // type's `typcollation` (RP-769; measured on 15.19).
    #[test]
    fn a_domain_takes_its_base_types_collation() {
        let domains = [
            domain("dt", 67000, "text"),
            domain("dtd", 67001, "dt"),
            domain("dn", 67002, "name"),
            domain("dta", 67003, "text[]"),
            domain("di", 67004, "int4"),
            domain("dv", 67005, "varchar"),
        ];
        let colls = domain_collations(&domains);
        let array = secantus_pgplan::USER_TYPE_ARRAY_OID_OFFSET;
        for (oid, want) in [
            (67000, DEFAULT_COLLATION),
            (67001, DEFAULT_COLLATION),
            (67002, C_COLLATION),
            (67003, DEFAULT_COLLATION),
            (67004, 0),
            (67005, DEFAULT_COLLATION),
        ] {
            assert_eq!(type_collation(oid, &colls), want, "domain {oid}");
            assert_eq!(type_collation(oid + array, &colls), want, "array {oid}");
        }
        // A built-in keeps its own, and an unknown oid has none.
        assert_eq!(type_collation(25, &colls), DEFAULT_COLLATION);
        assert_eq!(type_collation(99999, &colls), 0);
    }

    // A COLLATE clause names the domain's collation, which a domain over it
    // without one inherits, and the array type beside each takes (RP-782;
    // measured on 15.19).
    #[test]
    fn a_domains_collate_clause_is_its_collation() {
        let mut dc = domain("dc", 68000, "text");
        dc.collation = Some("C".into());
        let mut dcp = domain("dcp", 68002, "dc");
        dcp.collation = Some("POSIX".into());
        let domains = [dc, domain("dcd", 68001, "dc"), dcp];
        let colls = domain_collations(&domains);
        let array = secantus_pgplan::USER_TYPE_ARRAY_OID_OFFSET;
        for (oid, want) in [(68000, C_COLLATION), (68001, C_COLLATION), (68002, 951)] {
            assert_eq!(type_collation(oid, &colls), want, "domain {oid}");
            assert_eq!(type_collation(oid + array, &colls), want, "array {oid}");
        }
    }
}
