//! Giving disk space back: `compact`, as mongod runs it, over this store's
//! collection and index tables.
//!
//! mongod's `compact` runs WiredTiger's compaction (`WT_SESSION::compact`)
//! over the collection's own table and then each of its indexes', and
//! answers `bytesFreed`: the collection's storage size plus its indexes'
//! before, less the same after, and never below zero (a collection written
//! to while it compacts can end larger). Compaction moves the blocks at the
//! end of a file into the free space nearer its start and truncates the
//! file; a file is left alone unless at least `freeSpaceTargetMB` (default
//! 20 MB) of it is free, and WiredTiger then needs 1 MB and a tenth or a
//! fifth of the file free in its first 90% or 80%.
//!
//! Here, as in mongod, a collection's documents are in a table of its own
//! (`collection-<UUID>`, keyed by RecordId) and each of its indexes' entries,
//! the `_id` index's and the unique indexes' among them, in a table of its
//! own (`index-<UUID>`, keyed by KeyString). Those are the files `compact`
//! compacts, so what it gives back is the free space in the collection's own
//! files, and `bytesFreed` is what those files shrank by. That is mongod's
//! measure (file sizes before and after) over the files the collection is
//! kept in.
//!
//! The compaction is WiredTiger 12's, asked as mongod 8.2 asks it
//! (`WiredTigerRecordStore::wtCompact`, `WiredTigerIndexUtil::compact`):
//! `timeout=0`, `dryrun=true` for a dry run, and `free_space_target=<n>MB`
//! when the command gave one. A dry run compacts nothing and answers what
//! WiredTiger estimates it would rewrite, each table's `btree compact bytes
//! rewritten expected`. (Until RM-611 the vendored WiredTiger was 11.2,
//! which had neither, and this module modelled both; RM-316, the dry run's
//! missing estimate, went with it.)

use std::path::Path;
use std::sync::MutexGuard;

use super::*;
pub use crate::auto_compact::AutoCompactOutcome;

/// What a `compact` covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactTarget<'a> {
    /// A collection: the tables its documents and indexes are kept in.
    Collection(&'a str, &'a str),
    /// The oplog (`local.oplog.rs`): its table.
    Oplog,
    /// The catalog, where a database's view definitions are kept
    /// (`system.views`).
    Catalog,
}

/// How a `compact` ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactOutcome {
    /// It ran: the bytes the files gave back (or, for a dry run, the
    /// estimate), never below zero.
    Freed(i64),
    /// Another `compact` of the same target is running (mongod: 96
    /// OperationFailed, "Compaction is already in progress for <ns>").
    AlreadyRunning,
    /// WiredTiger answered `EBUSY` for this table: eviction could not keep
    /// up, or another session held the table exclusively (mongod: 11601
    /// Interrupted, "Compaction interrupted on <table>").
    Busy(String),
}

/// The file WiredTiger keeps `table:<name>` in (one column group, the
/// default): `<name>.wt` in the home.
fn table_file(table: &str) -> String {
    format!("{}.wt", table.trim_start_matches("table:"))
}

/// The whole of a file kept in `files`.
pub(crate) fn whole_file(files: &secantus_wt::fs::Files, name: &str) -> std::io::Result<Vec<u8>> {
    let file = files
        .0
        .open(name, secantus_wt::fs::FileKind::Other, false)?;
    let mut out = vec![0; file.size()? as usize];
    file.read_at(0, &mut out)?;
    Ok(out)
}

impl Storage {
    /// The size of a table's file, 0 when it has none (a table nothing has
    /// written to yet).
    fn file_size(&self, table: &str) -> Result<u64> {
        let name = table_file(table);
        let size = match &self.files {
            Some(files) => files.0.size(&name),
            None => std::fs::metadata(Path::new(&self.home).join(&name)).map(|m| m.len()),
        };
        match size {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
            other => other.map_err(|e| {
                StorageError::Internal(format!("could not read the size of {table}'s file: {e}"))
            }),
        }
    }

    fn has_file(&self, table: &str) -> bool {
        let name = table_file(table);
        match &self.files {
            Some(files) => files.0.exists(&name).unwrap_or(false),
            None => Path::new(&self.home).join(name).exists(),
        }
    }
}

/// Compact one table as mongod 8.2 does: `WT_SESSION::compact` with no time
/// limit, `dryrun=true` for a dry run and `free_space_target=<n>MB` when
/// given. A dry run answers WiredTiger's estimate of the bytes it would
/// rewrite; a compaction answers 0 (the caller measures the files).
pub(crate) fn compact_table(
    session: &Session,
    table: &str,
    dry_run: bool,
    free_space_target_mb: Option<i64>,
) -> Result<i64> {
    let mut config = "timeout=0".to_string();
    if dry_run {
        config.push_str(",dryrun=true");
    }
    if let Some(mb) = free_space_target_mb {
        config.push_str(&format!(",free_space_target={mb}MB"));
    }
    session.compact(table, Some(&config))?;
    if !dry_run {
        return Ok(0);
    }
    Ok(session.statistic(
        &format!("statistics:{table}"),
        secantus_wt::stat::WT_STAT_DSRC_BTREE_COMPACT_BYTES_REWRITTEN_EXPECTED,
    )?)
}

/// Whether a WiredTiger error is `EBUSY`.
pub(crate) fn is_busy(e: &WtError) -> bool {
    e.is_busy()
}

impl Storage {
    /// The tables a `compact` of `target` compacts, in mongod's order (the
    /// records, then the indexes): only those that exist.
    pub fn compact_tables(&self, target: CompactTarget<'_>) -> Result<Vec<String>> {
        let mut tables: Vec<String> = match target {
            CompactTarget::Collection(db, coll) => {
                let session = self.conn.open_session()?;
                let descs = self.index_descs(&session, db, coll)?;
                let mut tables: Vec<String> =
                    collection_table(&session, db, coll)?.into_iter().collect();
                tables.extend(index_table_of(&session, db, coll, ID_INDEX_NAME)?);
                for d in descs.iter().filter(|d| d.name != ID_INDEX_NAME) {
                    tables.extend(index_table_of(&session, db, coll, &d.name)?);
                }
                tables
            }
            CompactTarget::Oplog => vec![self.oplog_uri.clone()],
            CompactTarget::Catalog => vec![COLL_TABLE.to_string()],
        };
        tables.retain(|t| self.has_file(t));
        Ok(tables)
    }

    /// `compact`: compact the tables `target` lives in, and say how many
    /// bytes their files gave back.
    ///
    /// Safe beside every other operation: WiredTiger compacts a table while
    /// other sessions read and write it. Compaction checkpoints, so it holds
    /// the checkpoint gate a background `validate` reads one checkpoint
    /// under; the periodic checkpoint waits for it, and finds compaction's
    /// own checkpoints already taken. A store held in memory has nothing to
    /// give back and answers 0, as mongod's ephemeral engine does.
    pub fn compact(
        &self,
        target: CompactTarget<'_>,
        dry_run: bool,
        free_space_target_mb: Option<i64>,
    ) -> Result<CompactOutcome> {
        if self.in_memory {
            return Ok(CompactOutcome::Freed(0));
        }
        let key = match target {
            CompactTarget::Collection(db, coll) => format!("{db}.{coll}"),
            CompactTarget::Oplog => "local.oplog.rs".to_string(),
            CompactTarget::Catalog => "system.views".to_string(),
        };
        let Some(_running) = CompactClaim::take(&self.compaction.running, key) else {
            return Ok(CompactOutcome::AlreadyRunning);
        };
        let tables = self.compact_tables(target)?;
        let mut before = 0u64;
        for t in &tables {
            before += self.file_size(t)?;
        }
        let session = self.conn.open_session()?;
        let mut estimated = 0i64;
        {
            let _gate = self.compaction_gate();
            if !dry_run {
                self.release_standalone_history()?;
            }
            for t in &tables {
                match compact_table(&session, t, dry_run, free_space_target_mb) {
                    Ok(n) => estimated = estimated.saturating_add(n),
                    Err(StorageError::Wt(e)) if is_busy(&e) => {
                        return Ok(CompactOutcome::Busy(t.clone()));
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        if dry_run {
            return Ok(CompactOutcome::Freed(estimated.max(0)));
        }
        let mut after = 0u64;
        for t in &tables {
            after += self.file_size(t)?;
        }
        Ok(CompactOutcome::Freed(
            (before as i64).saturating_sub(after as i64).max(0),
        ))
    }

    /// (RM-10002.) A standalone `mongod` writes nothing at a timestamp, so a deleted
    /// record's space is free the moment the delete commits (`compact` of a
    /// collection three quarters deleted answered 40,972,288 `bytesFreed`
    /// of 45,101,056, mongod 8.2.11). This store's writes carry timestamps,
    /// and WiredTiger keeps whatever a delete hid until the oldest
    /// timestamp passes it, which trails the clock by five minutes: the
    /// same compaction gave back about half, and the rest only after that
    /// window (and a later checkpoint moved the file's end). A standalone
    /// has no reader at an older time, so compaction first moves the oldest
    /// timestamp up to the newest committed entry, as it is for mongod
    /// where nothing was ever kept. A replica-set member keeps the window,
    /// as mongod's does (`minSnapshotHistoryWindowInSeconds`).
    fn release_standalone_history(&self) -> Result<()> {
        if !self.timestamped {
            return Ok(());
        }
        self.refresh_member();
        if self.member.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(());
        }
        let bound = {
            let st = self.oplog.lock().unwrap_or_else(|e| e.into_inner());
            Storage::all_committed_ts_locked(&st)
        };
        let session = self.conn.open_session()?;
        if let Some(position) = crate::newest_entry_at_or_below(&session, &self.oplog_uri, bound)? {
            crate::set_timestamp_forward(&self.conn, "oldest", position)?;
        }
        Ok(())
    }

    /// Held while WiredTiger compacts, which checkpoints: the periodic
    /// checkpoint and a background `validate` hold it too.
    pub(crate) fn compaction_gate(&self) -> MutexGuard<'_, ()> {
        self.checkpoint_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }
}

/// The store's compaction state: the targets a `compact` is running on.
#[derive(Default)]
pub(crate) struct Compaction {
    running: Mutex<std::collections::HashSet<String>>,
}

impl Storage {
    /// `autoCompact`: turn WiredTiger's background compaction on (with
    /// `runOnce` and `freeSpaceTargetMB`) or off. Enabled, it leaves the
    /// oplog's table out, as mongod's command does. See
    /// [`crate::auto_compact`].
    pub fn auto_compact(
        &self,
        enable: bool,
        run_once: bool,
        free_space_target_mb: Option<i64>,
    ) -> Result<AutoCompactOutcome> {
        if self.in_memory {
            return Ok(AutoCompactOutcome::InMemory);
        }
        let excluded: Vec<String> = if enable && self.has_file(&self.oplog_uri) {
            vec![self.oplog_uri.clone()]
        } else {
            Vec::new()
        };
        let config = crate::auto_compact::config(enable, run_once, free_space_target_mb, &excluded);
        if enable {
            // A standalone keeps no history for the deletes to hide behind
            // (see `release_standalone_history`).
            self.release_standalone_history()?;
        }
        let session = self.conn.open_session()?;
        crate::auto_compact::signal(&session, &config)
    }
}

/// A running `compact`'s claim on its target, released when it ends.
struct CompactClaim<'a> {
    running: &'a Mutex<std::collections::HashSet<String>>,
    key: String,
}

impl<'a> CompactClaim<'a> {
    fn take(running: &'a Mutex<std::collections::HashSet<String>>, key: String) -> Option<Self> {
        let mut set = running.lock().unwrap_or_else(|e| e.into_inner());
        if !set.insert(key.clone()) {
            return None;
        }
        Some(CompactClaim { running, key })
    }
}

impl Drop for CompactClaim<'_> {
    fn drop(&mut self) {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}
