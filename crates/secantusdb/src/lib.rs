//! A single-node MongoDB server you can run inside your own process.
//!
//! SecantusDB speaks the real MongoDB wire protocol on a real TCP socket, over
//! the same WiredTiger storage engine MongoDB ships, scoped to a single node.
//! [`Server`] runs one in-process: a program, or its tests, connects to it
//! with the official `mongodb` driver, with no `mongod` to install or manage.
//!
//! ```
//! let server = secantus_mdb::Server::start()?;
//! // Connect any driver to `server.uri()`, e.g.
//! // mongodb::sync::Client::with_uri_str(server.uri())
//! assert!(server.uri().starts_with("mongodb://127.0.0.1:"));
//! # Ok::<(), secantus_mdb::Error>(())
//! ```
//!
//! [`Server::start`] gives each server its own temporary store, removed when
//! the server is dropped, and an OS-assigned port, so any number can run in
//! parallel. [`Server::builder`] sets a persistent store, a port, auth, TLS,
//! the WiredTiger cache and the background sweepers.
//!
//! Like the `secantusd-mdb` daemon, a server expires TTL-indexed documents
//! every 60 seconds ([`Builder::ttl_sweep`]). The noop oplog heartbeat, which
//! also prunes the oplog, is off by default, as on the daemon
//! ([`Builder::noop_heartbeat`]).
//!
//! Like the embedded Python handle, `start()` advertises a single-node replica
//! set named `secantus` (so drivers accept change streams and transactions)
//! and enables test commands (`configureFailPoint`); turn them off with
//! [`Builder::test_commands`]. The `secantusd-mdb` binary keeps `mongod`'s
//! defaults instead.
//!
//! Building this crate compiles WiredTiger from bundled source, which needs
//! CMake and a C compiler.

mod prepare;

use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub use prepare::{just_forked, prepare};
use secantus_commands::{CursorRegistry, Storage as CmdStorage};
pub use secantus_server::TlsOptions;
use secantus_server::{bind, RunningServer, ServerConfig};
use secantus_storage::supervise::supervise;
use secantus_storage::{
    log_as_written, mongod_engine_config, mongod_message_config, wt_config, Files, Storage,
    StorageOptions,
};
use secantus_storage_adapter::StorageAdapter;

/// The replica-set name [`Server::start`] advertises, as the Python server does.
pub const DEFAULT_REPLICA_SET: &str = "secantus";

/// The WiredTiger cache cap for an embedded server. Smaller than the daemon's
/// 4G because a test suite starts many of these; WiredTiger fills it lazily
/// either way.
pub const DEFAULT_CACHE_SIZE: &str = "256M";

/// How often a server expires TTL-indexed documents unless told otherwise:
/// mongod's and the daemon's 60 seconds.
pub const DEFAULT_TTL_SWEEP: Duration = Duration::from_secs(60);

/// The crate version, which is the server's version (`buildInfo` reports it).
pub const VERSION: &str = secantus_server::VERSION;

/// Why a server could not start.
#[derive(Debug)]
pub enum Error {
    /// Creating the storage directory, or binding the socket, failed.
    Io(std::io::Error),
    /// WiredTiger refused to open the store.
    Storage(String),
    /// The builder was given an inconsistent configuration.
    Config(String),
    /// [`Server::close`]: the store did not close cleanly.
    Close(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Storage(e) => write!(f, "failed to open storage: {e}"),
            Error::Config(e) => write!(f, "invalid server configuration: {e}"),
            Error::Close(e) => write!(f, "the store did not close cleanly: {e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

/// A running SecantusDB MongoDB server. Dropping it stops the server and, for a
/// temporary store, removes the store.
pub struct Server {
    running: Option<RunningServer>,
    address: SocketAddr,
    storage_path: PathBuf,
    temporary: bool,
    /// Observes the store without keeping it open: after the server stops, a
    /// live reference means a connection thread outlived the drain, and the
    /// directory must not be removed under an open WiredTiger.
    storage: Weak<Storage>,
    /// The sweeper threads and the flag that stops them.
    sweepers: Vec<JoinHandle<()>>,
    stop_sweepers: Arc<AtomicBool>,
}

impl Server {
    /// Start a server on `127.0.0.1` with an OS-assigned port and a temporary
    /// store that is removed when the server is dropped.
    pub fn start() -> Result<Server, Error> {
        Server::builder().start()
    }

    /// A builder for a server with a persistent store, a fixed port, auth, TLS
    /// or a different cache size.
    pub fn builder() -> Builder {
        Builder::default()
    }

    /// The bound address.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// The bound port.
    pub fn port(&self) -> u16 {
        self.address.port()
    }

    /// The cursors and transactions clients have open.
    pub fn open_work(&self) -> (usize, i64) {
        self.running
            .as_ref()
            .map_or((0, 0), |r| (r.open_cursors(), r.open_transactions()))
    }

    /// A connection string for this server. It carries `directConnection=true`,
    /// so a driver talks to this node and never waits to discover the
    /// replica-set members it advertises.
    pub fn uri(&self) -> String {
        format!("mongodb://{}/?directConnection=true", self.address)
    }

    /// The store's directory.
    pub fn storage_path(&self) -> &Path {
        &self.storage_path
    }

    /// Stop the server: close the listener, drain the connections, and close
    /// the store (WiredTiger's final checkpoint). Called by `Drop`; calling it
    /// first makes the moment explicit. Idempotent.
    pub fn stop(&mut self) {
        if let Err(e) = self.stop_store() {
            eprintln!("secantus-mdb: {e}");
        }
    }

    /// [`Server::stop`], and whether the store closed cleanly. After `Ok`
    /// every acknowledged write is in the checkpoint the close took, the
    /// store's files are no longer in use, and they may be copied or moved.
    /// After an `Err` the store is as a crash would leave it, and the next
    /// open recovers it from its log.
    pub fn close(mut self) -> Result<(), Error> {
        self.stop_store()
    }

    fn stop_store(&mut self) -> Result<(), Error> {
        let Some(mut running) = self.running.take() else {
            return Ok(());
        };
        // The sweepers first: joined, they have released the store and are
        // not mid-write when the connections drain and WiredTiger closes.
        self.stop_sweepers.store(true, Ordering::SeqCst);
        for sweeper in &self.sweepers {
            sweeper.thread().unpark();
        }
        let mut result = Ok(());
        for sweeper in self.sweepers.drain(..) {
            if sweeper.join().is_err() {
                result = Err(Error::Close("a background sweep panicked".into()));
            }
        }
        running.stop();
        // Dropping the server drops its reference to the store, which closes
        // when the last one goes. Holding that one here, it can be asked how
        // its close went.
        let storage = self.storage.upgrade();
        drop(running);
        match storage.map(Arc::try_unwrap) {
            Some(Ok(storage)) => {
                if let Err(e) = storage.close() {
                    result = Err(Error::Close(e.to_string()));
                }
            }
            Some(Err(_)) => {
                result = Err(Error::Close(
                    "a connection is still using the store".to_string(),
                ));
            }
            None => {}
        }
        self.remove_temporary();
        result
    }

    /// Remove a temporary store once nothing has it open.
    fn remove_temporary(&self) {
        if !self.temporary {
            return;
        }
        if self.storage.strong_count() > 0 {
            // A connection thread outlived stop()'s bounded drain and still has
            // the store open. Removing files from under an open WiredTiger is
            // how a WT_PANIC happens, so leave the directory and say so.
            eprintln!(
                "secantus-mdb: not removing {} -- the store is still open",
                self.storage_path.display()
            );
            return;
        }
        if let Err(e) = std::fs::remove_dir_all(&self.storage_path) {
            eprintln!(
                "secantus-mdb: could not remove {}: {e}",
                self.storage_path.display()
            );
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

impl fmt::Debug for Server {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Server")
            .field("address", &self.address)
            .field("storage_path", &self.storage_path)
            .field("temporary", &self.temporary)
            .field("running", &self.running.is_some())
            .finish()
    }
}

/// Configures a [`Server`]. Every setting has the default [`Server::start`]
/// uses.
#[derive(Debug, Clone)]
pub struct Builder {
    storage_path: Option<PathBuf>,
    host: String,
    port: u16,
    replica_set: Option<String>,
    auth: bool,
    tls: Option<TlsOptions>,
    cache_size: String,
    test_commands: bool,
    diagnostic_data: bool,
    ttl_sweep: Option<Duration>,
    ttl_sweep_at_start: bool,
    noop_heartbeat: Option<Duration>,
    sync_on_commit: bool,
    journal_every_write: bool,
    files: Option<Files>,
    preallocate_log: bool,
    spill_at_start: bool,
    #[cfg(unix)]
    unix_listener: Option<Arc<std::os::unix::net::UnixListener>>,
}

impl Default for Builder {
    fn default() -> Self {
        Builder {
            storage_path: None,
            host: "127.0.0.1".to_string(),
            port: 0,
            replica_set: Some(DEFAULT_REPLICA_SET.to_string()),
            auth: false,
            tls: None,
            cache_size: DEFAULT_CACHE_SIZE.to_string(),
            test_commands: true,
            diagnostic_data: true,
            ttl_sweep: Some(DEFAULT_TTL_SWEEP),
            ttl_sweep_at_start: false,
            noop_heartbeat: None,
            sync_on_commit: false,
            journal_every_write: false,
            files: None,
            preallocate_log: true,
            spill_at_start: true,
            #[cfg(unix)]
            unix_listener: None,
        }
    }
}

impl Builder {
    /// Keep the store at `path` (created if missing) and leave it there when
    /// the server is dropped. Without this the store is temporary.
    pub fn storage_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.storage_path = Some(path.into());
        self
    }

    /// The interface to bind. Default `127.0.0.1`.
    pub fn host(mut self, host: impl Into<String>) -> Self {
        self.host = host.into();
        self
    }

    /// The port to bind. Default `0`, an OS-assigned port, which is the only
    /// race-free choice when tests run in parallel.
    pub fn port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// The replica-set name to advertise, or `None` for a plain standalone.
    /// Change streams and transactions need a replica set.
    pub fn replica_set(mut self, name: Option<&str>) -> Self {
        self.replica_set = name.map(str::to_string);
        self
    }

    /// Require authentication (SCRAM-SHA-256).
    pub fn auth(mut self, on: bool) -> Self {
        self.auth = on;
        self
    }

    /// Serve TLS.
    pub fn tls(mut self, tls: TlsOptions) -> Self {
        self.tls = Some(tls);
        self
    }

    /// The WiredTiger cache cap, in WiredTiger's syntax (`"256M"`, `"1G"`).
    pub fn cache_size(mut self, size: impl Into<String>) -> Self {
        self.cache_size = size.into();
        self
    }

    /// Accept test-only commands such as `configureFailPoint`. Default on.
    pub fn test_commands(mut self, on: bool) -> Self {
        self.test_commands = on;
        self
    }

    /// Take a sample of the server's state each second, for
    /// `getDiagnosticData` and the store's `diagnostic.data`, as mongod does
    /// (its `diagnosticDataCollectionEnabled`). Default on. It is most of the
    /// processor time of a server nobody uses.
    pub fn diagnostic_data(mut self, on: bool) -> Self {
        self.diagnostic_data = on;
        self
    }

    /// How often to delete documents a TTL index has expired, or `None` to
    /// start the monitor switched off (`setParameter ttlMonitorEnabled: true`
    /// turns it on). Default [`DEFAULT_TTL_SWEEP`], 60 seconds, as on mongod;
    /// a test that waits for an expiry sets a shorter one.
    pub fn ttl_sweep(mut self, every: Option<Duration>) -> Self {
        self.ttl_sweep = every;
        self
    }

    /// Whether the TTL monitor makes its first pass as the server starts
    /// rather than one period later, as mongod does. For a server that is
    /// stopped while nobody uses it: run for less than a period each time, it
    /// would never expire a document. Default off.
    pub fn ttl_sweep_at_start(mut self, on: bool) -> Self {
        self.ttl_sweep_at_start = on;
        self
    }

    /// How often to write a noop oplog entry, or `None` (the default) for
    /// never. The heartbeat keeps a quiet change stream's resume token
    /// advancing, and each beat also prunes the oplog to its retention bounds.
    pub fn noop_heartbeat(mut self, every: Option<Duration>) -> Self {
        self.noop_heartbeat = every;
        self
    }

    /// Wait for the log to be durable at every commit, whatever the write
    /// concern, as `secantusd-mdb --sync-on-commit` does. Default off.
    pub fn sync_on_commit(mut self, on: bool) -> Self {
        self.sync_on_commit = on;
        self
    }

    /// Acknowledge no write before the journal holds it, whatever its write
    /// concern. What a client is told is as safe as with
    /// [`Builder::sync_on_commit`], for one sync a write instead of two, and
    /// writes that arrive together share one. Default off: a `w: 1` write is
    /// then as mongod's, in the journal within 100 ms.
    pub fn journal_every_write(mut self, on: bool) -> Self {
        self.journal_every_write = on;
        self
    }

    /// Keep the engine's files here rather than in the store's directory
    /// ([`StorageOptions::files`]).
    pub fn files(mut self, files: Files) -> Self {
        self.files = Some(files);
        self
    }

    /// Whether each log file is reserved to its full 128 MB as it is made,
    /// as mongod's is. Default on: a journaled write is somewhat cheaper for
    /// it, and every open reads the whole file back, 250 ms and more
    /// however small the store. Turn it off for a store opened and closed
    /// often; writes are as durable either way.
    pub fn preallocate_log(mut self, on: bool) -> Self {
        self.preallocate_log = on;
        self
    }

    /// Whether to open, as the server starts, the second storage engine that
    /// large aggregations spill to, as mongod does. Default on. Off, the
    /// first of them opens it, or the first `serverStatus`: a server that is
    /// started often and seldom spills starts sooner and takes less memory.
    pub fn spill_at_start(mut self, on: bool) -> Self {
        self.spill_at_start = on;
        self
    }

    /// Serve the connections that reach `listener`, a Unix socket the caller
    /// has bound, instead of a TCP port. Nothing is bound at the host and
    /// port, which are then only what [`Server::address`] and `hello` answer
    /// (port 0 as 27017). The server never removes the socket's file, and a
    /// client that connected before the start waits in the socket's backlog
    /// and is served.
    #[cfg(unix)]
    pub fn unix_listener(
        mut self,
        listener: impl Into<Arc<std::os::unix::net::UnixListener>>,
    ) -> Self {
        self.unix_listener = Some(listener.into());
        self
    }

    /// Open the store and start serving.
    pub fn start(self) -> Result<Server, Error> {
        for (name, every) in [
            ("ttl_sweep", self.ttl_sweep),
            ("noop_heartbeat", self.noop_heartbeat),
        ] {
            if every == Some(Duration::ZERO) {
                return Err(Error::Config(format!(
                    "{name} must be positive; use None to disable it"
                )));
            }
        }
        if self.cache_size.trim().is_empty() || self.cache_size.contains([',', '(', ')', '=']) {
            return Err(Error::Config(format!(
                "cache_size {:?} is not a WiredTiger size",
                self.cache_size
            )));
        }
        let (storage_path, temporary) = match self.storage_path.clone() {
            Some(p) => {
                std::fs::create_dir_all(&p)?;
                (p, false)
            }
            None => (temporary_dir()?, true),
        };
        let started = self.start_in(&storage_path, temporary);
        if started.is_err() && temporary {
            // Nothing holds the store open on the error path.
            let _ = std::fs::remove_dir_all(&storage_path);
        }
        started
    }

    fn start_in(&self, storage_path: &Path, temporary: bool) -> Result<Server, Error> {
        let home = storage_path
            .to_str()
            .ok_or_else(|| Error::Config(format!("{} is not UTF-8", storage_path.display())))?;
        // The embedded handle's 128MB log: many short-lived stores must not
        // each carry a large sparse log file.
        let mut log = wt_config(&self.cache_size, 1000, self.sync_on_commit, "128MB");
        if !self.preallocate_log {
            log = log_as_written(&log);
        }
        let storage = Storage::open_with_options(
            home,
            &StorageOptions {
                wt_config: Some(format!(
                    "{},{},{}",
                    log,
                    mongod_engine_config(),
                    mongod_message_config()
                )),
                // mongod's split, as `secantusd-mdb` creates stores (RM-210).
                data_nonlogged: Some(true),
                // mongod's lock file: a clean shutdown empties it, and the next
                // start reads an unclean one from it (RM-305).
                lock_file: Some("mongod.lock".to_string()),
                // mongod's own end to an oversized transaction: WiredTiger rolls
                // it back under a stuck cache, with no budget ahead of it.
                txn_dirty_budget: Some(false),
                acknowledged_in_journal: self.journal_every_write,
                files: self.files.clone(),
                ..StorageOptions::default()
            },
        )
        .map_err(|e| Error::Storage(e.to_string()))?;
        let storage = Arc::new(storage);
        let weak = Arc::downgrade(&storage);
        let adapter: Arc<dyn CmdStorage> = Arc::new(StorageAdapter::new(storage.clone()));
        // A time-series collection whose bucket collection a kill left
        // uncreated gets it before anyone is answered.
        secantus_commands::create_missing_buckets(adapter.as_ref())
            .map_err(|e| Error::Storage(format!("{e:?}")))?;
        // And what an `$out` left behind goes.
        secantus_commands::drop_temporary(adapter.as_ref())
            .map_err(|e| Error::Storage(format!("{e:?}")))?;
        let config = ServerConfig {
            replica_set_name: self.replica_set.clone(),
            require_auth: self.auth,
            tls: self.tls.clone(),
            enable_test_commands: self.test_commands,
            db_path: self.storage_path.as_ref().map(|p| p.display().to_string()),
            startup_parameters: vec![(
                secantus_commands::ftdc::ENABLED_PARAMETER.to_string(),
                self.diagnostic_data.into(),
            )],
            #[cfg(unix)]
            unix_listener: self.unix_listener.clone(),
            spill_at_start: self.spill_at_start,
            ..ServerConfig::default()
        };
        let addr = format!("{}:{}", self.host, self.port);
        let running = bind(&addr, config, adapter, Arc::new(CursorRegistry::new()))?;
        let stop_sweepers = Arc::new(AtomicBool::new(false));
        let mut sweepers = Vec::new();
        {
            // `None` starts the monitor switched off, as mongod's is with
            // `ttlMonitorEnabled=false`, so `setParameter ttlMonitorEnabled`
            // can turn it on (at mongod's 60-second cadence).
            let every = self.ttl_sweep.unwrap_or(DEFAULT_TTL_SWEEP);
            storage.set_ttl_started_period(every);
            if self.ttl_sweep.is_none() {
                storage.set_ttl_monitor(None, Some(false));
            }
            let storage = storage.clone();
            // Ticked often; the monitor decides whether a pass is due, so
            // `setParameter ttlMonitorSleepSecs` applies to a running server.
            let tick = every.min(Duration::from_millis(500));
            let mut overdue = self.ttl_sweep_at_start && self.ttl_sweep.is_some();
            sweepers.push(spawn_sweeper(
                "TTL monitor",
                tick,
                stop_sweepers.clone(),
                move || {
                    let mut pass = storage.ttl_monitor_tick(every).map(|_| ());
                    if std::mem::take(&mut overdue) && pass.is_ok() {
                        pass = storage
                            .prune_ttl_all_collections(bson::DateTime::now())
                            .map(|_| ());
                    }
                    if let Err(e) = pass {
                        eprintln!("secantus-mdb: TTL sweep failed: {e}");
                    }
                },
            ));
        }
        if let Some(every) = self.noop_heartbeat {
            let storage = storage.clone();
            sweepers.push(spawn_sweeper(
                "noop heartbeat",
                every,
                stop_sweepers.clone(),
                move || {
                    if let Err(e) = storage.emit_noop_heartbeat() {
                        eprintln!("secantus-mdb: noop heartbeat failed: {e}");
                    }
                    if let Err(e) = storage.prune_oplog(None) {
                        eprintln!("secantus-mdb: oplog prune failed: {e}");
                    }
                },
            ));
        }
        // Only the server and the sweepers hold the store from here.
        drop(storage);
        Ok(Server {
            address: running.address(),
            running: Some(running),
            storage_path: storage_path.to_path_buf(),
            temporary,
            storage: weak,
            sweepers,
            stop_sweepers,
        })
    }
}

/// Run `task` every `every` until `stop` is set. The thread is parked in
/// between: unpark it after setting `stop`.
fn spawn_sweeper<F>(
    name: &'static str,
    every: Duration,
    stop: Arc<AtomicBool>,
    mut task: F,
) -> JoinHandle<()>
where
    F: FnMut() + Send + 'static,
{
    thread::spawn(move || {
        supervise(name, || {
            let mut next = Instant::now() + every;
            while !stop.load(Ordering::SeqCst) {
                let now = Instant::now();
                if now >= next {
                    task();
                    next = Instant::now() + every;
                } else {
                    thread::park_timeout(next - now);
                }
            }
        })
    })
}

/// A new, empty directory under the system temp dir, unique to this process
/// and call.
fn temporary_dir() -> std::io::Result<PathBuf> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    loop {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("secantus-mdb-{}-{nanos}-{n}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}
