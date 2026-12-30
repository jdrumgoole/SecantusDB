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
//! The oplog is logged whatever the data is, unless `oplog_nonlogged` made it
//! otherwise (it is counted at each open then), so its own size is kept apart:
//! [`OPLOG_KEY`] in the size storer's private table holds the size of the
//! entries through one position. A checkpoint moves the position on, and
//! pruning takes away what it removed.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bson::{doc, Bson, Document};
use secantus_wt::{Session, WtError};

use crate::sizes::{CollectionSizes, PRIVATE_TABLE};
use crate::{decode_doc, encode_doc, Result, StorageError};

pub(crate) const TABLE: &str = "table:secantus_kept_sizes";
pub(crate) const TABLE_CFG: &str = "key_format=u,value_format=u";

/// The one row that says the table holds every size: written with the first.
/// Its value is the number after every row's that was taken away. A number is
/// not used again: a row taken away at a timestamp leaves it on the key, and
/// WiredTiger refuses a write there that has none.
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

/// The number [`COMPLETE`] holds, or 0 when there is none.
fn first_unused(value: &[u8]) -> Result<u64> {
    match value {
        [] => Ok(0),
        n => n
            .try_into()
            .map(u64::from_be_bytes)
            .map_err(|_| damaged("the next row's number")),
    }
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
        cur.reset()?;
        cur.set_key_u(COMPLETE);
        let unused = match cur.search() {
            Ok(()) => first_unused(&cur.get_value_u()?)?,
            Err(e) if e.is_not_found() => 0,
            Err(e) => return Err(e.into()),
        };
        Ok(Kept {
            next: AtomicU64::new(rows.last().map_or(0, |n| n + 1).max(unused)),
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
        cur.reset()?;
        cur.set_key_u(COMPLETE);
        cur.set_value_u(&self.next.load(Ordering::Relaxed).to_be_bytes());
        cur.insert()?;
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
    let mut unused = 0;
    while cur.next()? {
        let key = cur.get_key_u()?;
        match key.first() {
            Some(&SUM) => {}
            Some(&MOVE) => unused = unused.max(number(&key)? + 1),
            _ => unused = unused.max(first_unused(&cur.get_value_u()?)?),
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
    cur.reset()?;
    cur.set_key_u(COMPLETE);
    cur.set_value_u(&unused.to_be_bytes());
    cur.insert()?;
    Ok(())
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
