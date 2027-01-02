//! `secantusd-mdb --repair`: mongod's `--repair`, over this store's layout.
//!
//! mongod 8.2.11 `--repair` (measured 2026-10-26) opens the store, and for
//! each table runs WiredTiger's `verify`; a table that fails it is salvaged
//! (`WT_SESSION::salvage`: the file rebuilt from whatever of it still reads
//! back, the rest discarded). Then it validates every collection against its
//! indexes, rebuilding the indexes of a collection whose records were
//! salvaged or whose indexes disagree with them, and exits 0. Its log names
//! each step: `Verify succeeded. Not salvaging.` / `Verify failed. Running a
//! salvage operation.` for a table, `Repairing collection` and then either
//! `Validate did not make any repairs` or an index build for a collection.
//!
//! Here every collection's documents, `_id` index and other indexes are
//! tables of their own (`collection-<UUID>`, `index-<UUID>`), beside the
//! registry tables, the catalog and the oplog, so:
//!
//! 1. Every table is verified, and salvaged when that fails, on a bare
//!    WiredTiger connection before the store is opened -- `verify` and
//!    `salvage` need a table nobody else has open, and opening the store
//!    reads its tables. A store whose WiredTiger metadata itself is damaged
//!    (`WT_TRY_SALVAGE` at open) is opened with `salvage=true` first.
//! 2. The store is opened, which replays the oplog as after a crash.
//! 3. Every collection is checked against its indexes; a collection whose
//!    documents table was salvaged, or whose indexes (the `_id` index
//!    included) were in a salvaged table, or whose check finds an entry
//!    missing or extra, has its `_id` index and its other indexes rebuilt from
//!    its documents.
//!
//! Two documents a salvage brought back with the same `_id` (a deleted one
//! resurrected beside its replacement) keep the earlier one, in RecordId
//! order; the other is moved to `local.lost_and_found.<collection UUID>`,
//! as mongod's repair moves a record whose keys conflict
//! (`moveRecordToLostAndFound`, RM-318). It is copied there before it is
//! removed from its collection, so a crash between the two leaves it in
//! both, never in neither.

use super::*;

/// What a repair found and did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RepairReport {
    /// Tables that passed `verify`.
    pub verified: Vec<String>,
    /// Tables that failed it and were salvaged.
    pub salvaged: Vec<String>,
    /// Whether WiredTiger's own metadata had to be salvaged to open.
    pub metadata_salvaged: bool,
    /// Collections whose indexes were rebuilt, as `db.coll`.
    pub rebuilt: Vec<String>,
    /// Documents moved to `local.lost_and_found.<uuid>` for sharing an `_id`
    /// with an earlier one.
    pub duplicate_ids: u64,
    /// The `lost_and_found` collections they were moved to, as `local.coll`.
    pub lost_and_found: Vec<String>,
}

/// Repair the store at `home`, opened with `opts` (as the server would open
/// it), reporting each step to `log`. The store is closed again on return.
pub fn repair(
    home: &str,
    opts: &StorageOptions,
    log: &mut dyn FnMut(&str),
) -> Result<RepairReport> {
    if !std::path::Path::new(home).is_dir() {
        return Err(StorageError::Internal(format!(
            "Data directory {home} not found. Create the missing directory or specify another \
             path using --storage-path"
        )));
    }
    let mut report = RepairReport::default();
    let config = opts
        .wt_config
        .clone()
        .unwrap_or_else(|| DEFAULT_CONFIG.to_string());
    verify_and_salvage(home, &config, &mut report, log)?;

    let storage = Storage::open_with_options(home, opts)?;
    let salvaged = |t: &str| report.salvaged.iter().any(|s| s == t);
    let shared_index_salvaged = salvaged(IDX_TABLE);
    let mut rebuilt = Vec::new();
    let mut duplicates = 0u64;
    for db in storage.list_databases()? {
        for coll in storage.list_collections(&db)? {
            let ns = format!("{db}.{coll}");
            log(&format!("Repairing collection {ns}"));
            let check = storage.check_collection(&db, &coll)?;
            let inconsistent = check_disagrees(&check);
            let table = storage.collection_table_name(&db, &coll)?;
            let table_salvaged = table.as_deref().is_some_and(salvaged)
                || storage
                    .index_table_names(&db, &coll)?
                    .iter()
                    .any(|t| salvaged(t));
            if shared_index_salvaged || table_salvaged || inconsistent {
                let moved = storage.duplicate_id_records(&db, &coll)?;
                if !moved.is_empty() {
                    let uuid: [u8; 16] = storage
                        .collection_uuid(&db, &coll)?
                        .try_into()
                        .map_err(|_| StorageError::Internal(format!("{ns} has no UUID")))?;
                    let lost = format!("lost_and_found.{}", mdb_catalog::uuid_string(&uuid));
                    for (recordid, blob) in &moved {
                        storage.insert_one("local", &lost, blob)?;
                        storage.remove_record_for_repair(&db, &coll, recordid)?;
                    }
                    log(&format!(
                        "Moved {} documents of {ns} that share an _id with an earlier one to \
                         local.{lost}",
                        moved.len()
                    ));
                    duplicates += moved.len() as u64;
                    report.lost_and_found.push(format!("local.{lost}"));
                }
                duplicates += storage.rebuild_indexes(&db, &coll)?;
                storage.reset_search_graphs(&db, &coll)?;
                log(&format!("Rebuilt the indexes of {ns}"));
                rebuilt.push(ns);
            } else {
                log(&format!("Validate did not make any repairs: {ns}"));
            }
        }
    }
    storage.close()?;
    drop(storage);
    report.rebuilt = rebuilt;
    report.duplicate_ids = duplicates;
    Ok(report)
}

/// Whether a `check_collection` found the indexes and documents apart.
fn check_disagrees(check: &Document) -> bool {
    check.get_i64("undecodable").unwrap_or(0) > 0
        || check
            .get_array("indexes")
            .into_iter()
            .flatten()
            .filter_map(Bson::as_document)
            .any(|ix| {
                ix.get_i64("missing").unwrap_or(0) > 0 || ix.get_i64("extra").unwrap_or(0) > 0
            })
}

/// Step 1: verify every table, salvaging each that fails, on a bare
/// connection.
fn verify_and_salvage(
    home: &str,
    config: &str,
    report: &mut RepairReport,
    log: &mut dyn FnMut(&str),
) -> Result<()> {
    // The same layout check and log location as `Storage::open`: a bare
    // connection that missed `journal/` would start a fresh log and skip
    // recovery of the real one.
    crate::store_format::prepare(std::path::Path::new(home))?;
    let config = crate::store_format::mongod_log_config(config);
    let config = config.as_str();
    let left_log = crate::store_format::newest_log(home, &None)?;
    let conn = match Connection::open(home, config) {
        Ok(conn) => conn,
        Err(e) if e.is_try_salvage() => {
            log("WiredTiger metadata corruption detected: opening with salvage=true");
            report.metadata_salvaged = true;
            Connection::open(home, &format!("{config},salvage=true"))?
        }
        Err(e) => return Err(e.into()),
    };
    // A store closed as a standalone's has no stable timestamp, and a
    // table salvaged under none cannot be verified again until a stable
    // one is set. Set one past every timestamp the tables hold, and close
    // without keeping it (`use_timestamp=false`): the repair leaves no
    // stable timestamp behind, as a standalone's close leaves none.
    if conn.query_timestamp("get=stable_timestamp")? == "0" {
        conn.close_unstable();
        conn.set_timestamp("oldest_timestamp=1,stable_timestamp=7fffffff00000000")?;
    }
    let session = conn.open_session()?;
    let mut tables = Vec::new();
    {
        let cursor = session.open_cursor("metadata:", None)?;
        cursor.set_key_s("table:");
        let mut more = match cursor.search_near() {
            Ok(exact) if exact < 0 => cursor.next()?,
            Ok(_) => true,
            Err(e) if e.is_not_found() => false,
            Err(e) => return Err(e.into()),
        };
        while more {
            let key = cursor.get_key_s()?;
            if !key.starts_with("table:") {
                break;
            }
            tables.push(key);
            more = cursor.next()?;
        }
    }
    for table in tables {
        match session.verify(&table, None) {
            Ok(()) => {
                log(&format!("Verify succeeded. Not salvaging. {table}"));
                report.verified.push(table);
            }
            Err(e) if e.is_busy() => return Err(e.into()),
            Err(e) => {
                log(&format!(
                    "Verify failed ({e}). Running a salvage operation. {table}"
                ));
                session.salvage(&table, None)?;
                session.verify(&table, None)?;
                report.salvaged.push(table);
            }
        }
    }
    // This open is this server's own, and left every table as its last close
    // did: what that close says of them holds.
    if report.salvaged.is_empty() && !report.metadata_salvaged {
        let newest = crate::store_format::newest_log(home, &None)?;
        crate::sizes::SizeStorer::move_marker(&session, left_log, newest)?;
    }
    session.checkpoint(None)?;
    drop(session);
    drop(conn);
    Ok(())
}

impl Storage {
    /// Rebuild `db.coll`'s `_id` index and its other indexes from its
    /// The records of `db.coll` whose `_id` an earlier record (in RecordId
    /// order) already has, under the collection's collation: the ones a
    /// repair moves to `lost_and_found`, with their documents (RM-318).
    pub fn duplicate_id_records(&self, db: &str, coll: &str) -> Result<Vec<(RecordId, Vec<u8>)>> {
        let session = self.conn.open_session()?;
        if index_table_of(&session, db, coll, ID_INDEX_NAME)?.is_none() {
            return Ok(Vec::new());
        }
        let shape = self.id_shape(&session, db, coll)?;
        let mut seen: HashSet<Vec<u8>> = HashSet::new();
        let mut out = Vec::new();
        self.visit_docs(&session, db, coll, |recordid, blob| {
            let Some(long) = recordid.as_long() else {
                return Ok(());
            };
            let doc = decode_doc(blob)?;
            let id = doc.get("_id").unwrap_or(&Bson::Null);
            let entry = shape
                .id_entry(id, long)
                .map_err(|_| StorageError::UnsupportedId)?;
            if !seen.insert(entry.key) {
                out.push((recordid.clone(), blob.to_vec()));
            }
            Ok(())
        })?;
        Ok(out)
    }

    /// Remove the record `recordid` of `db.coll` from its documents table
    /// alone, logging no entry: a repair's move of a duplicate, whose index
    /// entries the rebuild that follows makes again (RM-318).
    pub fn remove_record_for_repair(
        &self,
        db: &str,
        coll: &str,
        recordid: &RecordId,
    ) -> Result<()> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let ns_lock = self.coll_lock(db, coll);
        let _c = ns_lock.lock().unwrap_or_else(|e| e.into_inner());
        let _untimestamped = untimestamped();
        let session = self.conn.open_session()?;
        begin_untimestamped(&session, self.timestamped)?;
        let removed = (|| -> Result<()> {
            let cur = open_doc_cursor(&session, db, coll, None)?;
            cur.set_key_ssq(db, coll, recordid);
            cur.search()?;
            let blob = cur.get_value_u()?.to_vec();
            cur.remove()?;
            self.sizes
                .adjust(&session, db, coll, Delta::remove(cur.stored_len(&blob)));
            Ok(())
        })();
        match removed {
            Ok(()) => commit_untimestamped(&session),
            Err(e) => {
                session.rollback_transaction(None)?;
                Err(e)
            }
        }
    }

    /// documents, as a repair does. Answers how many documents were left out
    /// of the `_id` index for sharing an `_id` with an earlier one (lowest
    /// RecordId first). Not oplogged: nothing a change stream should see.
    pub fn rebuild_indexes(&self, db: &str, coll: &str) -> Result<u64> {
        self.rebuild_indexes_of(db, coll, true)
    }

    /// `reIndex`'s rebuild: every index but `_id`, which is emptied and
    /// filled again in several transactions and so cannot be rebuilt under
    /// readers (a repair has none). Each is dropped and built again from its
    /// options, its spec written in creation order, as mongod writes it.
    pub fn rebuild_secondary_indexes(&self, db: &str, coll: &str) -> Result<()> {
        self.rebuild_indexes_of(db, coll, false).map(|_| ())
    }

    /// Bring index `name` of `(db, coll)` to exactly the entries its documents
    /// give it: SQL's `REINDEX`. The entries are corrected in place, by
    /// difference, and not dropped and built again: a transaction whose
    /// snapshot is older than rows other transactions have committed would
    /// build an index without them, where a difference between the entries
    /// and the documents of one snapshot leaves theirs alone. It is also
    /// safe under readers, which never see an entry missing that was there.
    ///
    /// Answers how many entries it wrote or removed. A unique index over
    /// documents that share a key is a [`StorageError::DuplicateKey`], and
    /// is left as it was. An index not ready is not touched. The caller
    /// keeps other transactions from writing the collection meanwhile.
    pub fn correct_index(&self, db: &str, coll: &str, name: &str) -> Result<u64> {
        /// The most entries one transaction outside a user's writes.
        const CHUNK: usize = 1000;
        // One this transaction built over rows its snapshot does not see has
        // entries no document of the snapshot gives it, and is as built.
        if !latest_rows::index_within_snapshot(db, coll, name) {
            return Ok(0);
        }
        // Its table holds a graph, and not an entry for each document.
        let vector = |ix: &Document| {
            ix.get_str("name") == Ok(name) && ix.contains_key(vector_index::VECTOR_OPT)
        };
        if self.list_indexes_shared(db, coll)?.iter().any(vector) {
            return Err(StorageError::Internal(format!(
                "the vector index {name:?} is dropped and built again, not corrected"
            )));
        }
        let _planner = PlannerScope::new();
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let ns_lock = self.coll_lock(db, coll);
        let _c = ns_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (wanting, stale) = self.retry_write_conflicts("correct_index", || {
            let session = self.op_session()?;
            // One snapshot for the documents and the entries.
            self.with_statement_txn(&session, || self.index_faults(&session, db, coll, name))
        })?;
        let changed = (wanting.len() + stale.len()) as u64;
        let write = |wanting: &[EntryKey], stale: &[EntryKey]| {
            self.retry_write_conflicts("correct_index", || {
                let session = self.op_session()?;
                self.with_statement_txn(&session, || {
                    let cur = open_index_cursor(&session, db, coll, name, Some("overwrite=false"))?;
                    for entry in wanting {
                        if !self.put_index_entry(&session, &cur, db, coll, name, entry)? {
                            cur.reset()?;
                            cur.set_key_u(&entry.key);
                            cur.set_value_u(&entry.note);
                            cur.update()?;
                        }
                    }
                    for entry in stale {
                        self.drop_index_entry(&session, &cur, db, coll, name, &entry.key)?;
                    }
                    Ok(())
                })
            })
        };
        // Writing one twice changes nothing, so a crash between two chunks
        // leaves an index the next run finishes.
        for chunk in wanting.chunks(CHUNK) {
            write(chunk, &[])?;
        }
        for chunk in stale.chunks(CHUNK) {
            write(&[], chunk)?;
        }
        Ok(changed)
    }

    /// What is wrong with index `name` in `session`'s snapshot: the entries
    /// it lacks or holds with another value, and the ones no document gives
    /// it.
    fn index_faults(
        &self,
        session: &Session,
        db: &str,
        coll: &str,
        name: &str,
    ) -> Result<(Vec<EntryKey>, Vec<EntryKey>)> {
        let entries = if name == ID_INDEX_NAME {
            if index_table_of(session, db, coll, name)?.is_none() {
                return Ok((Vec::new(), Vec::new()));
            }
            self.id_index_entries(session, db, coll)?
        } else {
            let Some((_, key, mut options)) = self
                .iter_indexes(session, db, coll)?
                .into_iter()
                .find(|(n, _, o)| n == name && index_ready(o))
            else {
                return Ok((Vec::new(), Vec::new()));
            };
            for stamp in BUILD_STAMPS {
                options.remove(*stamp);
            }
            let collation = options
                .get_document("collation")
                .ok()
                .and_then(secantus_core::collation::parse);
            let order = index_bindata_order(&options);
            let mut stored = options.clone();
            self.plan_index_entries(
                &|| self.scan_docs(session, db, coll),
                db,
                coll,
                name,
                &key,
                &options,
                &mut stored,
                order,
                parse_geo_2d(&key, &options),
                parse_geo_sphere(&key, &options),
                collation,
            )?
            .map(|plan| plan.entries)
            .unwrap_or_default()
        };
        // The first of several with one key is the entry, as a build writes
        // them.
        let mut expected: HashMap<Vec<u8>, Vec<u8>> = HashMap::with_capacity(entries.len());
        for e in entries {
            expected.entry(e.key).or_insert(e.note);
        }
        let (mut wanting, mut stale) = (Vec::new(), Vec::new());
        let cur = open_index_cursor(session, db, coll, name, None)?;
        while cur.next()? {
            let (key, held) = (cur.get_key_u()?, cur.get_value_u()?);
            match expected.remove(&key) {
                Some(note) if note == held => {}
                Some(note) => wanting.push(EntryKey { key, note }),
                None => {
                    let entry = EntryKey { key, note: held };
                    // A wildcard index's metadata keys are no document's.
                    if name == ID_INDEX_NAME || !is_metadata_entry(&entry) {
                        stale.push(entry);
                    }
                }
            }
        }
        wanting.extend(
            expected
                .into_iter()
                .map(|(key, note)| EntryKey { key, note }),
        );
        wanting.sort_by(|a, b| a.key.cmp(&b.key));
        Ok((wanting, stale))
    }

    /// The `_id` index's entry for every document, two of one `_id` a
    /// [`StorageError::DuplicateKey`].
    fn id_index_entries(&self, session: &Session, db: &str, coll: &str) -> Result<Vec<EntryKey>> {
        let shape = self.id_shape(session, db, coll)?;
        let mut seen: HashSet<Vec<u8>> = HashSet::new();
        let mut out = Vec::new();
        self.visit_docs(session, db, coll, |recordid, blob| {
            let Some(long) = recordid.as_long() else {
                return Ok(());
            };
            let doc = decode_doc(blob)?;
            let entry = shape
                .id_entry(doc.get("_id").unwrap_or(&Bson::Null), long)
                .map_err(|_| StorageError::UnsupportedId)?;
            if !seen.insert(entry.key.clone()) {
                return Err(StorageError::DuplicateKey(Box::new(UniqueConflict::new(
                    format!("{db}.{coll}"),
                    ID_INDEX_NAME,
                    &bson::doc! {"_id": 1},
                    &doc,
                    &entry.key,
                    None,
                ))));
            }
            out.push(EntryKey {
                key: entry.key,
                note: entry.value,
            });
            Ok(())
        })?;
        Ok(out)
    }

    /// Write `entries` to the emptied `_id` index `table`, in one
    /// transaction. The first document with an `_id` keeps it; the number of
    /// later ones is returned.
    fn write_id_entries(
        &self,
        session: &Session,
        table: &str,
        db: &str,
        coll: &str,
        entries: &[(Vec<u8>, Vec<u8>)],
    ) -> Result<u64> {
        begin_untimestamped(session, self.timestamped)?;
        let written = (|| -> Result<u64> {
            let cur = session.open_cursor(table, None)?;
            let mut duplicates = 0u64;
            for (key, value) in entries {
                cur.set_key_u(key);
                match cur.search() {
                    Ok(()) => {
                        duplicates += 1;
                        continue;
                    }
                    Err(e) if e.is_not_found() => {}
                    Err(e) => return Err(e.into()),
                }
                cur.set_key_u(key);
                cur.set_value_u(value);
                cur.insert()?;
                self.sizes.adjust(
                    session,
                    db,
                    coll,
                    Delta::entries(ID_INDEX_NAME, key.len() as i64),
                );
            }
            Ok(duplicates)
        })();
        match written {
            Ok(duplicates) => {
                commit_untimestamped(session)?;
                Ok(duplicates)
            }
            Err(e) => {
                session.rollback_transaction(None)?;
                Err(e)
            }
        }
    }

    fn rebuild_indexes_of(&self, db: &str, coll: &str, with_id: bool) -> Result<u64> {
        let _planner = PlannerScope::new();
        note_planner_write();
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let ns_lock = self.coll_lock(db, coll);
        let _c = ns_lock.lock().unwrap_or_else(|e| e.into_inner());
        let _gen = self.ddl_generation_scope();
        // Every write here logs no entry and is untimestamped, as mongod's
        // repair writes (RM-746).
        let _untimestamped = untimestamped();
        let session = self.conn.open_session()?;
        // Every index is built again in build order, so the in-memory order
        // a `collMod` moved them to is gone (mongod 8.2.11, RM-790).
        if let Ok(uuid) = collection_uuid(&session, db, coll) {
            self.index_order
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&uuid);
        }

        // The `_id` index: emptied, then one entry per document.
        let id_table = if with_id {
            index_table_of(&session, db, coll, ID_INDEX_NAME)?
        } else {
            None
        };
        if let Some(table) = &id_table {
            loop {
                begin_untimestamped(&session, self.timestamped)?;
                let removed = (|| -> Result<usize> {
                    let cur = session.open_cursor(table, None)?;
                    let mut keys = Vec::new();
                    let mut more = cur.next()?;
                    while more && keys.len() < PURGE_CHUNK_MAX_ROWS {
                        keys.push(cur.get_key_u()?);
                        more = cur.next()?;
                    }
                    let del = session.open_cursor(table, None)?;
                    let mut bytes = 0i64;
                    for k in &keys {
                        del.set_key_u(k);
                        del.remove()?;
                        bytes += k.len() as i64;
                    }
                    self.sizes
                        .adjust(&session, db, coll, Delta::entries(ID_INDEX_NAME, -bytes));
                    Ok(keys.len())
                })();
                match removed {
                    Ok(n) => {
                        commit_untimestamped(&session)?;
                        if n < PURGE_CHUNK_MAX_ROWS {
                            break;
                        }
                    }
                    Err(e) => {
                        session.rollback_transaction(None)?;
                        return Err(e);
                    }
                }
            }
        }
        // The documents are read in one session and their entries written in
        // another, a chunk at a time: a collection larger than memory must
        // still be repairable (#2921).
        let mut duplicates = 0u64;
        if let Some(table) = &id_table {
            let shape = self.id_shape(&session, db, coll)?;
            let reader = self.conn.open_session()?;
            let mut chunk: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
            self.visit_docs(&reader, db, coll, |recordid, blob| {
                let doc = decode_doc(blob)?;
                // A clustered collection has no `_id_` table to rebuild.
                let Some(long) = recordid.as_long() else {
                    return Ok(());
                };
                let entry = shape
                    .id_entry(doc.get("_id").unwrap_or(&Bson::Null), long)
                    .map_err(|_| StorageError::UnsupportedId)?;
                chunk.push((entry.key, entry.value));
                if chunk.len() >= PURGE_CHUNK_MAX_ROWS {
                    duplicates += self.write_id_entries(&session, table, db, coll, &chunk)?;
                    chunk.clear();
                }
                Ok(())
            })?;
            duplicates += self.write_id_entries(&session, table, db, coll, &chunk)?;
        }

        // Every other index, as a build makes one:
        // its catalog row, entries and claims dropped, then built again.
        let mut indexes: Vec<(String, Document, Document)> = Vec::new();
        {
            let cur = session.open_cursor(IDX_TABLE, None)?;
            cur.set_key_sss(db, coll, "");
            let mut more = match cur.search_near() {
                Ok(cmp) if cmp < 0 => cur.next()?,
                Ok(_) => true,
                Err(e) if e.is_not_found() => false,
                Err(e) => return Err(e.into()),
            };
            while more {
                let (d, c, name) = cur.get_key_sss()?;
                if d != db || c != coll {
                    break;
                }
                let blob = cur.get_value_u()?;
                if !blob.is_empty() && name != ID_INDEX_NAME && !search_index::is_search_row(&name)
                {
                    let payload = decode_doc(&blob)?;
                    let key = payload.get_document("key").cloned().unwrap_or_default();
                    let mut options = payload.get_document("options").cloned().unwrap_or_default();
                    for stamp in BUILD_STAMPS {
                        options.remove(*stamp);
                    }
                    indexes.push((name, key, options));
                }
                more = cur.next()?;
            }
        }
        for (name, key, options) in &indexes {
            begin_untimestamped(&session, self.timestamped)?;
            let outcome = (|| -> Result<()> {
                let c = session.open_cursor(IDX_TABLE, None)?;
                c.set_key_sss(db, coll, name);
                c.search()?;
                c.remove()?;
                // Its entries are in a table of its own: dropped (once this
                // commits), and a new one built.
                self.unplace_index(&session, db, coll, name)?;
                self.create_index_in_txn(&session, db, coll, name, key, options, false)?;
                Ok(())
            })();
            match outcome {
                Ok(()) => commit_untimestamped(&session)?,
                Err(e) => {
                    session.rollback_transaction(None)?;
                    return Err(e);
                }
            }
        }
        Ok(duplicates)
    }
}

#[cfg(test)]
mod correct_index_tests {
    use super::*;

    /// `db.c` with three documents, an index on `a` that is `unique` or not,
    /// and the index's entries tampered with by `f`.
    fn damaged(
        dir: &std::path::Path,
        unique: bool,
        name: &str,
        f: impl Fn(&Storage, &Session, &Cursor, Vec<(Vec<u8>, Vec<u8>)>),
    ) -> Storage {
        let st = Storage::open(dir.to_str().unwrap()).unwrap();
        let docs = [1, 2, 3].map(|i| encode_doc(&bson::doc! {"_id": i, "a": i}).unwrap());
        let (_, errors) = st.insert("db", "c", docs.to_vec(), true).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        st.create_index(
            "db",
            "c",
            "a_1",
            &bson::doc! {"a": 1},
            &bson::doc! {"unique": unique},
        )
        .unwrap();
        {
            let session = st.conn.open_session().unwrap();
            let cur =
                open_index_cursor(&session, "db", "c", name, Some("overwrite=false")).unwrap();
            let mut held = Vec::new();
            while cur.next().unwrap() {
                held.push((cur.get_key_u().unwrap(), cur.get_value_u().unwrap()));
            }
            assert_eq!(held.len(), 3);
            // The `_id` index of a store of timestamped tables takes a write
            // with no timestamp only from a transaction that says so.
            begin_untimestamped(&session, st.timestamped).unwrap();
            f(&st, &session, &cur, held);
            commit_untimestamped(&session).unwrap();
        }
        st
    }

    fn rows(st: &Storage, name: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
        let session = st.conn.open_session().unwrap();
        let cur = open_index_cursor(&session, "db", "c", name, None).unwrap();
        let mut out = Vec::new();
        while cur.next().unwrap() {
            out.push((cur.get_key_u().unwrap(), cur.get_value_u().unwrap()));
        }
        out
    }

    #[test]
    fn lost_stale_and_mistyped_entries_are_corrected() {
        for name in ["a_1", ID_INDEX_NAME] {
            let dir = tempfile::tempdir().unwrap();
            let was = std::cell::RefCell::new(Vec::new());
            let st = damaged(dir.path(), true, name, |st, session, cur, held| {
                // The first lost, the second under a key no document has,
                // the third with another value.
                for (key, _) in &held {
                    st.drop_index_entry(session, cur, "db", "c", name, key)
                        .unwrap();
                }
                let mut stray = held[1].0.clone();
                stray.push(9);
                for (key, note) in [(stray, held[1].1.clone()), (held[2].0.clone(), vec![7; 9])] {
                    let entry = EntryKey { key, note };
                    assert!(st
                        .put_index_entry(session, cur, "db", "c", name, &entry)
                        .unwrap());
                }
                *was.borrow_mut() = held;
            });
            let sized = st.sizes.get("db", "c");
            assert_eq!(st.correct_index("db", "c", name).unwrap(), 4, "{name}");
            assert_eq!(rows(&st, name), *was.borrow(), "{name}");
            assert_ne!(st.sizes.get("db", "c"), sized);
            assert_eq!(st.correct_index("db", "c", name).unwrap(), 0, "{name}");
        }
    }

    /// The entry lost, the unique index let a second document of the value
    /// in: that is reported, and nothing is written.
    #[test]
    fn a_unique_index_over_a_duplicate_is_refused_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let st = damaged(dir.path(), true, "a_1", |st, session, cur, held| {
            st.drop_index_entry(session, cur, "db", "c", "a_1", &held[0].0)
                .unwrap();
        });
        let twin = encode_doc(&bson::doc! {"_id": 4, "a": 1}).unwrap();
        let (_, errors) = st.insert("db", "c", vec![twin], true).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        let before = rows(&st, "a_1");
        let err = st.correct_index("db", "c", "a_1").unwrap_err();
        assert!(matches!(err, StorageError::DuplicateKey(_)), "{err:?}");
        assert_eq!(rows(&st, "a_1"), before);
        st.delete_by_id("db", "c", &Bson::Int32(4)).unwrap();
        assert_eq!(st.correct_index("db", "c", "a_1").unwrap(), 1);
        assert_eq!(rows(&st, "a_1").len(), 3);
    }
}
