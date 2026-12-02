//! PostgreSQL's own relations as `information_schema` lists them: every
//! `pg_catalog` and `information_schema` table and view, and their columns,
//! measured from PostgreSQL 15.19 (`catalog_relations.tsv`,
//! `catalog_columns.tsv`). A client that browses the system schemas through
//! `information_schema` sees what it would see on PostgreSQL.

use bson::{Bson, Document};
use secantus_pgcatalog::TableDef;

const RELATIONS: &str = include_str!("catalog_relations.tsv");
const COLUMNS: &str = include_str!("catalog_columns.tsv");

fn cell(s: &str) -> Option<&str> {
    (s != "\\N").then_some(s)
}

fn text(s: &str) -> Bson {
    cell(s).map_or(Bson::Null, |v| Bson::String(v.to_string()))
}

fn number(s: &str) -> Bson {
    cell(s)
        .and_then(|v| v.parse::<i32>().ok())
        .map_or(Bson::Null, Bson::Int32)
}

/// `information_schema.tables` rows for the system schemas.
pub(crate) fn relation_rows(def: &TableDef, db: &str) -> Vec<Document> {
    let f = |name: &str| def.field_of(name).expect("column");
    RELATIONS
        .lines()
        .filter_map(|l| {
            let [schema, name, kind] = l.split('\t').collect::<Vec<_>>()[..] else {
                return None;
            };
            let mut d = Document::new();
            d.insert(f("table_catalog"), db);
            d.insert(f("table_schema"), schema);
            d.insert(f("table_name"), name);
            d.insert(f("table_type"), kind);
            for k in [
                "self_referencing_column_name",
                "reference_generation",
                "user_defined_type_catalog",
                "user_defined_type_schema",
                "user_defined_type_name",
                "commit_action",
            ] {
                if let Some(field) = def.field_of(k) {
                    d.insert(field, Bson::Null);
                }
            }
            // Every table, and the two system views PostgreSQL 15.19 finds
            // auto-updatable.
            let insertable =
                kind == "BASE TABLE" || matches!(name, "pg_group" | "pg_stat_database_conflicts");
            if let Some(field) = def.field_of("is_insertable_into") {
                d.insert(field, if insertable { "YES" } else { "NO" });
            }
            if let Some(field) = def.field_of("is_typed") {
                d.insert(field, "NO");
            }
            Some(d)
        })
        .collect()
}

/// `information_schema.columns` rows for the system schemas.
pub(crate) fn column_rows(def: &TableDef, db: &str) -> Vec<Document> {
    let has = |name: &str| def.field_of(name);
    COLUMNS
        .lines()
        .filter_map(|l| {
            let v: Vec<&str> = l.split('\t').collect();
            let [schema, table, column, ordinal, default, nullable, data_type, charlen, precision, scale, dtprec, udt, identity, collation, generated, domain, udt_schema] =
                v[..]
            else {
                return None;
            };
            let mut d = Document::new();
            let mut put = |k: &str, b: Bson| {
                if let Some(field) = has(k) {
                    d.insert(field, b);
                }
            };
            put("table_catalog", Bson::String(db.to_string()));
            put("table_schema", text(schema));
            put("table_name", text(table));
            put("column_name", text(column));
            put("ordinal_position", number(ordinal));
            put("column_default", text(default));
            put("is_nullable", text(nullable));
            put("data_type", text(data_type));
            put("character_maximum_length", number(charlen));
            put("numeric_precision", number(precision));
            put("numeric_scale", number(scale));
            put("datetime_precision", number(dtprec));
            put("udt_catalog", Bson::String(db.to_string()));
            put("udt_schema", text(udt_schema));
            put("udt_name", text(udt));
            put("is_identity", text(identity));
            put("identity_generation", Bson::Null);
            put(
                "collation_catalog",
                if cell(collation).is_some() {
                    Bson::String(db.to_string())
                } else {
                    Bson::Null
                },
            );
            put(
                "collation_schema",
                if cell(collation).is_some() {
                    Bson::String("pg_catalog".into())
                } else {
                    Bson::Null
                },
            );
            put("collation_name", text(collation));
            put("domain_catalog", if cell(domain).is_some() { Bson::String(db.to_string()) } else { Bson::Null });
            put("domain_schema", if cell(domain).is_some() { Bson::String("information_schema".into()) } else { Bson::Null });
            put("domain_name", text(domain));
            put("is_generated", text(generated));
            put("generation_expression", Bson::Null);
            // The columns the dump does not carry, derived as for a table's.
            let mut derived = Document::new();
            crate::info_columns::fill(
                &mut derived,
                def,
                udt,
                -1,
                ordinal.parse().unwrap_or(0),
                udt_schema,
                db,
            );
            for (k, v) in derived {
                if !d.contains_key(&k) {
                    d.insert(k, v);
                }
            }
            Some(d)
        })
        .collect()
}

/// `pg_class_system.tsv`, recorded at the reference cluster's oids, read at
/// this host's (RP-1546): the oid, `reltype`, `reltoastrelid` and
/// `relfilenode` columns, and the table oid a TOAST relation's name carries.
fn classes() -> &'static str {
    static S: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    S.get_or_init(|| {
        secantus_pgplan::initdb::remap_toast_names(&secantus_pgplan::initdb::remap_tsv(
            include_str!("pg_class_system.tsv"),
            &[0, 7, 9, 13],
        ))
    })
}

/// `pg_class` rows for PostgreSQL 15.19's own relations -- every table,
/// view, index and TOAST relation in `pg_catalog`, `information_schema` and
/// `pg_toast` (`pg_class_system.tsv`) -- under this server's namespace oids.
pub(crate) fn class_rows(def: &TableDef, namespace_oid: impl Fn(&str) -> i64) -> Vec<Document> {
    let f = |name: &str| def.field_of(name);
    let mut out = Vec::new();
    for line in classes().lines() {
        let c: Vec<&str> = line.split('\t').collect();
        let [oid, relname, nsp, kind, natts, hasindex, shared, reltype, relam, toast, persistence, hasrules, checks, filenode, tablespace] =
            c.as_slice()
        else {
            continue;
        };
        let int = |s: &str| s.parse::<i64>().unwrap_or(0);
        let mut d = Document::new();
        let mut put = |name: &str, v: Bson| {
            if let Some(field) = f(name) {
                d.insert(field, v);
            }
        };
        put("oid", Bson::Int64(int(oid)));
        put("relname", Bson::String((*relname).to_string()));
        put("relnamespace", Bson::Int64(namespace_oid(nsp)));
        put("relkind", Bson::String((*kind).to_string()));
        put("relnatts", Bson::Int32(int(natts) as i32));
        put("relhasindex", Bson::Boolean(*hasindex == "1"));
        put("relisshared", Bson::Boolean(*shared == "1"));
        put("reltype", Bson::Int64(int(reltype)));
        put("relam", Bson::Int64(int(relam)));
        put("reltoastrelid", Bson::Int64(int(toast)));
        put("relpersistence", Bson::String((*persistence).to_string()));
        put("relhasrules", Bson::Boolean(*hasrules == "1"));
        put("relchecks", Bson::Int32(int(checks) as i32));
        put("relfilenode", Bson::Int64(int(filenode)));
        put("reltablespace", Bson::Int64(int(tablespace)));
        let (pages, tuples, allvisible) = initdb_class_size(int(oid)).unwrap_or((0, -1.0, 0));
        put("relpages", Bson::Int32(pages));
        put("reltuples", Bson::Double(tuples));
        put("relallvisible", Bson::Int32(allvisible));
        put("relowner", Bson::Int64(10));
        put("relrowsecurity", Bson::Boolean(false));
        put("relforcerowsecurity", Bson::Boolean(false));
        put("relispartition", Bson::Boolean(false));
        put("relpartbound", Bson::Null);
        put("relhastriggers", Bson::Boolean(false));
        put("relhassubclass", Bson::Boolean(false));
        put("relacl", system_relacl(relname, nsp, kind));
        out.push(d);
    }
    out
}

/// `relpages`, `reltuples` and `relallvisible` of each of PostgreSQL's own
/// relations as `initdb`'s VACUUM left them in a fresh database
/// (`pg15_class_sizes.tsv`, dumped by
/// `tools/probes/pg15_system_catalog_dump.py`), by oid. The planner sizes a
/// catalog from them (RP-314).
pub(crate) fn initdb_class_size(oid: i64) -> Option<(i32, f64, i32)> {
    let (pages, tuples, allvisible) = recorded_class_size(oid)?;
    // `initdb`'s VACUUM counted the rows it had made, and two catalogs'
    // rows depend on the host (RP-1546): `pg_collation` holds the locales
    // `pg_import_system_collations` found, and `pg_description` the ICU
    // comments. Their `reltuples`, and their indexes', is what this server
    // made of them, not the reference cluster's count. (Their pages stay
    // recorded: the heap and index models are the reference's, RP-1546.)
    let tuples = match oid {
        // `default`, `C`, `POSIX`, `ucs_basic`, then the imports and ICU;
        // `pg_collation_name_enc_nsp_index` and `pg_collation_oid_index`
        // hold one entry a row.
        3456 | 3164 | 3085 => {
            (4 + secantus_pgplan::collation::system_libc_collations().len()
                + secantus_pgplan::collation::icu_collations().count()) as f64
        }
        // The reference cluster's ICU comments out (892 collation comments,
        // 3 of them on `default`, `C` and `POSIX`), this server's in.
        // (`pg_description_o_c_o_index`, one entry a row, likewise.)
        2609 | 2675 => {
            tuples - 889.0 + crate::system_catalogs::icu_collation_comment_count() as f64
        }
        _ => tuples,
    };
    Some((pages, tuples, allvisible))
}

fn recorded_class_size(oid: i64) -> Option<(i32, f64, i32)> {
    static SIZES: std::sync::OnceLock<std::collections::HashMap<i64, (i32, f64, i32)>> =
        std::sync::OnceLock::new();
    SIZES
        .get_or_init(|| {
            secantus_pgplan::initdb_tsv!(include_str!("pg15_class_sizes.tsv"), [0])
                .lines()
                .map(|line| {
                    let c: Vec<&str> = line.split('\t').collect();
                    let [oid, pages, tuples, allvisible] = c.as_slice() else {
                        panic!("pg15_class_sizes.tsv: {line}");
                    };
                    let parse = |s: &str| s.parse::<i64>().expect("pg15_class_sizes.tsv: integer");
                    (
                        parse(oid),
                        (
                            parse(pages) as i32,
                            // A `real`: the double its float4 is carried as.
                            f64::from(tuples.parse::<f32>().expect("pg15_class_sizes.tsv: real")),
                            parse(allvisible) as i32,
                        ),
                    )
                })
                .collect()
        })
        .get(&oid)
        .copied()
}

/// `relacl` of one of PostgreSQL's own relations, as initdb leaves it
/// (15.19, bootstrap superuser `postgres`): every catalog table and view
/// readable by PUBLIC, except the few holding secrets or server state,
/// which only the superuser (or `pg_read_all_stats`) reads, and
/// `pg_settings`, which PUBLIC may also UPDATE (`SET`). Indexes, TOAST
/// relations and sequences carry none.
fn system_relacl(relname: &str, nsp: &str, kind: &str) -> Bson {
    if !matches!(kind, "r" | "v") || nsp == "pg_toast" {
        return Bson::Null;
    }
    // `information_schema.sql` grants SELECT to PUBLIC on each view and
    // table it documents, but not on its helper views, `sql_parts` or
    // `transforms`, which keep no ACL at all.
    if nsp == "information_schema"
        && matches!(
            relname,
            "_pg_foreign_data_wrappers"
                | "_pg_foreign_servers"
                | "_pg_foreign_table_columns"
                | "_pg_foreign_tables"
                | "_pg_user_mappings"
                | "sql_parts"
                | "transforms"
        )
    {
        return Bson::Null;
    }
    let owner = "postgres=arwdDxt/postgres";
    let items: Vec<String> = match relname {
        "pg_authid"
        | "pg_config"
        | "pg_file_settings"
        | "pg_hba_file_rules"
        | "pg_ident_file_mappings"
        | "pg_largeobject"
        | "pg_replication_origin_status"
        | "pg_shadow"
        | "pg_statistic"
        | "pg_statistic_ext_data"
        | "pg_subscription"
        | "pg_user_mapping"
            if nsp == "pg_catalog" =>
        {
            vec![owner.into()]
        }
        "pg_backend_memory_contexts" | "pg_shmem_allocations" if nsp == "pg_catalog" => {
            vec![owner.into(), "pg_read_all_stats=r/postgres".into()]
        }
        "pg_settings" if nsp == "pg_catalog" => vec![owner.into(), "=rw/postgres".into()],
        _ => vec![owner.into(), "=r/postgres".into()],
    };
    Bson::Array(items.into_iter().map(Bson::String).collect())
}

/// Install PostgreSQL's own relations in the planner, once: `'pg_statistic'
/// ::regclass`, `'information_schema.tables'::regclass` and their rendering.
pub(crate) fn install_system_relations() {
    static DONE: std::sync::Once = std::sync::Once::new();
    DONE.call_once(|| {
        secantus_pgplan::set_system_relations(
            classes()
                .lines()
                .filter_map(|l| {
                    let c: Vec<&str> = l.split('\t').collect();
                    Some((
                        c.get(2)?.to_string(),
                        c.get(1)?.to_string(),
                        c.first()?.parse().ok()?,
                    ))
                })
                .collect(),
        );
    });
}

/// The lines of `pg_class_system.tsv`.
pub(crate) fn system_class_lines() -> std::str::Lines<'static> {
    classes().lines()
}

/// The oid of PostgreSQL's own relation, by the name this server gives it
/// (`pg_class`, `information_schema.tables`).
pub(crate) fn system_relation_oid(relation: &str) -> Option<i64> {
    let (nsp, rel) = relation.split_once('.').unwrap_or(("pg_catalog", relation));
    system_class_lines().find_map(|l| {
        let mut c = l.split('\t');
        let oid = c.next()?;
        (c.next()? == rel && c.next()? == nsp).then(|| oid.parse().ok())?
    })
}

/// The lines of `pg_index_system.tsv`.
pub(crate) fn system_index_lines() -> std::str::Lines<'static> {
    indexes().lines()
}

/// `pg_index_system.tsv` at this host's oids (RP-1546): `indexrelid`,
/// `indrelid`, `indcollation`, `indclass`.
fn indexes() -> &'static str {
    secantus_pgplan::initdb_tsv!(include_str!("pg_index_system.tsv"), [0, 1, 16, 17])
}

/// `pg_index` rows for PostgreSQL 15.19's own indexes (`pg_index_system.tsv`,
/// dumped with `indexrelid < 16384`; the same 162 indexes
/// `pg_class_system.tsv` lists): indexrelid, indrelid, indnatts,
/// indnkeyatts, the ten flags in catalog order, indkey, indcollation,
/// indclass, indoption.
/// How many of PostgreSQL's own indexes are on relation `oid`.
pub(crate) fn system_index_count(oid: i64) -> i64 {
    let key = oid.to_string();
    indexes()
        .lines()
        .filter(|l| l.split('\t').nth(1) == Some(key.as_str()))
        .count() as i64
}

pub(crate) fn index_rows(def: &TableDef) -> Vec<Document> {
    let f = |name: &str| def.field_of(name);
    let mut out = Vec::new();
    for l in indexes().lines() {
        let c: Vec<&str> = l.split('\t').collect();
        let [indexrelid, indrelid, natts, nkeyatts, unique, nnd, primary, exclusion, immediate, clustered, valid, checkxmin, ready, live, replident, key, collation, class, option] =
            c.as_slice()
        else {
            continue;
        };
        let int = |s: &str| s.parse::<i64>().unwrap_or(0);
        let vector = |s: &str, wide: bool| {
            Bson::Array(
                s.split_whitespace()
                    .map(|v| {
                        if wide {
                            Bson::Int64(int(v))
                        } else {
                            Bson::Int32(int(v) as i32)
                        }
                    })
                    .collect(),
            )
        };
        let mut d = Document::new();
        let mut put = |name: &str, v: Bson| {
            if let Some(field) = f(name) {
                d.insert(field, v);
            }
        };
        put("indexrelid", Bson::Int64(int(indexrelid)));
        put("indrelid", Bson::Int64(int(indrelid)));
        put("indnatts", Bson::Int32(int(natts) as i32));
        put("indnkeyatts", Bson::Int32(int(nkeyatts) as i32));
        for (name, v) in [
            ("indisunique", unique),
            ("indnullsnotdistinct", nnd),
            ("indisprimary", primary),
            ("indisexclusion", exclusion),
            ("indimmediate", immediate),
            ("indisclustered", clustered),
            ("indisvalid", valid),
            ("indcheckxmin", checkxmin),
            ("indisready", ready),
            ("indislive", live),
            ("indisreplident", replident),
        ] {
            put(name, Bson::Boolean(*v == "1"));
        }
        put("indkey", vector(key, false));
        put("indcollation", vector(collation, true));
        put("indclass", vector(class, true));
        put("indoption", vector(option, false));
        put("indexprs", Bson::Null);
        put("indpred", Bson::Null);
        out.push(d);
    }
    out
}

/// One of PostgreSQL's own indexes as `pg_indexes` / `pg_get_indexdef`
/// print it.
pub(crate) struct SystemIndex {
    pub oid: i64,
    pub schema: String,
    pub table: String,
    pub name: String,
    /// The table is shared across databases: its tablespace is `pg_global`.
    pub shared: bool,
    pub def: String,
}

/// Every system index's definition, built from the dumped catalogs: all
/// are btree over plain columns with default operator classes and options
/// (checked against PostgreSQL 15.19's `pg_get_indexdef`).
pub(crate) fn system_indexes() -> &'static [SystemIndex] {
    static OUT: std::sync::OnceLock<Vec<SystemIndex>> = std::sync::OnceLock::new();
    OUT.get_or_init(|| {
        let classes: Vec<Vec<&str>> = classes().lines().map(|l| l.split('\t').collect()).collect();
        let class = |oid: &str| classes.iter().find(|c| c.first() == Some(&oid));
        let column = |rel: &str, num: &str| {
            attributes().lines().find_map(|l| {
                let c: Vec<&str> = l.split('\t').collect();
                (c.first() == Some(&rel) && c.get(3) == Some(&num)).then(|| c[1].to_string())
            })
        };
        indexes()
            .lines()
            .filter_map(|l| {
                let c: Vec<&str> = l.split('\t').collect();
                let (index, table) = (class(c.first()?)?, class(c.get(1)?)?);
                let columns: Vec<String> = c
                    .get(15)?
                    .split_whitespace()
                    .map(|n| column(c[1], n))
                    .collect::<Option<_>>()?;
                let unique = if c.get(4) == Some(&"1") {
                    "UNIQUE "
                } else {
                    ""
                };
                Some(SystemIndex {
                    oid: c[0].parse().ok()?,
                    schema: table[2].to_string(),
                    table: table[1].to_string(),
                    name: index[1].to_string(),
                    shared: table[6] == "1",
                    def: format!(
                        "CREATE {unique}INDEX {} ON {}.{} USING btree ({})",
                        index[1],
                        table[2],
                        table[1],
                        columns.join(", ")
                    ),
                })
            })
            .collect()
    })
}

/// `pg_attribute_system.tsv` at this host's oids (RP-1546): `attrelid`, the
/// base and declared types, `attcollation`.
fn attributes() -> &'static str {
    secantus_pgplan::initdb_tsv!(include_str!("pg_attribute_system.tsv"), [0, 2, 7, 8])
}

/// `(relation oid, attnum)` of a column of one of PostgreSQL's own
/// relations, by the name this server gives the relation (`pg_class`,
/// `information_schema.tables`) and the column's name.
pub(crate) fn system_column_source(relation: &str, column: &str) -> Option<(i64, i16)> {
    static MAP: std::sync::OnceLock<std::collections::HashMap<(String, String), (i64, i16)>> =
        std::sync::OnceLock::new();
    MAP.get_or_init(|| {
        let mut names = std::collections::HashMap::new();
        for line in classes().lines() {
            let c: Vec<&str> = line.split('\t').collect();
            let (Some(oid), Some(rel), Some(nsp)) = (c.first(), c.get(1), c.get(2)) else {
                continue;
            };
            let key = match *nsp {
                "pg_catalog" => (*rel).to_string(),
                "information_schema" => format!("information_schema.{rel}"),
                _ => continue,
            };
            names.insert(oid.to_string(), key);
        }
        let mut map = std::collections::HashMap::new();
        for line in attributes().lines() {
            let c: Vec<&str> = line.split('\t').collect();
            let (Some(rel), Some(att), Some(num)) = (c.first(), c.get(1), c.get(3)) else {
                continue;
            };
            let (Some(name), Ok(oid), Ok(num)) = (names.get(*rel), rel.parse(), num.parse()) else {
                continue;
            };
            if num > 0 {
                map.insert((name.clone(), (*att).to_string()), (oid, num));
            }
        }
        map
    })
    .get(&(relation.to_string(), column.to_string()))
    .copied()
}

/// `pg_attribute` rows for PostgreSQL's own relations' columns -- tables,
/// views, indexes and TOAST relations -- dumped from PostgreSQL 15
/// (`pg_attribute_system.tsv`: attrelid, attname, the column's type with an
/// `information_schema` domain smashed to its base type (what this server
/// computes the column as), attnum, attnotnull, atttypmod, atthasdef, then
/// the column's declared type, its collation, `attndims` and `attstorage` as
/// PostgreSQL 15.19 records them). The system columns (`ctid`, `xmin` ...,
/// attnum < 0) of every relation with storage are rows too.
pub(crate) fn attribute_rows(def: &TableDef) -> Vec<Document> {
    let f = |name: &str| def.field_of(name);
    let mut out = Vec::new();
    for l in attributes().lines() {
        let [relid, name, _base, num, notnull, typmod, hasdef, ty, collation, _, _] =
            l.split('\t').collect::<Vec<_>>()[..]
        else {
            continue;
        };
        let int = |s: &str| s.parse::<i64>().unwrap_or(0);
        let mut d = Document::new();
        let mut put = |k: &str, b: Bson| {
            if let Some(field) = f(k) {
                d.insert(field, b);
            }
        };
        put("attrelid", Bson::Int64(int(relid)));
        put("attname", Bson::String(name.to_string()));
        put("atttypid", Bson::Int64(int(ty)));
        put("attnum", Bson::Int32(int(num) as i32));
        put("attisdropped", Bson::Boolean(false));
        put("attnotnull", Bson::Boolean(notnull == "1"));
        put("atttypmod", Bson::Int32(int(typmod) as i32));
        put("atthasdef", Bson::Boolean(hasdef == "1"));
        put("attcollation", Bson::Int64(int(collation)));
        put("attgenerated", Bson::String(String::new()));
        out.push(d);
    }
    out
}

/// PostgreSQL 15's `pg_get_keywords()`, dumped from the reference server:
/// `word`, `catcode`, `barelabel`, `catdesc`, `baredesc`.
const KEYWORDS: &str = include_str!("pg_keywords.tsv");

/// `pg_get_keywords()`, served as a relation of that name (the planner
/// rewrites the FROM call to it).
pub(crate) fn pg_get_keywords_def() -> TableDef {
    TableDef::new(
        "pg_get_keywords",
        vec![
            secantus_pgcatalog::Column::new("word", "text", false),
            secantus_pgcatalog::Column::new("catcode", secantus_pgplan::QUOTED_CHAR, false),
            secantus_pgcatalog::Column::new("barelabel", "bool", false),
            secantus_pgcatalog::Column::new("catdesc", "text", false),
            secantus_pgcatalog::Column::new("baredesc", "text", false),
        ],
    )
}

pub(crate) fn pg_get_keywords_rows(def: &TableDef) -> Vec<Document> {
    let f = |c: &str| def.field_of(c).expect("column");
    KEYWORDS
        .lines()
        .filter_map(|line| {
            let mut parts = line.split('\t');
            let (word, code, bare, catdesc, baredesc) = (
                parts.next()?,
                parts.next()?,
                parts.next()?,
                parts.next()?,
                parts.next()?,
            );
            let mut d = Document::new();
            d.insert(f("word"), word);
            d.insert(f("catcode"), code);
            d.insert(f("barelabel"), bare == "t");
            d.insert(f("catdesc"), catdesc);
            d.insert(f("baredesc"), baredesc);
            Some(d)
        })
        .collect()
}

/// `(name, type oid, typmod)` for each column of one of PostgreSQL's own
/// relations, in attnum order, by the name this server gives it (`pg_amop`,
/// `information_schema.sql_features`).
///
/// Built once from the dumps: a view's `pg_rewrite` tree (`rule_trees`)
/// asks for it per column it renders, and re-reading `pg_class` and
/// `pg_attribute` on each call made every `CREATE VIEW` take ~1.6 s.
pub(crate) fn system_relation_columns(relation: &str) -> Option<Vec<(String, i64, i32)>> {
    type Cols = Vec<(String, i64, i32)>;
    static MAP: std::sync::OnceLock<std::collections::HashMap<(String, String), Cols>> =
        std::sync::OnceLock::new();
    let (nsp, rel) = match relation.split_once('.') {
        Some(("information_schema", r)) => ("information_schema", r),
        Some(_) => return None,
        None => ("pg_catalog", relation),
    };
    MAP.get_or_init(|| {
        let mut by_oid: std::collections::HashMap<&str, Vec<(i32, String, i64, i32)>> =
            std::collections::HashMap::new();
        for l in attributes().lines() {
            let c: Vec<&str> = l.split('\t').collect();
            let (Some(oid), Some(num)) = (c.first(), c.get(3).and_then(|n| n.parse::<i32>().ok()))
            else {
                continue;
            };
            if num > 0 {
                by_oid.entry(oid).or_default().push((
                    num,
                    c[1].to_string(),
                    c[2].parse().unwrap_or(25),
                    c.get(5).and_then(|t| t.parse().ok()).unwrap_or(-1),
                ));
            }
        }
        let mut out = std::collections::HashMap::new();
        for line in classes().lines() {
            let c: Vec<&str> = line.split('\t').collect();
            let (Some(oid), Some(name), Some(space)) = (c.first(), c.get(1), c.get(2)) else {
                continue;
            };
            let key = (space.to_string(), name.to_string());
            if out.contains_key(&key) {
                continue; // the first row of the name, as the scan found it
            }
            let mut cols = by_oid.get(oid).cloned().unwrap_or_default();
            cols.sort_by_key(|c| c.0);
            out.insert(
                key,
                cols.into_iter().map(|(_, n, t, m)| (n, t, m)).collect(),
            );
        }
        out
    })
    .get(&(nsp.to_string(), rel.to_string()))
    .cloned()
}

/// `(attcollation, attndims, attstorage)` of a system relation's column.
pub(crate) type AttributeFacts = (i64, i32, String);

/// What PostgreSQL 15.19 records for one of its own relations' columns
/// that this server does not compute: `(attcollation, attndims,
/// attstorage)` (`pg_attribute_system.tsv`). A catalog's collatable column
/// is collated `C`, an array column has one dimension, and a TOAST table's
/// `chunk_data` is stored plain -- none of which follows from the type.
pub(crate) fn system_attribute_facts(relid: i64, attnum: i64) -> Option<AttributeFacts> {
    static MAP: std::sync::OnceLock<std::collections::HashMap<(i64, i64), AttributeFacts>> =
        std::sync::OnceLock::new();
    MAP.get_or_init(|| {
        attributes()
            .lines()
            .filter_map(|l| {
                let c: Vec<&str> = l.split('\t').collect();
                let key = (c.first()?.parse().ok()?, c.get(3)?.parse().ok()?);
                let facts = (
                    c.get(8)?.parse().ok()?,
                    c.get(9)?.parse().ok()?,
                    c.get(10)?.to_string(),
                );
                Some((key, facts))
            })
            .collect()
    })
    .get(&(relid, attnum))
    .cloned()
}

/// A system relation's column name by number (`pg_attribute_system.tsv`).
pub(crate) fn system_attribute_name(relid: i64, attnum: i64) -> Option<String> {
    let (relid, attnum) = (relid.to_string(), attnum.to_string());
    attributes().lines().find_map(|l| {
        let c: Vec<&str> = l.split('\t').collect();
        (c.first() == Some(&relid.as_str()) && c.get(3) == Some(&attnum.as_str()))
            .then(|| c[1].to_string())
    })
}
