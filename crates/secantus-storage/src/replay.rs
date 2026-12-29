//! Oplog replay for point-in-time recovery — the Rust port of
//! `secantus.oplog_replay` (`_apply_entry` / `replay` / `restore_to_timestamp`).
//!
//! Replays a stopped source database's oplog forward into a fresh target,
//! stopping at a target timestamp. Each entry is applied through the ordinary
//! `Storage` write paths (insert / update / delete / DDL) with oplog emission
//! suppressed (`set_enable_oplog(false)` on the owned target), so the documents,
//! indexes, and natural order are rebuilt exactly as they were produced live.
//! Updates carrying a `$v: 2` diff are rolled forward with
//! `secantus_core::diff::apply_update_description`.
//!
//! The on-disk + oplog formats are identical to the Python server, so this
//! restores a Python-written backup and vice versa.

use bson::{Bson, Document, Timestamp};
use secantus_core::vars::Vars;

use crate::{Storage, StorageError};

const READ_CHUNK: usize = 2000;

type Result<T> = std::result::Result<T, StorageError>;

/// Outcome of a replay: how much was applied and the position reached.
#[derive(Debug, Default)]
pub struct ReplayStats {
    pub ops_applied: u64,
    pub entries_seen: u64,
    pub last_seq: i64,
}

fn ns_split(ns: &str) -> (String, String) {
    match ns.split_once('.') {
        Some((db, coll)) => (db.to_string(), coll.to_string()),
        None => (ns.to_string(), String::new()),
    }
}

fn empty_doc() -> Vars {
    secantus_core::vars::Vars::new()
}

/// An index build entry's `indexBuildUUID`.
fn build_uuid(o: &Document) -> Option<[u8; 16]> {
    match o.get("indexBuildUUID") {
        Some(Bson::Binary(b)) => <[u8; 16]>::try_from(b.bytes.as_slice()).ok(),
        _ => None,
    }
}

/// A time-series collection's index is logged only as its buckets' (RM-740,
/// as mongod 8.2.11 logs it): replaying an index on `system.buckets.<name>`
/// also makes the collection's own, its key read back from the buckets'.
fn time_series_index(storage: &Storage, db: &str, coll: &str, spec: &Document) -> Result<()> {
    let Some(name) = coll.strip_prefix(secantus_core::viewdefs::BUCKETS_PREFIX) else {
        return Ok(());
    };
    let Ok(ts) = storage
        .get_collection_options(db, name)
        .map(|o| o.get_document("timeseries").cloned())
    else {
        return Ok(());
    };
    let Ok(ts) = ts else { return Ok(()) };
    let Some(own) = secantus_core::viewdefs::collection_index_spec(spec, &ts) else {
        return Ok(());
    };
    let (Ok(ix_name), Ok(key)) = (own.get_str("name"), own.get_document("key")) else {
        return Ok(());
    };
    let options: Document = own
        .iter()
        .filter(|(k, _)| !matches!(k.as_str(), "v" | "key" | "name"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    storage.create_index(db, name, ix_name, key, &options)?;
    Ok(())
}

/// The time-series collection whose buckets `db.coll` is, and its stored
/// `timeseries` options.
fn time_series_of<'a>(storage: &Storage, db: &str, coll: &'a str) -> Option<(&'a str, Document)> {
    let name = coll.strip_prefix(secantus_core::viewdefs::BUCKETS_PREFIX)?;
    let options = storage.get_collection_options(db, name).ok()?;
    let ts = options.get_document("timeseries").ok()?.clone();
    Some((name, ts))
}

/// Apply a `c` (command) oplog entry's `o` to the matching Storage DDL. Mirrors
/// the `c` shapes Storage emits (create / drop / dropDatabase / createIndexes /
/// dropIndexes / collMod / renameCollection).
fn apply_command(storage: &Storage, db: &str, o: &Document, ui: Option<&Bson>) -> Result<()> {
    if let Ok(coll) = o.get_str("create") {
        // Collection options (capped / size / max / validator / viewOn / …) ride
        // the create entry as siblings of `create`; reconstruct them. The
        // collection keeps the UUID its entry names (`ui`), as mongod's
        // oplog application creates it: its catalog entry needs one (mongod
        // 8.2.11 refuses a store whose collection has none, "MustDowngrade:
        // Collection does not have UUID in KVCatalog"), and change events
        // and resume tokens name it.
        let mut options = Document::new();
        if let Some(Bson::Binary(b)) = ui {
            if !o.contains_key("uuid") && o.get("viewOn").is_none() {
                options.insert("uuid", Bson::Binary(b.clone()));
            }
        }
        for (k, v) in o {
            if k.as_str() != "create" && k.as_str() != "idIndex" {
                options.insert(k.clone(), v.clone());
            }
        }
        // A time-series collection is logged as its buckets' create, with
        // the options mongod keeps for them (RM-740): the collection's own
        // definition is made first, then the buckets with theirs. Its view
        // document is the `system.views` insert that follows.
        if let Some(name) = coll.strip_prefix(secantus_core::viewdefs::BUCKETS_PREFIX) {
            if let Some((own, buckets)) =
                secantus_core::viewdefs::split_buckets_catalog_options(&options)
            {
                storage.create_collection_with_options(db, name, &own)?;
                storage.create_collection_with_options(db, coll, &buckets)?;
                return Ok(());
            }
        }
        storage.create_collection_with_options(db, coll, &options)?;
    } else if let Ok(coll) = o.get_str("drop") {
        // A time-series collection's drop is logged as its buckets'
        // (RM-740): the collection goes with them.
        match time_series_of(storage, db, coll) {
            Some((name, _)) => storage.drop_collection(db, name)?,
            None => storage.drop_collection(db, coll)?,
        };
    } else if o.contains_key("dropDatabase") {
        storage.drop_database(db)?;
    } else if let Ok(coll) = o.get_str("createIndexes") {
        if let Ok(indexes) = o.get_array("indexes") {
            for spec in indexes {
                let Bson::Document(spec) = spec else { continue };
                let (Ok(name), Ok(key)) = (spec.get_str("name"), spec.get_document("key")) else {
                    continue;
                };
                let options: Document = spec
                    .iter()
                    .filter(|(k, _)| !matches!(k.as_str(), "v" | "key" | "name"))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                storage.create_index(db, coll, name, key, &options)?;
                time_series_index(storage, db, coll, spec)?;
            }
        }
    } else if let Ok(coll) = o.get_str("startIndexBuild") {
        // A two-phase build (RM-187/RM-224): recorded, so the open restarts
        // it unless its commit or abort is replayed too.
        let indexes: Vec<Document> = o
            .get_array("indexes")
            .map(|a| a.iter().filter_map(|s| s.as_document().cloned()).collect())
            .unwrap_or_default();
        if let Some(uuid) = build_uuid(o) {
            storage.replay_start_index_build(db, coll, &uuid, &indexes)?;
        }
    } else if let Ok(coll) = o.get_str("commitIndexBuild") {
        // The build's indexes, created as `createIndexes` creates them.
        if let Ok(indexes) = o.get_array("indexes") {
            for spec in indexes {
                let Bson::Document(spec) = spec else { continue };
                let (Ok(name), Ok(key)) = (spec.get_str("name"), spec.get_document("key")) else {
                    continue;
                };
                let options: Document = spec
                    .iter()
                    .filter(|(k, _)| !matches!(k.as_str(), "v" | "key" | "name"))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                storage.create_index(db, coll, name, key, &options)?;
                time_series_index(storage, db, coll, spec)?;
            }
        }
        if let Some(uuid) = build_uuid(o) {
            storage.replay_end_index_build(&uuid)?;
        }
    } else if o.contains_key("abortIndexBuild") {
        if let Some(uuid) = build_uuid(o) {
            storage.replay_end_index_build(&uuid)?;
        }
    } else if let Ok(coll) = o.get_str("dropIndexes") {
        if let Ok(name) = o.get_str("index") {
            storage.drop_index(db, coll, name)?;
        }
    } else if let Ok(coll) = o.get_str("collMod") {
        // A `collMod {index: {name, expireAfterSeconds}}` retunes a TTL index;
        // everything else (validator / changeStreamPreAndPostImages / …) is a
        // plain option write. A time-series collection's is logged on its
        // buckets, as the command gave it (RM-740): the change is made to
        // the collection's own options, which theirs are derived from.
        let time_series = time_series_of(storage, db, coll);
        if let Ok(index) = o.get_document("index") {
            if let (Ok(name), Some(expiry)) = (
                index.get_str("name"),
                index
                    .get_i64("expireAfterSeconds")
                    .ok()
                    .or_else(|| index.get_i32("expireAfterSeconds").ok().map(i64::from)),
            ) {
                storage.set_index_expiry(db, coll, name, expiry)?;
            }
            if let Ok(name) = index.get_str("name") {
                let mut changed: Document = index
                    .iter()
                    .filter(|(k, _)| matches!(k.as_str(), "hidden" | "unique" | "prepareUnique"))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                // An index converted to unique is no longer preparing to be.
                if changed.get_bool("unique") == Ok(true) {
                    changed.insert("prepareUnique", false);
                }
                if !changed.is_empty() {
                    storage.set_index_options(db, coll, name, &changed)?;
                    // A time-series collection's index is its buckets' too.
                    if let Some((own, _)) = &time_series {
                        storage.set_index_options(db, own, name, &changed)?;
                    }
                }
            }
        }
        // `cappedSize` / `cappedMax` are recorded as the command named them;
        // the options they set are `size` / `max` (a `cappedMax` of 0 or less
        // is no limit, stored as 2147483647).
        let desc: Document = o
            .iter()
            .filter(|(k, _)| k.as_str() != "collMod" && k.as_str() != "index")
            .map(|(k, v)| match (k.as_str(), v) {
                ("cappedSize", Bson::Int64(n)) => ("size".to_string(), stored_int(*n)),
                ("cappedMax", Bson::Int64(n)) => (
                    "max".to_string(),
                    stored_int(if *n <= 0 { i64::from(i32::MAX) } else { *n }),
                ),
                ("timeseries", Bson::Document(change)) => (
                    k.clone(),
                    match &time_series {
                        Some((_, now)) => {
                            Bson::Document(secantus_core::viewdefs::changed_timeseries(now, change))
                        }
                        None => v.clone(),
                    },
                ),
                ("expireAfterSeconds", Bson::String(_)) => (k.clone(), Bson::Null),
                _ => (k.clone(), v.clone()),
            })
            .collect();
        if !desc.is_empty() {
            let target = time_series.as_ref().map_or(coll, |(name, _)| *name);
            storage.coll_mod(db, target, &desc)?;
        }
    } else if let Ok(rename_from) = o.get_str("renameCollection") {
        if let Ok(to) = o.get_str("to") {
            let (sdb, scoll) = ns_split(rename_from);
            let (ddb, dcoll) = ns_split(to);
            storage.rename_collection(&sdb, &scoll, &ddb, &dcoll, o.contains_key("dropTarget"))?;
        }
    }
    // Unknown commands (e.g. an internal noop wrapped as 'c') are ignored.
    Ok(())
}

/// Apply one oplog entry to `storage`. Returns `Ok(true)` if it mutated state.
/// `storage` must have oplog emission disabled so the write paths don't re-emit.
pub fn apply_entry(storage: &Storage, entry: &Document) -> Result<bool> {
    apply_entry_with(storage, entry, false)
}

/// `apply_entry` for a `COMMIT PREPARED` replay, where a write the live
/// transaction could not have made is an error, not something to tolerate:
/// an insert whose key now exists fails the commit (the record stays for a
/// `ROLLBACK PREPARED`). The PITR replay above keeps its tolerant shape.
pub fn apply_entry_strict(storage: &Storage, entry: &Document) -> Result<bool> {
    apply_entry_with(storage, entry, true)
}

fn apply_entry_with(storage: &Storage, entry: &Document, strict: bool) -> Result<bool> {
    let op = entry.get_str("op").unwrap_or("");
    if op == "n" {
        return Ok(false); // periodic noop — changes nothing
    }
    let ns = entry.get_str("ns").unwrap_or("");
    if op == "c" {
        let (db, _) = ns_split(ns);
        if let Ok(o) = entry.get_document("o") {
            apply_command(storage, &db, o, entry.get("ui"))?;
        }
        return Ok(true);
    }
    let (db, coll) = ns_split(ns);
    if coll == secantus_core::viewdefs::SYSTEM_VIEWS && apply_view_write(storage, &db, op, entry)? {
        return Ok(true);
    }
    match op {
        "i" => {
            let o = entry
                .get_document("o")
                .map_err(|_| StorageError::Internal("replay: insert entry missing o".into()))?;
            let mut buf = Vec::new();
            secantus_core::bsondoc::write(o, &mut buf)
                .map_err(|e| StorageError::Bson(e.to_string()))?;
            let _split = storage.replayed_row_split(&db, &coll, &buf)?;
            if strict {
                storage.insert_one(&db, &coll, &buf)?;
            } else {
                storage.insert(&db, &coll, vec![buf], true)?;
            }
            Ok(true)
        }
        "u" => {
            let id = match entry.get_document("o2").ok().and_then(|o2| o2.get("_id")) {
                Some(id) => id.clone(),
                None => return Ok(false),
            };
            let keeps_header = crate::tuple_headers::entry_keeps_header(ns, &id);
            let filter = bson::doc! { "_id": id };
            let o = entry
                .get_document("o")
                .map_err(|_| StorageError::Internal("replay: update entry missing o".into()))?;
            let post: Document = if o.get_i32("$v").ok() == Some(2) && o.contains_key("diff") {
                // An update whose entry does not write the row's header was
                // not the PostgreSQL server's: applied to the record as
                // stored, it leaves the header behind (RP-2125).
                let existing = {
                    let _stored = (!keeps_header).then(crate::tuple_headers::Unmerged::begin);
                    storage.find_matching(&db, &coll, &filter)?
                };
                let Some(blob) = existing.into_iter().next() else {
                    // In-order replay should never reach an update for a missing
                    // doc; tolerate rather than corrupt the restore.
                    return Ok(false);
                };
                let pre = secantus_core::bsondoc::from_bytes(&blob)
                    .map_err(|e| StorageError::Bson(e.to_string()))?;
                let diff = o.get_document("diff").unwrap();
                secantus_core::diff::apply_update_description(pre, diff)
                    .map_err(|_| StorageError::Internal("replay: diff apply fell back".into()))?
            } else {
                o.clone() // full-document replacement
            };
            let _split = {
                let mut buf = Vec::new();
                secantus_core::bsondoc::write(&post, &mut buf)
                    .map_err(|e| StorageError::Bson(e.to_string()))?;
                storage.replayed_row_split(&db, &coll, &buf)?
            };
            storage.update_matching(
                &db,
                &coll,
                &filter,
                &post,
                false,
                false,
                &[],
                &empty_doc(),
                None,
                // Replay re-applies a write that already passed validation when
                // it was first accepted, so no validator is enforced here.
                None,
                false,
            )?;
            Ok(true)
        }
        "d" => {
            let id = entry
                .get_document("o2")
                .ok()
                .and_then(|o2| o2.get("_id").cloned())
                .or_else(|| {
                    entry
                        .get_document("o")
                        .ok()
                        .and_then(|o| o.get("_id").cloned())
                });
            let Some(id) = id else { return Ok(false) };
            storage.delete_matching(
                &db,
                &coll,
                &bson::doc! { "_id": id },
                1,
                &empty_doc(),
                None,
            )?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// A plain view's DDL, which mongod 8.2.11 logs as the writes to its
/// database's `system.views` (RM-745): the insert of its definition creates
/// the view, an update replacing it is its `collMod`, its delete the drop.
/// Applied as that DDL, which writes the document itself. `false` for a
/// write that is not a plain view's (a time-series collection's document),
/// applied as the plain write it is.
fn apply_view_write(storage: &Storage, db: &str, op: &str, entry: &Document) -> Result<bool> {
    let o = entry.get_document("o").ok();
    let id = entry
        .get_document("o2")
        .ok()
        .and_then(|o2| o2.get_str("_id").ok())
        .or_else(|| o.and_then(|o| o.get_str("_id").ok()));
    let Some(name) = id.and_then(|id| id.strip_prefix(db)?.strip_prefix('.')) else {
        return Ok(false);
    };
    let options = |def: &Document| -> Option<Document> {
        let on = def.get_str("viewOn").ok()?;
        // A time-series collection's document: its definition comes from
        // its buckets' entries (RM-740).
        if on.strip_prefix(secantus_core::viewdefs::BUCKETS_PREFIX) == Some(name) {
            return None;
        }
        let mut opts = bson::doc! {
            "viewOn": on,
            "viewPipeline": def.get_array("pipeline").cloned().unwrap_or_default(),
        };
        if let Some(c) = def.get("collation") {
            opts.insert("collation", c.clone());
        }
        Some(opts)
    };
    match op {
        "i" => {
            let Some(opts) = o.and_then(options) else {
                return Ok(false);
            };
            if !storage.create_collection_with_options(db, name, &opts)? {
                storage.coll_mod(db, name, &opts)?;
            }
        }
        // A replacement: a view's definition is replaced whole.
        "u" => {
            let Some(opts) = o.filter(|o| !o.contains_key("$v")).and_then(options) else {
                return Ok(false);
            };
            storage.coll_mod(db, name, &opts)?;
        }
        "d" => {
            let plain = storage
                .get_collection_options(db, name)
                .is_ok_and(|o| crate::is_plain_view(&o));
            if !plain {
                return Ok(false);
            }
            storage.drop_collection(db, name)?;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// Is `entry` at or before the target? An entry past the bound stops replay.
/// Both `ts` and `wall` are shared across a transaction's statements, so the cut
/// never splits a transaction.
fn within_bound(entry: &Document, up_to_ts: Option<Timestamp>, up_to_wall_ms: Option<i64>) -> bool {
    if let Some(bound) = up_to_ts {
        if let Some(Bson::Timestamp(ts)) = entry.get("ts") {
            if (ts.time, ts.increment) > (bound.time, bound.increment) {
                return false;
            }
        }
    }
    if let Some(bound_ms) = up_to_wall_ms {
        if let Some(Bson::DateTime(dt)) = entry.get("wall") {
            if dt.timestamp_millis() > bound_ms {
                return false;
            }
        }
    }
    true
}

/// Apply `entry`'s operations in order with `apply`, which says whether an
/// operation changed anything, and count those that did. Every replay of the
/// oplog goes through here -- a restore, an archive's and a crash recovery --
/// because an operation cannot be replayed alone: whether an update keeps its
/// row's tuple header is for the whole entry to say (RP-2125, #3849).
pub(crate) fn replay_ops(
    entry: &Document,
    mut apply: impl FnMut(&Document) -> Result<bool>,
) -> Result<u64> {
    let ops = crate::oplog_entry::unwind(entry);
    let _replaying = crate::tuple_headers::Replaying::begin();
    let _scope = crate::tuple_headers::EntryScope::begin(&ops);
    let mut applied = 0;
    for op in &ops {
        applied += u64::from(apply(op)?);
    }
    Ok(applied)
}

/// Replay `source`'s oplog into `target` (which must have oplog emission
/// disabled), stopping before the first entry past the target time. When `carry`
/// is set, the in-bound rows are also collected (verbatim) for the caller to
/// re-import onto the target so the restored oplog timeline is preserved.
fn replay(
    source: &Storage,
    target: &Storage,
    up_to_ts: Option<Timestamp>,
    up_to_wall_ms: Option<i64>,
    carry: bool,
) -> Result<(ReplayStats, Vec<(i64, Document)>)> {
    let mut stats = ReplayStats::default();
    let mut carried: Vec<(i64, Document)> = Vec::new();
    let mut start = source.oplog_floor_seq()?;
    if start == 0 {
        return Ok((stats, carried));
    }
    'outer: loop {
        let batch = source.read_oplog(start, READ_CHUNK)?;
        if batch.is_empty() {
            break;
        }
        for (seq, blob) in &batch {
            let entry = secantus_core::bsondoc::from_bytes(blob)
                .map_err(|e| StorageError::Bson(e.to_string()))?;
            if !within_bound(&entry, up_to_ts, up_to_wall_ms) {
                break 'outer;
            }
            stats.entries_seen += 1;
            stats.last_seq = *seq;
            if carry {
                carried.push((*seq, entry.clone()));
            }
            stats.ops_applied += replay_ops(&entry, |op| apply_entry(target, op))?;
        }
        start = batch[batch.len() - 1].0 + 1;
    }
    Ok((stats, carried))
}

/// Replay a pre-built `(seq, entry)` list (already in ascending seq order) into
/// `target`, stopping before the first entry past the bound. Used by PITR v2
/// restore, whose rows are stitched from mixed sources (archived segments + base
/// snapshots) rather than streamed from one source oplog.
pub fn replay_entries(
    target: &Storage,
    rows: &[(i64, Document)],
    up_to_ts: Option<Timestamp>,
    up_to_wall_ms: Option<i64>,
    carry: bool,
) -> Result<(ReplayStats, Vec<(i64, Document)>)> {
    let mut stats = ReplayStats::default();
    let mut carried: Vec<(i64, Document)> = Vec::new();
    for (seq, entry) in rows {
        if !within_bound(entry, up_to_ts, up_to_wall_ms) {
            break;
        }
        stats.entries_seen += 1;
        stats.last_seq = *seq;
        if carry {
            carried.push((*seq, entry.clone()));
        }
        stats.ops_applied += replay_ops(entry, |op| apply_entry(target, op))?;
    }
    Ok((stats, carried))
}

/// Rebuild `target_dir` as the database was at the target time by replaying
/// `source_dir`'s oplog forward. `source_dir` is a stopped server's data
/// directory (or an extracted backup archive); `target_dir` must be fresh. With
/// no bound, the whole oplog is replayed ("latest"). Mirrors Python
/// `oplog_replay.restore_to_timestamp`.
pub fn restore_to_timestamp(
    source_dir: &str,
    target_dir: &str,
    up_to_ts: Option<Timestamp>,
    up_to_wall_ms: Option<i64>,
    carry_oplog: bool,
) -> Result<ReplayStats> {
    // A directory that holds no store has no oplog: opening it would make a
    // new store (whose own initiating no-op would then read as a history).
    // A backup extracted and never opened has `WiredTiger.backup` where a
    // store that has run has `WiredTiger.wt`: WiredTiger makes the one from
    // the other when it opens the directory.
    let source = std::path::Path::new(source_dir);
    if !source.join("WiredTiger.wt").exists() && !source.join("WiredTiger.backup").exists() {
        return Err(StorageError::Internal(format!(
            "source has no oplog to replay: {source_dir} holds no store"
        )));
    }
    let source = Storage::open(source_dir)?;
    let floor = source.oplog_floor_seq()?;
    if floor == 0 {
        return Err(StorageError::Internal(
            "source has no oplog to replay (was it created with enable_oplog?)".into(),
        ));
    }
    // An empty-base replay is exact only when the source oplog still reaches
    // its first entry (nothing was pruned from the front).
    if !source.oplog_reaches_genesis()? {
        return Err(StorageError::Internal(format!(
            "source oplog floor is position {floor}, past genesis (its oldest entry is not the \
             initiating set): it has been truncated from the front, so an empty-base replay \
             would be partial"
        )));
    }
    std::fs::create_dir_all(target_dir)
        .map_err(|e| StorageError::Internal(format!("restore: create target dir: {e}")))?;
    let mut target = Storage::open(target_dir)?;
    target.set_enable_oplog(false); // replay drives the write paths without re-emitting
    let (stats, carried) = replay(&source, &target, up_to_ts, up_to_wall_ms, carry_oplog)?;
    if carry_oplog && !carried.is_empty() {
        // Preserve the replayed oplog timeline: write the in-bound rows verbatim
        // (with pre-images) so a change stream on the restored server resumes
        // from a token minted before the restore point. Default (no carry) leaves
        // a fresh empty timeline, like mongorestore.
        let mut pre_images: std::collections::HashMap<(i64, i64), Vec<u8>> =
            std::collections::HashMap::new();
        for (seq, _) in &carried {
            for (index, pre) in source.read_preimages_of(*seq)? {
                pre_images.insert((*seq, index), pre);
            }
        }
        target.import_oplog_segment(&carried, &pre_images)?;
    }
    target.checkpoint()?;
    Ok(stats)
}

/// A collection option's integer as `create` / `collMod` store it: an int32
/// where it fits.
fn stored_int(n: i64) -> Bson {
    i32::try_from(n).map_or(Bson::Int64(n), Bson::Int32)
}
