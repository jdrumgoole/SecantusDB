//! The rows an index is built over when the transaction building it reads an
//! older snapshot.
//!
//! PostgreSQL builds an index over every row the table holds, not the ones
//! the transaction's snapshot sees (`heapam_index_build_range_scan` with
//! `SnapshotAny`): a REPEATABLE READ block's `CREATE INDEX` indexes the rows
//! other transactions committed since its snapshot, and a UNIQUE one is
//! refused for two of them that share a key. The build holds a SHARE lock,
//! so no other transaction that is still open has written a value in the
//! table: a row holds what this transaction last wrote in it, or what was
//! last committed. Another transaction building an index at the same time
//! may have written its hidden fields, uncommitted, in rows it does not
//! otherwise change; those are left out, which is why the newest version of
//! a row is not simply the answer.
//!
//! The transaction itself goes on reading its snapshot, whose older versions
//! such an index has no entry for, so it does not read through the index:
//! what `indcheckxmin` does on PostgreSQL for an index whose table has a
//! broken HOT chain. A transaction that begins once this one has committed
//! sees every row the index was built over.

use super::*;

/// The rows of a collection as its table holds them, where the running
/// transaction's snapshot sees others.
#[derive(Default)]
pub struct LatestRows {
    /// Every row's document, in natural order.
    pub all: Vec<Vec<u8>>,
    /// Those of `all` the snapshot does not see, or sees another version of.
    pub unseen: Vec<Vec<u8>>,
    /// The rows the snapshot sees that are deleted since.
    pub deleted: Vec<Vec<u8>>,
    /// Where in `all` the rows of `unseen` are, in order.
    pub hidden: Vec<usize>,
    /// Every row the snapshot sees and `all` does not hold in that version,
    /// with the place in `all` it comes before, in natural order.
    pub past: Vec<(usize, Vec<u8>)>,
}

impl LatestRows {
    /// Fill `unseen`, `hidden` and `past` for `rows`, of which the snapshot
    /// does not see those `unseen` accepts and sees `past` beside the rest.
    fn place(
        &mut self,
        rows: &[ScannedDoc],
        unseen: impl Fn(&RecordId) -> bool,
        mut past: Vec<ScannedDoc>,
    ) {
        for (at, (recordid, blob)) in rows.iter().enumerate() {
            if unseen(recordid) {
                self.hidden.push(at);
                self.unseen.push(blob.clone());
            }
        }
        past.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        self.past = past
            .into_iter()
            .map(|(recordid, blob)| (rows.partition_point(|(r, _)| *r < recordid), blob))
            .collect();
    }
}

impl Storage {
    /// May the running transaction read through index `name`? Not through
    /// one it built over rows its snapshot does not see. Only a reader that
    /// picks an index itself has to ask: `find_matching` and the like do.
    pub fn index_within_snapshot(&self, db: &str, coll: &str, name: &str) -> bool {
        index_within_snapshot(db, coll, name)
    }

    /// The rows `(db, coll)` holds now, when the running transaction's
    /// snapshot sees others; `None` when it sees these, and outside a
    /// transaction. The caller keeps other transactions from writing the
    /// collection meanwhile.
    pub fn latest_rows(&self, db: &str, coll: &str) -> Result<Option<LatestRows>> {
        let session = self.op_session()?;
        Ok(self
            .latest_rows_on(&session, db, coll)?
            .map(|(rows, latest)| LatestRows {
                all: rows.into_iter().map(|(_, blob)| blob).collect(),
                ..latest
            }))
    }

    /// The rows an index of `(db, coll)` is built over on `session`.
    pub(crate) fn rows_to_index(
        &self,
        session: &Session,
        db: &str,
        coll: &str,
    ) -> Result<Vec<ScannedDoc>> {
        match self.latest_rows_on(session, db, coll)? {
            Some((rows, _)) => Ok(rows),
            None => self.scan_docs(session, db, coll),
        }
    }

    /// [`Self::latest_rows`] on `session`, the rows with their RecordIds and
    /// not in [`LatestRows::all`].
    pub(crate) fn latest_rows_on(
        &self,
        session: &Session,
        db: &str,
        coll: &str,
    ) -> Result<Option<(Vec<ScannedDoc>, LatestRows)>> {
        if !Self::behind_commits(session, db, coll) {
            return Ok(None);
        }
        // A table of the transaction's own making holds every row, and what
        // the snapshot sees of it is recorded.
        if let Some(seen) = new_table::rows_seen(db, coll) {
            // One another transaction altered holds what it did for any
            // transaction; only the rows this one wrote are seen as held.
            let latest = match new_table::altered_by_another(db, coll) {
                true => new_table::as_held(|| self.latest_rows_on(session, db, coll))?,
                false => None,
            };
            let unseen: HashSet<RecordId> = latest
                .iter()
                .flat_map(|(rows, l)| l.hidden.iter().map(|&at| rows[at].0.clone()))
                .collect();
            let rows = match latest {
                Some((rows, _)) => rows,
                None => new_table::as_held(|| self.scan_docs(session, db, coll))?,
            };
            let mut held = HashSet::new();
            let mut hidden = HashSet::new();
            for (recordid, blob) in &rows {
                let key = id_key_of_blob(blob)?;
                if seen.rows.contains_key(&key) || unseen.contains(recordid) {
                    hidden.insert(recordid.clone());
                }
                held.insert(key);
            }
            let mut latest = LatestRows::default();
            let mut past = Vec::new();
            for (key, row) in &seen.rows {
                let Some((recordid, blob)) = row else {
                    continue;
                };
                if !held.contains(key) {
                    latest.deleted.push(blob.clone());
                }
                past.push((recordid.clone(), blob.clone()));
            }
            latest.place(&rows, |recordid| hidden.contains(recordid), past);
            return Ok(Some((rows, latest)));
        }
        let snapshot: Vec<ScannedDoc> = self.scan_docs(session, db, coll)?;
        let mut seen: HashMap<RecordId, Vec<u8>> = snapshot.iter().cloned().collect();
        // A row the snapshot sees at its newest version is unchanged since,
        // or this transaction's own write.
        let mut rows: Vec<ScannedDoc> = Vec::new();
        let mut others: HashSet<RecordId> = HashSet::new();
        let newest = self.conn.open_uncommitted_session()?;
        self.visit_docs(&newest, db, coll, |recordid, blob| {
            if seen.get(recordid).is_some_and(|held| held == blob) {
                seen.remove(recordid);
                rows.push((recordid.clone(), blob.to_vec()));
            } else {
                others.insert(recordid.clone());
            }
            Ok(())
        })?;
        // Every other row is as it was last committed.
        let mut latest = LatestRows::default();
        let mut changed = false;
        let committed = self.pooled_session()?;
        self.visit_docs(&committed, db, coll, |recordid, blob| {
            let held = seen.get(recordid).map(Vec::as_slice);
            if held.is_none() && !others.contains(recordid) {
                return Ok(());
            }
            changed |= held != Some(blob);
            seen.remove(recordid);
            rows.push((recordid.clone(), blob.to_vec()));
            Ok(())
        })?;
        latest.deleted = seen.into_values().collect();
        if !changed && latest.deleted.is_empty() {
            return Ok(None);
        }
        rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let mut past = Vec::new();
        let mut same = HashSet::new();
        for (recordid, blob) in snapshot {
            match rows.binary_search_by(|(r, _)| r.cmp(&recordid)) {
                Ok(at) if rows[at].1 == blob => {
                    same.insert(recordid);
                }
                _ => past.push((recordid, blob)),
            }
        }
        latest.place(&rows, |recordid| !same.contains(recordid), past);
        Ok(Some((rows, latest)))
    }

    /// May a commit to `(db, coll)` have followed the snapshot of the
    /// running transaction, whose session is `session`?
    pub(crate) fn behind_commits(session: &Session, db: &str, coll: &str) -> bool {
        let hp = ACTIVE_HANDLE.with(|c| c.get());
        let own = std::ptr::eq(ACTIVE_TXN_SESSION.with(|c| c.get()), session);
        if !own || hp.is_null() {
            return false;
        }
        // SAFETY: installed by `with_user_transaction` for the statement
        // running on this thread, which is this one.
        let handle = unsafe { &*hp };
        // One it holds until its own commit is seen by no other.
        if handle
            .deferred_creates
            .contains_key(&(db.to_string(), coll.to_string()))
        {
            return false;
        }
        !Self::no_commit_touching_since(handle.epoch, &|d, c| {
            if d == db && c == coll {
                NsRead::All
            } else {
                NsRead::No
            }
        })
    }
}

/// Keep the running transaction from reading through index `name`, which it
/// built over rows its snapshot does not see.
pub(crate) fn note_index_past_snapshot(db: &str, coll: &str, name: &str) {
    let hp = ACTIVE_HANDLE.with(|c| c.get());
    if !hp.is_null() {
        // SAFETY: as in `behind_commits`.
        unsafe { &mut *hp }.indexes_past_snapshot.insert((
            db.to_string(),
            coll.to_string(),
            name.to_string(),
        ));
    }
}

/// May the running transaction read through index `name`
/// ([`note_index_past_snapshot`])?
pub(crate) fn index_within_snapshot(db: &str, coll: &str, name: &str) -> bool {
    let hp = ACTIVE_HANDLE.with(|c| c.get());
    if hp.is_null() || ACTIVE_TXN_SESSION.with(|c| c.get()).is_null() {
        return true;
    }
    // SAFETY: as in `behind_commits`.
    let past = &unsafe { &*hp }.indexes_past_snapshot;
    past.is_empty() || !past.contains(&(db.to_string(), coll.to_string(), name.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(st: &Storage, id: i32, a: i32) {
        let doc = encode_doc(&bson::doc! {"_id": id, "a": a}).unwrap();
        let (_, errors) = st.insert("db", "c", vec![doc], true).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
    }

    fn set(st: &Storage, id: i32, field: &str, v: i32) {
        st.update_matching(
            "db",
            "c",
            &bson::doc! {"_id": id},
            &bson::doc! {"$set": {field: v}},
            false,
            false,
            &[],
            &Vars::new(),
            None,
            None,
            false,
        )
        .unwrap();
    }

    fn remove(st: &Storage, id: i32) {
        st.delete_matching("db", "c", &bson::doc! {"_id": id}, 1, &Vars::new(), None)
            .unwrap();
    }

    fn shown(rows: &[Vec<u8>]) -> Vec<(i32, i32, bool)> {
        rows.iter()
            .map(|raw| {
                let d = decode_doc(raw).unwrap();
                (
                    d.get_i32("_id").unwrap(),
                    d.get_i32("a").unwrap(),
                    d.contains_key("other"),
                )
            })
            .collect()
    }

    /// The transaction's own writes and the commits of others, but not what
    /// another transaction still open has written.
    #[test]
    fn the_rows_are_the_committed_ones_and_the_transactions_own() {
        let dir = tempfile::tempdir().unwrap();
        let st = Storage::open(dir.path().to_str().unwrap()).unwrap();
        for id in 1..=6 {
            put(&st, id, id);
        }
        let mut own = st.begin_user_transaction().unwrap();
        st.with_user_transaction(&mut own, || {
            assert!(st.latest_rows("db", "c").unwrap().is_none());
            set(&st, 1, "a", 10);
            remove(&st, 2);
            put(&st, 7, 7);
            assert!(st.latest_rows("db", "c").unwrap().is_none());
        })
        .unwrap();
        set(&st, 3, "a", 30);
        remove(&st, 4);
        put(&st, 8, 8);
        let mut other = st.begin_user_transaction().unwrap();
        st.with_user_transaction(&mut other, || {
            set(&st, 5, "other", 1);
            set(&st, 8, "other", 1);
        })
        .unwrap();
        st.with_user_transaction(&mut own, || {
            let rows = st.latest_rows("db", "c").unwrap().unwrap();
            assert_eq!(
                shown(&rows.all),
                [1, 3, 5, 6, 7, 8].map(|id| (
                    id,
                    if id == 1 || id == 3 { id * 10 } else { id },
                    false
                ))
            );
            assert_eq!(shown(&rows.unseen), [(3, 30, false), (8, 8, false)]);
            assert_eq!(shown(&rows.deleted), [(4, 4, false)]);
        })
        .unwrap();
        st.rollback_user_transaction(&mut other).unwrap();
        st.rollback_user_transaction(&mut own).unwrap();
        assert!(st.latest_rows("db", "c").unwrap().is_none());
    }

    /// An index built behind its table's commits holds their entries, is not
    /// read through by the transaction that built it, and is by the next.
    #[test]
    fn an_index_built_behind_commits_holds_their_rows() {
        let dir = tempfile::tempdir().unwrap();
        let st = Storage::open(dir.path().to_str().unwrap()).unwrap();
        put(&st, 1, 1);
        put(&st, 2, 2);
        let mut own = st.begin_user_transaction().unwrap();
        st.with_user_transaction(&mut own, || {
            assert_eq!(
                st.scan_docs(&st.op_session().unwrap(), "db", "c")
                    .unwrap()
                    .len(),
                2
            );
        })
        .unwrap();
        set(&st, 1, "a", 5);
        put(&st, 3, 3);
        let find = |a: i32| {
            let rows = st.find_matching("db", "c", &bson::doc! {"a": a}).unwrap();
            shown(&rows).iter().map(|r| r.0).collect::<Vec<_>>()
        };
        st.with_user_transaction(&mut own, || {
            let unique = bson::doc! {"unique": true};
            st.create_index("db", "c", "a_1", &bson::doc! {"a": 1}, &unique)
                .unwrap();
            assert!(!index_within_snapshot("db", "c", "a_1"));
            // Nor when a hint names it.
            let hintable = st
                .hintable_indexes(&st.op_session().unwrap(), "db", "c")
                .unwrap();
            assert!(!hintable.iter().any(|(name, _, _)| name == "a_1"));
            assert_eq!((find(1), find(5), find(3)), (vec![1], vec![], vec![]));
            assert_eq!(st.correct_index("db", "c", "a_1").unwrap(), 0);
        })
        .unwrap();
        st.commit_user_transaction(&mut own).unwrap();
        assert_eq!((find(1), find(5), find(3)), (vec![], vec![1], vec![3]));
        assert_eq!(st.correct_index("db", "c", "a_1").unwrap(), 0);
    }
}
