//! The one-time re-keying of the indexes of a store a format-15 build wrote.
//! (One in format 16 has these keys already, and is walked all the same.)
//!
//! That format keyed a compound index over fields of one array
//! (`{"items.sku": 1, "items.qty": 1}`) with every value of each field
//! combined with every value of the others, and stopped at 10,000 keys, where
//! mongod keys the fields element by element. So its entries hold keys no
//! document has, and lack keys documents do have. A format-15 store is
//! therefore brought to mongod's keys as it opens, before it serves anything
//! and before the oplog is replayed onto it.
//!
//! The entries are corrected **in place**, by difference, and in batches, so
//! that opening a store takes memory for a batch and not for an index:
//!
//! 1. each index is walked, and an entry that is no key of the document it
//!    names (or names no document) is removed;
//! 2. the documents are walked, and the keys an index lacks are added;
//! 3. a unique index is walked once more, and two neighbouring entries with
//!    one value are reported.
//!
//! Each batch reads under a session of its own and writes in transactions of
//! at most [`CHUNK`], so no cursor or snapshot lives as long as the walk.
//! Running it again on a store it has already corrected, or one a crash left
//! part-way, changes only what is still wrong. The store keeps its format
//! number until the corrected entries are checkpointed, so a crash at any
//! point runs it again; only then is
//! [`crate::store_format::STORE_FORMAT_VERSION`] written.
//!
//! A unique index of such a store can hold two documents with one of mongod's
//! keys: a key past the 10,000th was never checked, and a sparse index lacked
//! the `(value, null)` keys. Both entries are written and the pair is
//! reported; `validate` reports it too.

use super::*;

/// How many entries one transaction of the correction writes or removes, and
/// how many one batch of an index walk reads.
const CHUNK: usize = 1000;

/// How many bytes of documents one batch of a collection walk holds (and never
/// more than [`CHUNK`] documents).
const DOC_BYTES: usize = 16 << 20;

/// How many keys, over all cached documents, a walk of an index keeps: the
/// entries of one document lie all through it.
const CACHED_KEYS: usize = 500_000;

/// How many duplicate pairs of one unique index are logged one by one.
const LOGGED_DUPLICATES: u64 = 5;

/// The keys of recently read documents, by RecordId: none for one that is gone
/// or outside the partial filter.
#[derive(Default)]
struct KeyCache {
    of: HashMap<RecordId, HashSet<Vec<u8>>>,
    held: usize,
}

/// The next documents of a collection after `after`, up to [`DOC_BYTES`].
fn doc_batch(
    session: &Session,
    db: &str,
    coll: &str,
    after: Option<&RecordId>,
) -> Result<Vec<ScannedDoc>> {
    let cur = match open_doc_cursor(session, db, coll, None) {
        Ok(c) => c,
        Err(e) if e.is_missing_table() => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut more = match after {
        Some(a) => cur.seek_gt(a)?,
        None => cur.first()?,
    };
    let mut out = Vec::new();
    let mut bytes = 0;
    while more && out.len() < CHUNK && bytes < DOC_BYTES {
        let (d, c, rid) = cur.get_key_ssq()?;
        if d != db || c != coll {
            break;
        }
        let value = cur.get_value_u()?;
        bytes += value.len();
        out.push((rid, value));
        more = cur.next()?;
    }
    Ok(out)
}

/// Whether the entries a format-15 build wrote for this index can differ from
/// mongod's: the index reads through a path, or has seen an array.
fn may_differ(key_spec: &Document, options: &Document) -> bool {
    options.get_bool("multikey").unwrap_or(false) || key_spec.keys().any(|f| f.contains('.'))
}

impl Storage {
    /// Refuse a store of an earlier format that holds SQL tables: a
    /// timestamp's key in it, a row's `_id` among them, lacks its microseconds.
    pub(crate) fn refuse_earlier_sql_tables(&self) -> Result<()> {
        for db in self.list_databases()? {
            let sql = self.list_collections(&db)?;
            if sql.iter().any(|c| c == "__sql_catalog__") {
                return Err(StorageError::Internal(format!(
                    "the store at {} holds SQL tables (database {db}) in an earlier \
                     SecantusDB store format; this build reads those in format {} only. \
                     Dump it with the build that wrote it, then restore into a new store \
                     with this one.",
                    self.home,
                    crate::store_format::STORE_FORMAT_VERSION,
                )));
            }
        }
        Ok(())
    }

    /// Correct every index of the store that [`may_differ`].
    pub(crate) fn upgrade_index_keys(&self) -> Result<()> {
        // Which indexes, from the registry: names only.
        let mut found: Vec<(String, String, String)> = Vec::new();
        {
            let session = self.conn.open_session()?;
            let cur = session.open_cursor(IDX_TABLE, None)?;
            let mut more = cur.next()?;
            while more {
                let (db, coll, name) = cur.get_key_sss()?;
                let blob = cur.get_value_u()?;
                if !blob.is_empty() && name != ID_INDEX_NAME {
                    let payload = decode_doc(&blob)?;
                    let key = payload.get_document("key").cloned().unwrap_or_default();
                    let options = payload.get_document("options").cloned().unwrap_or_default();
                    if may_differ(&key, &options) {
                        found.push((db, coll, name));
                    }
                }
                more = cur.next()?;
            }
        }
        for (db, coll, name) in found {
            self.upgrade_index(&db, &coll, &name).map_err(|e| {
                StorageError::Internal(format!(
                    "the index {name} of {db}.{coll} was written by an earlier build and \
                     could not be re-keyed: {e:?}. Open the store with the build that \
                     wrote it to drop or repair the index."
                ))
            })?;
        }
        Ok(())
    }

    fn upgrade_index(&self, db: &str, coll: &str, name: &str) -> Result<()> {
        let desc = {
            let session = self.conn.open_session()?;
            self.index_descs(&session, db, coll)?
                .into_iter()
                // A wildcard or `2d` index's keys did not change, and no
                // earlier format has a text or vector index.
                .find(|d| {
                    d.name == name
                        && d.wildcard.is_none()
                        && d.geo_2d.is_none()
                        && d.text.is_none()
                        && d.vector.is_none()
                })
        };
        let Some(desc) = desc else {
            return Ok(());
        };
        let removed = self.remove_stale_entries(db, coll, &desc)?;
        let added = self.add_missing_entries(db, coll, &desc)?;
        if desc.unique && desc.geo_sphere.is_none() {
            self.report_duplicates(db, coll, &desc)?;
        }
        if added + removed > 0 {
            eprintln!(
                "secantus-storage: re-keyed index {name} of {db}.{coll}: {added} entries \
                 added, {removed} removed"
            );
        }
        Ok(())
    }

    /// The next [`CHUNK`] entry keys of an index after `after`.
    fn entry_batch(
        &self,
        db: &str,
        coll: &str,
        name: &str,
        after: Option<&[u8]>,
    ) -> Result<Vec<Vec<u8>>> {
        let session = self.conn.open_session()?;
        let cur = open_index_cursor(&session, db, coll, name, None)?;
        let mut more = match after {
            Some(after) => seek_ge(&cur, after)?,
            None => cur.next()?,
        };
        let mut out = Vec::new();
        while more && out.len() < CHUNK {
            let key = cur.get_key_u()?.to_vec();
            if after != Some(key.as_slice()) {
                out.push(key);
            }
            more = cur.next()?;
        }
        Ok(out)
    }

    /// The document at `rid`, if there is one.
    fn doc_at(
        &self,
        session: &Session,
        db: &str,
        coll: &str,
        rid: &RecordId,
    ) -> Result<Option<Document>> {
        let cur = open_doc_cursor(session, db, coll, None)?;
        cur.set_key_ssq(db, coll, rid);
        match cur.search() {
            Ok(()) => Ok(Some(decode_doc(&cur.get_value_u()?)?)),
            Err(e) if e.is_not_found() => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// The entries the document `doc` at `rid` has in the index.
    fn entries_of(
        &self,
        doc: &Document,
        desc: &IndexDesc,
        rid: &RecordId,
    ) -> Result<Vec<EntryKey>> {
        if !self.doc_in_partial(doc, desc)? {
            return Ok(Vec::new());
        }
        let mut entries = self.packed_entry_keys(doc, desc, rid)?;
        entries.retain(|e| !is_metadata_entry(e));
        Ok(entries)
    }

    /// Remove every entry that is not a key of the document it names.
    fn remove_stale_entries(&self, db: &str, coll: &str, desc: &IndexDesc) -> Result<u64> {
        let mut cache = KeyCache::default();
        let mut after: Option<Vec<u8>> = None;
        let mut removed = 0u64;
        loop {
            let batch = self.entry_batch(db, coll, &desc.name, after.as_deref())?;
            let Some(last) = batch.last() else {
                return Ok(removed);
            };
            after = Some(last.clone());
            let mut stale: Vec<&[u8]> = Vec::new();
            let session = self.conn.open_session()?;
            for key in &batch {
                let Some(rid) = ixkeys::entry_rid(key, desc.rid_bytes) else {
                    return Err(StorageError::Internal(format!(
                        "an entry of index {} holds no RecordId",
                        desc.name
                    )));
                };
                if !cache.of.contains_key(&rid) {
                    let keys: HashSet<Vec<u8>> = match self.doc_at(&session, db, coll, &rid)? {
                        Some(doc) => self
                            .entries_of(&doc, desc, &rid)?
                            .into_iter()
                            .map(|e| e.key)
                            .collect(),
                        None => HashSet::new(),
                    };
                    if cache.held + keys.len() > CACHED_KEYS {
                        cache = KeyCache::default();
                    }
                    cache.held += keys.len().max(1);
                    cache.of.insert(rid.clone(), keys);
                }
                if !cache.of[&rid].contains(key) {
                    stale.push(key);
                }
            }
            if stale.is_empty() {
                continue;
            }
            self.upgrade_txn(&session, || {
                let cur =
                    open_index_cursor(&session, db, coll, &desc.name, Some("overwrite=false"))?;
                for key in &stale {
                    self.drop_index_entry(&session, &cur, db, coll, &desc.name, key)?;
                }
                Ok(())
            })?;
            removed += stale.len() as u64;
        }
    }

    /// Add the keys the documents have and the index lacks, and record what
    /// makes it multikey.
    fn add_missing_entries(&self, db: &str, coll: &str, desc: &IndexDesc) -> Result<u64> {
        let mut paths: Vec<Vec<String>> = vec![Vec::new(); desc.key_spec.len()];
        let mut multikey = false;
        let mut missing: Vec<EntryKey> = Vec::new();
        let mut added = 0u64;
        let mut after: Option<RecordId> = None;
        loop {
            let session = self.conn.open_session()?;
            let batch = doc_batch(&session, db, coll, after.as_ref())?;
            let Some(last) = batch.last() else {
                break;
            };
            after = Some(last.0.clone());
            for (rid, blob) in &batch {
                let doc = decode_doc(blob)?;
                if !self.doc_in_partial(&doc, desc)? {
                    continue;
                }
                let (makes, doc_paths) = desc.multikey_paths_of(&doc);
                multikey |= makes;
                for (have, add) in paths.iter_mut().zip(doc_paths) {
                    for path in add {
                        if !have.contains(&path) {
                            have.push(path);
                        }
                    }
                }
                {
                    let cur = open_index_cursor(&session, db, coll, &desc.name, None)?;
                    for entry in self.entries_of(&doc, desc, rid)? {
                        cur.reset()?;
                        cur.set_key_u(&entry.key);
                        match cur.search() {
                            Ok(()) => {}
                            Err(e) if e.is_not_found() => missing.push(entry),
                            Err(e) => return Err(e.into()),
                        }
                    }
                }
                while missing.len() >= CHUNK {
                    let rest = missing.split_off(CHUNK);
                    added += self.add_entries(&session, db, coll, &desc.name, &missing)?;
                    missing = rest;
                }
            }
            added += self.add_entries(&session, db, coll, &desc.name, &missing)?;
            missing.clear();
        }
        let session = self.conn.open_session()?;
        self.record_upgraded_paths(&session, db, coll, desc, multikey, &paths)?;
        Ok(added)
    }

    /// Write `entries` (at most [`CHUNK`]) in one transaction.
    fn add_entries(
        &self,
        session: &Session,
        db: &str,
        coll: &str,
        name: &str,
        entries: &[EntryKey],
    ) -> Result<u64> {
        if entries.is_empty() {
            return Ok(0);
        }
        self.upgrade_txn(session, || {
            let cur = open_index_cursor(session, db, coll, name, Some("overwrite=false"))?;
            for entry in entries {
                self.put_index_entry(session, &cur, db, coll, name, entry)?;
            }
            Ok(())
        })?;
        Ok(entries.len() as u64)
    }

    /// Log the pairs of documents that share a value of a unique index: its
    /// entries of one value are neighbours.
    fn report_duplicates(&self, db: &str, coll: &str, desc: &IndexDesc) -> Result<u64> {
        let mut after: Option<Vec<u8>> = None;
        let mut previous: Option<(Vec<u8>, RecordId)> = None;
        let mut found = 0u64;
        loop {
            let batch = self.entry_batch(db, coll, &desc.name, after.as_deref())?;
            let Some(last) = batch.last() else {
                break;
            };
            after = Some(last.clone());
            for key in &batch {
                let (Some(value), Some(rid)) = (
                    ixkeys::entry_prefix(key, desc.rid_bytes),
                    ixkeys::entry_rid(key, desc.rid_bytes),
                ) else {
                    continue;
                };
                if let Some((before, other)) = &previous {
                    if before == value && *other != rid {
                        found += 1;
                        if found <= LOGGED_DUPLICATES {
                            eprintln!(
                                "secantus-storage: unique index {} of {db}.{coll} holds a \
                                 duplicate key, which the build that wrote it did not check: \
                                 documents {other:?} and {rid:?}",
                                desc.name
                            );
                        }
                    }
                }
                previous = Some((value.to_vec(), rid));
            }
        }
        if found > 0 {
            eprintln!(
                "secantus-storage: unique index {} of {db}.{coll}: {found} duplicate keys in all \
                 (`validate` reports the index)",
                desc.name
            );
        }
        Ok(found)
    }

    /// Record what `multikeyPaths` the documents give the index, as mongod
    /// keeps them: added to what is there, never cleared -- except under a
    /// numeric path component, which the earlier build read as expanding an
    /// array where mongod reads a position.
    fn record_upgraded_paths(
        &self,
        session: &Session,
        db: &str,
        coll: &str,
        desc: &IndexDesc,
        multikey: bool,
        found: &[Vec<String>],
    ) -> Result<()> {
        let cur = session.open_cursor(IDX_TABLE, None)?;
        cur.set_key_sss(db, coll, &desc.name);
        match cur.search() {
            Ok(()) => {}
            Err(e) if e.is_not_found() => return Ok(()),
            Err(e) => return Err(e.into()),
        }
        let mut payload = decode_doc(&cur.get_value_u()?)?;
        let mut opts = payload.get_document("options").cloned().unwrap_or_default();
        let flagged = opts.get_bool("multikey").unwrap_or(false);
        // A geo index is flagged whatever its documents hold.
        if !multikey && !flagged {
            return Ok(());
        }
        let recorded = stored_multikey_paths(&opts, &desc.key_spec);
        let mut paths = recorded.clone();
        for ((field, have), add) in desc.key_spec.keys().zip(paths.iter_mut()).zip(found) {
            if field
                .split('.')
                .any(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_digit()))
            {
                have.clear();
            }
            for path in add {
                if !have.contains(path) {
                    have.push(path.clone());
                }
            }
            have.sort();
        }
        if flagged && paths == recorded {
            return Ok(());
        }
        opts.insert("multikey", Bson::Boolean(true));
        if desc.geo_sphere.is_some() || paths.iter().any(|p| !p.is_empty()) {
            let mut out = Document::new();
            for (field, parts) in desc.key_spec.keys().zip(paths) {
                out.insert(
                    field.clone(),
                    Bson::Array(parts.into_iter().map(Bson::String).collect()),
                );
            }
            opts.insert(MULTIKEY_PATHS, out);
        }
        payload.insert("options", Bson::Document(opts));
        let blob = encode_doc(&payload)?;
        self.upgrade_txn(session, || {
            let cur = session.open_cursor(IDX_TABLE, None)?;
            cur.set_key_sss(db, coll, &desc.name);
            cur.set_value_u(&blob);
            cur.update()?;
            sync_catalog_entry(session, db, coll)
        })
    }

    /// One untimestamped transaction of the correction.
    fn upgrade_txn(&self, session: &Session, write: impl FnOnce() -> Result<()>) -> Result<()> {
        begin_untimestamped(session, self.timestamped)?;
        match write() {
            Ok(()) => commit_untimestamped(session),
            Err(e) => {
                session.rollback_transaction(None)?;
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store_format::{FORMAT_FILE, REKEYED_FORMAT_VERSION, STORE_FORMAT_VERSION};
    use bson::doc;

    /// The index's entries, as keys.
    fn entries(storage: &Storage) -> BTreeSet<Vec<u8>> {
        let session = storage.conn.open_session().unwrap();
        let cur = open_index_cursor(&session, "db", "c", "xy", None).unwrap();
        let mut out = BTreeSet::new();
        let mut more = cur.next().unwrap();
        while more {
            out.insert(cur.get_key_u().unwrap().to_vec());
            more = cur.next().unwrap();
        }
        out
    }

    /// How many documents the router finds through the index.
    fn found(storage: &Storage, x: i32) -> usize {
        storage
            .find_matching("db", "c", &doc! {"a.x": x, "a.y": x})
            .unwrap()
            .len()
    }

    /// Whether `validate` finds the index right, and how many keys it has.
    fn keys_per_index(storage: &Storage) -> (bool, i64) {
        let report = storage.check_collection("db", "c").unwrap();
        let index = report
            .get_array("indexes")
            .unwrap()
            .iter()
            .filter_map(Bson::as_document)
            .find(|ix| ix.get_str("name") == Ok("xy"))
            .unwrap();
        let right = index.get_i64("missing") == Ok(0) && index.get_i64("extra") == Ok(0);
        (right, index.get_i64("keys").unwrap())
    }

    /// Give the store the entries a format-15 build wrote: every `x` with
    /// every `y`, the ones past the first hundred left out.
    fn as_format_15(storage: &Storage) {
        let session = storage.conn.open_session().unwrap();
        let desc = storage
            .index_descs(&session, "db", "c")
            .unwrap()
            .into_iter()
            .find(|d| d.name == "xy")
            .unwrap();
        let shape = desc.shape();
        let cur = open_index_cursor(&session, "db", "c", "xy", Some("overwrite=false")).unwrap();
        for (rid, blob) in storage
            .scan_docs_batch(&session, "db", "c", None, usize::MAX)
            .unwrap()
        {
            let doc = decode_doc(&blob).unwrap();
            let product =
                secantus_core::index_keys::combined_keys(&doc, &["a.x", "a.y"], false, 1_000_000)
                    .unwrap();
            storage
                .upgrade_txn(&session, || {
                    for entry in storage.packed_entry_keys(&doc, &desc, &rid)? {
                        storage.drop_index_entry(&session, &cur, "db", "c", "xy", &entry.key)?;
                    }
                    for values in product.iter().take(60) {
                        let entry = shape.entry(values, &rid).unwrap();
                        storage.put_index_entry(&session, &cur, "db", "c", "xy", &entry)?;
                    }
                    Ok(())
                })
                .unwrap();
        }
    }

    fn format_of(dir: &std::path::Path) -> u32 {
        std::fs::read_to_string(dir.join(FORMAT_FILE))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    #[test]
    fn a_format_15_store_is_rekeyed_as_it_opens() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_str().unwrap();
        let (correct, documents) = {
            let storage = Storage::open(home).unwrap();
            storage
                .create_index("db", "c", "xy", &doc! {"a.x": 1, "a.y": 1}, &doc! {})
                .unwrap();
            let pairs: Vec<Bson> = (0..30)
                .map(|i| Bson::Document(doc! {"x": i, "y": i}))
                .collect();
            let docs = [
                doc! {"_id": 1, "a": pairs},
                doc! {"_id": 2, "a": {"x": 1, "y": 1}},
            ];
            for d in &docs {
                storage
                    .insert_one("db", "c", &bson::to_vec(d).unwrap())
                    .unwrap();
            }
            let correct = entries(&storage);
            assert_eq!(keys_per_index(&storage), (true, 31));
            as_format_15(&storage);
            // What the earlier build's store looks like: a late element is
            // not there, and keys no document has are.
            assert_eq!(found(&storage, 29), 0);
            assert!(!keys_per_index(&storage).0);
            (correct, docs.len())
        };
        assert_eq!(documents, 2);
        std::fs::write(
            dir.path().join(FORMAT_FILE),
            format!("{REKEYED_FORMAT_VERSION}\n"),
        )
        .unwrap();
        {
            let storage = Storage::open(home).unwrap();
            assert_eq!(format_of(dir.path()), STORE_FORMAT_VERSION);
            assert_eq!(entries(&storage), correct);
            assert_eq!(keys_per_index(&storage), (true, 31));
            assert_eq!(found(&storage, 29), 1);
            // A crash part-way leaves the store at format 15 and partly
            // corrected: the next open finishes it.
            as_format_15(&storage);
        }
        std::fs::write(
            dir.path().join(FORMAT_FILE),
            format!("{REKEYED_FORMAT_VERSION}\n"),
        )
        .unwrap();
        let storage = Storage::open(home).unwrap();
        assert_eq!(entries(&storage), correct);
        assert_eq!(format_of(dir.path()), STORE_FORMAT_VERSION);
    }

    /// A row's key is not an index entry to correct: a store with SQL tables is
    /// left as it was for the build that wrote it.
    #[test]
    fn an_earlier_store_with_sql_tables_is_refused_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_str().unwrap();
        {
            let storage = Storage::open(home).unwrap();
            let table = bson::to_vec(&doc! {"_id": "t"}).unwrap();
            storage.insert_one("pg", "__sql_catalog__", &table).unwrap();
        }
        for earlier in REKEYED_FORMAT_VERSION..STORE_FORMAT_VERSION {
            std::fs::write(dir.path().join(FORMAT_FILE), format!("{earlier}\n")).unwrap();
            for _ in 0..2 {
                let refused = Storage::open(home).err().unwrap().to_string();
                assert!(refused.contains("holds SQL tables"), "{refused}");
                assert_eq!(format_of(dir.path()), earlier);
            }
        }
        std::fs::write(
            dir.path().join(FORMAT_FILE),
            format!("{STORE_FORMAT_VERSION}\n"),
        )
        .unwrap();
        assert!(Storage::open(home).is_ok());
    }

    /// A unique index of an earlier store can hold two documents with one of
    /// mongod's keys. `validate` says so, as mongod's does.
    #[test]
    fn a_duplicate_in_a_unique_index_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path().to_str().unwrap()).unwrap();
        storage
            .create_index("db", "c", "xy", &doc! {"a.x": 1, "a.y": 1}, &doc! {})
            .unwrap();
        for id in [1, 2] {
            let d = doc! {"_id": id, "a": [{"x": 1}, {"y": id}]};
            storage
                .insert_one("db", "c", &bson::to_vec(&d).unwrap())
                .unwrap();
        }
        // Make the index unique under the entries it has.
        {
            let session = storage.conn.open_session().unwrap();
            let cur = session.open_cursor(IDX_TABLE, None).unwrap();
            cur.set_key_sss("db", "c", "xy");
            cur.search().unwrap();
            let mut payload = decode_doc(&cur.get_value_u().unwrap()).unwrap();
            payload
                .get_document_mut("options")
                .unwrap()
                .insert("unique", true);
            let blob = encode_doc(&payload).unwrap();
            let write = session.open_cursor(IDX_TABLE, None).unwrap();
            storage
                .upgrade_txn(&session, || {
                    write.set_key_sss("db", "c", "xy");
                    write.set_value_u(&blob);
                    Ok(write.update()?)
                })
                .unwrap();
        }
        storage.ddl_generation.fetch_add(1, Ordering::AcqRel);
        let report = storage.check_collection("db", "c").unwrap();
        let why = report
            .get_array("indexes")
            .unwrap()
            .iter()
            .filter_map(Bson::as_document)
            .find_map(|ix| ix.get_str("duplicate").ok())
            .map(str::to_string);
        assert_eq!(
            why.as_deref(),
            Some(
                "Unique index 'xy' has duplicate key: { : 1, : null }, first record: \
                 RecordId(1), second record: RecordId(2)"
            )
        );
    }

    /// Many batches of documents and of entries: after the correction the
    /// index is, entry for entry, the one a build makes.
    #[test]
    fn several_batches_are_corrected_to_what_a_build_makes() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_str().unwrap();
        let spec = doc! {"a.x": 1, "a.y": 1};
        let documents = 3 * CHUNK as i32 / 10 + 7;
        {
            let storage = Storage::open(home).unwrap();
            storage
                .create_index("db", "c", "xy", &spec, &doc! {})
                .unwrap();
            for id in 0..documents {
                // Values shared between documents, so that one document's
                // entries lie all through the index.
                let pairs: Vec<Bson> = (0..10)
                    .map(|i| Bson::Document(doc! {"x": i, "y": (id + i) % 13}))
                    .collect();
                let d = doc! {"_id": id, "a": pairs};
                storage
                    .insert_one("db", "c", &bson::to_vec(&d).unwrap())
                    .unwrap();
            }
            as_format_15(&storage);
            // An entry of a document that is not there.
            let session = storage.conn.open_session().unwrap();
            let desc = storage.index_descs(&session, "db", "c").unwrap();
            let desc = desc.into_iter().find(|d| d.name == "xy").unwrap();
            let entry = desc
                .shape()
                .entry(&[Bson::Int32(1), Bson::Int32(1)], &RecordId::Long(999_999))
                .unwrap();
            let cur =
                open_index_cursor(&session, "db", "c", "xy", Some("overwrite=false")).unwrap();
            storage
                .put_index_entry(&session, &cur, "db", "c", "xy", &entry)
                .unwrap();
        }
        std::fs::write(
            dir.path().join(FORMAT_FILE),
            format!("{REKEYED_FORMAT_VERSION}\n"),
        )
        .unwrap();
        let storage = Storage::open(home).unwrap();
        let corrected = entries(&storage);
        assert!(corrected.len() > 2 * CHUNK);
        assert_eq!(keys_per_index(&storage), (true, i64::from(documents) * 10));
        storage.drop_index("db", "c", "xy").unwrap();
        storage
            .create_index("db", "c", "xy", &spec, &doc! {})
            .unwrap();
        assert_eq!(entries(&storage), corrected);
    }
}
