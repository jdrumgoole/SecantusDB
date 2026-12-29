//! The one-time re-keying of the indexes of a store a format-15 build wrote.
//!
//! That format keyed a compound index over fields of one array
//! (`{"items.sku": 1, "items.qty": 1}`) with every value of each field
//! combined with every value of the others, and stopped at 10,000 keys, where
//! mongod keys the fields element by element. So its entries hold keys no
//! document has, and lack keys documents do have. A format-15 store is
//! therefore brought to mongod's keys as it opens, before it serves anything
//! and before the oplog is replayed onto it.
//!
//! The entries are corrected **in place**, by difference: the keys each
//! document has are worked out, entries that are no key are removed and
//! missing ones added. Running it again on a store it has already corrected,
//! or one a crash left part-way, changes only what is still wrong. The store
//! keeps its format number (15) until the corrected entries are
//! checkpointed, so a crash at any point runs it again; only then is
//! [`crate::store_format::STORE_FORMAT_VERSION`] written.
//!
//! A unique index of such a store can hold two documents with one of mongod's
//! keys: a key past the 10,000th was never checked, and a sparse index lacked
//! the `(value, null)` keys. Both entries are written and the pair is
//! reported; `validate` reports it too.

use super::*;

/// How many entries one transaction of the correction writes or removes.
const CHUNK: usize = 1000;

/// What one index needed.
#[derive(Default)]
struct Corrected {
    added: usize,
    removed: usize,
}

/// Whether the entries a format-15 build wrote for this index can differ from
/// mongod's: the index reads through a path, or has seen an array.
fn may_differ(key_spec: &Document, options: &Document) -> bool {
    options.get_bool("multikey").unwrap_or(false) || key_spec.keys().any(|f| f.contains('.'))
}

impl Storage {
    /// Correct every index of the store that [`may_differ`].
    pub(crate) fn upgrade_index_keys(&self) -> Result<()> {
        // Which collections have such an index, from the registry.
        let mut found: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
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
                        found.entry((db, coll)).or_default().insert(name);
                    }
                }
                more = cur.next()?;
            }
        }
        for ((db, coll), names) in found {
            self.upgrade_collection_keys(&db, &coll, &names)
                .map_err(|e| {
                    StorageError::Internal(format!(
                        "the indexes {names:?} of {db}.{coll} were written by an earlier build \
                         and could not be re-keyed: {e:?}. Nothing else was changed; open the \
                         store with the build that wrote it to drop or repair the index."
                    ))
                })?;
        }
        Ok(())
    }

    fn upgrade_collection_keys(
        &self,
        db: &str,
        coll: &str,
        names: &BTreeSet<String>,
    ) -> Result<()> {
        let session = self.conn.open_session()?;
        let descs: Vec<IndexDesc> = self
            .index_descs(&session, db, coll)?
            .into_iter()
            // A wildcard or `2d` index's keys did not change.
            .filter(|d| names.contains(&d.name) && d.wildcard.is_none() && d.geo_2d.is_none())
            .collect();
        if descs.is_empty() {
            return Ok(());
        }

        // Every entry the documents have, and what makes each index multikey.
        let mut wanted: Vec<BTreeMap<Vec<u8>, Vec<u8>>> = vec![BTreeMap::new(); descs.len()];
        let mut paths: Vec<Vec<Vec<String>>> = descs
            .iter()
            .map(|d| vec![Vec::new(); d.key_spec.len()])
            .collect();
        let mut multikey = vec![false; descs.len()];
        // A unique index's values, to the document that has each.
        let mut owners: Vec<HashMap<Vec<u8>, RecordId>> = vec![HashMap::new(); descs.len()];
        let mut after: Option<RecordId> = None;
        loop {
            let batch = self.scan_docs_batch(&session, db, coll, after.clone(), CHUNK)?;
            let Some(last) = batch.last() else {
                break;
            };
            after = Some(last.0.clone());
            for (rid, blob) in &batch {
                let doc = decode_doc(blob)?;
                for (i, desc) in descs.iter().enumerate() {
                    if !self.doc_in_partial(&doc, desc)? {
                        continue;
                    }
                    let (makes, doc_paths) = desc.multikey_paths_of(&doc);
                    multikey[i] |= makes;
                    for (have, add) in paths[i].iter_mut().zip(doc_paths) {
                        for path in add {
                            if !have.contains(&path) {
                                have.push(path);
                            }
                        }
                    }
                    for entry in self.packed_entry_keys(&doc, desc, rid)? {
                        if !is_metadata_entry(&entry) {
                            wanted[i].insert(entry.key, entry.type_bits);
                        }
                    }
                    if desc.unique && desc.geo_sphere.is_none() {
                        let shape = desc.shape();
                        for (_, values) in desc.key_values(&doc, desc.sparse)? {
                            let value = shape.exact(&values)?;
                            if let Some(other) = owners[i].insert(value, rid.clone()) {
                                if other != *rid {
                                    eprintln!(
                                        "secantus-storage: unique index {} of {db}.{coll} holds \
                                         a duplicate key, which the build that wrote it did not \
                                         check: documents {other:?} and {rid:?} (_id {:?})",
                                        desc.name,
                                        doc.get("_id")
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        for (i, desc) in descs.iter().enumerate() {
            let done = self.correct_entries(&session, db, coll, &desc.name, &wanted[i])?;
            self.record_upgraded_paths(&session, db, coll, desc, multikey[i], &paths[i])?;
            if done.added + done.removed > 0 {
                eprintln!(
                    "secantus-storage: re-keyed index {} of {db}.{coll}: {} entries added, \
                     {} removed",
                    desc.name, done.added, done.removed
                );
            }
        }
        Ok(())
    }

    /// Make index `name`'s entries exactly `wanted` (key to TypeBits).
    fn correct_entries(
        &self,
        session: &Session,
        db: &str,
        coll: &str,
        name: &str,
        wanted: &BTreeMap<Vec<u8>, Vec<u8>>,
    ) -> Result<Corrected> {
        let mut stale: Vec<Vec<u8>> = Vec::new();
        let mut held: HashSet<Vec<u8>> = HashSet::new();
        {
            let cur = open_index_cursor(session, db, coll, name, None)?;
            let mut more = cur.next()?;
            while more {
                let key = cur.get_key_u()?.to_vec();
                if wanted.contains_key(&key) {
                    held.insert(key);
                } else {
                    stale.push(key);
                }
                more = cur.next()?;
            }
        }
        let missing: Vec<EntryKey> = wanted
            .iter()
            .filter(|(key, _)| !held.contains(*key))
            .map(|(key, type_bits)| EntryKey {
                key: key.clone(),
                type_bits: type_bits.clone(),
            })
            .collect();
        for chunk in stale.chunks(CHUNK) {
            self.upgrade_txn(session, || {
                let cur = open_index_cursor(session, db, coll, name, Some("overwrite=false"))?;
                for key in chunk {
                    self.drop_index_entry(session, &cur, db, coll, name, key)?;
                }
                Ok(())
            })?;
        }
        for chunk in missing.chunks(CHUNK) {
            self.upgrade_txn(session, || {
                let cur = open_index_cursor(session, db, coll, name, Some("overwrite=false"))?;
                for entry in chunk {
                    self.put_index_entry(session, &cur, db, coll, name, entry)?;
                }
                Ok(())
            })?;
        }
        Ok(Corrected {
            added: missing.len(),
            removed: stale.len(),
        })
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
            .scan_docs_batch(&session, "db", "c", None, 100)
            .unwrap()
        {
            let doc = decode_doc(&blob).unwrap();
            let product =
                secantus_core::index_keys::combined_keys(&doc, &["a.x", "a.y"], false, 1_000_000)
                    .unwrap();
            for entry in storage.packed_entry_keys(&doc, &desc, &rid).unwrap() {
                storage
                    .drop_index_entry(&session, &cur, "db", "c", "xy", &entry.key)
                    .unwrap();
            }
            for values in product.iter().take(100) {
                let entry = shape.entry(values, &rid).unwrap();
                storage
                    .put_index_entry(&session, &cur, "db", "c", "xy", &entry)
                    .unwrap();
            }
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
            write.set_key_sss("db", "c", "xy");
            write.set_value_u(&blob);
            write.update().unwrap();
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
}
