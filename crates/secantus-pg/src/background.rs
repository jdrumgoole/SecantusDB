//! The server's background processes as the backend status array holds
//! them (RP-1141): what `pg_stat_activity` lists beside the client
//! backends, and what `pg_stat_get_db_numbackends(0)` counts.
//!
//! A PostgreSQL 15 postmaster in normal running has five children that are
//! no client's, each with a `PgBackendStatus` entry and no database: the
//! checkpointer, the background writer and the walwriter (auxiliary
//! processes, always running), the autovacuum launcher (while
//! `AutoVacuumingActive()`, that is `autovacuum` and `track_counts` both
//! on), and the logical replication launcher (a background worker, unless
//! `max_logical_replication_workers` is 0). Here the checkpointer, the
//! autovacuum launcher and the logical replication launcher are threads of
//! this server; the background writer's and the walwriter's work, writing
//! dirty pages out and flushing the log, is done by WiredTiger's eviction
//! and log threads, which run for as long as the store is open. Each is
//! registered as the server starts, before it accepts a client, so its pid
//! comes before any client's, as a postmaster's children's do; and each
//! goes as the server stops.
//!
//! Every one waits at its main loop's latch while idle, the wait event a
//! quiet server shows: the background writer hibernating
//! (`BgWriterHibernate`), the others in their `*Main` events.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use secantus_storage::Storage;

/// A background process's `BackendType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Checkpointer,
    BackgroundWriter,
    Walwriter,
    AutovacuumLauncher,
    LogicalLauncher,
}

impl Kind {
    /// `GetBackendTypeDesc`.
    pub(crate) fn backend_type(self) -> &'static str {
        match self {
            Kind::Checkpointer => "checkpointer",
            Kind::BackgroundWriter => "background writer",
            Kind::Walwriter => "walwriter",
            Kind::AutovacuumLauncher => "autovacuum launcher",
            Kind::LogicalLauncher => "logical replication launcher",
        }
    }

    /// The `Activity` wait event of its idle main loop.
    pub(crate) fn wait_event(self) -> &'static str {
        match self {
            Kind::Checkpointer => "CheckpointerMain",
            Kind::BackgroundWriter => "BgWriterHibernate",
            Kind::Walwriter => "WalWriterMain",
            Kind::AutovacuumLauncher => "AutoVacuumMain",
            Kind::LogicalLauncher => "LogicalLauncherMain",
        }
    }

    /// An auxiliary process: its status slot follows every backend's
    /// (`MaxBackends + AuxProcType`), where the two launchers take
    /// backend slots, ahead of any client's.
    pub(crate) fn auxiliary(self) -> bool {
        matches!(
            self,
            Kind::Checkpointer | Kind::BackgroundWriter | Kind::Walwriter
        )
    }

    /// The order of the auxiliary slots (`AuxProcType`): the background
    /// writer, then the checkpointer, then the walwriter.
    fn slot(self) -> u8 {
        match self {
            Kind::AutovacuumLauncher => 0,
            Kind::LogicalLauncher => 1,
            Kind::BackgroundWriter => 2,
            Kind::Checkpointer => 3,
            Kind::Walwriter => 4,
        }
    }
}

/// One background process's status entry.
#[derive(Clone, Debug)]
pub(crate) struct Process {
    pub kind: Kind,
    pub pid: i32,
    pub start: bson::DateTime,
}

fn registry() -> &'static Mutex<HashMap<usize, Vec<Process>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<usize, Vec<Process>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn key(storage: &Arc<Storage>) -> usize {
    Arc::as_ptr(storage) as usize
}

/// The server's start: its auxiliary processes and both launchers, each
/// with a pid drawn before any client's, in the order a postmaster starts
/// them (`checkpointer`, `bgwriter`, `walwriter`, then the launchers). A
/// store closed before at the same address left nothing behind.
pub(crate) fn start(storage: &Arc<Storage>) {
    let start = bson::DateTime::now();
    let processes = [
        Kind::Checkpointer,
        Kind::BackgroundWriter,
        Kind::Walwriter,
        Kind::AutovacuumLauncher,
        Kind::LogicalLauncher,
    ]
    .into_iter()
    .map(|kind| Process {
        kind,
        pid: crate::next_backend_pid(),
        start,
    })
    .collect();
    registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key(storage), processes);
}

/// A process that did not start (a launcher configured away) or has ended.
pub(crate) fn remove(storage: &Arc<Storage>, kind: Kind) {
    if let Some(list) = registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_mut(&key(storage))
    {
        list.retain(|p| p.kind != kind);
    }
}

/// The server stops: every background process ends with it.
pub(crate) fn stop(storage: &Arc<Storage>) {
    registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&key(storage));
}

/// The background processes running now, in their status slots' order.
/// The autovacuum launcher runs only while the server's configuration has
/// `autovacuum` and `track_counts` on (`AutoVacuumingActive`): the
/// postmaster starts it only then, and it exits at the reload that turns
/// either off.
pub(crate) fn running(storage: &Arc<Storage>) -> Vec<Process> {
    let mut list = registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key(storage))
        .cloned()
        .unwrap_or_default();
    if list.iter().any(|p| p.kind == Kind::AutovacuumLauncher) {
        let on = |name: &str| crate::alter_system::server_flag(storage, name, true);
        if !(on("autovacuum") && on("track_counts")) {
            list.retain(|p| p.kind != Kind::AutovacuumLauncher);
        }
    }
    list.sort_by_key(|p| p.kind.slot());
    list
}
