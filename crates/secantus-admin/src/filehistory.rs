//! The query page's history, kept by the console in files of its own.
//!
//! `secantus-mdb-admin` is a client of the server it administers and writes
//! nothing there that is not a command of whoever is logged in, so what the
//! query page remembers is kept where the console runs: a directory of the
//! operator's (`--state-dir`), a folder in it for each server, and in that
//! one file for each owner (a user as `name@database`; one file for
//! everyone on a server without access control). A user who may only read
//! has a history all the same, and it stays on the machine it was typed at.
//!
//! An entry holds what [`crate::history`] hands over, with the credentials
//! already blanked. The files are the operator's alone where the platform
//! has such a thing (mode 0600 in a 0700 directory on Unix). A file is
//! replaced whole, by a rename, so a reader never sees half of one.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::backend::{BackendError, HistoryEntry};
use crate::history::KEPT;

#[derive(Serialize, Deserialize)]
struct Entry {
    id: String,
    kind: String,
    payload: String,
    /// Milliseconds since 1970.
    at: i64,
}

/// One owner's file: the newest entry first.
#[derive(Serialize, Deserialize)]
struct Kept {
    /// Whose it is: read back and compared, so a file is never taken for
    /// another owner's.
    owner: String,
    entries: Vec<Entry>,
}

/// The history of one server's console users.
pub struct FileHistory {
    /// The server's folder; `None` keeps no history.
    dir: Option<PathBuf>,
    /// Held while a file is read, added to and replaced, so two requests
    /// do not each write over the other's entry.
    turn: Mutex<()>,
}

fn failed(what: &str, path: &Path, e: &dyn std::fmt::Display) -> BackendError {
    BackendError(format!("{what} {}: {e}", path.display()))
}

/// A directory only its owner can enter, made with its parents.
fn private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// A new file only its owner can read.
fn private_file(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

impl FileHistory {
    /// The history kept in `dir`; none at all for `None`.
    pub fn new(dir: Option<PathBuf>) -> FileHistory {
        FileHistory {
            dir,
            turn: Mutex::new(()),
        }
    }

    /// `owner`'s file. A user's name may hold anything and be any length;
    /// its hash is a file name on every platform.
    fn file(dir: &Path, owner: &str) -> PathBuf {
        let name: String = Sha256::digest(owner.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        dir.join(format!("{name}.json"))
    }

    fn read(path: &Path, owner: &str) -> Result<Vec<Entry>, BackendError> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(failed("reading", path, &e)),
        };
        let kept: Kept =
            serde_json::from_str(&text).map_err(|e| failed("the history file", path, &e))?;
        if kept.owner != owner {
            return Err(failed("the history file", path, &"it is another owner's"));
        }
        Ok(kept.entries)
    }

    /// Keep an entry for `owner`, and drop that owner's oldest beyond
    /// [`KEPT`].
    pub fn record(&self, owner: &str, kind: &str, payload: &str) -> Result<(), BackendError> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        let _turn = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        private_dir(dir).map_err(|e| failed("creating", dir, &e))?;
        let path = FileHistory::file(dir, owner);
        let mut entries = FileHistory::read(&path, owner)?;
        entries.insert(
            0,
            Entry {
                // The form of id the history's links have always had.
                id: bson::oid::ObjectId::new().to_hex(),
                kind: kind.to_string(),
                payload: payload.to_string(),
                at: bson::DateTime::now().timestamp_millis(),
            },
        );
        entries.truncate(KEPT);
        let text = serde_json::to_string(&Kept {
            owner: owner.to_string(),
            entries,
        })
        .map_err(|e| failed("encoding", &path, &e))?;
        // Written beside it and renamed over it: whole, or not at all.
        let beside = path.with_extension("json.new");
        let mut file = private_file(&beside).map_err(|e| failed("writing", &beside, &e))?;
        file.write_all(text.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|e| failed("writing", &beside, &e))?;
        drop(file);
        fs::rename(&beside, &path).map_err(|e| failed("replacing", &path, &e))
    }

    /// The newest `limit` entries of `owner`, newest first.
    pub fn recent(&self, owner: &str, limit: usize) -> Result<Vec<HistoryEntry>, BackendError> {
        let Some(dir) = &self.dir else {
            return Ok(Vec::new());
        };
        let _turn = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(FileHistory::read(&FileHistory::file(dir, owner), owner)?
            .into_iter()
            .take(limit)
            .map(|entry| HistoryEntry {
                id: entry.id,
                kind: entry.kind,
                payload: entry.payload,
                at_millis: entry.at,
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of this test's own under the build's temporary one.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("filehistory-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn entries_come_back_newest_first_and_each_owner_has_their_own() {
        let dir = scratch("owners");
        let history = FileHistory::new(Some(dir.join("server")));
        assert_eq!(history.recent("ann@admin", 10), Ok(Vec::new()));
        history.record("ann@admin", "find", "{\"a\":1}").unwrap();
        history
            .record("ann@admin", "aggregate", "{\"a\":2}")
            .unwrap();
        history.record("", "find", "{\"anonymous\":true}").unwrap();

        let anns = history.recent("ann@admin", 10).unwrap();
        assert_eq!(
            anns.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
            ["aggregate", "find"]
        );
        assert_eq!(anns[0].payload, "{\"a\":2}");
        assert_eq!(anns[0].id.len(), 24);
        assert_ne!(anns[0].id, anns[1].id);
        assert!(anns[0].at_millis >= anns[1].at_millis);
        assert_eq!(history.recent("ann@admin", 1).unwrap().len(), 1);
        assert_eq!(history.recent("", 10).unwrap().len(), 1);
        assert_eq!(history.recent("bob@admin", 10), Ok(Vec::new()));

        // Another console over the same directory reads what this one kept.
        let again = FileHistory::new(Some(dir.join("server")));
        assert_eq!(again.recent("ann@admin", 10).unwrap().len(), 2);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_oldest_beyond_what_is_kept_are_dropped() {
        let dir = scratch("kept");
        let history = FileHistory::new(Some(dir.clone()));
        for n in 0..KEPT + 3 {
            history.record("u@d", "find", &n.to_string()).unwrap();
        }
        let kept = history.recent("u@d", usize::MAX).unwrap();
        assert_eq!(kept.len(), KEPT);
        assert_eq!(kept[0].payload, (KEPT + 2).to_string());
        assert_eq!(kept[KEPT - 1].payload, "3");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_directory_keeps_nothing_and_a_spoiled_file_is_said() {
        let none = FileHistory::new(None);
        assert_eq!(none.record("u@d", "find", "{}"), Ok(()));
        assert_eq!(none.recent("u@d", 10), Ok(Vec::new()));

        let dir = scratch("spoiled");
        let history = FileHistory::new(Some(dir.clone()));
        history.record("u@d", "find", "{}").unwrap();
        let path = FileHistory::file(&dir, "u@d");
        fs::write(&path, "not json").unwrap();
        let refused = history.recent("u@d", 10).unwrap_err();
        assert!(refused.0.contains("the history file"), "{refused}");
        // And it is not written over: what is there is not understood.
        assert!(history.record("u@d", "find", "{}").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "not json");

        // A file that says it is someone else's is not this owner's.
        fs::write(&path, "{\"owner\":\"other@d\",\"entries\":[]}").unwrap();
        let refused = history.recent("u@d", 10).unwrap_err();
        assert!(refused.0.contains("another owner's"), "{refused}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_files_are_the_operators_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch("modes");
        let history = FileHistory::new(Some(dir.clone()));
        history.record("u@d", "find", "{}").unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&FileHistory::file(&dir, "u@d")), 0o600);
        fs::remove_dir_all(&dir).unwrap();
    }
}
