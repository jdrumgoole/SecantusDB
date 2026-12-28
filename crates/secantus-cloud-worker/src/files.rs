//! A volume as the file system WiredTiger works on.

use std::io;
use std::sync::Arc;

use secantus_volume::{Error, FileId, Volume};
use secantus_wt::fs::{File, FileKind, FileSystem};

/// A volume's changes become durable in the order they were made, so a sync
/// has to wait only where something is promised once it returns.
///
/// Nothing is promised by a table's file: what makes its new contents count is
/// a later write to the log or to WiredTiger's own files, whose sync covers
/// it. Those wait.
pub struct VolumeFiles(pub Arc<Volume>);

struct VolumeFile {
    volume: Arc<Volume>,
    file: FileId,
    kind: FileKind,
}

fn io_error(e: Error) -> io::Error {
    let kind = match &e {
        Error::NotFound(_) => io::ErrorKind::NotFound,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, e.to_string())
}

impl VolumeFiles {
    fn find(&self, name: &str) -> io::Result<FileId> {
        self.0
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
            .0
            .list(&format!("{directory}{prefix}"))
            .into_iter()
            .map(|name| name[directory.len()..].to_string())
            .filter(|name| !name.contains('/'))
            .collect())
    }

    fn exists(&self, name: &str) -> io::Result<bool> {
        Ok(self.0.find(name).is_some())
    }

    fn open(&self, name: &str, kind: FileKind, create: bool) -> io::Result<Box<dyn File>> {
        let file = match self.0.find(name) {
            Some(file) => file,
            None if create => self.0.create_file(name).map_err(io_error)?,
            None => return Err(io::Error::new(io::ErrorKind::NotFound, name.to_string())),
        };
        Ok(Box::new(VolumeFile {
            volume: self.0.clone(),
            file,
            kind,
        }))
    }

    fn remove(&self, name: &str, durable: bool) -> io::Result<()> {
        self.0.remove(name).map_err(io_error)?;
        self.settle(durable)
    }

    fn rename(&self, from: &str, to: &str, durable: bool) -> io::Result<()> {
        self.0.rename(from, to).map_err(io_error)?;
        self.settle(durable)
    }

    fn size(&self, name: &str) -> io::Result<u64> {
        self.0.size(self.find(name)?).map_err(io_error)
    }
}

impl VolumeFiles {
    fn settle(&self, durable: bool) -> io::Result<()> {
        if durable {
            self.0.sync().map_err(io_error)?;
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
