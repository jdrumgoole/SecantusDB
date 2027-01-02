//! The store's on-disk format: what a store directory must hold before
//! WiredTiger is opened on it, and the refusal of a store in an older layout.
//!
//! SecantusDB stores are moving to mongod's own layout
//! (`tasks/mongod-storage-model-plan.md`), so a mongod 8.2 can open them and
//! SecantusDB can open mongod's. A store therefore carries mongod's
//! `storage.bson`, keeps WiredTiger's log in `journal/` (snappy-compressed,
//! as mongod's), and is written by a WiredTiger built as mongod builds it
//! (`WT_STANDALONE_BUILD=OFF`).
//!
//! That WiredTiger refuses the files of the earlier layout outright (their
//! btree version is 2.1, it reads only 1.1; it answers `EACCES`). So the
//! layout is checked HERE, from the directory listing, before
//! `wiredtiger_open`: an old store gets a message naming what to do, never
//! WiredTiger's error.
//!
//! [`FORMAT_FILE`] records the layout version of a store SecantusDB wrote.
//! mongod ignores the file. A store without it but with `storage.bson` was
//! written by mongod.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::Path;

use bson::doc;

use secantus_wt::fs::Files;

use crate::{Result, StorageError};

/// The layout version this build writes and reads. Every change to the
/// on-disk layout moves it on (each phase of the storage-model plan does),
/// and a store at any other version is refused.
///
/// 16: a compound index's keys are mongod's (fields of one array element by
/// element). 17: a PostgreSQL timestamp's key has its microseconds. A store in
/// format 15 or 16 is read, and its indexes re-keyed as it opens
/// ([`StoreKind::Upgrade`]), unless it holds SQL tables: it is then refused.
pub const STORE_FORMAT_VERSION: u32 = 17;

/// The earliest version this build opens: from it on the layout is this one's,
/// and without SQL tables only index entries differ.
pub const REKEYED_FORMAT_VERSION: u32 = 15;

/// The file holding [`STORE_FORMAT_VERSION`] in a SecantusDB-written store.
pub const FORMAT_FILE: &str = "secantus.format";

/// mongod's `storage.bson` file name.
pub const STORAGE_BSON: &str = "storage.bson";

/// mongod's lock file in its `--dbpath`.
const MONGOD_LOCK: &str = "mongod.lock";

/// The directory WiredTiger keeps its log in, as mongod's `--dbpath` does.
pub const JOURNAL_DIR: &str = "journal";

/// WiredTiger's own table of what the store holds: there from the moment the
/// store is one.
pub(crate) const METADATA_FILE: &str = "WiredTiger.wt";

/// The last releases that read the earlier layout, named in the refusal.
const LAST_OLD_LAYOUT_RELEASES: &str = "secantusd-mdb 0.5.3-beta.198 or secantusd-pg 0.1.0-beta.20";

/// The bytes of mongod 8.2.11's `storage.bson` (measured in the plan's phase
/// 0b): `{storage: {engine: "wiredTiger", options: {directoryPerDB: false,
/// directoryForIndexes: false, groupCollections: false}}}`.
pub fn mongod_storage_bson() -> Vec<u8> {
    let d = doc! {
        "storage": {
            "engine": "wiredTiger",
            "options": {
                "directoryPerDB": false,
                "directoryForIndexes": false,
                "groupCollections": false,
            },
        },
    };
    secantus_core::bsondoc::to_vec(&d).expect("a fixed document always encodes")
}

/// What [`prepare`] found at `home`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreKind {
    /// No store yet: [`prepare`] laid out a new one.
    Created,
    /// A store this build wrote, at [`STORE_FORMAT_VERSION`].
    Current,
    /// A store a build from [`REKEYED_FORMAT_VERSION`] on wrote. The open re-keys
    /// its indexes and then [`mark_opened`] moves it on.
    Upgrade,
    /// A store mongod wrote (`storage.bson`, no [`FORMAT_FILE`]) holding
    /// nothing [`catalog_findings`] refuses, or one whose log needs
    /// recovery first (a killed mongod), which is checked once WiredTiger
    /// has recovered it. The open builds this server's registry from
    /// mongod's catalog, and [`mark_opened`] writes the format file once
    /// it has succeeded (mongod ignores the file).
    Mongod,
}

/// Check the store at `home` before WiredTiger opens it, and lay out a new
/// one: `journal/`, `storage.bson` and [`FORMAT_FILE`].
///
/// Refuses, with what to do, a store in the earlier SecantusDB layout, one
/// at another layout version, and one mongod wrote that holds something
/// this server cannot serve, named ([`catalog_findings`]).
pub fn prepare(home: &Path) -> Result<StoreKind> {
    prepare_store(home, home.join(METADATA_FILE).exists())
}

/// [`prepare`], told whether WiredTiger's files are there: they need not be
/// in `home` ([`crate::StorageOptions::files`]).
pub(crate) fn prepare_store(home: &Path, has_wt: bool) -> Result<StoreKind> {
    let has_storage_bson = home.join(STORAGE_BSON).exists();
    let format = home.join(FORMAT_FILE);

    if !has_wt {
        if has_storage_bson && !format.exists() {
            // mongod writes storage.bson before WiredTiger's files; a
            // directory holding only that is still mongod's, and holds no
            // store to open.
            return Err(mongod_store(home, &[]));
        }
        fs::create_dir_all(home.join(JOURNAL_DIR)).map_err(|e| io_error(home, e))?;
        if !has_storage_bson {
            write_atomically(&home.join(STORAGE_BSON), &mongod_storage_bson())?;
        }
        write_atomically(&format, format!("{STORE_FORMAT_VERSION}\n").as_bytes())?;
        return Ok(StoreKind::Created);
    }

    if !has_storage_bson {
        return Err(StorageError::Internal(format!(
            "the store at {} was written by an earlier SecantusDB, whose on-disk layout \
             this build does not read (it moved to mongod's layout). Dump it with the \
             release that wrote it ({LAST_OLD_LAYOUT_RELEASES} or earlier): \
             `mongodump --uri <that server>` / `pg_dump`, then restore into a new store \
             with this build (`mongorestore` / `psql`).",
            home.display()
        )));
    }
    if !format.exists() {
        // mongod empties its lock file as it stops cleanly and leaves its
        // pid in it otherwise (its "Detected unclean shutdown"): a store it
        // was killed on needs log recovery, which read-only WiredTiger
        // refuses, so it is checked once it has been opened and recovered.
        let unclean = fs::metadata(home.join(MONGOD_LOCK)).is_ok_and(|m| m.len() > 0);
        if unclean {
            return Ok(StoreKind::Mongod);
        }
        return match mongod_store_findings(home) {
            Ok(findings) if !findings.is_empty() => Err(mongod_store(home, &findings)),
            // Nothing refused; or a log WiredTiger must recover before the
            // catalog can be read, checked again once it has.
            _ => Ok(StoreKind::Mongod),
        };
    }
    let text = fs::read_to_string(&format).map_err(|e| io_error(home, e))?;
    match text.trim().parse::<u32>() {
        Ok(STORE_FORMAT_VERSION) => {
            fs::create_dir_all(home.join(JOURNAL_DIR)).map_err(|e| io_error(home, e))?;
            Ok(StoreKind::Current)
        }
        Ok(REKEYED_FORMAT_VERSION..STORE_FORMAT_VERSION) => {
            fs::create_dir_all(home.join(JOURNAL_DIR)).map_err(|e| io_error(home, e))?;
            Ok(StoreKind::Upgrade)
        }
        Ok(other) => Err(StorageError::Internal(format!(
            "the store at {} is in SecantusDB store format {other}; this build reads \
             format {STORE_FORMAT_VERSION} only. Dump it with the build that wrote it, \
             then restore into a new store with this one.",
            home.display()
        ))),
        Err(_) => Err(StorageError::Internal(format!(
            "{} does not hold a SecantusDB store format version: {:?}",
            format.display(),
            text.trim()
        ))),
    }
}

/// The number of the newest file of WiredTiger's log in the store at `home`,
/// 0 with none. Every open of a store, by this server, mongod or any other,
/// begins a new one, so it tells whether another server opened the store
/// since this one closed it: a standalone mongod leaves no other trace, as
/// it writes no oplog.
pub(crate) fn newest_log(home: &str, files: &Option<Files>) -> Result<i64> {
    const PREFIX: &str = "WiredTigerLog.";
    let journal = Path::new(home).join(JOURNAL_DIR);
    let listed = match files {
        Some(files) => files.0.list(JOURNAL_DIR, PREFIX),
        None => fs::read_dir(&journal).and_then(|entries| {
            entries
                .map(|f| Ok(f?.file_name().to_string_lossy().into_owned()))
                .collect()
        }),
    };
    let names = match listed {
        Ok(names) => names,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(io_error(&journal, e)),
    };
    let number = |name: &String| name.strip_prefix(PREFIX)?.parse().ok();
    Ok(names.iter().filter_map(number).max().unwrap_or(0))
}

/// The WiredTiger connection config with the log moved to `journal/` and
/// snappy-compressed, as mongod opens it. Every `log=(...)` clause gains
/// `path` and `compressor` unless it already names them; a config without
/// one gets a logging clause of its own. An in-memory config is returned
/// unchanged: it has no log.
pub fn mongod_log_config(config: &str) -> String {
    if config.contains("in_memory=true") {
        return config.to_string();
    }
    let mut out = String::with_capacity(config.len() + 48);
    let mut rest = config;
    let mut found = false;
    while let Some(at) = rest.find("log=(") {
        // `statistics_log=(` and the like are not the log clause.
        let preceded_by_ident = rest[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let open = at + "log=(".len();
        out.push_str(&rest[..open]);
        rest = &rest[open..];
        if preceded_by_ident {
            continue;
        }
        found = true;
        let close = rest.find(')').unwrap_or(rest.len());
        let body = &rest[..close];
        let mut extra = String::new();
        if !body
            .split(',')
            .any(|kv| kv.trim_start().starts_with("path="))
        {
            extra.push_str("path=journal,");
        }
        if !body
            .split(',')
            .any(|kv| kv.trim_start().starts_with("compressor="))
        {
            extra.push_str(&format!("compressor={},", journal_compressor()));
        }
        if body.is_empty() {
            extra.pop();
        }
        out.push_str(&extra);
    }
    out.push_str(rest);
    if !found {
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(&format!(
            "log=(enabled=true,path=journal,compressor={})",
            journal_compressor()
        ));
    }
    out
}

/// The journal's compressor: snappy, mongod's default, or what
/// `SECANTUS_JOURNAL_COMPRESSOR` names (`secantusd-mdb
/// --wiredTigerJournalCompressor`, which takes mongod's four: none, snappy,
/// zlib, zstd; RM-10014).
fn journal_compressor() -> String {
    std::env::var("SECANTUS_JOURNAL_COMPRESSOR")
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "snappy".to_string())
}

/// The refusal of a store mongod wrote, naming what in it this server
/// cannot serve.
pub(crate) fn mongod_store(home: &Path, findings: &[String]) -> StorageError {
    let what = if findings.is_empty() {
        " It holds no WiredTiger store yet.".to_string()
    } else {
        format!(
            " It holds what this server cannot serve: {}.",
            findings.join("; ")
        )
    };
    StorageError::Internal(format!(
        "the store at {} was written by mongod.{what} Move the data with mongodump / \
         mongorestore.",
        home.display()
    ))
}

/// The refusal of a store this server wrote and mongod wrote to since,
/// naming what mongod added that this server cannot serve.
pub(crate) fn written_by_mongod_since(home: &Path, findings: &[String]) -> StorageError {
    StorageError::Internal(format!(
        "the store at {} was written by mongod since this server last closed it, and \
         holds what this server cannot serve: {}. Open it with mongod, or move the data \
         with mongodump / mongorestore.",
        home.display(),
        findings.join("; ")
    ))
}

/// Write [`FORMAT_FILE`] into a store mongod wrote, or one of
/// [`REKEYED_FORMAT_VERSION`], once this server has opened it: from then on
/// it is a store of this format.
pub fn mark_opened(home: &Path) -> Result<()> {
    write_atomically(
        &home.join(FORMAT_FILE),
        format!("{STORE_FORMAT_VERSION}\n").as_bytes(),
    )
}

/// The index kinds this server does not key as mongod does (storage-model
/// plan, phase 4), by the value naming them in an index's key pattern: a
/// store mongod wrote holding one is refused by name. `2d`, `2dsphere`
/// (version 3), text (version 3) and wildcard indexes are keyed as mongod
/// keys them and adopted (RM-775).
const UNSERVED_INDEX_KINDS: &[&str] = &["2dsphere_bucket", "columnstore"];

/// The collection options of a `_mdb_catalog` entry this server keeps and
/// serves: mongod's own (`uuid`, the oplog's `autoIndexId`), what `create`
/// and `collMod` persist here, and a clustered or time-series collection's.
const SERVED_COLLECTION_OPTIONS: &[&str] = &[
    "uuid",
    "autoIndexId",
    "capped",
    "size",
    "max",
    "clusteredIndex",
    "expireAfterSeconds",
    "validator",
    "validationLevel",
    "validationAction",
    "changeStreamPreAndPostImages",
    "timeseries",
    "collation",
    "storageEngine",
    "indexOptionDefaults",
];

/// The fields of an index spec this server keeps and serves.
const SERVED_INDEX_OPTIONS: &[&str] = &[
    "v",
    "key",
    "name",
    "unique",
    "prepareUnique",
    "sparse",
    "background",
    "partialFilterExpression",
    "expireAfterSeconds",
    "collation",
    "hidden",
    "2dsphereIndexVersion",
    "textIndexVersion",
    "weights",
    "default_language",
    "language_override",
    "bits",
    "min",
    "max",
    "finestIndexedLevel",
    "coarsestIndexedLevel",
    "wildcardProjection",
    "storageEngine",
];

/// What in a store mongod wrote this server cannot serve, named (plan
/// decision 10: refused by name when the store is opened, never skipped),
/// read without writing anything: WiredTiger is opened read-only, which it
/// refuses for a store whose log still needs recovery (a mongod that was
/// killed): `Err` with WiredTiger's answer then, and the store is checked
/// again once it has been opened and recovered ([`catalog_findings`]).
pub fn mongod_store_findings(home: &Path) -> std::result::Result<Vec<String>, String> {
    let config = mongod_log_config("readonly=true,cache_size=64M,log=(enabled=true)");
    let conn = secantus_wt::Connection::open(&home.to_string_lossy(), &config)
        .map_err(|e| e.to_string())?;
    let found = conn
        .open_session()
        .map_err(StorageError::from)
        .and_then(|session| catalog_findings(&session));
    Ok(match found {
        Ok(found) => found,
        Err(e) => vec![format!("a catalog this server could not read ({e})")],
    })
}

/// What in the store `session` reads this server cannot serve, named: a
/// replica-set configuration of more than one member, an index of a kind
/// this server does not key as mongod does, an index of another version
/// than 2, a collection or index option
/// it does not keep, an index of a time-series collection's buckets that no
/// index of the collection gives, a feature
/// compatibility version other than 8.2. Checked
/// whenever another server (mongod) wrote the store, before this server
/// writes to it.
pub(crate) fn catalog_findings(session: &secantus_wt::Session) -> Result<Vec<String>> {
    catalog_findings_after(
        session,
        &crate::adopt::Replayed::default(),
        &crate::adopt::Registry::default(),
    )
}

/// Whether `ident` is one mongod gives a table of `kind`, `collection` or
/// `index`: `<kind>-<unique>`, in a directory of its database's under
/// `directoryPerDB`, or `<kind>/<unique>` under `directoryForIndexes`. A row
/// that names another table, the catalog itself for one, had the server read
/// and write that table as the collection (#2960).
fn is_table_of(ident: &str, kind: &str) -> bool {
    let mut parts = ident.rsplit('/');
    let last = parts.next().unwrap_or("");
    let unique = match last.strip_prefix(kind).and_then(|r| r.strip_prefix('-')) {
        Some(unique) => unique,
        None if parts.next() == Some(kind) => last,
        None => return false,
    };
    !unique.is_empty() && !ident.contains(['\0', ':', '\\']) && !ident.contains("..")
}

/// [`catalog_findings`] of the catalog as crash recovery's replay leaves it:
/// an index or collection an oplog entry after the recovery point drops is
/// not judged, as mongod's restart replays the drop before it serves
/// anything (RM-756). Nor is an index, or a collection's options, that `ours`
/// lists as the catalog does: this server made it, and served it.
pub(crate) fn catalog_findings_after(
    session: &secantus_wt::Session,
    replayed: &crate::adopt::Replayed,
    ours: &crate::adopt::Registry,
) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut idents: Vec<(String, String)> = Vec::new();
    let mut named: HashSet<String> = HashSet::new();
    let cur = session.open_cursor("table:_mdb_catalog", None)?;
    let mut more = cur.next()?;
    while more {
        let entry = secantus_core::bsondoc::from_bytes(&cur.get_value_u()?)
            .map_err(|e| StorageError::Internal(format!("_mdb_catalog: {e}")))?;
        more = cur.next()?;
        let Ok(md) = entry.get_document("md") else {
            continue;
        };
        let ns = md.get_str("ns").unwrap_or("").to_string();
        if let Ok(ident) = entry.get_str("ident") {
            if !is_table_of(ident, "collection") {
                out.push(format!("{ns}'s table {ident:?}, which is no collection's"));
            } else if !named.insert(ident.to_string()) {
                out.push(format!("{ns}'s table {ident:?}, which is another's too"));
            } else {
                idents.push((ns.clone(), ident.to_string()));
            }
        }
        for (name, ident) in entry.get_document("idxIdent").into_iter().flatten() {
            let ident = ident.as_str().unwrap_or("");
            if !is_table_of(ident, "index") {
                out.push(format!(
                    "{ns}'s index {name}'s table {ident:?}, which is no index's"
                ));
            } else if !named.insert(ident.to_string()) {
                out.push(format!(
                    "{ns}'s index {name}'s table {ident:?}, which is another's too"
                ));
            }
        }
        if replayed.drops_collection(&ns) {
            continue;
        }
        // A time-series collection's buckets: each index is listed on the
        // collection on its own fields, which a key it cannot be is not.
        let ts = ns
            .split_once('.')
            .filter(|(_, c)| c.starts_with(secantus_core::viewdefs::BUCKETS_PREFIX))
            .and_then(|_| md.get_document("options").ok())
            .and_then(|o| o.get_document("timeseries").ok())
            .cloned();
        if let Ok(options) = md.get_document("options") {
            for (option, _) in options.iter().filter(|_| !ours.has_options(&ns, options)) {
                if !SERVED_COLLECTION_OPTIONS.contains(&option.as_str()) {
                    out.push(format!("{ns}'s collection option {option}"));
                }
            }
        }
        for ix in md.get_array("indexes").into_iter().flatten() {
            let Some(ix) = ix.as_document() else {
                continue;
            };
            let Ok(spec) = ix.get_document("spec") else {
                continue;
            };
            let name = spec.get_str("name").unwrap_or("");
            if replayed.drops_index(&ns, name) || ours.has_index(&ns, name, spec) {
                continue;
            }
            if let Some(ts) = &ts {
                if name != "_id_"
                    && secantus_core::viewdefs::collection_index_spec(spec, ts).is_none()
                {
                    out.push(format!(
                        "{ns}'s index {name}, keyed on the buckets as no index of the \
                         time-series collection is"
                    ));
                }
            }
            let version = spec.get("v").and_then(|v| match v {
                bson::Bson::Int32(n) => Some(i64::from(*n)),
                bson::Bson::Int64(n) => Some(*n),
                bson::Bson::Double(d) => Some(*d as i64),
                _ => None,
            });
            // Version 1 is keyed in version 1 keys, which this server writes
            // too, except for `_id_`, whose keys it reads as version 2's.
            let keyed = match version {
                Some(2) => true,
                Some(1) => name != "_id_",
                _ => false,
            };
            if !keyed {
                out.push(format!(
                    "{ns}'s index {name} of version {:?} (this server keys version 2, \
                     and version 1 but for _id)",
                    spec.get("v")
                ));
            }
            let Ok(key) = spec.get_document("key") else {
                continue;
            };
            let kind = key.iter().find_map(|(_, v)| {
                v.as_str()
                    .filter(|k| UNSERVED_INDEX_KINDS.contains(k))
                    .map(str::to_string)
            });
            if let Some(kind) = kind {
                out.push(format!("{ns}'s index {name} ({kind})"));
            }
            // A `2dsphere` or text index of a version this server does not
            // key (1 and 2 of either key by strings of their own).
            if key
                .values()
                .any(|v| matches!(v.as_str(), Some("2dsphere" | "text")))
            {
                if let Some(e) = crate::unsupported_index_type(key, spec) {
                    out.push(format!("{ns}'s index {name} ({e})"));
                }
            }
            for (option, _) in spec {
                if !SERVED_INDEX_OPTIONS.contains(&option.as_str()) {
                    out.push(format!("{ns}'s index {name}'s option {option}"));
                }
            }
        }
    }
    let docs = |ns: &str| -> Result<Vec<bson::Document>> {
        let Some((_, ident)) = idents.iter().find(|(n, _)| n == ns) else {
            return Ok(Vec::new());
        };
        let cur = session.open_cursor(&format!("table:{ident}"), None)?;
        let mut docs = Vec::new();
        let mut more = cur.next()?;
        while more {
            if let Ok(d) = secantus_core::bsondoc::from_bytes(&cur.get_value_u()?) {
                docs.push(d);
            }
            more = cur.next()?;
        }
        Ok(docs)
    };
    for config in docs("local.system.replset")? {
        // (One without `members` is no configuration: mongod writes none.)
        let Ok(members) = config.get_array("members").map(Vec::len) else {
            continue;
        };
        if members != 1 {
            out.push(format!(
                "a local.system.replset configuration of {members} members (set {:?}); a \
                 single-node server serves a set of one",
                config.get_str("_id").unwrap_or("")
            ));
        }
    }
    for v in docs("admin.system.version")? {
        if v.get_str("_id") == Ok("featureCompatibilityVersion")
            && (v.get_str("version") != Ok("8.2") || v.contains_key("targetVersion"))
        {
            out.push(format!(
                "a featureCompatibilityVersion of {:?} (this server serves 8.2)",
                v.get_str("version").unwrap_or("")
            ));
        }
    }
    Ok(out)
}

fn io_error(home: &Path, e: std::io::Error) -> StorageError {
    StorageError::Internal(format!("preparing the store at {}: {e}", home.display()))
}

/// Write `bytes` to `path` through a temporary file and a rename, and sync
/// both, so a crash leaves the old file or the new one, never part of one.
fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let home = path.parent().unwrap_or_else(|| Path::new("."));
    let run = || -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        if let Ok(dir) = fs::File::open(home) {
            // Persists the rename; not every platform can sync a directory.
            let _ = dir.sync_all();
        }
        Ok(())
    };
    run().map_err(|e| io_error(home, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// mongod does not start on a catalog row that names another table; this
    /// server took the catalog itself for the collection (#2960).
    #[test]
    fn a_row_that_names_another_table_is_a_finding() {
        let home = std::env::temp_dir().join(format!("secantus-idents-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        let conn = secantus_wt::Connection::open(&home.to_string_lossy(), "create").unwrap();
        let session = conn.open_session().unwrap();
        session
            .create("table:_mdb_catalog", "key_format=q,value_format=u")
            .unwrap();
        let cur = session.open_cursor("table:_mdb_catalog", None).unwrap();
        for (key, (coll, ident, index)) in [
            ("good", "collection-1", "index-1"),
            ("the_catalog", "_mdb_catalog", "index-2"),
            ("shared", "collection-1", "index-3"),
            ("bad_index", "collection-4", "sizeStorer"),
        ]
        .into_iter()
        .enumerate()
        {
            let ns = format!("app.{coll}");
            let row = bson::doc! {
                "md": {"ns": &ns, "options": {}, "indexes": []},
                "idxIdent": {"_id_": index}, "ns": &ns, "ident": ident,
            };
            cur.set_key_q(key as i64 + 1);
            cur.set_value_u(&bson::to_vec(&row).unwrap());
            cur.insert().unwrap();
        }
        drop(cur);
        assert_eq!(
            catalog_findings(&session).unwrap(),
            [
                "app.the_catalog's table \"_mdb_catalog\", which is no collection's",
                "app.shared's table \"collection-1\", which is another's too",
                "app.bad_index's index _id_'s table \"sizeStorer\", which is no index's",
            ]
        );
        drop(session);
        drop(conn);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn only_a_collections_table_is_a_collections() {
        for ident in [
            "collection-0-12",
            "collection-6f1e",
            "db/collection-1",
            "collection/7-8",
            "db/collection/7-8",
        ] {
            assert!(is_table_of(ident, "collection"), "{ident}");
            assert!(!is_table_of(ident, "index"), "{ident}");
        }
        for ident in [
            "_mdb_catalog",
            "sizeStorer",
            "secantus_docs",
            "",
            "collection-",
            "index-1",
            "x/_mdb_catalog",
            "../collection-1",
            "collection-1\0",
        ] {
            assert!(!is_table_of(ident, "collection"), "{ident}");
        }
    }

    #[test]
    fn storage_bson_is_mongods() {
        // 114 bytes, as mongod 8.2.11 writes it (phase 0b fixture).
        let bytes = mongod_storage_bson();
        assert_eq!(bytes.len(), 114);
        assert_eq!(&bytes[..4], &[0x72, 0, 0, 0]);
    }

    #[test]
    fn log_config_gains_journal_and_snappy() {
        assert_eq!(
            mongod_log_config("create,log=(enabled=true,file_max=128MB,prealloc=false),statistics=(fast)"),
            "create,log=(path=journal,compressor=snappy,enabled=true,file_max=128MB,prealloc=false),statistics=(fast)"
        );
        // Already named: left alone.
        assert_eq!(
            mongod_log_config("log=(enabled=true,path=elsewhere,compressor=zstd)"),
            "log=(enabled=true,path=elsewhere,compressor=zstd)"
        );
        // statistics_log is not the log clause.
        assert_eq!(
            mongod_log_config("statistics_log=(wait=0),log=(enabled=true)"),
            "statistics_log=(wait=0),log=(path=journal,compressor=snappy,enabled=true)"
        );
        assert_eq!(
            mongod_log_config("create"),
            "create,log=(enabled=true,path=journal,compressor=snappy)"
        );
        assert_eq!(
            mongod_log_config("create,in_memory=true"),
            "create,in_memory=true"
        );
    }

    #[test]
    fn a_new_store_is_laid_out_as_mongods() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(prepare(dir.path()).unwrap(), StoreKind::Created);
        assert!(dir.path().join(JOURNAL_DIR).is_dir());
        assert_eq!(
            fs::read(dir.path().join(STORAGE_BSON)).unwrap(),
            mongod_storage_bson()
        );
        assert_eq!(
            fs::read_to_string(dir.path().join(FORMAT_FILE)).unwrap(),
            format!("{STORE_FORMAT_VERSION}\n")
        );
    }

    #[test]
    fn an_old_layout_store_is_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("WiredTiger.wt"), b"").unwrap();
        let err = prepare(dir.path()).unwrap_err().to_string();
        assert!(err.contains("earlier SecantusDB"), "{err}");
        assert!(err.contains("0.5.3-beta.198"), "{err}");
    }

    #[test]
    fn a_mongod_store_is_opened_and_gets_no_format_file_before_it_opens() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("WiredTiger.wt"), b"").unwrap();
        fs::write(dir.path().join(STORAGE_BSON), mongod_storage_bson()).unwrap();
        // Read-only WiredTiger cannot read it: checked again once opened.
        assert_eq!(prepare(dir.path()).unwrap(), StoreKind::Mongod);
        assert!(!dir.path().join(FORMAT_FILE).exists());
        // A directory with mongod's storage.bson and nothing else.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(STORAGE_BSON), mongod_storage_bson()).unwrap();
        let err = prepare(dir.path()).unwrap_err().to_string();
        assert!(err.contains("written by mongod"), "{err}");
    }

    #[test]
    fn another_format_version_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("WiredTiger.wt"), b"").unwrap();
        fs::write(dir.path().join(STORAGE_BSON), mongod_storage_bson()).unwrap();
        fs::write(dir.path().join(FORMAT_FILE), "0\n").unwrap();
        let err = prepare(dir.path()).unwrap_err().to_string();
        assert!(err.contains("store format 0"), "{err}");
    }

    #[test]
    fn the_previous_layouts_are_refused_and_this_one_is_format_17() {
        // Format 16 kept a PostgreSQL timestamp key as its milliseconds alone;
        // format 17 has its microseconds in the key, and writes the bounds of
        // a `tstzrange` with their `+00`. A store with no SQL table in it is
        // opened (`Storage::upgrade_index_keys`).
        // Format 15 keyed a compound index over fields of one array with
        // the product of their values; format 16 keys them element by
        // element as mongod does. The layout is the same, so a format-15
        // store is opened and re-keyed rather than refused.
        // Format 14 keyed no document that holds nothing under the wildcard
        // field of a compound wildcard index, where mongod keys one whose
        // other fields are there (RM-1115); format 15 does, so a read
        // through such an index's leading fields misses no document.
        // Format 13 kept a SQL row's `xmin`, `cmin`, `xmax` and `ctid` as
        // `__sys_*` fields of its document; format 14 keeps them beside it,
        // in `secantus_pg_tuple_headers` (RP-1074).
        // Format 12 kept every PostgreSQL sequence's state (`last_value`,
        // `is_called`) in its row of the shared `__sql_sequences__`; format
        // 13 keeps it in the sequence's own relation, `__sql_seq_<oid>__`,
        // as PostgreSQL keeps it in the sequence's file (RP-1076).
        // Format 11 kept users and roles in `secantus_users` /
        // `secantus_roles`; format 12 keeps them in `admin.system.users` /
        // `admin.system.roles`, as mongod does (RM-744).
        // Format 10 keyed a `2d` index by a cell of its own (BinData subtype
        // 0, y first), a `2dsphere` index by a covering of every ancestor of
        // each cell (BinData) and a wildcard index by one null entry per
        // document; format 11 writes mongod's keys for all three.
        // Format 9 kept a drop's and a rename's pending work in
        // `secantus_drop_tombstones` and finished it at the next open; format
        // 10 does both in one transaction over the catalog, as mongod does,
        // and the table is gone.
        // Format 8 kept a view (and a time-series collection's own
        // namespace) as a collection with tables and an `_mdb_catalog` row,
        // and a multikey index held the whole leaf array as an entry besides
        // its elements; format 9 keeps a view as a `system.views` document
        // and an index holds mongod's keys only.
        // Format 7 kept the collection sizes in `secantus_size_storer`, keyed
        // by namespace (`key_format=SS`); format 8 keeps them in mongod's
        // `sizeStorer`, keyed by the ident's table URI, with only the index
        // bytes and the clean-close marker in this server's own table.
        // Format 6 held a document in its table as `[id_key length][id_key]
        // [BSON]`; format 7 stores the document alone, as mongod does.
        assert_eq!(STORE_FORMAT_VERSION, 17);
        for old in ["4", "5", "6", "7", "8", "9", "10", "11", "12", "13", "14"] {
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join("WiredTiger.wt"), b"").unwrap();
            fs::write(dir.path().join(STORAGE_BSON), mongod_storage_bson()).unwrap();
            fs::write(dir.path().join(FORMAT_FILE), format!("{old}\n")).unwrap();
            let err = prepare(dir.path()).unwrap_err().to_string();
            assert!(err.contains(&format!("store format {old}")), "{err}");
            assert!(err.contains("format 17 only"), "{err}");
        }
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("WiredTiger.wt"), b"").unwrap();
        fs::write(dir.path().join(STORAGE_BSON), mongod_storage_bson()).unwrap();
        for old in ["15\n", "16\n"] {
            fs::write(dir.path().join(FORMAT_FILE), old).unwrap();
            assert_eq!(prepare(dir.path()).unwrap(), StoreKind::Upgrade);
            // Only the open that finished re-keying moves it on.
            assert_eq!(
                fs::read_to_string(dir.path().join(FORMAT_FILE)).unwrap(),
                old
            );
            mark_opened(dir.path()).unwrap();
            assert_eq!(prepare(dir.path()).unwrap(), StoreKind::Current);
        }
    }
}
