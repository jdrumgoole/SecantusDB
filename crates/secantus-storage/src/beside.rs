//! The files a store has beside WiredTiger's, when WiredTiger's are not in
//! the home directory ([`crate::StorageOptions::files`]).
//!
//! The store's own layout files and the PostgreSQL server's settings file are
//! read and written in the home by name. That directory is this machine's, so
//! each is kept in the store's files as well, under [`KEPT`], and put back in
//! the home before the store is opened.

use std::io;
use std::path::Path;

use secantus_wt::fs::{FileKind, Files};

use crate::{Result, Storage, StorageError};

const KEPT: &str = "beside";

fn failed(what: &str, name: &str, e: io::Error) -> StorageError {
    StorageError::Internal(format!("{what} the store's {name}: {e}"))
}

/// The whole of a file kept in `files`.
pub(crate) fn whole_file(files: &Files, name: &str) -> io::Result<Vec<u8>> {
    let file = files.0.open(name, FileKind::Other, false)?;
    let mut out = vec![0; file.size()? as usize];
    file.read_at(0, &mut out)?;
    Ok(out)
}

/// Make the home's files those the store keeps.
pub(crate) fn restore(files: &Files, home: &Path) -> Result<()> {
    let kept = files
        .0
        .list(KEPT, "")
        .map_err(|e| failed("listing", "files", e))?;
    for name in kept {
        let bytes = whole_file(files, &format!("{KEPT}/{name}"))
            .map_err(|e| failed("reading", &name, e))?;
        std::fs::write(home.join(&name), bytes).map_err(|e| failed("restoring", &name, e))?;
    }
    Ok(())
}

/// Keep the home's `name` as it is now, if it is not already. It becomes
/// durable with, or before, whatever the store next makes durable; `wait`
/// makes it so now.
pub(crate) fn keep(files: &Files, home: &Path, name: &str, wait: bool) -> Result<()> {
    let bytes = match std::fs::read(home.join(name)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(failed("reading", name, e)),
    };
    let kept = format!("{KEPT}/{name}");
    let run = || -> io::Result<()> {
        if files.0.exists(&kept)? && whole_file(files, &kept)? == bytes {
            return Ok(());
        }
        let new = format!("{kept}.new");
        let file = files.0.open(&new, FileKind::Other, true)?;
        file.truncate(0)?;
        file.write_at(0, &bytes)?;
        drop(file);
        files.0.rename(&new, &kept, wait)
    };
    run().map_err(|e| failed("keeping", name, e))
}

impl Storage {
    /// Tell the store that the file `name` in its home was written: where the
    /// store's files are not the home's, it is made durable with them before
    /// this returns.
    pub fn home_file_written(&self, name: &str) -> Result<()> {
        match &self.files {
            Some(files) => keep(files, Path::new(&self.home), name, true),
            None => Ok(()),
        }
    }
}
