//! A new table file for a collection whose rows are all written again.
//!
//! PostgreSQL's `ALTER TABLE` and `TRUNCATE` write a table to a new file and
//! swap it in (`make_new_heap`, `finish_heap_swap`,
//! `RelationSetNewRelfilenumber`), whatever the transaction's snapshot sees.
//! A WiredTiger transaction cannot do that in place: it cannot write a row
//! committed since its snapshot. In a table of its own making it can write
//! every row, so [`Storage::start_new_table`] lists an empty one in the
//! collection's placement, with an empty table for each of its indexes. The
//! collection keeps its name, UUID, options and indexes.
//!
//! The old tables are dropped once the transaction has committed, the new
//! ones if it rolls back. A savepoint's rollback lists the old ones again
//! ([`Storage::restore_table`]): they hold the rows as they were at the
//! swap, the ones the snapshot does not see among them, which nothing could
//! put back one by one.
//!
//! The oplog gets a delete for each row left behind, and the rows written
//! after are its inserts, so a replay needs to know nothing of the swap.
//!
//! `ALTER TABLE` does not write every table to a new file on PostgreSQL. Where
//! it does not (`ADD PRIMARY KEY`, `DROP COLUMN`), the transaction goes on
//! seeing its snapshot's rows, though the new table here holds the later
//! ones: [`Storage::note_rows_seen`] keeps the difference, which its reads
//! lay over the table.
//!
//! A transaction whose snapshot is older than the swap still reads the old
//! table. What it wrote there would be lost, so a write is a conflict
//! ([`Storage::write_index_descs`]).

use std::cell::Cell;

use super::*;

/// The tables a collection had when a savepoint was taken, before
/// [`Storage::start_new_table`] replaced them or a drop unlisted them.
#[derive(Debug, Clone)]
pub struct UndoTable {
    pub db: String,
    pub coll: String,
    placement: mdb_catalog::Placement,
    /// Its registry row.
    options: Vec<u8>,
    /// Its indexes' registry rows, by name.
    indexes: Vec<(String, Vec<u8>)>,
    sizes: sizes::CollectionSizes,
    /// The RecordId its next row was to get: rows of the running transaction
    /// may have the ones before it, which no other session sees.
    next_record_id: i64,
    rows_seen: Option<Arc<TableOverlay>>,
    /// Were `rows_seen` another transaction's change
    /// ([`Storage::note_rows_altered`])?
    altered: bool,
}

/// The tables the running transaction has unlisted: the ones still here when
/// it commits are dropped. One listed again is taken out
/// ([`Storage::restore_table`]).
pub(crate) type Leaving = Arc<Mutex<HashSet<String>>>;

/// The tables whose definitions a transaction has compared with those its
/// snapshot holds, for the SQL layer.
#[derive(Debug, Default)]
pub struct Compared {
    pub tables: HashSet<String>,
    /// The catalog as the snapshot holds it, read once.
    pub catalog: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

/// `f` on the running transaction's [`Compared`]; `None` outside one.
pub fn with_compared<T>(f: impl FnOnce(&mut Compared) -> T) -> Option<T> {
    let held = active_held_rows()?;
    let mut h = held.lock().unwrap_or_else(|e| e.into_inner());
    Some(f(&mut h.compared))
}

thread_local! {
    static AS_HELD: Cell<bool> = const { Cell::new(false) };
}

/// Run `f` reading and writing the tables the transaction gave a new file as
/// they are, not as its snapshot saw them ([`Storage::note_rows_seen`]).
pub fn as_held<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            AS_HELD.with(|a| a.set(self.0));
        }
    }
    let _restore = Restore(AS_HELD.with(|a| a.replace(true)));
    f()
}

/// What [`Storage::note_rows_seen`] recorded of `(db, coll)`.
pub(crate) fn rows_seen(db: &str, coll: &str) -> Option<Arc<TableOverlay>> {
    if AS_HELD.with(Cell::get) {
        return None;
    }
    let held = active_held_rows()?;
    let h = held.lock().unwrap_or_else(|e| e.into_inner());
    if h.rows_seen.is_empty() {
        return None;
    }
    h.rows_seen
        .get(&(db.to_string(), coll.to_string()))
        .cloned()
}

/// [`rows_seen`], also under [`as_held`].
fn rows_seen_of(db: &str, coll: &str) -> Option<Arc<TableOverlay>> {
    let held = active_held_rows()?;
    let h = held.lock().unwrap_or_else(|e| e.into_inner());
    h.rows_seen
        .get(&(db.to_string(), coll.to_string()))
        .cloned()
}

/// The running transaction has dropped `(db, coll)`: what it saw of its rows
/// says nothing of a collection made under the name later.
pub(crate) fn forget_rows_seen(db: &str, coll: &str) {
    if let Some(held) = active_held_rows() {
        let mut h = held.lock().unwrap_or_else(|e| e.into_inner());
        let key = (db.to_string(), coll.to_string());
        h.rows_seen.remove(&key);
        h.rows_altered.remove(&key);
    }
}

/// Was it recorded for a definition another transaction changed
/// ([`Storage::note_rows_altered`])? The table is then not of the running
/// transaction's making.
pub(crate) fn altered_by_another(db: &str, coll: &str) -> bool {
    active_held_rows().is_some_and(|held| {
        let h = held.lock().unwrap_or_else(|e| e.into_inner());
        !h.rows_altered.is_empty() && h.rows_altered.contains(&(db.to_string(), coll.to_string()))
    })
}

/// Replace it, answering what it was.
fn set_rows_seen(
    db: &str,
    coll: &str,
    rows: Option<Arc<TableOverlay>>,
) -> Option<Arc<TableOverlay>> {
    let held = active_held_rows()?;
    let mut h = held.lock().unwrap_or_else(|e| e.into_inner());
    let key = (db.to_string(), coll.to_string());
    match rows {
        Some(rows) => h.rows_seen.insert(key, rows),
        None => h.rows_seen.remove(&key),
    }
}

/// Those of `rows`, the candidates of a write under `filter`, that the
/// snapshot sees. A row it sees in another version than the table holds was
/// changed since: writing it is a conflict, as in the old table.
pub(crate) fn writable(
    db: &str,
    coll: &str,
    filter: &Document,
    mut rows: Vec<ScannedDoc>,
) -> Result<Vec<ScannedDoc>> {
    let Some(seen) = rows_seen(db, coll) else {
        return Ok(rows);
    };
    for (_, blob) in seen.rows.values().flatten() {
        let raw =
            bson::RawDocument::from_bytes(blob).map_err(|_| StorageError::QueryUnsupported)?;
        if secantus_core::query::matches_raw(raw, filter, &Vars::new(), None)
            .map_err(query_fault)?
        {
            return Err(StorageError::WriteConflict);
        }
    }
    let mut keep = Vec::with_capacity(rows.len());
    for (_, blob) in &rows {
        keep.push(!seen.rows.contains_key(&id_key_of_blob(blob)?));
    }
    let mut keep = keep.into_iter();
    rows.retain(|_| keep.next().unwrap_or(true));
    Ok(rows)
}

/// The `_id` of a stored document.
fn blob_id(blob: &[u8]) -> Result<Bson> {
    Ok(decode_doc(blob)?.remove("_id").unwrap_or(Bson::Null))
}

impl Storage {
    /// Record how the running transaction's snapshot sees `(db, coll)`, which
    /// it has just given a new table: the rows whose `_id` is in `hidden`
    /// were committed since, and `past` are the rows it sees that the table
    /// does not hold, each at the RecordId it is read at
    /// ([`Self::reserve_record_id`]). An `_id` can be in both.
    pub fn note_rows_seen(
        &self,
        db: &str,
        coll: &str,
        hidden: &[Bson],
        past: Vec<(RecordId, Vec<u8>)>,
    ) -> Result<()> {
        let mut seen = TableOverlay::default();
        for id in hidden {
            seen.rows.insert(id_key(id)?, None);
        }
        for (recordid, blob) in past {
            let mut key = id_key_of_blob(&blob)?;
            let taken = match seen.rows.get(&key) {
                Some(row) => row.is_some(),
                None => as_held(|| self.find_by_id(db, coll, &blob_id(&blob)?))?.is_some(),
            };
            if taken {
                // Rows the snapshot sees can share a key that is new, as
                // the ones the table holds cannot. This one is read by scans
                // alone, under a key no `_id` has.
                key.extend_from_slice(b"\0seen");
                key.extend_from_slice(&u64::from(seen.rows.len() as u32).to_be_bytes());
            }
            seen.rows.insert(key, Some((recordid, blob)));
        }
        set_rows_seen(db, coll, Some(Arc::new(seen)));
        Ok(())
    }

    /// Record how the running transaction sees `(db, coll)`, whose
    /// definition another transaction changed after its snapshot: `rows`, in
    /// natural order, in place of all its snapshot holds. False, and nothing
    /// is recorded, when the transaction has written rows of the collection
    /// already.
    pub fn note_rows_altered(&self, db: &str, coll: &str, rows: Vec<Vec<u8>>) -> Result<bool> {
        let Some(held) = active_held_rows() else {
            return Err(StorageError::Internal(
                "rows seen outside a transaction".into(),
            ));
        };
        let wrote = |h: &Held| h.rows.iter().any(|(d, c, _)| d == db && c == coll);
        if wrote(&held.lock().unwrap_or_else(|e| e.into_inner())) {
            return Ok(false);
        }
        let session = self.op_session()?;
        let mut hidden = Vec::new();
        for (_, blob) in as_held(|| self.scan_docs(&session, db, coll))? {
            hidden.push(blob_id(&blob)?);
        }
        let mut past = Vec::with_capacity(rows.len());
        for blob in rows {
            past.push((self.reserve_record_id(db, coll)?, blob));
        }
        self.note_rows_seen(db, coll, &hidden, past)?;
        held.lock()
            .unwrap_or_else(|e| e.into_inner())
            .rows_altered
            .insert((db.to_string(), coll.to_string()));
        Ok(true)
    }

    /// May another transaction have committed a write to `(db, coll)` since
    /// the running one's snapshot?
    pub fn committed_since_snapshot(&self, db: &str, coll: &str) -> Result<bool> {
        let session = self.op_session()?;
        Ok(Self::behind_commits(&session, db, coll))
    }

    /// Does the running transaction see `(db, coll)` otherwise than the table
    /// it gave it holds it ([`Self::note_rows_seen`])?
    pub fn has_rows_seen(&self, db: &str, coll: &str) -> bool {
        rows_seen(db, coll).is_some()
    }

    /// A RecordId of `(db, coll)` that no row will have.
    pub fn reserve_record_id(&self, db: &str, coll: &str) -> Result<RecordId> {
        Ok(RecordId::Long(self.mint_record_id(db, coll)?))
    }

    /// Give `(db, coll)` a new, empty table and new, empty index tables, in
    /// the running user transaction. The rows the caller then inserts are the
    /// collection's rows. The caller keeps every other transaction off the
    /// collection until this one ends.
    pub fn start_new_table(&self, db: &str, coll: &str) -> Result<()> {
        if !self.in_user_txn() {
            return Err(StorageError::Internal(
                "a new table outside a transaction".into(),
            ));
        }
        let _op = self.ddl_scope();
        let _planner = PlannerScope::new();
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let ns_lock = self.coll_lock(db, coll);
        let _c = ns_lock.lock().unwrap_or_else(|e| e.into_inner());
        let _gen = self.ddl_generation_scope();
        let session = self.op_session()?;
        let missing = || StorageError::Internal(format!("{db}.{coll} has no table to replace"));
        let old = mdb_catalog::read_placement(&session, db, coll)?.ok_or_else(missing)?;
        let raw_options = coll_options_raw(&session, db, coll)?.ok_or_else(missing)?;
        let options = decode_doc(&raw_options)?;
        let rows = self.rows_to_index(&session, db, coll)?;

        let mut new = place_new_collection(
            &session,
            coll,
            self.data_nonlogged && !table_logged_by_mongod(db, coll),
            old.clustered,
            &options
                .get_document("indexOptionDefaults")
                .map(|d| mdb_catalog::wired_tiger_config_string(d.get("storageEngine")))
                .unwrap_or_default(),
            &mdb_catalog::wired_tiger_config_string(options.get("storageEngine")),
        )?;
        new.catalog_id = old.catalog_id;
        // Its tables are part of no transaction: listed or not, they go if
        // this one rolls back, also when what follows fails.
        let made = Arc::new(Mutex::new(new.idents().cloned().collect::<Vec<_>>()));
        {
            let pending = self.drop_pending.clone();
            let made = Arc::clone(&made);
            session.on_transaction_end(Box::new(move |committed| {
                if !committed {
                    let mut made = made.lock().unwrap_or_else(|e| e.into_inner());
                    pending.lock().extend(std::mem::take(&mut *made));
                }
            }));
        }
        self.drop_on_commit(&session, old.idents().cloned().collect());
        for (name, _, opts) in self.iter_indexes(&session, db, coll)? {
            if !old.indexes.contains_key(&name) {
                continue;
            }
            let unique = opts.get_bool("unique").unwrap_or(false);
            let ident = make_index_table(self, &session, db, coll, unique, &opts)?;
            made.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(ident.clone());
            new.indexes.insert(name, ident);
        }

        let was = UndoTable {
            db: db.to_string(),
            coll: coll.to_string(),
            placement: old,
            options: raw_options.clone(),
            indexes: self.collect_idx_rows(&session, db, coll)?,
            sizes: self.sizes.get(db, coll),
            next_record_id: self.next_record_id(db, coll)?,
            altered: altered_by_another(db, coll),
            rows_seen: set_rows_seen(db, coll, None),
        };
        note_planner_write_of(db, coll);
        mdb_catalog::write_placement(&session, db, coll, &new)?;
        // The registry row as it was: a transaction that changed it under an
        // older snapshot conflicts, whatever it changed.
        {
            let cur = session.open_cursor(COLL_TABLE, None)?;
            cur.set_key_ss(db, coll);
            cur.set_value_u(&raw_options);
            cur.update()?;
        }
        sync_catalog_entry(&session, db, coll)?;
        self.sizes
            .adjust(&session, db, coll, Delta::drop_all(&was.sizes));
        self.log_rows_left(&session, db, coll, &rows)?;
        undo_note_table(was);
        Ok(())
    }

    /// Drop the tables `idents`, which `session`'s transaction has unlisted,
    /// once it commits, unless it lists them again.
    pub(crate) fn drop_on_commit(&self, session: &Session, idents: Vec<String>) {
        let pending = self.drop_pending.clone();
        let held = active_held_rows()
            .filter(|_| std::ptr::eq(session, ACTIVE_TXN_SESSION.with(|c| c.get())));
        let Some(held) = held else {
            session.on_transaction_end(Box::new(move |committed| {
                if committed {
                    pending.lock().extend(idents);
                }
            }));
            return;
        };
        let leaving = {
            let h = held.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(&h.leaving)
        };
        leaving
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(idents);
        session.on_transaction_end(Box::new(move |committed| {
            let mut leaving = leaving.lock().unwrap_or_else(|e| e.into_inner());
            if committed {
                pending.lock().extend(leaving.drain());
            }
        }));
    }

    /// Record, for the savepoints of the running transaction, the tables of
    /// `(db, coll)`, which it is about to drop: rolling back to one lists
    /// them again, with the rows other transactions have committed to them
    /// and this one's snapshot does not see. A collection the transaction
    /// created and holds until commit has no table listed; the journal's
    /// rows bring it back.
    pub(crate) fn note_table_dropped(&self, session: &Session, db: &str, coll: &str) -> Result<()> {
        let altered = altered_by_another(db, coll);
        let placement = mdb_catalog::read_placement(session, db, coll)?;
        let options = coll_options_raw(session, db, coll)?;
        let (Some(placement), Some(options)) = (placement, options) else {
            return Ok(());
        };
        undo_note_table(UndoTable {
            db: db.to_string(),
            coll: coll.to_string(),
            placement,
            options,
            indexes: self.collect_idx_rows(session, db, coll)?,
            sizes: self.sizes.get(db, coll),
            next_record_id: self.next_record_id(db, coll)?,
            rows_seen: rows_seen_of(db, coll),
            altered,
        });
        Ok(())
    }

    /// The oplog's deletes of `rows`, which `(db, coll)` holds no more.
    fn log_rows_left(
        &self,
        session: &Session,
        db: &str,
        coll: &str,
        rows: &[ScannedDoc],
    ) -> Result<()> {
        for (recordid, blob) in rows {
            note_row(db, coll, recordid)?;
            note_deleted(db, coll, blob);
        }
        if !self.enable_oplog || rows.is_empty() {
            return Ok(());
        }
        let pre_images_on = pre_post_images_enabled(session, db, coll)?;
        let ui = collection_uuid(session, db, coll)?;
        let ns = format!("{db}.{coll}");
        let mut entries = Vec::with_capacity(rows.len());
        let mut pre_images = Vec::with_capacity(rows.len());
        for (_, blob) in rows {
            let doc = decode_doc(blob)?;
            let id = encode_id_doc(doc.get("_id").unwrap_or(&Bson::Null))?;
            let entry = Self::oplog_entry_crud("d", &ns, Some(&ui), &id, &id)?;
            entries.push(OplogEntry::Raw(entry));
            pre_images.push(pre_images_on.then(|| blob.clone()));
        }
        self.emit_oplog_entries(session, entries, pre_images)?;
        Ok(())
    }

    /// List the tables `was` names again, in the running user transaction: a
    /// ROLLBACK TO of a savepoint taken before [`Self::start_new_table`].
    /// The rows written since the savepoint and before the swap are the
    /// journal's to put back. The oplog is told of the difference, as it was
    /// of the swap.
    pub fn restore_table(&self, was: &UndoTable) -> Result<()> {
        let (db, coll) = (was.db.as_str(), was.coll.as_str());
        let _op = self.ddl_scope();
        let _planner = PlannerScope::new();
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let ns_lock = self.coll_lock(db, coll);
        let _c = ns_lock.lock().unwrap_or_else(|e| e.into_inner());
        let _gen = self.ddl_generation_scope();
        let session = self.op_session()?;
        note_planner_write_of(db, coll);
        let listed = coll_options_raw(&session, db, coll)?.is_some();
        if let Some(p) = mdb_catalog::read_placement(&session, db, coll)? {
            let now = self.scan_docs(&session, db, coll)?;
            self.log_rows_left(&session, db, coll, &now)?;
            // This transaction has written them: they go once it is over.
            let pending = self.drop_pending.clone();
            session.on_transaction_end(Box::new(move |_| {
                pending.lock().extend(p.idents().cloned());
            }));
        }
        if !listed {
            // Dropped since.
            let cur = session.open_cursor(COLL_TABLE, None)?;
            cur.set_key_ss(db, coll);
            cur.set_value_u(&was.options);
            cur.insert()?;
            note_coll_table_write(db, coll);
        }
        // One made under the name since numbered its own from 1.
        let next = self.next_record_id(db, coll)?.max(was.next_record_id);
        self.set_next_record_id(db, coll, next);
        mdb_catalog::write_placement(&session, db, coll, &was.placement)?;
        self.remove_index_registry_rows(&session, db, coll)?;
        {
            let cur = session.open_cursor(IDX_TABLE, None)?;
            for (name, payload) in &was.indexes {
                cur.reset()?;
                cur.set_key_sss(db, coll, name);
                cur.set_value_u(payload);
                cur.insert()?;
            }
        }
        sync_catalog_entry(&session, db, coll)?;
        if let Some(held) = active_held_rows() {
            let mut h = held.lock().unwrap_or_else(|e| e.into_inner());
            {
                let mut leaving = h.leaving.lock().unwrap_or_else(|e| e.into_inner());
                for ident in was.placement.idents() {
                    leaving.remove(ident);
                }
            }
            if was.altered {
                h.rows_altered.insert((db.to_string(), coll.to_string()));
            }
        }
        set_rows_seen(db, coll, was.rows_seen.clone());
        let gone = self.sizes.get(db, coll);
        self.sizes
            .adjust(&session, db, coll, Delta::drop_all(&gone));
        self.sizes
            .adjust(&session, db, coll, Delta::arrive(&was.sizes));
        if !listed && self.enable_oplog {
            let options = secantus_core::viewdefs::listed_options(&decode_doc(&was.options)?);
            self.emit_create_oplog(&session, db, coll, &options)?;
        }
        let rows = self.rows_to_index(&session, db, coll)?;
        self.log_rows_back(&session, db, coll, &rows)
    }

    /// The oplog's inserts of `rows`, which `(db, coll)` holds again.
    fn log_rows_back(
        &self,
        session: &Session,
        db: &str,
        coll: &str,
        rows: &[ScannedDoc],
    ) -> Result<()> {
        if !self.enable_oplog || rows.is_empty() {
            return Ok(());
        }
        let ui = collection_uuid(session, db, coll)?;
        let ns = format!("{db}.{coll}");
        let mut entries = Vec::with_capacity(rows.len());
        for (_, blob) in rows {
            let doc = decode_doc(blob)?;
            let id = encode_id_doc(doc.get("_id").unwrap_or(&Bson::Null))?;
            let entry = Self::oplog_entry_crud("i", &ns, Some(&ui), blob, &id)?;
            entries.push(OplogEntry::Raw(entry));
        }
        let none = vec![None; entries.len()];
        self.emit_oplog_entries(session, entries, none)?;
        Ok(())
    }
}
