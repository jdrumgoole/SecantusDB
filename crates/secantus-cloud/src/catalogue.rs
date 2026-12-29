//! The databases that exist. This host's copy is one `redb` file; a million
//! sleeping databases are a million rows in it and nothing in memory.
//!
//! The file is an index. The authoritative copy of each record goes to the
//! object store beside the database's volume ([`crate::volumes`]), so that
//! another host can serve the database when this one is lost.

use std::collections::HashSet;
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use redb::{
    Database, Durability, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition,
};
use serde::{Deserialize, Serialize};

use crate::auth::Verifier;
use crate::locked;

/// Which server a database runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    Mongodb,
    Postgresql,
}

impl Engine {
    pub const ALL: [Engine; 2] = [Engine::Mongodb, Engine::Postgresql];

    pub fn name(self) -> &'static str {
        match self {
            Engine::Mongodb => "mongodb",
            Engine::Postgresql => "postgresql",
        }
    }
}

/// A database's name on every wire and in every path: 20 characters of
/// lower-case base32, 100 random bits. It is a DNS label, holds no `.` and
/// cannot be guessed.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DbId(String);

const ID_LEN: usize = 20;
const ID_ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

impl DbId {
    pub fn random() -> DbId {
        let bytes: [u8; ID_LEN] = rand::random();
        DbId(
            bytes
                .iter()
                .map(|b| ID_ALPHABET[usize::from(b & 31)] as char)
                .collect(),
        )
    }

    /// `None` for anything [`DbId::random`] could not have made, so an id is
    /// always safe in a path. Host names are case-insensitive, so this is.
    pub fn parse(s: &str) -> Option<DbId> {
        let s = s.to_ascii_lowercase();
        (s.len() == ID_LEN && s.bytes().all(|b| ID_ALPHABET.contains(&b))).then_some(DbId(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DbId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A moment in a database's history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum At {
    /// Everything up to and including this segment of the volume.
    Segment(u64),
    /// Everything durable at this time, in milliseconds since 1970.
    TimeMs(i64),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Parent {
    pub database: DbId,
    /// `None`: the parent's newest segment when the branch was made.
    pub at: Option<At>,
}

/// One database.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub id: DbId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub engine: Engine,
    /// The volume in the object store that holds it.
    pub volume: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<Parent>,
    pub created_ms: i64,
    /// The one user the gateway lets in, the database's owner.
    pub user: String,
    pub verifier: Verifier,
    /// Set before the volume is deleted and never cleared: a deletion that
    /// was interrupted can be asked for again, and nobody logs in meanwhile.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleting: bool,
}

const DATABASES: TableDefinition<&str, &[u8]> = TableDefinition::new("databases");
/// `(parent, child)`, for "which branches does this database have".
const BRANCHES: TableDefinition<(&str, &str), ()> = TableDefinition::new("branches");
/// The last wake of each database that has had one, in microseconds.
const LAST_WAKE: TableDefinition<&str, u64> = TableDefinition::new("last_wake");
/// The last segment of each volume as its last sleep left it, and the run of
/// the gateway that saw it. These rows wait for no disk, so after a crash one
/// may say less than the volume holds: another run's are not believed.
const HEADS: TableDefinition<&str, (u64, u64)> = TableDefinition::new("heads");
/// When to look for history to delete, in milliseconds since 1970, of each
/// database that may have some, and whether it was woken since that was set.
const DUE: TableDefinition<&str, (u64, bool)> = TableDefinition::new("due");
/// `(when, id)` for the same rows, to find those that are due.
const DUE_BY_TIME: TableDefinition<(u64, &str), ()> = TableDefinition::new("due_by_time");
const SETTINGS: TableDefinition<&str, &[u8]> = TableDefinition::new("settings");
/// The setting that is there once every record of the store is here.
const COMPLETE: &str = "complete";

/// Pages `redb` may keep in memory. The file system caches the rest.
const CACHE_BYTES: usize = 32 << 20;

#[derive(Debug)]
pub enum CatalogueError {
    Database(redb::Error),
    /// A row that is not a record.
    Corrupt(String),
}

impl fmt::Display for CatalogueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CatalogueError::Database(e) => write!(f, "the catalogue: {e}"),
            CatalogueError::Corrupt(m) => write!(f, "the catalogue holds a bad record: {m}"),
        }
    }
}

impl std::error::Error for CatalogueError {}

impl<E: Into<redb::Error>> From<E> for CatalogueError {
    fn from(e: E) -> Self {
        CatalogueError::Database(e.into())
    }
}

type Result2<T> = Result<T, CatalogueError>;

/// The local index. Reads are a few page-cache reads and are made in place;
/// the writes wait for the disk, so they run on tokio's blocking threads.
#[derive(Clone)]
pub struct Catalogue {
    db: Arc<Database>,
    /// This run of the gateway.
    run: u64,
    /// Whether it holds every record the store does.
    complete: Arc<AtomicBool>,
    /// What was removed before it did, so that a copy read from the store
    /// earlier does not come back.
    removed: Arc<Mutex<HashSet<String>>>,
    /// Whether [`Catalogue::settle`] has something to bring to the disk.
    unsettled: Arc<AtomicBool>,
}

fn decode(id: &str, bytes: &[u8]) -> Result2<Record> {
    serde_json::from_slice(bytes).map_err(|e| CatalogueError::Corrupt(format!("{id}: {e}")))
}

/// Set or forget when the history of `id` is due, and whether it was woken
/// since.
fn set_due(tx: &redb::WriteTransaction, id: &str, due: Option<(u64, bool)>) -> Result2<()> {
    let (mut rows, mut by_time) = (tx.open_table(DUE)?, tx.open_table(DUE_BY_TIME)?);
    let was = match due {
        Some(due) => rows.insert(id, due)?,
        None => rows.remove(id)?,
    }
    .map(|v| v.value().0);
    if let Some(was) = was {
        by_time.remove((was, id))?;
    }
    if let Some((at, _)) = due {
        by_time.insert((at, id), ())?;
    }
    Ok(())
}

fn encode(record: &Record) -> Vec<u8> {
    serde_json::to_vec(record).expect("a record has only string keys")
}

impl Catalogue {
    pub fn open(path: &Path) -> Result2<Catalogue> {
        let db = Database::builder()
            .set_cache_size(CACHE_BYTES)
            .create(path)?;
        let tx = db.begin_write()?;
        tx.open_table(DATABASES)?;
        tx.open_table(BRANCHES)?;
        tx.open_table(LAST_WAKE)?;
        tx.open_table(HEADS)?;
        tx.open_table(DUE)?;
        tx.open_table(DUE_BY_TIME)?;
        let complete = tx.open_table(SETTINGS)?.get(COMPLETE)?.is_some();
        tx.commit()?;
        Ok(Catalogue {
            db: Arc::new(db),
            run: rand::random(),
            complete: Arc::new(complete.into()),
            removed: Arc::default(),
            unsettled: Arc::default(),
        })
    }

    /// Whether this holds every record the store does. A new file does not
    /// until [`crate::volumes::Volumes::recover`] has read them all.
    pub fn is_complete(&self) -> bool {
        self.complete.load(Ordering::Acquire)
    }

    pub async fn set_complete(&self) -> Result2<()> {
        self.write(|tx| {
            tx.open_table(SETTINGS)?.insert(COMPLETE, &[][..])?;
            Ok(())
        })
        .await?;
        self.complete.store(true, Ordering::Release);
        locked(&self.removed).clear();
        Ok(())
    }

    /// Run a write and commit it to the disk.
    async fn write(
        &self,
        what: impl FnOnce(&redb::WriteTransaction) -> Result2<()> + Send + 'static,
    ) -> Result2<()> {
        self.commit(Durability::Immediate, what).await
    }

    async fn commit(
        &self,
        durability: Durability,
        what: impl FnOnce(&redb::WriteTransaction) -> Result2<()> + Send + 'static,
    ) -> Result2<()> {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || {
            let mut tx = db.begin_write()?;
            tx.set_durability(durability)?;
            what(&tx)?;
            tx.commit()?;
            Ok(())
        })
        .await
        .map_err(|e| CatalogueError::Corrupt(format!("a write to it was abandoned: {e}")))?
    }

    /// 32 random bytes made when the file was, the key of [`crate::auth::Decoys`].
    pub fn secret(&self) -> Result2<[u8; 32]> {
        let tx = self.db.begin_write()?;
        let secret = {
            let mut settings = tx.open_table(SETTINGS)?;
            let kept: Option<[u8; 32]> = settings
                .get("decoy_secret")?
                .and_then(|v| v.value().try_into().ok());
            match kept {
                Some(secret) => secret,
                None => {
                    let secret: [u8; 32] = rand::random();
                    settings.insert("decoy_secret", secret.as_slice())?;
                    secret
                }
            }
        };
        tx.commit()?;
        Ok(secret)
    }

    pub fn get(&self, id: &DbId) -> Result2<Option<Record>> {
        let table = self.db.begin_read()?.open_table(DATABASES)?;
        let row = table.get(id.as_str())?;
        row.map(|v| decode(id.as_str(), v.value())).transpose()
    }

    /// Store a record, new or changed.
    pub async fn put(&self, record: &Record) -> Result2<()> {
        let record = record.clone();
        self.write(move |tx| {
            let id = record.id.as_str();
            tx.open_table(DATABASES)?
                .insert(id, encode(&record).as_slice())?;
            if let Some(parent) = &record.parent {
                tx.open_table(BRANCHES)?
                    .insert((parent.database.as_str(), id), ())?;
            }
            Ok(())
        })
        .await
    }

    /// Add records read from the store, under one commit. What is here
    /// already is newer, and what was removed since stays so; once every
    /// record is here, there is nothing to learn. The history of each is
    /// looked at when `due_ms` comes.
    pub async fn learn(&self, records: Vec<Record>, due_ms: u64) -> Result2<()> {
        let (complete, removed) = (self.complete.clone(), self.removed.clone());
        self.write(move |tx| {
            if complete.load(Ordering::Acquire) {
                return Ok(());
            }
            let mut databases = tx.open_table(DATABASES)?;
            let mut branches = tx.open_table(BRANCHES)?;
            for record in &records {
                let id = record.id.as_str();
                if locked(&removed).contains(id) || databases.get(id)?.is_some() {
                    continue;
                }
                databases.insert(id, encode(record).as_slice())?;
                set_due(tx, id, Some((due_ms, false)))?;
                if let Some(parent) = &record.parent {
                    branches.insert((parent.database.as_str(), record.id.as_str()), ())?;
                }
            }
            Ok(())
        })
        .await
    }

    pub async fn remove(&self, record: &Record) -> Result2<()> {
        let record = record.clone();
        let removed = (!self.is_complete()).then(|| self.removed.clone());
        self.write(move |tx| {
            let id = record.id.as_str();
            if let Some(removed) = removed {
                locked(&removed).insert(id.to_owned());
            }
            tx.open_table(DATABASES)?.remove(id)?;
            tx.open_table(LAST_WAKE)?.remove(id)?;
            tx.open_table(HEADS)?.remove(id)?;
            set_due(tx, id, None)?;
            if let Some(parent) = &record.parent {
                tx.open_table(BRANCHES)?
                    .remove((parent.database.as_str(), id))?;
            }
            Ok(())
        })
        .await
    }

    /// Up to `limit` records after `after`, in order of id.
    pub fn list(&self, after: Option<&DbId>, limit: usize) -> Result2<Vec<Record>> {
        use std::ops::Bound::{Excluded, Unbounded};
        let table = self.db.begin_read()?.open_table(DATABASES)?;
        let from: std::ops::Bound<&str> = after.map_or(Unbounded, |id| Excluded(id.as_str()));
        let mut records = Vec::new();
        for row in table.range((from, Unbounded))?.take(limit) {
            let (id, value) = row?;
            records.push(decode(id.value(), value.value())?);
        }
        Ok(records)
    }

    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> Result2<u64> {
        Ok(self.db.begin_read()?.open_table(DATABASES)?.len()?)
    }

    /// Which of these ids have no record here.
    pub fn unknown(&self, ids: Vec<DbId>) -> Result2<Vec<DbId>> {
        let table = self.db.begin_read()?.open_table(DATABASES)?;
        let mut out = Vec::new();
        for id in ids {
            if table.get(id.as_str())?.is_none() {
                out.push(id);
            }
        }
        Ok(out)
    }

    /// One of the branches made from this database, if it has any.
    pub fn a_branch_of(&self, id: &DbId) -> Result2<Option<String>> {
        let table = self.db.begin_read()?.open_table(BRANCHES)?;
        let first = table.range((id.as_str(), "")..)?.next().transpose()?;
        Ok(first.and_then(|(key, _)| {
            let (parent, child) = key.value();
            (parent == id.as_str()).then(|| child.to_owned())
        }))
    }

    /// Where the volume of `id` ended when it last went to sleep, and forget
    /// it: only a sleep that follows this wake may say so again.
    pub async fn take_head(&self, id: &DbId) -> Result2<Option<u64>> {
        let table = self.db.begin_read()?.open_table(HEADS)?;
        let row = table.get(id.as_str())?.map(|v| v.value());
        if row.is_some() {
            let id = id.clone();
            self.commit(Durability::None, move |tx| {
                tx.open_table(HEADS)?.remove(id.as_str())?;
                Ok(())
            })
            .await?;
        }
        Ok(row
            .filter(|(run, _)| *run == self.run)
            .map(|(_, head)| head))
    }

    /// Remember where the volume of `id` ends, now that it sleeps. Without it
    /// the next wake asks the store.
    pub async fn set_head(&self, id: &DbId, head: u64) -> Result2<()> {
        let (id, run) = (id.clone(), self.run);
        self.commit(Durability::None, move |tx| {
            if tx.open_table(DATABASES)?.get(id.as_str())?.is_some() {
                tx.open_table(HEADS)?.insert(id.as_str(), (run, head))?;
            }
            Ok(())
        })
        .await
    }

    /// Change when history is due. A wake waits behind every write, so these
    /// wait for no disk: [`Catalogue::settle`] takes them there together.
    async fn note_due(
        &self,
        what: impl FnOnce(&redb::WriteTransaction) -> Result2<()> + Send + 'static,
    ) -> Result2<()> {
        self.commit(Durability::None, what).await?;
        self.unsettled.store(true, Ordering::Release);
        Ok(())
    }

    /// Bring what was noted without waiting for the disk there. What a crash
    /// takes before that is noted again when the database is next woken.
    pub async fn settle(&self) -> Result2<()> {
        if self.unsettled.swap(false, Ordering::AcqRel) {
            self.write(|_| Ok(())).await?;
        }
        Ok(())
    }

    /// Note that `id` was woken, and so may be written: look at its history at
    /// `due_ms`, unless that is to be done earlier.
    pub async fn woken(&self, id: &DbId, due_ms: u64) -> Result2<()> {
        let row = {
            let table = self.db.begin_read()?.open_table(DUE)?;
            let row = table.get(id.as_str())?.map(|v| v.value());
            row
        };
        if row.is_some_and(|(_, woken)| woken) {
            return Ok(());
        }
        let id = id.clone();
        self.note_due(move |tx| {
            let id = id.as_str();
            // Not for a database that was deleted meanwhile.
            if tx.open_table(DATABASES)?.get(id)?.is_none() {
                return Ok(());
            }
            let row = tx.open_table(DUE)?.get(id)?.map(|v| v.value().0);
            set_due(tx, id, Some((row.unwrap_or(due_ms), true)))
        })
        .await
    }

    /// Up to `limit` databases whose history was to be looked at by `now_ms`.
    pub fn due(&self, now_ms: u64, limit: usize) -> Result2<Vec<DbId>> {
        let table = self.db.begin_read()?.open_table(DUE_BY_TIME)?;
        let mut out = Vec::new();
        for row in table.range(..(now_ms + 1, ""))?.take(limit) {
            out.push(DbId(row?.0.value().1.to_owned()));
        }
        Ok(out)
    }

    /// Look at the history of `id` next at `due_ms`.
    pub async fn put_off(&self, id: &DbId, due_ms: u64) -> Result2<()> {
        let id = id.clone();
        self.note_due(move |tx| {
            let id = id.as_str();
            let known = tx.open_table(DATABASES)?.get(id)?.is_some();
            set_due(tx, id, known.then_some((due_ms, false)))
        })
        .await
    }

    /// `id` has no history to delete, unless it was woken since
    /// [`Catalogue::put_off`].
    pub async fn no_history(&self, id: &DbId) -> Result2<()> {
        let id = id.clone();
        self.note_due(move |tx| {
            let id = id.as_str();
            let row = tx.open_table(DUE)?.get(id)?.map(|v| v.value());
            match row {
                Some((_, false)) => set_due(tx, id, None),
                _ => Ok(()),
            }
        })
        .await
    }

    pub fn last_wake_us(&self, id: &DbId) -> Result2<Option<u64>> {
        let table = self.db.begin_read()?.open_table(LAST_WAKE)?;
        let row = table.get(id.as_str())?;
        Ok(row.map(|v| v.value()))
    }

    /// Record how long a wake took. Nothing waits for the disk: the next
    /// durable write carries it there, and losing it loses a figure.
    pub async fn set_last_wake(&self, id: &DbId, us: u64) -> Result2<()> {
        let id = id.clone();
        self.commit(Durability::None, move |tx| {
            // Not for a database that was deleted meanwhile.
            if tx.open_table(DATABASES)?.get(id.as_str())?.is_some() {
                tx.open_table(LAST_WAKE)?.insert(id.as_str(), us)?;
            }
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn record(parent: Option<Parent>) -> Record {
        let id = DbId::random();
        Record {
            volume: id.to_string(),
            id,
            name: Some("shop".into()),
            engine: Engine::Mongodb,
            parent,
            created_ms: 1,
            user: "app".into(),
            verifier: Verifier::derive("pw").unwrap(),
            deleting: false,
        }
    }

    #[test]
    fn an_id_is_a_dns_label_and_only_what_we_make() {
        for _ in 0..100 {
            let id = DbId::random();
            assert_eq!(DbId::parse(id.as_str()), Some(id.clone()));
            assert_eq!(DbId::parse(&id.as_str().to_uppercase()), Some(id));
        }
        for bad in [
            "",
            "abc",
            "../../../../etc/pass",
            "aaaaaaaaaaaaaaaaaaa.",
            "aaaaaaaaaaaaaaaaaaa1",
        ] {
            assert_eq!(DbId::parse(bad), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn records_survive_a_reopen_and_page_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.redb");
        let mut ids = Vec::new();
        let secret = {
            let c = Catalogue::open(&path).unwrap();
            for _ in 0..25 {
                let r = record(None);
                c.put(&r).await.unwrap();
                ids.push(r.id);
            }
            c.secret().unwrap()
        };
        ids.sort();
        let c = Catalogue::open(&path).unwrap();
        assert_eq!(c.secret().unwrap(), secret);
        assert_eq!(c.len().unwrap(), 25);
        let mut seen = Vec::new();
        while let page @ [_, ..] = &c.list(seen.last(), 10).unwrap()[..] {
            seen.extend(page.iter().map(|r| r.id.clone()));
        }
        assert_eq!(seen, ids);
        assert_eq!(c.get(&DbId::random()).unwrap(), None);
    }

    #[tokio::test]
    async fn what_is_learnt_from_the_store_never_replaces_or_brings_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.redb");
        let (gone, changed, other) = (record(None), record(None), record(None));
        {
            let c = Catalogue::open(&path).unwrap();
            assert!(!c.is_complete());
            let newer = Record {
                name: Some("newer".into()),
                ..changed.clone()
            };
            c.put(&newer).await.unwrap();
            c.put(&gone).await.unwrap();
            c.remove(&gone).await.unwrap();
            c.learn(vec![gone.clone(), changed.clone(), other.clone()], 5)
                .await
                .unwrap();
            assert_eq!(c.get(&gone.id).unwrap(), None);
            assert_eq!(c.get(&changed.id).unwrap(), Some(newer));
            assert_eq!(c.get(&other.id).unwrap(), Some(other.clone()));
            let ids = vec![gone.id.clone(), other.id.clone()];
            assert_eq!(c.unknown(ids).unwrap(), std::slice::from_ref(&gone.id));
            assert_eq!(c.due(5, 9).unwrap(), std::slice::from_ref(&other.id));
            c.set_complete().await.unwrap();
        }
        let c = Catalogue::open(&path).unwrap();
        assert!(c.is_complete());
        c.remove(&other).await.unwrap();
        c.learn(vec![other.clone()], 5).await.unwrap();
        assert_eq!(c.get(&other.id).unwrap(), None);
    }

    #[tokio::test]
    async fn history_is_due_until_there_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let c = Catalogue::open(&dir.path().join("c.redb")).unwrap();
        let (a, b) = (record(None), record(None));
        let (one, two) = (a.id.clone(), b.id.clone());
        // One that is not there has none.
        c.woken(&one, 10).await.unwrap();
        assert_eq!(c.due(u64::MAX - 1, 9).unwrap(), []);
        c.put(&a).await.unwrap();
        c.put(&b).await.unwrap();
        c.woken(&one, 10).await.unwrap();
        c.woken(&two, 20).await.unwrap();
        // The first wake counts.
        c.woken(&one, 30).await.unwrap();
        assert_eq!(c.due(9, 9).unwrap(), []);
        assert_eq!(c.due(10, 9).unwrap(), std::slice::from_ref(&one));
        assert_eq!(c.due(20, 9).unwrap(), [one.clone(), two.clone()]);
        assert_eq!(c.due(20, 1).unwrap(), std::slice::from_ref(&one));
        // Woken while it is looked at: it may have more.
        c.put_off(&one, 40).await.unwrap();
        c.woken(&one, 90).await.unwrap();
        c.no_history(&one).await.unwrap();
        assert_eq!(c.due(20, 9).unwrap(), std::slice::from_ref(&two));
        assert_eq!(c.due(40, 9).unwrap(), [two.clone(), one.clone()]);
        c.put_off(&one, 50).await.unwrap();
        c.no_history(&one).await.unwrap();
        assert_eq!(c.due(99, 9).unwrap(), std::slice::from_ref(&two));
        c.remove(&b).await.unwrap();
        c.put_off(&two, 1).await.unwrap();
        assert_eq!(c.due(99, 9).unwrap(), []);
    }

    #[tokio::test]
    async fn a_branch_is_found_until_it_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let c = Catalogue::open(&dir.path().join("c.redb")).unwrap();
        let parent = record(None);
        let child = record(Some(Parent {
            database: parent.id.clone(),
            at: Some(At::Segment(3)),
        }));
        c.put(&parent).await.unwrap();
        c.put(&child).await.unwrap();
        assert_eq!(c.get(&child.id).unwrap().as_ref(), Some(&child));
        assert_eq!(
            c.a_branch_of(&parent.id).unwrap().as_deref(),
            Some(child.id.as_str())
        );
        assert_eq!(c.a_branch_of(&child.id).unwrap(), None);
        c.set_last_wake(&child.id, 1500).await.unwrap();
        assert_eq!(c.last_wake_us(&child.id).unwrap(), Some(1500));
        c.remove(&child).await.unwrap();
        assert_eq!(c.a_branch_of(&parent.id).unwrap(), None);
        c.set_last_wake(&child.id, 1500).await.unwrap();
        assert_eq!(c.last_wake_us(&child.id).unwrap(), None);
    }
}
