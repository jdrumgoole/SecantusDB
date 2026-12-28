//! A volume as the file system WiredTiger works on.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use secantus_volume::{Error, FileId, Volume};
use secantus_wt::fs::{File, FileKind, FileSystem};

/// A volume's changes become durable in the order they were made, so a sync
/// has to wait only where something is promised once it returns.
///
/// Nothing is promised by a table's file: what makes its new contents count is
/// a later write to the log or to WiredTiger's own files, whose sync covers
/// it. Those wait.
pub struct VolumeFiles {
    volume: Arc<Volume>,
    /// Bytes of log written since the last checkpoint.
    logged: Arc<AtomicU64>,
}

/// A crash, or a branch of a database in use, has this much log read back
/// before the first answer. More would show in the wake; a much smaller limit
/// would have a busy database do little but checkpoint.
const LOG_LIMIT: u64 = 32 << 20;
/// What WiredTiger replaces to complete a checkpoint.
const TURTLE: &str = "WiredTiger.turtle";

struct VolumeFile {
    volume: Arc<Volume>,
    file: FileId,
    kind: FileKind,
    logged: Arc<AtomicU64>,
}

fn io_error(e: Error) -> io::Error {
    let kind = match &e {
        Error::NotFound(_) => io::ErrorKind::NotFound,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, e.to_string())
}

impl VolumeFiles {
    pub fn new(volume: Arc<Volume>) -> VolumeFiles {
        VolumeFiles {
            volume,
            logged: Arc::default(),
        }
    }

    fn find(&self, name: &str) -> io::Result<FileId> {
        self.volume
            .find(name)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, name.to_string()))
    }
}

impl FileSystem for VolumeFiles {
    fn list(&self, directory: &str, prefix: &str) -> io::Result<Vec<String>> {
        let directory = match directory {
            "" => String::new(),
            d => format!("{d}/"),
        };
        Ok(self
            .volume
            .list(&format!("{directory}{prefix}"))
            .into_iter()
            .map(|name| name[directory.len()..].to_string())
            .filter(|name| !name.contains('/'))
            .collect())
    }

    fn exists(&self, name: &str) -> io::Result<bool> {
        Ok(self.volume.find(name).is_some())
    }

    fn open(&self, name: &str, kind: FileKind, create: bool) -> io::Result<Box<dyn File>> {
        let file = match self.volume.find(name) {
            Some(file) => file,
            None if create => self.volume.create_file(name).map_err(io_error)?,
            None => return Err(io::Error::new(io::ErrorKind::NotFound, name.to_string())),
        };
        Ok(Box::new(VolumeFile {
            volume: self.volume.clone(),
            file,
            kind,
            logged: self.logged.clone(),
        }))
    }

    fn remove(&self, name: &str, durable: bool) -> io::Result<()> {
        self.volume.remove(name).map_err(io_error)?;
        self.settle(durable)
    }

    fn rename(&self, from: &str, to: &str, durable: bool) -> io::Result<()> {
        self.volume.rename(from, to).map_err(io_error)?;
        if to == TURTLE {
            self.logged.store(0, Ordering::Relaxed);
        }
        self.settle(durable)
    }

    fn size(&self, name: &str) -> io::Result<u64> {
        self.volume.size(self.find(name)?).map_err(io_error)
    }

    fn wants_checkpoint(&self) -> bool {
        self.logged.load(Ordering::Relaxed) >= LOG_LIMIT
    }
}

impl VolumeFiles {
    fn settle(&self, durable: bool) -> io::Result<()> {
        if durable {
            self.volume.sync().map_err(io_error)?;
        }
        Ok(())
    }
}

impl File for VolumeFile {
    fn read_at(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        self.volume
            .read_at(self.file, offset, out)
            .map_err(io_error)
    }

    fn write_at(&self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        if self.kind == FileKind::Log {
            self.logged.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        }
        self.volume
            .write_at(self.file, offset, bytes)
            .map_err(io_error)
    }

    fn size(&self) -> io::Result<u64> {
        self.volume.size(self.file).map_err(io_error)
    }

    fn truncate(&self, size: u64) -> io::Result<()> {
        self.volume.truncate(self.file, size).map_err(io_error)
    }

    fn sync(&self, wait: bool) -> io::Result<()> {
        if !wait || self.kind == FileKind::Data {
            return Ok(());
        }
        self.volume.sync().map_err(io_error)
    }
}
