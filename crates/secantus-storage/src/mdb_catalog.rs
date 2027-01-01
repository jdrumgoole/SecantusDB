//! mongod's catalog and table names: `_mdb_catalog`, and each collection's
//! own WiredTiger table, named by an *ident*.
//!
//! mongod 8.2.11 keeps one WiredTiger table per collection, named
//! `collection-<UUID>` (a random UUID, not the collection's), and lists every
//! collection in `_mdb_catalog`, a table keyed by a RecordId whose values are
//! `{md: {ns, options, indexes}, idxIdent, ident, ns}` (measured in
//! `tasks/mongod-storage-model-plan.md`, phase 0b; the full record is
//! `tests/fixtures/storage_model/mongod-8.2.11-layout.json`).
//!
//! This server keeps its own registry (`secantus_collections`,
//! `secantus_indexes`), which its transactional machinery is built on, and
//! writes `_mdb_catalog` beside it, in the same WiredTiger transaction, at
//! every registry write ([`crate::Storage`]'s `sync_catalog_entry`): so the
//! catalog mongod reads always says what the registry says, crash or no
//! crash. Which ident a collection's documents live in is kept in
//! [`IDENTS_TABLE`], keyed by namespace, so a lookup is one search.

use std::collections::BTreeMap;

use bson::{doc, Bson, Document};
use secantus_wt::Session;

use crate::{decode_doc, encode_doc, new_uuid_bytes, Result, StorageError};

/// mongod's catalog table.
pub const CATALOG_TABLE: &str = "table:_mdb_catalog";

/// `(db, coll) -> {ident, catalogId}`: where a collection's documents live
/// and which `_mdb_catalog` row lists it. This server's own table; mongod
/// ignores it.
pub const IDENTS_TABLE: &str = "table:secantus_idents";

/// The configuration mongod 8.2.11 creates a collection's table (and
/// `_mdb_catalog`) with: a RecordId key, the BSON document as the value,
/// snappy, and `app_metadata=(formatVersion=1)` (phase 0b). Logging is the
/// store's data-table mode, applied by the caller (mongod's replica-set
/// model, unlogged, is phase 4b of the plan).
pub const COLLECTION_TABLE_CFG: &str = "type=file,memory_page_max=10m,split_pct=90,\
     leaf_value_max=64MB,checksum=on,block_compressor=snappy,key_format=q,\
     value_format=u,app_metadata=(formatVersion=1)";

/// A clustered collection's table (a time-series collection's buckets,
/// `config.system.preimages`, one made with `clusteredIndex`): the same, with
/// `key_format=u`, because the RecordId is the index key of `_id`, and, for
/// the buckets of a time-series collection, zstd where a collection has
/// snappy (measured on mongod 8.2.11, phase 0b).
pub fn clustered_collection_table_cfg(buckets: bool) -> String {
    let cfg = COLLECTION_TABLE_CFG.replace("key_format=q", "key_format=u");
    if buckets {
        cfg.replace("block_compressor=snappy", "block_compressor=zstd")
    } else {
        cfg
    }
}

/// A collection's table made with the user's `configString` `user` (its
/// `storageEngine.wiredTiger.configString`), laid out as mongod 8.2.11's
/// `generateCreateString` lays it out (read off WiredTiger's own parse error,
/// RM-802): the defaults, the server-wide slot (empty), the user's string,
/// then what it cannot change -- `exclusive`, `key_format`, `app_metadata`
/// and the logging mode. `value_format` is left to the string (WiredTiger's
/// default is `u`), as mongod leaves it: `value_format=S` makes a string-valued
/// table, whose records `secantus-wt`'s cursor reads and writes as C strings
/// (Joe's decision, 2026-12-13: copy mongod's mechanism, RM-802).
pub fn user_collection_table_cfg(
    clustered: bool,
    buckets: bool,
    user: &str,
    logged: bool,
) -> String {
    let compressor = if buckets { "zstd" } else { "snappy" };
    let key_format = if clustered { "u" } else { "q" };
    let tail = if logged { ",log=(enabled=true)" } else { "" };
    format!(
        "type=file,memory_page_max=10m,split_pct=90,leaf_value_max=64MB,checksum=on,\
         block_compressor={compressor},,{user},,exclusive=true,key_format={key_format},\
         app_metadata=(formatVersion=1){tail}"
    )
}

/// Whether `coll` is the bucket collection of a time-series collection:
/// mongod's `isTimeseriesBucketsCollection`, a name that begins
/// `system.buckets.`.
pub fn is_buckets_collection(coll: &str) -> bool {
    coll.starts_with("system.buckets.")
}

/// The configuration mongod 8.2.11 creates an index's table with (phase 0b):
/// `key_format=u,value_format=u` (the index key and RecordId are the key, the
/// type note the value), no block compressor, prefix compression, 16k pages,
/// and `app_metadata=(formatVersion=8)`, a unique secondary index's
/// `formatVersion=14` (the same key layout, the RecordId appended).
///
/// The options a user gives go where mongod's `generateCreateString` puts
/// them (measured 8.2.11, 2026-11-25, by reading `collStats` and a
/// `WT_SESSION::create` refusal's text): after the defaults, so each
/// overrides one, in the order the collection's `indexOptionDefaults`
/// `storageEngine.wiredTiger.configString` then the index's own, and before
/// `key_format`, `value_format`, `app_metadata` and `log`, which no
/// `configString` changes. The server's own startup default
/// (`--wiredTigerIndexConfigString`) is the empty slot before them.
/// `logged` is the store's logging mode; the caller's data-table mode follows.
///
/// A `v: 1` index (`version_one`) is
/// `formatVersion=6`, or 13 when unique (read off mongod 8.2.11's
/// own tables).
pub fn index_table_cfg(
    unique: bool,
    version_one: bool,
    defaults: &str,
    own: Option<&str>,
    logged: bool,
) -> String {
    let format_version = match (unique, version_one) {
        (false, false) => 8,
        (true, false) => 14,
        (false, true) => 6,
        (true, true) => 13,
    };
    let tail = if logged { ",log=(enabled=true)" } else { "" };
    // The empty slots are mongod's: the server-wide default
    // (`--wiredTigerIndexConfigString`) before the collection's, and ones
    // after each. The `_id_` index made with the collection has no slot of
    // its own (measured 8.2.11, read off WiredTiger's own parse errors).
    let own = own.map(|o| format!("{o},,")).unwrap_or_default();
    // mongod's `--wiredTigerIndexPrefixCompression` (on by default):
    // `secantusd-mdb` passes it as `SECANTUS_INDEX_PREFIX_COMPRESSION`
    // (RM-10014).
    let prefix = std::env::var("SECANTUS_INDEX_PREFIX_COMPRESSION").map_or(true, |v| v != "false");
    format!(
        "type=file,internal_page_max=16k,leaf_page_max=16k,checksum=on,\
         prefix_compression={prefix},,{defaults},,{own}key_format=u,value_format=u,\
         app_metadata=(formatVersion={format_version}){tail}"
    )
}

/// An index's table with no user options: `_id_`'s, and every index's of a
/// collection with no `indexOptionDefaults`.
pub fn default_index_table_cfg(unique: bool, logged: bool) -> String {
    index_table_cfg(unique, false, "", Some(""), logged)
}

/// The `storageEngine.wiredTiger.configString` of a `storageEngine` option
/// document (an index spec's, or a collection's `indexOptionDefaults`'s),
/// or `""`.
pub fn wired_tiger_config_string(storage_engine: Option<&bson::Bson>) -> String {
    storage_engine
        .and_then(|e| e.as_document())
        .and_then(|e| e.get_document("wiredTiger").ok())
        .and_then(|w| w.get_str("configString").ok())
        .unwrap_or("")
        .to_string()
}

/// A collection's ident: `collection-<UUID>`, as mongod 8.2 names them.
pub fn new_collection_ident() -> String {
    format!("collection-{}", uuid_string(&new_uuid_bytes()))
}

/// An index's ident: `index-<UUID>`, as mongod 8.2 names them.
pub fn new_index_ident() -> String {
    format!("index-{}", uuid_string(&new_uuid_bytes()))
}

/// The WiredTiger URI of an ident's table.
pub fn table_uri(ident: &str) -> String {
    format!("table:{ident}")
}

pub(crate) fn uuid_string(b: &[u8; 16]) -> String {
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// Where a collection lives: its ident, its `_mdb_catalog` row, and the
/// idents of its secondary indexes' tables (`idxIdent`: index name to
/// ident). The `_id_` index has no table of its own yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    pub ident: String,
    pub catalog_id: i64,
    pub indexes: BTreeMap<String, String>,
    /// The collection is clustered: its table is keyed by the index key of
    /// `_id` (`key_format=u`) and it has no `_id_` table.
    pub clustered: bool,
}

impl Placement {
    pub fn table(&self) -> String {
        table_uri(&self.ident)
    }

    /// Every ident this placement names: the collection's and each index's.
    pub fn idents(&self) -> impl Iterator<Item = &String> {
        std::iter::once(&self.ident).chain(self.indexes.values())
    }

    fn to_doc(&self) -> Document {
        let mut indexes = Document::new();
        for (name, ident) in &self.indexes {
            indexes.insert(name.clone(), ident.clone());
        }
        let mut d = doc! {"ident": &self.ident, "catalogId": self.catalog_id, "indexes": indexes};
        if self.clustered {
            d.insert("clustered", true);
        }
        d
    }

    fn from_doc(d: &Document) -> Option<Placement> {
        let mut indexes = BTreeMap::new();
        if let Ok(ix) = d.get_document("indexes") {
            for (name, ident) in ix {
                indexes.insert(name.clone(), ident.as_str()?.to_string());
            }
        }
        Some(Placement {
            ident: d.get_str("ident").ok()?.to_string(),
            catalog_id: d.get_i64("catalogId").ok()?,
            indexes,
            clustered: d.get_bool("clustered").unwrap_or(false),
        })
    }
}

/// The placement recorded for `(db, coll)`, read in `session`'s snapshot.
pub fn read_placement(session: &Session, db: &str, coll: &str) -> Result<Option<Placement>> {
    let cur = match session.open_cursor(IDENTS_TABLE, None) {
        Ok(c) => c,
        Err(e) if e.is_not_found() => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    cur.set_key_ss(db, coll);
    match cur.search() {
        Ok(()) => Ok(Placement::from_doc(&decode_row(&cur.get_value_u()?)?)),
        Err(e) if e.is_not_found() => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn write_placement(session: &Session, db: &str, coll: &str, p: &Placement) -> Result<()> {
    let blob = encode_doc(&p.to_doc())?;
    let cur = session.open_cursor(IDENTS_TABLE, None)?;
    cur.set_key_ss(db, coll);
    cur.set_value_u(&blob);
    cur.insert()?;
    Ok(())
}

pub fn remove_placement(session: &Session, db: &str, coll: &str) -> Result<()> {
    let cur = session.open_cursor(IDENTS_TABLE, None)?;
    cur.set_key_ss(db, coll);
    match cur.remove() {
        Ok(()) => Ok(()),
        Err(e) if e.is_not_found() => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Every placement, `(db, coll, placement)`.
pub fn all_placements(session: &Session) -> Result<Vec<(String, String, Placement)>> {
    let cur = session.open_cursor(IDENTS_TABLE, None)?;
    let mut out = Vec::new();
    while cur.next()? {
        let (db, coll) = cur.get_key_ss()?;
        if let Some(p) = Placement::from_doc(&decode_row(&cur.get_value_u()?)?) {
            out.push((db, coll, p));
        }
    }
    Ok(out)
}

/// The idents a `_mdb_catalog` row names: its collection's and its indexes'.
pub(crate) fn idents_named(entry: &Document) -> Vec<String> {
    let indexes = entry.get_document("idxIdent").ok();
    (entry.get("ident").into_iter())
        .chain(indexes.into_iter().flat_map(|ix| ix.values()))
        .filter_map(|i| i.as_str().map(str::to_string))
        .collect()
}

/// The highest `_mdb_catalog` RecordId in use (0 for an empty catalog):
/// the next row takes one more.
pub fn max_catalog_id(session: &Session) -> Result<i64> {
    let cur = session.open_cursor(CATALOG_TABLE, None)?;
    if cur.prev()? {
        Ok(cur.get_key_q()?)
    } else {
        Ok(0)
    }
}

/// Write `_mdb_catalog` row `id`.
pub fn write_entry(session: &Session, id: i64, entry: &Document) -> Result<()> {
    let blob = encode_doc(entry)?;
    let cur = session.open_cursor(CATALOG_TABLE, None)?;
    cur.set_key_q(id);
    cur.set_value_u(&blob);
    cur.insert()?;
    Ok(())
}

/// Remove `_mdb_catalog` row `id`, if it is there.
pub fn remove_entry(session: &Session, id: i64) -> Result<()> {
    let cur = session.open_cursor(CATALOG_TABLE, None)?;
    cur.set_key_q(id);
    match cur.remove() {
        Ok(()) => Ok(()),
        Err(e) if e.is_not_found() => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// A catalog row as a document. mongod writes the partial filter of a
/// time-series index in two parts that can both be an `$and` (8.2.11), two
/// fields of one name, of which a [`Document`] keeps the last: here one
/// `$and` holds what both ask.
pub fn decode_row(bytes: &[u8]) -> Result<Document> {
    let mut row = decode_doc(bytes)?;
    const FILTER: &str = "partialFilterExpression";
    if !bytes.windows(FILTER.len()).any(|w| w == FILTER.as_bytes()) {
        return Ok(row);
    }
    let raw =
        bson::RawDocument::from_bytes(bytes).map_err(|e| StorageError::Bson(e.to_string()))?;
    let whole = |filter: &bson::RawDocument| -> Option<Document> {
        let mut clauses = Vec::new();
        let mut names = std::collections::HashSet::new();
        let mut twice = false;
        for field in filter {
            let (name, value) = field.ok()?;
            twice |= !names.insert(name.to_string());
            let value = bson::Bson::try_from(value.to_raw_bson()).ok()?;
            match (&*name, value) {
                ("$and", bson::Bson::Array(items)) => clauses.extend(items),
                (_, value) => clauses.push(bson::Bson::Document(
                    std::iter::once((name.to_string(), value)).collect(),
                )),
            }
        }
        twice.then(|| bson::doc! { "$and": clauses })
    };
    let raw_indexes = (raw.get_document("md").ok())
        .and_then(|md| md.get_array("indexes").ok())
        .into_iter()
        .flatten();
    let filters: Vec<Option<Document>> = raw_indexes
        .map(|ix| {
            let spec = ix.ok()?.as_document()?.get_document("spec").ok()?;
            whole(spec.get_document(FILTER).ok()?)
        })
        .collect();
    let indexes = (row.get_document_mut("md").ok()).and_then(|md| md.get_array_mut("indexes").ok());
    for (ix, filter) in indexes.into_iter().flatten().zip(filters) {
        let spec = ix
            .as_document_mut()
            .and_then(|ix| ix.get_document_mut("spec").ok());
        if let (Some(spec), Some(filter)) = (spec, filter) {
            spec.insert(FILTER, filter);
        }
    }
    Ok(row)
}

/// Read `_mdb_catalog` row `id`.
pub fn read_entry(session: &Session, id: i64) -> Result<Option<Document>> {
    let cur = session.open_cursor(CATALOG_TABLE, None)?;
    cur.set_key_q(id);
    match cur.search() {
        Ok(()) => Ok(Some(decode_row(&cur.get_value_u()?)?)),
        Err(e) if e.is_not_found() => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Every row of the catalog, in RecordId order: the order the collections
/// were created in, whatever they have been renamed to since.
pub fn all_entries(session: &Session) -> Result<Vec<Document>> {
    let cur = session.open_cursor(CATALOG_TABLE, None)?;
    let mut out = Vec::new();
    while cur.next()? {
        out.push(decode_row(&cur.get_value_u()?)?);
    }
    Ok(out)
}

/// The ident of the catalog row for `ns` (a namespace this server keeps no
/// placement for, as `local.oplog.rs`), read in `session`'s snapshot.
pub fn ident_of_ns(session: &Session, ns: &str) -> Result<Option<String>> {
    Ok(entry_of_ns(session, ns)?.and_then(|e| e.get_str("ident").ok().map(str::to_string)))
}

/// The catalog id (RecordId) of `ns`'s row, found by scanning the catalog.
pub fn catalog_id_of_ns(session: &Session, ns: &str) -> Result<Option<i64>> {
    let cur = session.open_cursor(CATALOG_TABLE, None)?;
    while cur.next()? {
        let entry = decode_row(&cur.get_value_u()?)?;
        if entry.get_str("ns") == Ok(ns) {
            return Ok(Some(cur.get_key_q()?));
        }
    }
    Ok(None)
}

/// The whole catalog row for `ns`, found by scanning the catalog.
pub fn entry_of_ns(session: &Session, ns: &str) -> Result<Option<Document>> {
    let cur = session.open_cursor(CATALOG_TABLE, None)?;
    while cur.next()? {
        let entry = decode_row(&cur.get_value_u()?)?;
        if entry.get_str("ns") == Ok(ns) {
            return Ok(Some(entry));
        }
    }
    Ok(None)
}

/// One index as mongod lists it in `md.indexes`: `{spec, ready, multikey,
/// multikeyPaths}`. `multikey_paths` holds, per key field, one byte per
/// path component, 1 where that component is an array (mongod's
/// `MultikeyPaths` as `binData`); `None` for an index kind mongod tracks no
/// paths for (`2d`, `hashed`, text, wildcard: measured 8.2.11, the entry has
/// no `multikeyPaths` field).
pub struct CatalogIndex {
    pub spec: Document,
    pub ready: bool,
    pub multikey: bool,
    pub multikey_paths: Option<Vec<(String, Vec<u8>)>>,
}

/// A collection's `_mdb_catalog` value, `{md: {ns, options, indexes},
/// idxIdent, ident, ns}`. [`laid_out`] puts its fields in the order mongod's
/// write of it would.
pub fn entry_doc(
    ns: &str,
    options: Document,
    indexes: &[CatalogIndex],
    ident: &str,
    idx_idents: &[(String, String)],
) -> Document {
    let indexes: Vec<Bson> = indexes
        .iter()
        .map(|ix| {
            let mut out = doc! {
                "spec": ix.spec.clone(),
                "ready": ix.ready,
                "multikey": ix.multikey,
            };
            if let Some(fields) = &ix.multikey_paths {
                let mut paths = Document::new();
                for (field, bytes) in fields {
                    paths.insert(
                        field.clone(),
                        Bson::Binary(bson::Binary {
                            subtype: bson::spec::BinarySubtype::Generic,
                            bytes: bytes.clone(),
                        }),
                    );
                }
                out.insert("multikeyPaths", paths);
            }
            Bson::Document(out)
        })
        .collect();
    let mut idx_ident = Document::new();
    for (name, ident) in idx_idents {
        idx_ident.insert(name.clone(), ident.clone());
    }
    doc! {
        "md": {"ns": ns, "options": options, "indexes": indexes},
        "idxIdent": idx_ident,
        "ident": ident,
        "ns": ns,
    }
}

/// `entry` with its top-level fields where mongod 8.2.11's write of it puts
/// them, given the row it replaces; `None` when that row says the same, and
/// there is nothing to write. mongod appends what it sets, then the old
/// row's other fields in their order:
/// - a new row is `ident, idxIdent, md, ns`;
/// - a metadata write (an index, a `collMod`) sets `md` and `idxIdent`; a
///   new collection with an index has had one;
/// - a rename sets `ns` and `md`.
pub fn laid_out(entry: &Document, have: Option<&Document>) -> Result<Option<Document>> {
    const NEW: [&str; 4] = ["ident", "idxIdent", "md", "ns"];
    let ordered = |first: &[&str], rest: &[&str]| {
        let mut out = Document::new();
        for k in first.iter().chain(rest) {
            if let Some(v) = entry.get(k).filter(|_| !out.contains_key(k)) {
                out.insert(*k, v.clone());
            }
        }
        out
    };
    // Every finished row has its `uuid`: one without is still being made,
    // by the `create` this write is part of.
    let made = |row: &&Document| {
        row.get_document("md")
            .and_then(|md| md.get_document("options"))
            .is_ok_and(|o| o.contains_key("uuid"))
    };
    let Some(have) = have.filter(made) else {
        let indexed = entry
            .get_document("idxIdent")
            .is_ok_and(|idx| !idx.is_empty());
        let set: &[&str] = if indexed { &["md", "idxIdent"] } else { &[] };
        return Ok(Some(ordered(set, &NEW)));
    };
    let old: Vec<&str> = have.keys().map(String::as_str).collect();
    // Compared as bytes: `Document`'s equality ignores field order, and the
    // order of an index's spec is part of what is kept (RM-734).
    if encode_doc(&ordered(&old, &NEW))? == encode_doc(have)? {
        return Ok(None);
    }
    let set = if have.get("ns") == entry.get("ns") {
        ["md", "idxIdent"]
    } else {
        ["ns", "md"]
    };
    Ok(Some(ordered(&set, &old)))
}

/// The per-field multikey path bytes mongod records for an index's key
/// pattern: one byte per dotted component of each field, 1 where the
/// component held an array. `array_components` names the components (by
/// field, then position) this server saw arrays at.
pub fn multikey_paths(
    key: &Document,
    array_components: &[(String, usize)],
) -> Vec<(String, Vec<u8>)> {
    key.keys()
        .map(|field| {
            let mut bytes = vec![0u8; field.split('.').count()];
            for (f, i) in array_components {
                if f == field && *i < bytes.len() {
                    bytes[*i] = 1;
                }
            }
            (field.clone(), bytes)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partial_filter_of_two_ands_keeps_both() {
        let and = |clauses: Vec<Document>| {
            let mut a = bson::RawArrayBuf::new();
            for c in clauses {
                a.push(bson::RawDocumentBuf::try_from(&c).unwrap());
            }
            a
        };
        let mut filter = bson::RawDocumentBuf::new();
        filter.append("$and", and(vec![bson::doc! {"meta": {"$gt": 1}}]));
        filter.append("$and", and(vec![bson::doc! {"control.max.x": {"$gt": 2}}]));
        let mut spec = bson::RawDocumentBuf::new();
        spec.append("name", "i");
        spec.append("partialFilterExpression", filter);
        let mut ix = bson::RawDocumentBuf::new();
        ix.append("spec", spec);
        let mut indexes = bson::RawArrayBuf::new();
        indexes.push(ix);
        let mut md = bson::RawDocumentBuf::new();
        md.append("indexes", indexes);
        let mut row = bson::RawDocumentBuf::new();
        row.append("md", md);
        let read = decode_row(row.as_bytes()).unwrap();
        assert_eq!(
            read,
            bson::doc! {"md": {"indexes": [{"spec": {
                "name": "i",
                "partialFilterExpression": {"$and": [
                    {"meta": {"$gt": 1}}, {"control.max.x": {"$gt": 2}},
                ]},
            }}]}}
        );
    }

    #[test]
    fn idents_are_named_as_mongod_names_them() {
        let ident = new_collection_ident();
        assert!(ident.starts_with("collection-"));
        let uuid = &ident["collection-".len()..];
        let parts: Vec<_> = uuid.split('-').map(str::len).collect();
        assert_eq!(parts, [8, 4, 4, 4, 12]);
        assert_ne!(ident, new_collection_ident());
    }

    #[test]
    fn an_entry_has_mongods_fields_in_mongods_order() {
        let e = entry_doc(
            "app.c",
            doc! {"uuid": 1},
            &[CatalogIndex {
                spec: doc! {"v": 2, "key": {"_id": 1}, "name": "_id_"},
                ready: true,
                multikey: false,
                multikey_paths: Some(multikey_paths(&doc! {"_id": 1}, &[])),
            }],
            "collection-x",
            &[("_id_".into(), "index-y".into())],
        );
        assert_eq!(
            e.keys().collect::<Vec<_>>(),
            ["md", "idxIdent", "ident", "ns"]
        );
        let md = e.get_document("md").unwrap();
        assert_eq!(md.keys().collect::<Vec<_>>(), ["ns", "options", "indexes"]);
        let ix = md.get_array("indexes").unwrap()[0].as_document().unwrap();
        assert_eq!(
            ix.keys().collect::<Vec<_>>(),
            ["spec", "ready", "multikey", "multikeyPaths"]
        );
    }

    #[test]
    fn a_row_is_laid_out_as_mongods_write_of_it() {
        let row = |ns: &str, indexed: bool, size: i32| {
            let idx = if indexed {
                doc! {"a_1": "index-a"}
            } else {
                doc! {}
            };
            doc! {
                "md": {"ns": ns, "options": {"uuid": 1, "size": size}},
                "idxIdent": idx, "ident": "collection-x", "ns": ns,
            }
        };
        let keys = |d: &Document| d.keys().cloned().collect::<Vec<_>>();
        let put = |e: &Document, have: Option<&Document>| laid_out(e, have).unwrap();

        let new = put(&row("a.c", false, 1), None).unwrap();
        assert_eq!(keys(&new), ["ident", "idxIdent", "md", "ns"]);
        // Nothing changed: nothing to write, whatever the row's order.
        assert_eq!(put(&row("a.c", false, 1), Some(&new)), None);
        let renamed = put(&row("a.d", false, 1), Some(&new)).unwrap();
        assert_eq!(keys(&renamed), ["ns", "md", "ident", "idxIdent"]);
        let changed = put(&row("a.d", false, 2), Some(&renamed)).unwrap();
        assert_eq!(keys(&changed), ["md", "idxIdent", "ns", "ident"]);
        let indexed = put(&row("a.c", true, 1), None).unwrap();
        assert_eq!(keys(&indexed), ["md", "idxIdent", "ident", "ns"]);
        // A row with no uuid is one its create is still making.
        let half = doc! {"md": {"options": {}}, "idxIdent": {}, "ident": "x", "ns": "a.c"};
        assert_eq!(
            keys(&put(&row("a.c", false, 1), Some(&half)).unwrap()),
            keys(&new)
        );
    }

    #[test]
    fn multikey_paths_mark_the_array_components() {
        let key = doc! {"a.b": 1, "c": 1};
        assert_eq!(
            multikey_paths(&key, &[("a.b".into(), 1)]),
            vec![("a.b".to_string(), vec![0, 1]), ("c".to_string(), vec![0])]
        );
    }
}
