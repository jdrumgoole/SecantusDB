//! Where a volume's objects live.
//!
//! A volume asks five things of an object store: create an object that must
//! not exist yet, overwrite one, read a range, list names in order after a
//! given one, and delete. [`FileStore`] keeps objects as files (one machine, a
//! network disk, tests); [`crate::S3Store`] speaks S3.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use crate::error::{Error, Result};

/// How a conditional create ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Created {
    /// The object is durable and this caller wrote it.
    Yes,
    /// An object of that name was there already; nothing was written.
    Exists,
}

/// Durable objects under names. Every method returns only once its effect is
/// durable, and a name written is seen by every later read and listing (S3's
/// own guarantee since 2020).
pub trait ObjectStore: Send + Sync {
    /// Create `key`, unless it exists.
    fn create(&self, key: &str, data: &[u8]) -> Result<Created>;
    /// Create or replace `key`.
    fn put(&self, key: &str, data: &[u8]) -> Result<()>;
    /// The whole object, or `None` if there is none.
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>>;
    /// `len` bytes from `offset`; fewer only at the object's end.
    fn get_range(&self, key: &str, offset: u64, len: usize) -> Result<Vec<u8>>;
    /// Up to `limit` keys starting with `prefix` and sorting after `after`,
    /// in byte order.
    fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>>;
    /// Remove `key`; removing one that is not there is not an error.
    fn delete(&self, key: &str) -> Result<()>;
    /// Remove objects, many at a time, and return how many.
    fn remove(&self, keys: &[String]) -> Result<u64> {
        remove(&|key| self.delete(key), keys)
    }
    /// Remove everything under `prefix`.
    fn clear(&self, prefix: &str) -> Result<()> {
        loop {
            let page = self.list(prefix, None, KEYS_AT_ONCE)?;
            self.remove(&page)?;
            if page.len() < KEYS_AT_ONCE {
                return Ok(());
            }
        }
    }
}

/// Names asked for at once. A store of files looks at all of them each time.
pub(crate) const KEYS_AT_ONCE: usize = 50_000;

/// Objects removed at once.
const REMOVED_AT_ONCE: usize = 32;

/// A store far away answers each request only after a while, and a volume that
/// saw many small commits has many objects.
fn remove(delete: &(dyn Fn(&str) -> Result<()> + Sync), keys: &[String]) -> Result<u64> {
    let next = AtomicUsize::new(0);
    let work = || -> Result<()> {
        while let Some(key) = keys.get(next.fetch_add(1, Ordering::Relaxed)) {
            delete(key)?;
        }
        Ok(())
    };
    std::thread::scope(|s| {
        let at_once: Vec<_> = (0..keys.len().min(REMOVED_AT_ONCE))
            .map(|_| s.spawn(work))
            .collect();
        at_once.into_iter().try_for_each(|t| {
            t.join()
                .unwrap_or_else(|_| Err(Error::Store("removing objects panicked".into())))
        })
    })?;
    Ok(keys.len() as u64)
}

/// Objects as files under a directory.
pub struct FileStore {
    root: PathBuf,
    next_tmp: AtomicU64,
}

impl FileStore {
    pub fn new(root: impl Into<PathBuf>) -> Result<FileStore> {
        let root = root.into();
        fs::create_dir_all(root.join(".tmp"))
            .map_err(|e| Error::Store(format!("{}: {e}", root.display())))?;
        Ok(FileStore {
            root,
            next_tmp: AtomicU64::new(0),
        })
    }

    fn path(&self, key: &str) -> PathBuf {
        self.root.join(key)
    }

    /// A complete, synced temporary file holding `data`.
    fn temporary(&self, data: &[u8]) -> std::io::Result<PathBuf> {
        let n = self.next_tmp.fetch_add(1, Ordering::Relaxed);
        let tmp = self
            .root
            .join(".tmp")
            .join(format!("{}-{n}", std::process::id()));
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        if let Err(e) = f.write_all(data).and_then(|()| f.sync_all()) {
            // Most likely the disk is full: do not leave it fuller.
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(tmp)
    }

    /// Move a finished temporary file to `path` with `place`, making its
    /// directory if it is new, and sync the directory.
    fn place(
        &self,
        tmp: &Path,
        path: &Path,
        place: impl Fn(&Path, &Path) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let dir = path.parent().unwrap_or(&self.root);
        let mut tries = 0;
        loop {
            match place(tmp, path) {
                // A delete may take the directory away again before the file
                // is in it.
                Err(e) if e.kind() == ErrorKind::NotFound && tries < 100 => {
                    tries += 1;
                    match self.make(dir) {
                        // Also said of a directory that was there and has gone
                        // since. It is not the object that exists.
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::NotFound | ErrorKind::AlreadyExists
                            ) => {}
                        made => made?,
                    }
                }
                other => {
                    other?;
                    return match File::open(dir) {
                        // The file has been deleted since, and its directory.
                        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                        dir => dir?.sync_all(),
                    };
                }
            }
        }
    }

    fn make(&self, dir: &Path) -> std::io::Result<()> {
        fs::create_dir_all(dir)?;
        // Each directory just made is a name in the one above it.
        let mut up = dir;
        while let Some(parent) = up.parent().filter(|p| p.starts_with(&self.root)) {
            match File::open(parent) {
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                parent => parent?.sync_all()?,
            }
            up = parent;
        }
        Ok(())
    }

    /// Remove the directories that held `path` and now hold nothing.
    fn prune(&self, path: &Path) -> std::io::Result<()> {
        let mut dir = path.parent();
        while let Some(empty) = dir.filter(|d| *d != self.root && d.starts_with(&self.root)) {
            match fs::remove_dir(empty) {
                Ok(()) => dir = empty.parent(),
                Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => return Ok(()),
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

fn store_error(key: &str, e: std::io::Error) -> Error {
    Error::Store(format!("{key}: {e}"))
}

impl ObjectStore for FileStore {
    fn create(&self, key: &str, data: &[u8]) -> Result<Created> {
        let tmp = self.temporary(data).map_err(|e| store_error(key, e))?;
        // `link` is the create that fails if the name is taken.
        let placed = self.place(&tmp, &self.path(key), |from, to| fs::hard_link(from, to));
        let removed = fs::remove_file(&tmp);
        match placed {
            Ok(()) => {
                removed.map_err(|e| store_error(key, e))?;
                Ok(Created::Yes)
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                // Whoever made it may have ended before its name was durable,
                // and whoever is told that it exists relies on it.
                let path = self.path(key);
                match File::open(path.parent().unwrap_or(&self.root)) {
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    dir => dir
                        .and_then(|dir| dir.sync_all())
                        .map_err(|e| store_error(key, e))?,
                }
                Ok(Created::Exists)
            }
            Err(e) => Err(store_error(key, e)),
        }
    }

    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        let tmp = self.temporary(data).map_err(|e| store_error(key, e))?;
        self.place(&tmp, &self.path(key), |from, to| fs::rename(from, to))
            .map_err(|e| {
                // Gone already if it was the directory that did not sync.
                let _ = fs::remove_file(&tmp);
                store_error(key, e)
            })
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        match File::open(self.path(key)) {
            Ok(mut f) => {
                let mut out = Vec::new();
                f.read_to_end(&mut out).map_err(|e| store_error(key, e))?;
                Ok(Some(out))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(store_error(key, e)),
        }
    }

    fn get_range(&self, key: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        let f = File::open(self.path(key)).map_err(|e| match e.kind() {
            ErrorKind::NotFound => Error::NotFound(format!("object {key}")),
            _ => store_error(key, e),
        })?;
        let mut out = vec![0; len];
        let mut done = 0;
        while done < len {
            match f.read_at(&mut out[done..], offset + done as u64) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(store_error(key, e)),
            }
        }
        out.truncate(done);
        Ok(out)
    }

    fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        // Every prefix this crate lists ends at a directory.
        let dir = prefix.trim_end_matches('/');
        let mut names = Vec::new();
        match fs::read_dir(self.path(dir)) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry.map_err(|e| store_error(prefix, e))?;
                    if entry
                        .file_type()
                        .map_err(|e| store_error(prefix, e))?
                        .is_file()
                    {
                        let key = format!("{dir}/{}", entry.file_name().to_string_lossy());
                        if after.is_none_or(|a| key.as_str() > a) {
                            names.push(key);
                        }
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(store_error(prefix, e)),
        }
        names.sort_unstable();
        names.truncate(limit);
        Ok(names)
    }

    fn delete(&self, key: &str) -> Result<()> {
        let path = self.path(key);
        match fs::remove_file(&path) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
            _ => self.prune(&path),
        }
        .map_err(|e| store_error(key, e))
    }
}

impl ObjectStore for std::sync::Arc<dyn ObjectStore> {
    fn create(&self, key: &str, data: &[u8]) -> Result<Created> {
        (**self).create(key, data)
    }
    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        (**self).put(key, data)
    }
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        (**self).get(key)
    }
    fn get_range(&self, key: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        (**self).get_range(key, offset, len)
    }
    fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        (**self).list(prefix, after, limit)
    }
    fn delete(&self, key: &str) -> Result<()> {
        (**self).delete(key)
    }
    fn remove(&self, keys: &[String]) -> Result<u64> {
        (**self).remove(keys)
    }
    fn clear(&self, prefix: &str) -> Result<()> {
        (**self).clear(prefix)
    }
}

/// Another store, answering each request no sooner than a set time: what a
/// volume does over a store as slow as a remote one, measured on one machine.
pub struct DelayedStore<S> {
    pub inner: S,
    pub write: Duration,
    pub read: Duration,
}

impl<S: ObjectStore> DelayedStore<S> {
    fn after<T>(delay: Duration, f: impl FnOnce() -> T) -> T {
        let started = std::time::Instant::now();
        // Half of it on the way there, the rest on the way back.
        std::thread::sleep(delay / 2);
        let out = f();
        if let Some(rest) = delay.checked_sub(started.elapsed()) {
            std::thread::sleep(rest);
        }
        out
    }
}

impl<S: ObjectStore> ObjectStore for DelayedStore<S> {
    fn create(&self, key: &str, data: &[u8]) -> Result<Created> {
        Self::after(self.write, || self.inner.create(key, data))
    }
    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        Self::after(self.write, || self.inner.put(key, data))
    }
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        Self::after(self.read, || self.inner.get(key))
    }
    fn get_range(&self, key: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        Self::after(self.read, || self.inner.get_range(key, offset, len))
    }
    fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        Self::after(self.read, || self.inner.list(prefix, after, limit))
    }
    fn delete(&self, key: &str) -> Result<()> {
        Self::after(self.write, || self.inner.delete(key))
    }
}
