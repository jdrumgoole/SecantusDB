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

//!
//! The two launchers are also in the proc array, so a superuser signals
//! them (RP-1323, [`signal`]); an auxiliary process is not. A launcher that
//! exits is started again by the postmaster as a new process, with its own
//! pid and start time: each thread here runs one such process after another.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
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

/// What wakes a launcher that sleeps, once it runs.
#[derive(Default)]
struct Wake(OnceLock<Box<dyn Fn() + Send + Sync>>);

impl std::fmt::Debug for Wake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Wake")
    }
}

/// One background process's status entry.
#[derive(Clone, Debug)]
pub(crate) struct Process {
    pub kind: Kind,
    pub pid: i32,
    pub start: bson::DateTime,
    /// Set to have this process exit: one process's alone, so a signal to a
    /// launcher never reaches the one started after it.
    exit: Arc<AtomicBool>,
    wake: Arc<Wake>,
}

impl Process {
    fn new(kind: Kind) -> Self {
        Process {
            kind,
            pid: crate::next_backend_pid(),
            start: bson::DateTime::now(),
            exit: Arc::default(),
            wake: Arc::default(),
        }
    }

    /// Has this process been told to exit?
    pub(crate) fn exiting(&self) -> bool {
        self.exit.load(Ordering::SeqCst)
    }

    /// Have `wake` called when this process is told to exit, for one that is
    /// about to sleep: it looks at [`Self::exiting`] after this.
    pub(crate) fn wake_with(&self, wake: impl Fn() + Send + Sync + 'static) {
        // Said once: a process is one launcher's.
        let _ = self.wake.0.set(Box::new(wake));
    }

    fn tell_to_exit(&self) {
        self.exit.store(true, Ordering::SeqCst);
        if let Some(wake) = self.wake.0.get() {
            wake();
        }
    }
}

fn registry() -> &'static Mutex<HashMap<usize, Vec<Process>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<usize, Vec<Process>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn key(storage: &Arc<Storage>) -> usize {
    Arc::as_ptr(storage) as usize
}

/// `f` over a running server's processes; `None` once it has stopped.
fn with<R>(storage: &Arc<Storage>, f: impl FnOnce(&mut Vec<Process>) -> R) -> Option<R> {
    registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_mut(&key(storage))
        .map(f)
}

/// `AutoVacuumingActive()`: the server's configuration has `autovacuum` and
/// `track_counts` both on.
fn autovacuuming_active(storage: &Arc<Storage>) -> bool {
    let on = |name: &str| crate::alter_system::server_flag(storage, name, true);
    on("autovacuum") && on("track_counts")
}

/// The server's start: its auxiliary processes and its launchers, each
/// with a pid drawn before any client's, in the order a postmaster starts
/// them (`checkpointer`, `bgwriter`, `walwriter`, then the launchers). A
/// store closed before at the same address left nothing behind.
pub(crate) fn start(storage: &Arc<Storage>) {
    let mut kinds = vec![Kind::Checkpointer, Kind::BackgroundWriter, Kind::Walwriter];
    if autovacuuming_active(storage) {
        kinds.push(Kind::AutovacuumLauncher);
    }
    kinds.push(Kind::LogicalLauncher);
    let processes = kinds.into_iter().map(Process::new).collect();
    registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key(storage), processes);
}

/// A process that did not start (a launcher configured away).
pub(crate) fn remove(storage: &Arc<Storage>, kind: Kind) {
    with(storage, |list| list.retain(|p| p.kind != kind));
}

/// The process `pid` has exited.
pub(crate) fn exited(storage: &Arc<Storage>, pid: i32) {
    with(storage, |list| list.retain(|p| p.pid != pid));
}

/// The postmaster starts a process of `kind`, unless one is running.
pub(crate) fn launch(storage: &Arc<Storage>, kind: Kind) {
    with(storage, |list| {
        if !list.iter().any(|p| p.kind == kind) {
            list.push(Process::new(kind));
        }
    });
}

/// The autovacuum launcher `pid` exited: the postmaster starts another at
/// once, while `AutoVacuumingActive()`.
pub(crate) fn relaunch_autovacuum(storage: &Arc<Storage>, pid: i32) {
    exited(storage, pid);
    reloaded(storage);
}

/// The configuration was read again. The autovacuum launcher exits at a
/// reload that turns `autovacuum` or `track_counts` off, and the postmaster
/// starts a new one at the reload that has both on. The settings are read
/// under the registry's lock, so the last reload decides.
pub(crate) fn reloaded(storage: &Arc<Storage>) {
    with(storage, |list| {
        let is = |p: &Process| p.kind == Kind::AutovacuumLauncher;
        if autovacuuming_active(storage) {
            if !list.iter().any(is) {
                list.push(Process::new(Kind::AutovacuumLauncher));
            }
            return;
        }
        for p in list.iter().filter(|p| is(p)) {
            p.tell_to_exit();
        }
        list.retain(|p| !is(p));
    });
}

/// The server stops: every background process ends with it.
pub(crate) fn stop(storage: &Arc<Storage>) {
    registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&key(storage));
}

/// The running process of `kind`, if there is one.
pub(crate) fn current(storage: &Arc<Storage>, kind: Kind) -> Option<Process> {
    with(storage, |list| {
        list.iter().find(|p| p.kind == kind).cloned()
    })
    .flatten()
}

/// Is `pid` a launcher of this server, one a superuser may signal
/// (`BackendPidGetProc` finds no auxiliary process)?
pub(crate) fn is_launcher(storage: &Arc<Storage>, pid: i32) -> bool {
    with(storage, |list| {
        list.iter().any(|p| p.pid == pid && !p.kind.auxiliary())
    })
    .unwrap_or(false)
}

/// Is a background process of this server running as `pid`, of any kind
/// (`kill(pid, 0)` finds it)?
pub(crate) fn exists(storage: &Arc<Storage>, pid: i32) -> bool {
    with(storage, |list| list.iter().any(|p| p.pid == pid)).unwrap_or(false)
}

/// `kill(pid, SIGTERM)` (`terminate`) or `SIGINT` of a launcher: false when
/// it is no longer running. A terminate ends either. A cancel ends the
/// logical replication launcher, whose error is its exit
/// (`StartBackgroundWorker`); the autovacuum launcher runs on.
pub(crate) fn signal(storage: &Arc<Storage>, pid: i32, terminate: bool) -> bool {
    with(storage, |list| {
        let Some(p) = list.iter().find(|p| p.pid == pid && !p.kind.auxiliary()) else {
            return false;
        };
        if terminate || p.kind == Kind::LogicalLauncher {
            p.tell_to_exit();
        }
        true
    })
    .unwrap_or(false)
}

/// The background processes running now, in their status slots' order.
pub(crate) fn running(storage: &Arc<Storage>) -> Vec<Process> {
    let mut list = with(storage, |list| list.clone()).unwrap_or_default();
    list.sort_by_key(|p| p.kind.slot());
    list
}
