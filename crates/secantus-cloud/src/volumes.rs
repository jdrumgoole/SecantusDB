//! The object store: every database's volume (`secantus-volume`) and, beside
//! them, the authoritative copy of every database's record.
//!
//! ```text
//! host             which gateway serves this store
//! databases/<id>   the record, as JSON
//! <volume>/...     the volume
//! log/<place>      a gateway with log keepers served this store (`keepers`)
//! log/store        which store this is, to its log keepers
//! ```

use std::path::Path;
use std::sync::Arc;

use secantus_volume as volume;
use volume::{Cleaned, Created, Error, FileStore, JoinedStore, ObjectStore, S3Config, S3Store};

use crate::catalogue::{At, Catalogue, CatalogueError, DbId, Record};
use crate::keepers::store::{self as log_store, LogStore};
use crate::slow::{Counts, SlowStore};

const HOST: &str = "host";
const RECORDS: &str = "databases/";
/// Records read at once when a new host learns what exists.
const READERS: usize = 64;
const RECORDS_AT_ONCE: usize = 2_000;
/// Keys asked for at once. A store of files looks at all of them each time.
const KEYS_AT_ONCE: usize = 50_000;

/// Why the store could not do what was asked of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// The request is wrong: a segment that does not exist, say.
    Invalid(String),
    Failed(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Invalid(m) | StoreError::Failed(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<Error> for StoreError {
    fn from(e: Error) -> StoreError {
        match e {
            Error::NotFound(_) => StoreError::Invalid(e.to_string()),
            _ => StoreError::Failed(e.to_string()),
        }
    }
}

impl From<CatalogueError> for StoreError {
    fn from(e: CatalogueError) -> StoreError {
        StoreError::Failed(e.to_string())
    }
}

type Result<T> = std::result::Result<T, StoreError>;

#[derive(Clone)]
pub struct Volumes {
    store: Arc<dyn ObjectStore>,
    /// With log keepers: `store` is this.
    log: Option<Arc<LogStore>>,
    /// With the test tool that makes it slow.
    counts: Option<Arc<Counts>>,
}

fn record_key(id: &DbId) -> String {
    format!("{RECORDS}{id}")
}

impl Volumes {
    /// `file:///path`, or `s3://bucket/prefix` with the credentials in the
    /// environment (`S3Config::from_url`).
    pub fn open(url: &str) -> std::result::Result<Volumes, String> {
        let store: Arc<dyn ObjectStore> = if let Some(path) = url.strip_prefix("file://") {
            if !Path::new(path).is_absolute() {
                return Err(format!("--store {url}: the path must be absolute"));
            }
            Arc::new(FileStore::new(path).map_err(|e| format!("--store {url}: {e}"))?)
        } else {
            let config = S3Config::from_url(url).map_err(|e| format!("--store {url}: {e}"))?;
            Arc::new(S3Store::new(config).map_err(|e| format!("--store {url}: {e}"))?)
        };
        let slow = SlowStore::around(&store)?;
        let counts = slow.as_ref().map(|s| s.counts.clone());
        Ok(Volumes {
            store: match slow {
                Some(slow) => Arc::new(slow),
                None => store,
            },
            log: None,
            counts,
        })
    }

    /// The same store as this gateway is to write it: with log keepers, or
    /// without. A gateway with them may have left writes there that one without
    /// would not see.
    pub async fn ready(mut self, log: Option<log_store::Settings>) -> Result<Volumes> {
        let store = self.store.clone();
        let runtime = tokio::runtime::Handle::current();
        let begin = move || -> volume::Result<_> {
            let (log, store): (_, Arc<dyn ObjectStore>) = match log {
                Some(settings) => {
                    let log = Arc::new(log_store::start(&runtime, store, &settings)?);
                    (Some(log.clone()), log)
                }
                None => {
                    let upto = log_store::without_keepers(&*store)?;
                    (None, Arc::new(JoinedStore::new(store, upto)))
                }
            };
            Ok((log, store))
        };
        (self.log, self.store) = tokio::task::spawn_blocking(begin)
            .await
            .map_err(|e| StoreError::Failed(format!("starting the log was abandoned: {e}")))??;
        Ok(self)
    }

    pub fn log(&self) -> Option<&Arc<LogStore>> {
        self.log.as_ref()
    }

    pub fn counts(&self) -> Option<&Counts> {
        self.counts.as_deref()
    }

    /// Have the store hold everything: nobody writes it any more.
    pub async fn finish(&self) -> Result<()> {
        let Some(log) = self.log.clone() else {
            return Ok(());
        };
        tokio::task::spawn_blocking(move || log.finish())
            .await
            .map_err(|e| StoreError::Failed(format!("ending the log was abandoned: {e}")))?
            .map_err(StoreError::from)
    }

    /// Serve one volume, and nothing else of the store, on a socket at `path`.
    pub fn serve(&self, volume: &str, path: &Path) -> std::io::Result<volume::Serving> {
        let listener = std::os::unix::net::UnixListener::bind(path)?;
        if let Some(log) = &self.log {
            log.prepare(volume)?;
        }
        Ok(volume::serve(listener, self.store.clone(), volume))
    }

    /// The store's calls block, so each of these runs on a blocking thread.
    async fn blocking<T: Send + 'static>(
        &self,
        what: impl FnOnce(&dyn ObjectStore) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || what(&*store))
            .await
            .map_err(|e| StoreError::Failed(format!("a call to the store was abandoned: {e}")))?
    }

    /// Make an empty volume.
    pub async fn create(&self, volume: &str) -> Result<()> {
        let name = volume.to_owned();
        self.blocking(move |s| Ok(volume::create(s, &name)?)).await
    }

    /// Make `child` a volume that begins as `parent` was at `at`, copying
    /// nothing. Returns the segment that was.
    pub async fn branch(&self, parent: &str, child: &str, at: Option<At>) -> Result<u64> {
        let (parent, child) = (parent.to_owned(), child.to_owned());
        self.blocking(move |s| {
            let at = match at {
                None => None,
                Some(At::Segment(n)) => Some(n),
                Some(At::TimeMs(ms)) => {
                    let ms = u64::try_from(ms)
                        .map_err(|_| StoreError::Invalid("that is before 1970".into()))?;
                    Some(volume::segment_at_time(s, &parent, ms)?)
                }
            };
            Ok(volume::branch(s, &parent, at, &child)?)
        })
        .await
    }

    /// Write the authoritative copy of a record. Done before the local copy,
    /// so a record this host knows is never one the store does not.
    pub async fn put(&self, record: &Record) -> Result<()> {
        let key = record_key(&record.id);
        let bytes = serde_json::to_vec(record).map_err(|e| StoreError::Failed(e.to_string()))?;
        self.blocking(move |s| Ok(s.put(&key, &bytes)?)).await
    }

    /// Delete a database's volume and then its record. Asked again after a
    /// failure, so what is already gone is not an error.
    pub async fn delete(&self, record: &Record) -> Result<()> {
        let (name, key) = (record.volume.clone(), record_key(&record.id));
        self.blocking(move |s| {
            match volume::delete(s, &name) {
                Ok(()) | Err(Error::NotFound(_)) => {}
                Err(e) => return Err(e.into()),
            }
            Ok(s.delete(&key)?)
        })
        .await
    }

    /// Give up what only moments before `before_ms` need.
    pub async fn clean(&self, volume: &str, before_ms: u64) -> Result<Cleaned> {
        let name = volume.to_owned();
        self.blocking(move |s| Ok(volume::clean(s, &name, before_ms)?))
            .await
    }

    /// The store's own copy of a record.
    pub async fn get(&self, id: &DbId) -> Result<Option<Record>> {
        let id = id.clone();
        self.blocking(move |s| read(s, &id)).await
    }

    /// Fill the catalogue with every record of the store: this host has taken
    /// over from one that was lost. Returns how many it lacked. One that was
    /// stopped part way carries on where it was. When the history of each was
    /// to be looked at went with the lost host: it is now `due_ms`.
    pub async fn recover(&self, catalogue: &Catalogue, due_ms: u64) -> Result<u64> {
        let mut after: Option<String> = None;
        let mut found = 0;
        loop {
            let from = after.clone();
            let keys = self
                .blocking(move |s| Ok(s.list(RECORDS, from.as_deref(), KEYS_AT_ONCE)?))
                .await?;
            let Some(last) = keys.last() else { break };
            after = Some(last.clone());
            let ids = keys
                .iter()
                .map(|key| {
                    DbId::parse(&key[RECORDS.len()..])
                        .ok_or_else(|| StoreError::Failed(format!("{key} is not a record")))
                })
                .collect::<Result<Vec<_>>>()?;
            for some in catalogue.unknown(ids)?.chunks(RECORDS_AT_ONCE) {
                let some = some.to_vec();
                let records = self.blocking(move |s| read_all(s, &some)).await?;
                found += records.len() as u64;
                catalogue.learn(records, due_ms).await?;
            }
        }
        catalogue.set_complete().await?;
        Ok(found)
    }

    /// Take the store over from whichever gateway had it, which stops when it
    /// next looks ([`Volumes::lost`]). Until then no write of it can be lost
    /// or mixed with this one's, since a volume has one writer.
    pub async fn claim(&self) -> Result<String> {
        let me = DbId::random().to_string();
        let bytes = me.clone().into_bytes();
        self.blocking(move |s| Ok(s.put(HOST, &bytes)?)).await?;
        Ok(me)
    }

    /// Whether another gateway has taken the store since `me` was claimed.
    pub async fn lost(&self, me: &str) -> Result<bool> {
        let me = me.to_owned();
        self.blocking(move |s| Ok(s.get(HOST)?.as_deref() != Some(me.as_bytes())))
            .await
    }

    /// Whether the store takes, gives back and forgets an object, and says
    /// that one exists rather than replace it: without that last, two hosts
    /// could write one database.
    pub async fn check(&self) -> Result<()> {
        let key = format!("check/{}", DbId::random());
        self.blocking(move |s| {
            let first = s.create(&key, b"1")?;
            let second = s.create(&key, b"2")?;
            let kept = s.get(&key)?;
            s.delete(&key)?;
            if (first, second) != (Created::Yes, Created::Exists) || kept.as_deref() != Some(b"1") {
                return Err(StoreError::Failed(
                    "it replaces an object it was asked only to create, so two hosts could \
                     write one database"
                        .into(),
                ));
            }
            Ok(())
        })
        .await
    }
}

fn read(store: &dyn ObjectStore, id: &DbId) -> Result<Option<Record>> {
    let key = record_key(id);
    let Some(bytes) = store.get(&key)? else {
        return Ok(None);
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| StoreError::Failed(format!("{key} is not a record: {e}")))
}

/// These records, less those deleted since they were listed.
fn read_all(store: &dyn ObjectStore, ids: &[DbId]) -> Result<Vec<Record>> {
    let share = ids.len().div_ceil(READERS).max(1);
    let read = std::thread::scope(|scope| {
        let readers: Vec<_> = ids
            .chunks(share)
            .map(|some| {
                scope.spawn(move || {
                    some.iter()
                        .filter_map(|id| read(store, id).transpose())
                        .collect::<Result<Vec<_>>>()
                })
            })
            .collect();
        readers
            .into_iter()
            .map(|r| {
                r.join()
                    .unwrap_or_else(|_| Err(StoreError::Failed("a reader panicked".into())))
            })
            .collect::<Result<Vec<_>>>()
    })?;
    Ok(read.into_iter().flatten().collect())
}
