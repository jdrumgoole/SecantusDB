//! Sizes that survive a crash, for a store that is opened where it was left.
//!
//! The size storer's counts ([`crate::sizes`]) are saved at a clean close; a
//! store that did not close cleanly is counted again, by reading all of it.
//! That is once in a while on a machine of its own. It is every open of a
//! store branched while in use, or taken over from a machine that was lost,
//! and there each row read comes from far away.
//!
//! Here each transaction that moves a size also writes what it moved, as one
//! row of [`TABLE`], so the two commit or are lost together whatever ends the
//! process. The sizes at an open are the ones last added up plus the rows
//! since. The rows are new keys, so no two transactions meet in one; a
//! background pass ([`fold`]) adds them up and takes them away.
//!
//! The table is logged as the data tables are. Where they are not logged, a
//! crash takes both back to the last checkpoint, and the replay of the oplog
//! moves the sizes again as it writes the rows. mongod's collections of
//! `local` are logged either way, so theirs are counted (they are small).
//!
//! The oplog is logged whatever the data is, so its own size is kept apart:
//! [`OPLOG_KEY`] in the size storer's private table holds the size of the
//! entries through one position. A checkpoint moves the position on, and
//! pruning takes away what it removed. An oplog made without logging goes back
//! to the last checkpoint in a crash, and is counted at each open instead.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bson::{doc, Bson, Document};
use secantus_wt::{Cursor, Session, WtError};

use crate::sizes::{CollectionSizes, PRIVATE_TABLE};
use crate::{decode_doc, encode_doc, Result, StorageError};

pub(crate) const TABLE: &str = "table:secantus_kept_sizes";
pub(crate) const TABLE_CFG: &str = "key_format=u,value_format=u";

/// The one row that says the table holds every size: written with the first.
/// Its value is the first number no row had yet when rows were last taken
/// away. A number is never used again: a row's key may keep the timestamp it
/// was taken away or written at, and WiredTiger refuses a write to it without
/// one.
const COMPLETE: &[u8] = b"a";
/// `b` and a namespace: its sizes, as last added up.
const SUM: u8 = b'b';
/// `c` and a number: what one transaction moved.
const MOVE: u8 = b'c';

/// In [`PRIVATE_TABLE`]: no ident URI has this form.
const OPLOG_KEY: &[u8] = b"secantus:oplogSize";

/// Rows are added up once there are this many.
const FOLD_AT: usize = 4096;

pub(crate) type Sizes = BTreeMap<(String, String), CollectionSizes>;

/// The rows not yet added up: committed ones, and those of transactions still
/// running.
pub(crate) struct Kept {
    next: AtomicU64,
    rows: Mutex<BTreeSet<u64>>,
}

fn move_key(n: u64) -> Vec<u8> {
    let mut key = vec![MOVE];
    key.extend(n.to_be_bytes());
    key
}

fn sum_key(ns: &(String, String)) -> Vec<u8> {
    let mut key = vec![SUM];
    key.extend(ns.0.as_bytes());
    key.push(0);
    key.extend(ns.1.as_bytes());
    key
}

fn encode(sizes: &CollectionSizes) -> Document {
    let mut d = doc! {"n": sizes.records, "b": sizes.data_size, "i": sizes.id_index_size};
    if !sizes.index_sizes.is_empty() {
        let indexes: Document = sizes
            .index_sizes
            .iter()
            .map(|(name, bytes)| (name.clone(), Bson::Int64(*bytes)))
            .collect();
        d.insert("x", indexes);
    }
    d
}

fn damaged(what: &str) -> StorageError {
    StorageError::Internal(format!("{TABLE}: {what} is not in the form it is written"))
}

fn decode(d: &Document) -> Result<CollectionSizes> {
    let n = |key: &str| d.get_i64(key).map_err(|_| damaged("a size"));
    let mut index_sizes = BTreeMap::new();
    if let Ok(indexes) = d.get_document("x") {
        for (name, bytes) in indexes {
            index_sizes.insert(
                name.clone(),
                bytes.as_i64().ok_or_else(|| damaged("an index's size"))?,
            );
        }
    }
    Ok(CollectionSizes {
        records: n("n")?,
        data_size: n("b")?,
        id_index_size: n("i")?,
        index_sizes,
    })
}

fn encode_move(moved: &Sizes) -> Result<Vec<u8>> {
    let all: Vec<Bson> = moved
        .iter()
        .map(|((db, coll), sizes)| {
            let mut d = encode(sizes);
            d.insert("db", db.as_str());
            d.insert("c", coll.as_str());
            Bson::Document(d)
        })
        .collect();
    encode_doc(&doc! {"m": all})
}

fn add_move(value: &[u8], to: &mut Sizes) -> Result<()> {
    let d = decode_doc(value)?;
    for m in d.get_array("m").map_err(|_| damaged("a row"))? {
        let m = m.as_document().ok_or_else(|| damaged("a row"))?;
        let ns = |key: &str| {
            m.get_str(key)
                .map(str::to_string)
                .map_err(|_| damaged("a namespace"))
        };
        to.entry((ns("db")?, ns("c")?))
            .or_default()
            .add(&decode(m)?);
    }
    Ok(())
}

fn number(key: &[u8]) -> Result<u64> {
    key[1..]
        .try_into()
        .map(u64::from_be_bytes)
        .map_err(|_| damaged("a row's key"))
}

/// What [`COMPLETE`] says, 0 where it is not there.
fn unused_from(cur: &Cursor) -> Result<u64> {
    cur.reset()?;
    cur.set_key_u(COMPLETE);
    match cur.search() {
        Ok(()) => match cur.get_value_u()?.as_slice() {
            [] => Ok(0),
            value => value
                .try_into()
                .map(u64::from_be_bytes)
                .map_err(|_| damaged("the rows' next number")),
        },
        Err(e) if e.is_not_found() => Ok(0),
        Err(e) => Err(e.into()),
    }
}

fn set_unused_from(cur: &Cursor, n: u64) -> Result<()> {
    cur.reset()?;
    cur.set_key_u(COMPLETE);
    cur.set_value_u(&n.to_be_bytes());
    cur.insert()?;
    Ok(())
}

impl Kept {
    /// The table as it is, for a store about to write.
    pub(crate) fn open(session: &Session) -> Result<Kept> {
        let cur = session.open_cursor(TABLE, None)?;
        let mut rows = BTreeSet::new();
        // From the end: the rows' keys are the last.
        while cur.prev()? {
            let key = cur.get_key_u()?;
            if key.first() != Some(&MOVE) {
                break;
            }
            rows.insert(number(&key)?);
        }
        let after = rows.last().map_or(0, |n| n + 1);
        Ok(Kept {
            next: AtomicU64::new(after.max(unused_from(&cur)?)),
            rows: Mutex::new(rows),
        })
    }

    fn rows(&self) -> std::sync::MutexGuard<'_, BTreeSet<u64>> {
        self.rows.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Have `session`'s transaction write that it moved `(db, coll)`'s sizes,
    /// with whatever else it moves, as it commits.
    pub(crate) fn moved(
        self: &Arc<Self>,
        session: &Session,
        db: &str,
        coll: &str,
        by: CollectionSizes,
    ) {
        let kept = self.clone();
        session.before_commit(
            || Box::new(Sizes::new()),
            |noted: &mut (dyn Any + Send)| {
                if let Some(moved) = noted.downcast_mut::<Sizes>() {
                    moved
                        .entry((db.to_string(), coll.to_string()))
                        .or_default()
                        .add(&by);
                }
            },
            move |session: &Session, noted: Box<dyn Any + Send>| match noted.downcast::<Sizes>() {
                Ok(moved) => kept.write(session, &moved),
                Err(_) => Ok(()),
            },
        );
    }

    /// Write one row in `session`'s transaction.
    fn write(
        self: &Arc<Self>,
        session: &Session,
        moved: &Sizes,
    ) -> std::result::Result<(), WtError> {
        let mut moved = moved.clone();
        moved.retain(|_, by| !by.is_empty());
        if moved.is_empty() {
            return Ok(());
        }
        let value = encode_move(&moved).map_err(|e| WtError::other(format!("{e:?}")))?;
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        self.rows().insert(n);
        let kept = self.clone();
        session.on_transaction_end(Box::new(move |committed| {
            if !committed {
                kept.rows().remove(&n);
            }
        }));
        let cur = session.open_cursor(TABLE, None)?;
        cur.set_key_u(&move_key(n));
        cur.set_value_u(&value);
        cur.insert()
    }

    /// [`Self::moved`] for a change with no transaction of its own to go
    /// with, `begin` starting the one it gets.
    pub(crate) fn moved_alone(
        self: &Arc<Self>,
        session: &Session,
        db: &str,
        coll: &str,
        by: CollectionSizes,
        begin: Option<&str>,
    ) -> Result<()> {
        session.begin_transaction(begin)?;
        self.moved(session, db, coll, by);
        session.commit_transaction(None)?;
        Ok(())
    }

    pub(crate) fn waiting(&self) -> usize {
        self.rows().len()
    }

    pub(crate) fn wants_fold(&self) -> bool {
        self.waiting() >= FOLD_AT
    }

    /// Add up the rows `session`'s transaction sees, and take them away. The
    /// caller commits, then says so to [`Self::folded`].
    pub(crate) fn fold(&self, session: &Session) -> Result<Vec<u64>> {
        let Some(first) = self.rows().first().copied() else {
            return Ok(Vec::new());
        };
        let cur = session.open_cursor(TABLE, None)?;
        let mut moved = Sizes::new();
        let mut done = Vec::new();
        cur.set_key_u(&move_key(first));
        let mut more = match cur.search_near() {
            Ok(at) => at >= 0 || cur.next()?,
            Err(e) if e.is_not_found() => false,
            Err(e) => return Err(e.into()),
        };
        while more {
            done.push(number(&cur.get_key_u()?)?);
            add_move(&cur.get_value_u()?, &mut moved)?;
            more = cur.next()?;
        }
        for (ns, by) in moved {
            if by.is_empty() {
                continue;
            }
            let key = sum_key(&ns);
            cur.reset()?;
            cur.set_key_u(&key);
            let mut sum = match cur.search() {
                Ok(()) => decode(&decode_doc(&cur.get_value_u()?)?)?,
                Err(e) if e.is_not_found() => CollectionSizes::default(),
                Err(e) => return Err(e.into()),
            };
            sum.add(&by);
            cur.reset()?;
            cur.set_key_u(&key);
            if sum.is_empty() {
                match cur.remove() {
                    Err(e) if !e.is_not_found() => return Err(e.into()),
                    _ => {}
                }
            } else {
                cur.set_value_u(&encode_doc(&encode(&sum))?);
                cur.insert()?;
            }
        }
        for n in &done {
            cur.reset()?;
            cur.set_key_u(&move_key(*n));
            cur.remove()?;
        }
        if let Some(last) = done.last() {
            let unused = unused_from(&cur)?.max(last + 1);
            set_unused_from(&cur, unused)?;
        }
        Ok(done)
    }

    pub(crate) fn folded(&self, done: &[u64]) {
        let mut rows = self.rows();
        for n in done {
            rows.remove(n);
        }
    }
}

/// The sizes the table holds, or `None` when it never held them all.
pub(crate) fn load(
    session: &Session,
) -> Result<Option<HashMap<(String, String), CollectionSizes>>> {
    let cur = session.open_cursor(TABLE, None)?;
    let mut complete = false;
    let mut sizes = Sizes::new();
    while cur.next()? {
        let key = cur.get_key_u()?;
        let value = cur.get_value_u()?;
        match key.first() {
            Some(&SUM) => {
                let ns = std::str::from_utf8(&key[1..])
                    .ok()
                    .and_then(|ns| ns.split_once('\0'))
                    .ok_or_else(|| damaged("a sum's key"))?;
                sizes
                    .entry((ns.0.to_string(), ns.1.to_string()))
                    .or_default()
                    .add(&decode(&decode_doc(&value)?)?);
            }
            Some(&MOVE) => add_move(&value, &mut sizes)?,
            _ => complete = true,
        }
    }
    sizes.retain(|_, s| !s.is_empty());
    Ok(complete.then(|| sizes.into_iter().collect()))
}

/// Make the table hold `sizes` and nothing else, in `session`'s transaction.
pub(crate) fn restart(
    session: &Session,
    sizes: impl IntoIterator<Item = ((String, String), CollectionSizes)>,
) -> Result<()> {
    let cur = session.open_cursor(TABLE, None)?;
    let mut old = Vec::new();
    let mut unused = unused_from(&cur)?;
    cur.reset()?;
    while cur.next()? {
        let key = cur.get_key_u()?;
        if key.first() == Some(&MOVE) {
            unused = unused.max(number(&key)? + 1);
        }
        old.push(key);
    }
    for key in old {
        cur.reset()?;
        cur.set_key_u(&key);
        cur.remove()?;
    }
    for (ns, sizes) in sizes {
        cur.reset()?;
        cur.set_key_u(&sum_key(&ns));
        cur.set_value_u(&encode_doc(&encode(&sizes))?);
        cur.insert()?;
    }
    set_unused_from(&cur, unused)
}

/// The oplog's size through one position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OplogSize {
    pub through: i64,
    pub records: i64,
    pub bytes: i64,
}

pub(crate) fn oplog_size(session: &Session) -> Result<Option<OplogSize>> {
    let cur = session.open_cursor(PRIVATE_TABLE, None)?;
    cur.set_key_u(OPLOG_KEY);
    match cur.search() {
        Ok(()) => {
            let d = decode_doc(&cur.get_value_u()?)?;
            let n = |key: &str| d.get_i64(key).map_err(|_| damaged("the oplog's size"));
            Ok(Some(OplogSize {
                through: n("through")?,
                records: n("n")?,
                bytes: n("b")?,
            }))
        }
        Err(e) if e.is_not_found() => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Write it, or take it away: the next open then counts the oplog.
pub(crate) fn set_oplog_size(session: &Session, size: Option<OplogSize>) -> Result<()> {
    let cur = session.open_cursor(PRIVATE_TABLE, None)?;
    cur.set_key_u(OPLOG_KEY);
    match size {
        Some(s) => {
            cur.set_value_u(&encode_doc(
                &doc! {"through": s.through, "n": s.records, "b": s.bytes},
            )?);
            cur.insert()?;
        }
        None => match cur.remove() {
            Err(e) if !e.is_not_found() => return Err(e.into()),
            _ => {}
        },
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_table_cfg;
    use secantus_wt::Connection;

    fn number_written(kept: &Kept) -> u64 {
        *kept.rows().last().unwrap()
    }

    /// WiredTiger refuses a write with no timestamp to a key that an earlier
    /// write gave one, and a taken away row's key may keep its own on disk.
    #[test]
    fn a_rows_number_is_never_used_again() {
        let home = tempfile::tempdir().unwrap();
        let conn = Connection::open(home.path().to_str().unwrap(), "create").unwrap();
        let session = conn.open_session().unwrap();
        session
            .create(TABLE, &data_table_cfg(TABLE_CFG, true))
            .unwrap();
        let ns = || ("app".to_string(), "c".to_string());
        let one = CollectionSizes {
            records: 1,
            ..CollectionSizes::default()
        };
        let mut written = 0;
        // As the store begins: with the sizes it is found to have.
        let begin = |records: i64| {
            let sizes = CollectionSizes {
                records,
                ..CollectionSizes::default()
            };
            session
                .begin_transaction(Some("no_timestamp=true"))
                .unwrap();
            restart(&session, [(ns(), sizes)]).unwrap();
            session.commit_transaction(None).unwrap();
            Arc::new(Kept::open(&session).unwrap())
        };
        let mut last = None;
        for round in 0..3 {
            let kept = begin(written);
            for n in 0..4 {
                session.begin_transaction(None).unwrap();
                kept.moved(&session, "app", "c", one.clone());
                if round < 2 {
                    let at = 10 * (round + 1) + n;
                    session
                        .timestamp_transaction(&format!("commit_timestamp={at:x}"))
                        .unwrap();
                }
                session.commit_transaction(None).unwrap();
                written += 1;
                let number = number_written(&kept);
                assert!(last.is_none_or(|l| number > l), "{number} after {last:?}");
                last = Some(number);
            }
            if round == 1 {
                // Added up, and opened as a clean close leaves it.
                session.begin_transaction(None).unwrap();
                let done = kept.fold(&session).unwrap();
                session
                    .timestamp_transaction("commit_timestamp=100")
                    .unwrap();
                session.commit_transaction(None).unwrap();
                kept.folded(&done);
                assert_eq!((done.len(), kept.waiting()), (4, 0));
                let next = Kept::open(&session).unwrap().next;
                assert!(next.into_inner() > last.unwrap());
            }
            let sizes = load(&session).unwrap().unwrap();
            assert_eq!(sizes[&ns()].records, written);
        }
    }
}
