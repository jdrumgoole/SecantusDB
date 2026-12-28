//! The databases that exist. This host's copy is one `redb` file; a million
//! sleeping databases are a million rows in it and nothing in memory.
//!
//! The file is an index. The authoritative copy of each record goes to the
//! object store beside the database's volume ([`RecordStore`]), so that
//! another host can serve the database when this one is lost.

use std::fmt;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use redb::{
    Database, Durability, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition,
};
use serde::{Deserialize, Serialize};

use crate::auth::Verifier;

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

pub type Pending<'a, T> = Pin<Box<dyn Future<Output = Result<T, StoreError>> + Send + 'a>>;

/// Why the store could not do what was asked of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// This build cannot do it at all.
    Unsupported(String),
    /// The request is wrong: a segment that does not exist, say.
    Invalid(String),
    Failed(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Unsupported(m) | StoreError::Invalid(m) | StoreError::Failed(m) => {
                f.write_str(m)
            }
        }
    }
}

impl std::error::Error for StoreError {}

/// What the gateway asks of the object store, which the volume layer
/// (`crates/secantus-volume`) answers.
pub trait RecordStore: Send + Sync {
    /// Write the authoritative copy of a record. Done before the local copy,
    /// so a record this host knows is never one the store does not.
    fn put(&self, record: &Record) -> Pending<'_, ()>;

    /// Make `child` a volume that begins as `parent` was at `at`, copying
    /// nothing.
    fn branch(&self, parent: &str, child: &str, at: Option<At>) -> Pending<'_, ()>;

    /// Delete a database's volume and then its record. Asked again after a
    /// failure, so what is already gone is not an error.
    fn delete(&self, record: &Record) -> Pending<'_, ()>;
}

/// Records on this host alone, until the volume layer supplies the store. A
/// volume comes into being when its worker first opens it.
pub struct LocalOnly;

impl RecordStore for LocalOnly {
    fn put(&self, _: &Record) -> Pending<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn branch(&self, _: &str, _: &str, _: Option<At>) -> Pending<'_, ()> {
        Box::pin(async {
            Err(StoreError::Unsupported(
                "this build of the gateway has no volume layer, which is what makes a branch"
                    .into(),
            ))
        })
    }

    fn delete(&self, record: &Record) -> Pending<'_, ()> {
        log::warn!(
            "database {} is deleted from the catalogue; its volume {} is left in the store, \
             because this build has no volume layer",
            record.id,
            record.volume
        );
        Box::pin(async { Ok(()) })
    }
}

const DATABASES: TableDefinition<&str, &[u8]> = TableDefinition::new("databases");
/// `(parent, child)`, for "which branches does this database have".
const BRANCHES: TableDefinition<(&str, &str), ()> = TableDefinition::new("branches");
/// The last wake of each database that has had one, in microseconds.
const LAST_WAKE: TableDefinition<&str, u64> = TableDefinition::new("last_wake");
const SETTINGS: TableDefinition<&str, &[u8]> = TableDefinition::new("settings");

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
}

fn decode(id: &str, bytes: &[u8]) -> Result2<Record> {
    serde_json::from_slice(bytes).map_err(|e| CatalogueError::Corrupt(format!("{id}: {e}")))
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
        tx.open_table(SETTINGS)?;
        tx.commit()?;
        Ok(Catalogue { db: Arc::new(db) })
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

    /// Store many new records under one commit.
    pub async fn put_all(&self, records: Vec<Record>) -> Result2<()> {
        self.write(move |tx| {
            let mut databases = tx.open_table(DATABASES)?;
            let mut branches = tx.open_table(BRANCHES)?;
            for record in &records {
                databases.insert(record.id.as_str(), encode(record).as_slice())?;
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
        self.write(move |tx| {
            let id = record.id.as_str();
            tx.open_table(DATABASES)?.remove(id)?;
            tx.open_table(LAST_WAKE)?.remove(id)?;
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

    pub fn len(&self) -> Result2<u64> {
        Ok(self.db.begin_read()?.open_table(DATABASES)?.len()?)
    }

    pub fn is_empty(&self) -> Result2<bool> {
        Ok(self.len()? == 0)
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
