//! The serve loop, as a library: [`bind`] → [`RunningPgServer`] → `stop`.
//!
//! There is exactly ONE accept path in this crate and this is it. The
//! `secantusd-pg` binary is a CLI wrapper around [`bind`], and the embedded
//! Python handle (`_secantus_server`'s `PgServer`) wraps the same call — so a
//! durability or shutdown fix lands in both by construction, which is the whole
//! reason the loop moved out of `main.rs`.
//!
//! # Storage ownership is the durability contract
//!
//! `Storage` checkpoints WiredTiger in its `Drop`. Without that checkpoint every
//! acknowledged write since the last one is lost — measured 2026-08-31: a
//! SIGTERM after `CREATE TABLE` + `INSERT` left the catalog document and the
//! rows both gone, while the client had been told the writes succeeded.
//!
//! So [`bind`] takes `Storage` **by value** and [`RunningPgServer`] owns it for
//! the rest of its life. It is deliberately NOT an `Arc<Storage>` parameter: a
//! caller holding a second `Arc` would keep the store alive past `stop()`, the
//! checkpoint would not run, and nothing would say so. Handing ownership over
//! makes "stopping the server checkpoints the store" a property of the type
//! rather than a rule someone has to remember.
//!
//! [`RunningPgServer::stop`] therefore: tells the accept loop and every live
//! connection to finish, drains them (each holds an `Arc<Storage>` clone), shuts
//! the tokio runtime down so any straggler is dropped, and only then drops the
//! last `Arc` — which is where the checkpoint happens. If a wedged task still
//! holds a reference when the bounded drain gives up, the checkpoint cannot
//! run, and `stop` says so loudly on stderr rather than returning as though the
//! data were safe.
//!
//! The connections have to be TOLD, not just waited for. A pooled PostgreSQL
//! connection sits idle in `process_socket` indefinitely -- a real backend never
//! hangs up on one -- so a `stop()` that only waited would block for the whole
//! drain timeout every time a caller left a connection open, which in an
//! embedded test is most of the time (measured: 10.8s). Each connection task
//! therefore selects its socket against a shutdown watch, and drops the
//! connection when it fires. Cancelling there is safe: storage calls are
//! synchronous, so a task is never cancelled part-way through a write, and an
//! open transaction rolls back with its handle.

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use secantus_storage::{log_as_written, wt_config, Storage, StorageOptions};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::{DatabaseRegistry, HandlerFactory, PgHandler, TlsConfig};

/// Whether a store this server opens syncs the WiredTiger log on every commit.
///
/// PostgreSQL's default (`synchronous_commit = on`) is that an acknowledged
/// COMMIT survives a crash, and so does this server's DURABLE mode -- the
/// shipped default. The precedence is the storage's own close-time `durable`
/// rule: `SECANTUS_FORCE_DURABLE=1` always syncs; otherwise
/// `SECANTUS_TEST_FAST_STORAGE=1` (the test suite's fast mode) does not, and
/// anything else does. Pure over its inputs so it is testable without touching
/// the process environment.
pub fn sync_on_commit(force_durable: bool, fast_storage: bool) -> bool {
    force_durable || !fast_storage
}

/// The commit-sync METHOD, matched to PostgreSQL's default on this platform.
///
/// `wt_config` asks for `method=fsync`, and on macOS WiredTiger's fsync is
/// `fcntl(F_FULLFSYNC)` -- a drive-cache flush costing ~5-8 ms a commit.
/// PostgreSQL's macOS default is `wal_sync_method = open_datasync` (an
/// `O_DSYNC` WAL file, no `F_FULLFSYNC`), so there this server uses
/// WiredTiger's `method=dsync`, which opens the log `O_DSYNC` the same way.
///
/// **The guarantee that buys, on macOS: an acknowledged COMMIT survives a
/// process kill (and an OS crash the kernel survives far enough to flush),
/// but NOT a power loss** -- the drive's volatile cache is not flushed. That
/// is exactly PostgreSQL's default guarantee on macOS. Linux keeps
/// `method=fsync` (fdatasync, which is PostgreSQL's Linux default too).
/// Measured 2026-10-03 on an M-series Mac, durable autocommit UPDATE median:
/// fsync 7.9 ms, dsync 149 us, PG15 82 us; a SIGKILL after 20 acked runs
/// lost nothing. The Rust MongoDB
/// server does not call this and is unchanged.
///
/// Under `method=dsync` concurrent commits share log writes: stock WiredTiger
/// gives every synced commit a log slot and a synchronous write of its own,
/// and `cmake/patch_wt_dsync_group.py` lets commits that arrive during a write
/// join the next one. A commit still returns, and becomes visible, only after
/// its record is written.
///
/// Under `method=fsync` (Linux) every commit keeps its own slot and write,
/// and `cmake/patch_wt_fsync_group.py` credits one `fsync` with every commit
/// written before it began, where stock WiredTiger credited only the syncing
/// thread's own and the next thread synced again.
pub fn commit_sync_method(config: &str) -> String {
    if cfg!(target_os = "macos") {
        config.replace("method=fsync", "method=dsync")
    } else {
        config.to_string()
    }
}

/// The log file size for a store whose commits sync, where the log is
/// zero-filled ([`zero_filled_log`]).
const ZERO_FILLED_LOG_FILE_MAX: &str = "16MB";

/// Is the log zero-filled on this platform when commits sync? Linux only: it
/// is where it was measured, and macOS syncs a different way
/// ([`commit_sync_method`]).
const ZERO_FILL_SYNCED_LOG: bool = cfg!(target_os = "linux");

/// A log file written with zeros when it is created, for a store whose
/// commits sync, as PostgreSQL does for a WAL segment.
///
/// WiredTiger sizes a new log file with `fallocate`, which reserves the
/// blocks but leaves them UNWRITTEN. The first write into such a block makes
/// the filesystem record that it now holds data, so the `fdatasync` after
/// every commit also commits a filesystem journal transaction. Over blocks
/// that already hold zeros it has only the data to flush. Measured 2026-10-09
/// on a DigitalOcean `c-16` (ext4): the average `fdatasync` went from about
/// 150 to 110 us, and a durable `UPDATE` by primary key from 2.3k to 2.7k
/// statements a second with one client and from 9.0k to 12.1k with eight.
/// Preallocation alone (`prealloc=true`) changed nothing.
///
/// The file is 16 MB, not 128: zero-filling 128 MB added 150 ms to every
/// start, 16 MB adds 25 ms, and the throughput is the same. A transaction
/// larger than one file spans files as before.
///
/// It only applies when commits sync. Without a sync per commit there is no
/// `fdatasync` to make cheaper, and the test suite's fast mode starts
/// thousands of stores.
pub fn zero_filled_log(config: &str, synced: bool) -> String {
    if synced && ZERO_FILL_SYNCED_LOG {
        config.replace("prealloc=false)", "prealloc=false,zero_fill=true)")
    } else {
        config.to_string()
    }
}

/// WiredTiger's eviction triggers raised for this server (RP-256; Joe,
/// 2026-10-25): a transaction's uncommitted writes stay in the cache, and
/// the defaults (20% dirty, 10% updates) roll back one of about 500,000
/// small rows at 4G, where PostgreSQL has no limit. At 50% the limit is
/// about twice that; no setting removes it (a scope decision). Inserted
/// before any `SECANTUS_WT_CONFIG_EXTRA`, which still overrides it.
fn large_transactions(config: &str) -> String {
    config.replacen(
        "statistics=(fast)",
        "statistics=(fast),eviction_dirty_trigger=50,eviction_updates_trigger=50",
        1,
    )
}

/// Open the store the PostgreSQL server serves, with a per-commit log sync in
/// durable mode (see [`sync_on_commit`]).
///
/// The Rust MongoDB server shares `secantus-storage` and keeps its own
/// default (`transaction_sync` off, `--sync-on-commit` to opt in); this is the
/// PG server choosing the synced configuration, not a storage-wide change.
/// Measured 2026-10-02: without it a `CREATE TABLE` + `INSERT` acknowledged
/// just before a SIGKILL were gone after restart.
pub fn open_storage(home: &str) -> secantus_storage::Result<Storage> {
    open_storage_with(home, &StoreOptions::default())
}

/// [`open_storage`] with a WiredTiger cache cap other than the daemon's 4G, in
/// WiredTiger's syntax (`"256M"`). The embedded [`crate::PgServer`] uses a
/// smaller one, because a test suite starts many servers.
pub fn open_storage_with_cache(home: &str, cache_size: &str) -> secantus_storage::Result<Storage> {
    open_storage_with(home, &StoreOptions::default().cache_size(cache_size))
}

/// How [`open_storage_with`] opens the store.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct StoreOptions {
    /// The WiredTiger cache cap, in WiredTiger's syntax (`"256M"`).
    pub cache_size: String,
    /// See [`secantus_storage::StorageOptions::transaction_memory`].
    pub transaction_memory: Option<u64>,
    /// Write each 16 MB log file full of zeros before it is used, where
    /// commits sync ([`zero_filled_log`]): a durable commit is cheaper for
    /// it, but every open writes and syncs a whole file and every open
    /// after it reads one, 30 ms and more on a store of a few kilobytes.
    /// On by default. Off, a log file grows as it is written: for a store
    /// opened and closed often, or one whose files are not on a local disk.
    /// Every commit syncs either way, and a crash recovers the same.
    pub preallocate_log: bool,
    /// Keep the engine's files here rather than in the store's directory
    /// ([`StorageOptions::files`]); `preallocate_log` is then off.
    pub files: Option<secantus_storage::Files>,
}

impl Default for StoreOptions {
    fn default() -> Self {
        StoreOptions {
            cache_size: "4G".into(),
            transaction_memory: None,
            preallocate_log: true,
            files: None,
        }
    }
}

impl StoreOptions {
    /// See the field.
    pub fn transaction_memory(mut self, bytes: Option<u64>) -> Self {
        self.transaction_memory = bytes;
        self
    }

    /// See the field.
    pub fn cache_size(mut self, size: impl Into<String>) -> Self {
        self.cache_size = size.into();
        self
    }

    /// See the field.
    pub fn preallocate_log(mut self, on: bool) -> Self {
        self.preallocate_log = on;
        self
    }
}

/// [`open_storage`] with everything [`StoreOptions`] can say.
pub fn open_storage_with(home: &str, options: &StoreOptions) -> secantus_storage::Result<Storage> {
    secantus_pgplan::cancel::ask_for_memory(secantus_core::process_memory::room_for);
    let force = std::env::var("SECANTUS_FORCE_DURABLE").as_deref() == Ok("1");
    let fast = std::env::var("SECANTUS_TEST_FAST_STORAGE").as_deref() == Ok("1");
    // The same engine knobs as `Storage::open`'s default config, with only
    // `transaction_sync` chosen here.
    let synced = sync_on_commit(force, fast);
    // Filling the log ahead saves a local file system's work, not another's.
    let filled = synced && options.preallocate_log && options.files.is_none();
    let log_file_max = if filled && ZERO_FILL_SYNCED_LOG {
        ZERO_FILLED_LOG_FILE_MAX
    } else {
        "128MB"
    };
    let config = commit_sync_method(&large_transactions(&wt_config(
        &options.cache_size,
        1000,
        synced,
        log_file_max,
    )));
    let config = if options.preallocate_log && options.files.is_none() {
        zero_filled_log(&config, filled)
    } else {
        log_as_written(&config)
    };
    // Opening can rebuild an outdated index (`rebuild_outdated_indexes`); one
    // this server rebuilds keeps PostgreSQL's BinData order. Scoped, because
    // the opening thread may be a caller's (an embedded server's Python).
    let storage = secantus_core::order::with_bindata_order(
        secantus_core::order::BinDataOrder::Bytes,
        || {
            Storage::open_with_options(
                home,
                &StorageOptions {
                    wt_config: Some(config),
                    sql_rows: true,
                    transaction_memory: options.transaction_memory,
                    files: options.files.clone(),
                    ..StorageOptions::default()
                },
            )
        },
    )?;
    // The host's libc collations, imported when the store was created
    // (RP-1546).
    crate::system_collations::install(&storage)?;
    Ok(storage)
}

/// How long `stop` waits for live connection tasks to finish before giving up
/// on a clean drain and tearing the runtime down anyway. A backstop, not the
/// expected path: the shutdown watch ends idle connections immediately.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the runtime shutdown waits for a worker still inside a synchronous
/// storage call. Storage calls are sync, so a task is never cancelled mid-write;
/// this only bounds how long we wait for one to come back.
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// How many connections are live, and a wait for there to be none.
#[derive(Default)]
struct Active {
    count: Mutex<usize>,
    none: Condvar,
}

impl Active {
    fn count(&self) -> usize {
        *self.count.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wait until no connection is live, or `timeout` passes.
    fn wait_for_none(&self, timeout: Duration) {
        let count = self.count.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self
            .none
            .wait_timeout_while(count, timeout, |n| *n > 0)
            .unwrap_or_else(|e| e.into_inner());
    }
}

/// Increments the live-connection count for a connection task's lifetime and
/// decrements on drop — so a cancelled or panicking task still releases its
/// slot. The count reaching zero is what tells `stop` that no task holds an
/// `Arc<Storage>` any more.
struct ConnGuard(Arc<Active>);

impl ConnGuard {
    fn new(active: Arc<Active>) -> Self {
        *active.count.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        ConnGuard(active)
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        let mut count = self.0.count.lock().unwrap_or_else(|e| e.into_inner());
        *count -= 1;
        if *count == 0 {
            self.0.none.notify_all();
        }
    }
}

/// A running PostgreSQL-wire server: a bound address, the runtime its accept
/// loop lives on, and the `Storage` it owns.
///
/// Dropping it (or calling [`stop`](Self::stop)) shuts the server down and
/// closes the store, checkpointing WiredTiger. See the module docs for why the
/// handle owns the storage.
pub struct RunningPgServer {
    address: SocketAddr,
    /// `None` once stopped. Dropping the runtime is what cancels any connection
    /// task the drain did not catch.
    runtime: Option<Runtime>,
    accept: Option<JoinHandle<()>>,
    stop_flag: Arc<AtomicBool>,
    /// Broadcast to the accept loop and every live connection task. Sending
    /// `true` is what makes an idle pooled connection let go promptly.
    shutdown: watch::Sender<bool>,
    active: Arc<Active>,
    /// The last `Arc` to the store. `stop` drops it — that is the checkpoint.
    storage: Option<Arc<Storage>>,
    /// The autovacuum launcher, joined before the store closes.
    autovacuum: Option<std::thread::JoinHandle<()>>,
    /// The logical replication launcher, stopped before the statistics
    /// are written: its scans reach them as it exits (RP-1096).
    logical_launcher: Option<crate::logical_launcher::Launcher>,
    /// Set by `stop` once the store is known to be closed (its last reference
    /// dropped, so the close-checkpoint ran).
    store_closed: bool,
    /// Every expression index's fields are right on every row, as far as
    /// this server found and wrote them.
    rows_current: bool,
    /// What went wrong closing the store, for [`Self::close`].
    close_error: Option<String>,
    live: Arc<crate::live::Live>,
}

impl RunningPgServer {
    /// A handle that re-reads the server's login files. After `stop` a
    /// reload changes what no connection will see.
    pub fn reloader(&self) -> crate::live::Reloader {
        crate::live::Reloader(self.live.clone())
    }

    /// The address the listener actually BOUND. With `127.0.0.1:0` this is how
    /// the caller learns the kernel-assigned port; it is resolved inside
    /// [`bind`], before the handle exists, so there is never a window in which
    /// the port is chosen but not yet listened on.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// A libpq connection string a client can use (`dbname=postgres
    /// user=postgres`). Matches what the psycopg gauge and the slice tests
    /// build by hand.
    pub fn dsn(&self) -> String {
        format!(
            "host={} port={} dbname=postgres user=postgres",
            self.address.ip(),
            self.address.port()
        )
    }

    /// The store, without keeping it open.
    pub(crate) fn storage_weak(&self) -> std::sync::Weak<Storage> {
        self.storage
            .as_ref()
            .map(Arc::downgrade)
            .unwrap_or_default()
    }

    /// Whether [`stop`](Self::stop) has run and closed the store. False before
    /// `stop`, and after a `stop` whose drain gave up with the store still
    /// referenced (reported on stderr). A caller that owns the store's
    /// directory removes it only when this is true: deleting files from under
    /// an open WiredTiger is how a `WT_PANIC` happens.
    pub fn store_closed(&self) -> bool {
        self.store_closed
    }

    /// Stop accepting, drain connections, and close the store (checkpointing
    /// WiredTiger). Idempotent — a second call is a no-op — and called by
    /// `Drop`.
    ///
    /// Safe to call from anywhere, a tokio runtime included. The teardown ends
    /// by shutting down the handle's OWN runtime, which tokio refuses from an
    /// async context ("Cannot drop a runtime in a context where blocking is not
    /// allowed"), so a `#[tokio::test]` that let the handle fall out of scope
    /// used to panic in `Drop`. From inside a runtime the teardown now runs on
    /// a plain thread and this call waits for it, so it still returns only
    /// once the store is closed -- the checkpoint is not left to race the
    /// caller.
    pub fn stop(&mut self) {
        if self.storage.is_none() {
            return;
        }
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(storage) = self.storage.as_ref() {
            crate::background::stop(storage);
        }
        // The launcher sees the flag at once, or when the table its worker
        // is on is done.
        if let Some(launcher) = self.autovacuum.take() {
            launcher.thread().unpark();
            let _ = launcher.join();
        }
        if let Some(launcher) = self.logical_launcher.take() {
            launcher.stop();
        }
        // Tell the accept loop and every live connection to finish. Ignore a
        // send error: it only means every receiver is already gone.
        let _ = self.shutdown.send(true);
        if let Some(handle) = self.accept.take() {
            handle.abort();
        }
        let teardown = Teardown {
            address: self.address,
            active: Arc::clone(&self.active),
            runtime: self.runtime.take(),
            storage: self.storage.take(),
            rows_current: self.rows_current,
        };
        if tokio::runtime::Handle::try_current().is_err() {
            self.closed_as(teardown.run());
            return;
        }
        // Inside a runtime: hand the blocking part to a thread that is not.
        // Joining blocks this worker until the store is closed, which is what
        // `stop` promises; the server's connections run on its own runtime,
        // so nothing the drain waits for needs the caller's.
        match std::thread::Builder::new()
            .name("secantus-pg-stop".into())
            .spawn(move || teardown.run())
        {
            Ok(thread) => match thread.join() {
                Ok(closed) => self.closed_as(closed),
                Err(panic) => std::panic::resume_unwind(panic),
            },
            // No thread to be had: report it rather than return as if stopped
            // (the teardown was moved into the failed spawn and dropped, which
            // is exactly the runtime drop this path exists to avoid).
            Err(e) => {
                let e = format!(
                    "could not start the shutdown thread for {}: {e}; the store's \
                     close-checkpoint may not have run",
                    self.address
                );
                eprintln!("secantus-pg: WARNING: {e}");
                self.close_error = Some(e);
            }
        }
    }

    fn closed_as(&mut self, closed: Closed) {
        self.store_closed = closed.store_closed;
        self.close_error = closed.error;
    }

    /// [`stop`](Self::stop), and whether the store closed cleanly: `Err`
    /// carries the first write or checkpoint of the close that failed, or a
    /// drain that gave up with the store still open. Each is on stderr too.
    /// After an `Err` the next open recovers the store from its log, as
    /// after a crash.
    pub fn close(mut self) -> Result<(), String> {
        self.stop();
        match self.close_error.take() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

/// How a [`Teardown`] ended.
struct Closed {
    /// False only when a reference outlived the drain.
    store_closed: bool,
    /// The first thing that failed.
    error: Option<String>,
}

/// What this build notes in the store as it closes one cleanly, whose
/// expression indexes' fields it kept on every row and whose sessions took
/// their temporary objects with them: the next open of this build, finding
/// the note and nothing written since, need not look for what
/// [`bring_up_to_date`] puts right (`Storage::set_close_note`).
const CLOSE_NOTE: &str = concat!("secantus-pg ", env!("CARGO_PKG_VERSION"));

/// The blocking half of [`RunningPgServer::stop`]: wait for the connections,
/// shut the runtime down, and close the store. Owns everything it touches so it
/// can run on a thread of its own.
struct Teardown {
    address: SocketAddr,
    active: Arc<Active>,
    runtime: Option<Runtime>,
    storage: Option<Arc<Storage>>,
    rows_current: bool,
}

impl Teardown {
    /// Close the store, and answer how that went.
    fn run(mut self) -> Closed {
        // Wait for the connections, bounded. Each holds an `Arc<Storage>`
        // clone and the checkpoint below cannot run while one is outstanding.
        self.active.wait_for_none(DRAIN_TIMEOUT);
        // Dropping the runtime cancels whatever the drain did not catch. A task
        // inside a synchronous storage call is not cancelled mid-write —
        // cancellation only happens at an await point — so this cannot tear a
        // write; it only bounds how long we wait for one to return.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
        }
        let mut closed = Closed {
            store_closed: true,
            error: None,
        };
        let Some(storage) = self.storage.take() else {
            return closed;
        };
        let mut fail = |e: String| {
            eprintln!("secantusd-pg: {e}");
            closed.error.get_or_insert(e);
        };
        let _all = secantus_core::process_memory::unrefused();
        // The heaps' last changes reach the store (RP-193).
        let heaps_written = crate::heap::flush_store(&storage, true);
        // The oid counter's exact next, as a shutdown checkpoint
        // records it (RP-1876).
        if let Err(e) = crate::save_oid_counter(&storage) {
            fail(format!("could not write the oid counter: {e}"));
        }
        // The cumulative statistics survive a clean shutdown (RP-070).
        if let Err(e) = crate::pgstat::save_store(&storage) {
            fail(format!("could not write the statistics: {e}"));
        }
        // What the next open may skip, should nothing else write the store.
        let temp_left = crate::TEMP_OBJECTS_LEFT.load(Ordering::Acquire);
        if self.rows_current && heaps_written && !temp_left {
            storage.set_close_note(CLOSE_NOTE);
        }
        match Arc::try_unwrap(storage) {
            Ok(storage) => {
                // The close-checkpoint. `Storage` logs each failure.
                if let Err(e) = storage.close() {
                    closed
                        .error
                        .get_or_insert(format!("closing the store: {e}"));
                }
            }
            Err(still_shared) => {
                // Never silent: this is a database, and reaching here means
                // the acknowledged writes since the last checkpoint are at
                // risk. Report it rather than returning as if stopped.
                let e = format!(
                    "the store behind {} is still referenced after the shutdown \
                     drain ({} live connection(s)); its close-checkpoint has NOT \
                     run and writes since the last checkpoint may be lost",
                    self.address,
                    self.active.count(),
                );
                eprintln!("secantus-pg: WARNING: {e}");
                closed.error.get_or_insert(e);
                closed.store_closed = false;
                drop(still_shared);
            }
        }
        closed
    }
}

impl Drop for RunningPgServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Each connection thread's (and runtime worker's) stack: see `bind`.
pub const WORKER_STACK_BYTES: usize = 256 << 20;

/// Open a listener on `addr` and start serving the PostgreSQL wire protocol
/// over `storage`.
///
/// Synchronous and runtime-free by contract: an embedder calls this from a
/// plain thread (a Python thread, in the `_secantus_server` case), so the
/// handle brings its own tokio runtime rather than requiring an ambient one.
/// The bound address is resolved before returning, which is what makes
/// `"127.0.0.1:0"` usable.
///
/// It may equally be called from INSIDE a runtime -- a `#[tokio::test]`, the
/// way a Rust caller writes one. It used to `block_on` its own runtime to bind
/// the listener, which tokio refuses from an async context ("Cannot start a
/// runtime from within a runtime"), so it panicked before returning a handle.
/// Nothing here blocks on a runtime now: the socket is bound with std, and
/// registered with the handle's runtime by entering it.
///
/// `storage` is taken by value and owned by the returned handle — see the
/// module docs; that ownership is what makes `stop()` checkpoint.
pub fn bind(
    addr: &str,
    storage: Storage,
    databases: Arc<DatabaseRegistry>,
) -> io::Result<RunningPgServer> {
    bind_tls(addr, storage, databases, None)
}

/// [`bind`], offering TLS when `tls` names a certificate and key.
///
/// The files are read HERE, before the socket is bound: a path that does not
/// open or a key that does not match is an error from this call, never a
/// server that came up without the TLS it was asked for.
pub fn bind_tls(
    addr: &str,
    storage: Storage,
    databases: Arc<DatabaseRegistry>,
    tls: Option<&TlsConfig>,
) -> io::Result<RunningPgServer> {
    bind_with(
        addr,
        storage,
        databases,
        &ServerOptions {
            tls: tls.cloned(),
            ..ServerOptions::default()
        },
    )
}

/// What a server is started with beyond its address and its store.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ServerOptions {
    /// Offer TLS with this certificate and key; see [`bind_tls`].
    pub tls: Option<TlsConfig>,
    /// Trust a user there is no role for, as a role with no password is
    /// trusted. By default such a user is refused, as PostgreSQL refuses a
    /// role that does not exist.
    pub trust_unknown_users: bool,
    /// A `pg_hba.conf`. With one, its lines decide every login and the
    /// options that stand in for such lines may not be given.
    pub hba_file: Option<std::path::PathBuf>,
    /// The `pg_ident.conf` a `map=` in the `pg_hba.conf` is looked up in.
    pub ident_file: Option<std::path::PathBuf>,
    /// Serve the connections of this Unix socket and listen on no TCP port;
    /// see [`ServerOptions::unix_listener`].
    #[cfg(unix)]
    pub unix_listener: Option<Arc<std::os::unix::net::UnixListener>>,
    /// This is [`crate::prepare`]'s own server: its start is not the time
    /// `pg_postmaster_start_time()` reports.
    pub(crate) preparing: bool,
}

impl ServerOptions {
    pub fn tls(mut self, tls: Option<TlsConfig>) -> Self {
        self.tls = tls;
        self
    }

    /// Trust a user there is no role for, as a role with no password is
    /// trusted: a test that connects as a name nobody created. By default
    /// such a user is asked for a password, as PostgreSQL asks one under a
    /// `scram-sha-256` line in `pg_hba.conf`, and none it gives is right.
    pub fn trust_unknown_users(mut self, trust: bool) -> Self {
        self.trust_unknown_users = trust;
        self
    }

    /// Refuse a user there is no role for: the default since 0.1.0-beta.17,
    /// so `refuse_unknown_users(true)` changes nothing and `(false)` is
    /// [`ServerOptions::trust_unknown_users`].
    #[deprecated(note = "unknown users are refused by default; use trust_unknown_users")]
    pub fn refuse_unknown_users(mut self, refuse: bool) -> Self {
        self.trust_unknown_users = !refuse;
        self
    }

    /// Decide every login by the `pg_hba.conf` at this path: the first line
    /// that matches a connection's transport, database, user and address
    /// says how it must prove who it is, and a connection no line matches
    /// is refused. The file takes the place of
    /// [`ServerOptions::trust_unknown_users`] and of [`TlsConfig`]'s
    /// `require_tls`, `client_cert`, `client_name` and `user_map`, and
    /// giving one of those beside it is an error.
    pub fn hba_file(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.hba_file = Some(path.into());
        self
    }

    /// The `pg_ident.conf` for a `map=` in the `pg_hba.conf`.
    pub fn ident_file(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.ident_file = Some(path.into());
        self
    }

    /// Serve the connections that reach this Unix socket, bound by the
    /// caller, INSTEAD of a TCP port: the address given beside it is then
    /// only the one the server names itself by (port 0 as 5432), and
    /// nothing is bound there. A connection made before the server started
    /// waits in the socket's backlog and is served once it has.
    ///
    /// The server shares the socket and never removes its file, so the
    /// caller may hand the same listener to one server after another. It
    /// is made non-blocking. TLS is not offered over it, as PostgreSQL
    /// offers none; `local` lines of a `pg_hba.conf` decide its logins.
    #[cfg(unix)]
    pub fn unix_listener(mut self, listener: Arc<std::os::unix::net::UnixListener>) -> Self {
        self.unix_listener = Some(listener);
        self
    }

    /// The `pg_hba.conf` and what it needs, checked against the options it
    /// replaces.
    fn hba_files(&self, data_dir: &std::path::Path) -> io::Result<Option<crate::hba::HbaFiles>> {
        // Without `--hba-file`, the data directory's `pg_hba.conf` and
        // `pg_ident.conf` when the store has them, as PostgreSQL reads them
        // by default (Joe, 2026-10-23); without either, the options' rules.
        let default_hba = data_dir.join("pg_hba.conf");
        let default_ident = data_dir.join("pg_ident.conf");
        let defaulted;
        let options = if self.hba_file.is_none() && default_hba.exists() {
            defaulted = ServerOptions {
                hba_file: Some(default_hba),
                ident_file: self
                    .ident_file
                    .clone()
                    .or_else(|| default_ident.exists().then_some(default_ident)),
                ..self.clone()
            };
            &defaulted
        } else {
            self
        };
        options.hba_files_given()
    }

    fn hba_files_given(&self) -> io::Result<Option<crate::hba::HbaFiles>> {
        let Some(hba_file) = &self.hba_file else {
            if self.ident_file.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a user name map file is for a pg_hba.conf, and none was given",
                ));
            }
            return Ok(None);
        };
        let replaced = [
            (self.trust_unknown_users, "trusting unknown users"),
            (
                self.tls.as_ref().is_some_and(|tls| tls.require_tls),
                "requiring TLS",
            ),
            (
                self.tls
                    .as_ref()
                    .is_some_and(|tls| tls.client_cert != crate::tls::ClientCert::Optional),
                "a client certificate mode",
            ),
            (
                self.tls
                    .as_ref()
                    .is_some_and(|tls| tls.client_name != crate::tls::ClientName::CommonName),
                "a client name",
            ),
            (
                self.tls.as_ref().is_some_and(|tls| tls.user_map.is_some()),
                "a user name map",
            ),
        ];
        if let Some((_, what)) = replaced.iter().find(|(given, _)| *given) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{what} is said in the pg_hba.conf; it cannot be given beside one"),
            ));
        }
        Ok(Some(crate::hba::HbaFiles {
            hba_file: hba_file.clone(),
            ident_file: self.ident_file.clone(),
            has_ca: self.tls.as_ref().is_some_and(|tls| tls.ca_file.is_some()),
        }))
    }
}

/// [`bind_tls`] with everything [`ServerOptions`] can say.
pub fn bind_with(
    addr: &str,
    storage: Storage,
    databases: Arc<DatabaseRegistry>,
    options: &ServerOptions,
) -> io::Result<RunningPgServer> {
    // The server's start, as `pg_postmaster_start_time()` reports it.
    if !options.preparing {
        secantus_pgplan::scalar::postmaster_start();
    }
    let live = Arc::new(crate::live::Live {
        hba: match options.hba_files(&crate::alter_system::data_directory(&storage))? {
            Some(files) => Some(crate::hba::LiveHba::new(files)?),
            None => None,
        },
        tls: match &options.tls {
            Some(config) => Some(crate::tls::LiveTls::new(config)?),
            None => None,
        },
        launcher: Arc::default(),
    });
    let trust_unknown_users = options.trust_unknown_users;
    // Statements are planned and run on each connection's own thread (see
    // `accept_loop`; the runtime below accepts), and planning recurses once per expression level: tokio's 2 MiB default
    // overflowed on a 24-term `||` chain, which ABORTS the process -- every
    // connection with it. The stack is reserved, not committed, so a large
    // one costs address space only. `planning_depth_guard` refuses what even
    // this cannot hold, as PostgreSQL's 54001 does.
    let runtime = Builder::new_multi_thread()
        .thread_stack_size(WORKER_STACK_BYTES)
        .on_thread_start(mark_bytea_order)
        .enable_all()
        .build()?;
    let (listener, address) = {
        // Registering a socket with the runtime's reactor must happen inside
        // the runtime. Entering one is not blocking on it, so this is safe
        // from an async context too.
        let _entered = runtime.enter();
        listen(addr, options)?
    };

    let storage = Arc::new(storage);
    // Transaction ids run on from the store's last reservation.
    crate::xids::install(&storage).map_err(std::io::Error::other)?;
    // A store starts with no serializable transaction (one closed before at
    // the same address left its state behind).
    crate::ssi::forget(std::sync::Arc::as_ptr(&storage) as usize);
    crate::heap::forget_store(std::sync::Arc::as_ptr(&storage) as usize);
    crate::btree::forget_store(std::sync::Arc::as_ptr(&storage) as usize);
    crate::hash_index::forget_store(std::sync::Arc::as_ptr(&storage) as usize);
    crate::am_ssi::forget_store(std::sync::Arc::as_ptr(&storage) as usize);
    // The cumulative statistics a clean shutdown kept (RP-070).
    crate::pgstat::restore_store(&storage).map_err(std::io::Error::other)?;
    // What only a crash or another writer leaves behind: rows whose
    // expression indexes' fields are not current, temporary objects of
    // sessions that never ended, a catalog collection not made yet. After a
    // clean stop of this build with nothing written since there is none of
    // it, and nothing is read to find that out.
    let refresh = storage.open_record().close_note.as_deref() != Some(CLOSE_NOTE);
    let rows_current = !refresh || bring_up_to_date(&storage, &databases)?;
    // The built-in catalogs' rows are built once a process, by the first
    // statement that installs the planner's catalog -- half a second in a
    // debug build in which a cancel was not seen (RP-202). PostgreSQL has
    // its catalogs before a backend runs a query, so they are built here,
    // before any client connects.
    static BUILT: AtomicBool = AtomicBool::new(false);
    if refresh || !BUILT.load(Ordering::Acquire) {
        let handler = PgHandler::new(storage.clone(), databases.clone());
        if handler.select_database("postgres").is_ok() {
            handler.install_user_types();
            BUILT.store(true, Ordering::Release);
        }
        if let Err(e) = handler.ensure_oid_counter() {
            eprintln!("secantusd-pg: could not create the oid counter: {e}");
        }
    }
    let stop_flag = Arc::new(AtomicBool::new(false));
    let active = Arc::new(Active::default());
    let (shutdown, shutdown_rx) = watch::channel(false);

    // The postmaster's children start before it accepts a client (RP-1141).
    crate::background::start(&storage);
    let databases_for_autovacuum = databases.clone();
    let accept = {
        let storage = storage.clone();
        let stop_flag = stop_flag.clone();
        let active = active.clone();
        runtime.spawn(accept_loop(
            listener,
            storage,
            databases,
            LoginRules {
                live: live.clone(),
                trust_unknown_users,
            },
            stop_flag,
            active,
            shutdown_rx,
        ))
    };

    let logical_launcher = crate::logical_launcher::launch(
        &storage,
        databases_for_autovacuum.clone(),
        live.launcher.clone(),
        stop_flag.clone(),
    );
    let autovacuum =
        crate::autovacuum::launch(&storage, databases_for_autovacuum, stop_flag.clone());
    if logical_launcher.is_none() {
        crate::background::remove(&storage, crate::background::Kind::LogicalLauncher);
    }
    if autovacuum.is_none() {
        crate::background::remove(&storage, crate::background::Kind::AutovacuumLauncher);
    }
    Ok(RunningPgServer {
        address,
        runtime: Some(runtime),
        accept: Some(accept),
        autovacuum,
        logical_launcher,
        stop_flag,
        shutdown,
        active,
        storage: Some(storage),
        store_closed: false,
        rows_current,
        close_error: None,
        live,
    })
}

/// Put right what a crash or another writer left in `storage`, before any
/// client connects. Answers whether every row is current, for the next
/// clean stop to note ([`CLOSE_NOTE`]).
fn bring_up_to_date(storage: &Arc<Storage>, databases: &Arc<DatabaseRegistry>) -> io::Result<bool> {
    let every = databases.all(storage);
    let mut current = every.is_ok();
    for info in every.unwrap_or_default() {
        crate::heap_store::end_run(storage, &info.name).map_err(io::Error::other)?;
        if !info.allow_conn {
            // Its rows are not read: only an earlier note vouches for them
            // (template0 has no table of a user's).
            current &= info.name == "template0";
            continue;
        }
        let handler = PgHandler::new(storage.clone(), databases.clone());
        if handler.select_database(&info.name).is_err() {
            current = false;
            continue;
        }
        handler.install_user_types();
        // Expression indexes keep a computed field on every row.
        match handler.refresh_all_expression_indexes() {
            Ok(all) => current &= all,
            Err(e) => {
                current = false;
                eprintln!("secantusd-pg: could not rebuild the expression indexes: {e}");
            }
        }
        for (done, what) in [
            (
                handler.drop_orphan_temp_functions(),
                "drop orphaned temp functions",
            ),
            (handler.drop_orphan_temp_types(), "drop orphaned temp types"),
            (
                handler.ensure_catalog_collections(),
                "create the catalog collections",
            ),
        ] {
            if let Err(e) = done {
                current = false;
                eprintln!("secantusd-pg: could not {what}: {e}");
            }
        }
    }
    Ok(current)
}

/// What the server accepts connections from.
enum Listener {
    Tcp(TcpListener),
    #[cfg(unix)]
    Unix(tokio::net::UnixListener),
}

/// A connection taken from a [`Listener`], for the thread that serves it.
enum Socket {
    Tcp(std::net::TcpStream),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
}

impl Listener {
    async fn accept(&self) -> io::Result<Socket> {
        match self {
            Listener::Tcp(l) => {
                let (s, _) = l.accept().await?;
                s.into_std().map(Socket::Tcp).map_err(not_taken)
            }
            #[cfg(unix)]
            Listener::Unix(l) => {
                let (s, _) = l.accept().await?;
                s.into_std().map(Socket::Unix).map_err(not_taken)
            }
        }
    }
}

fn not_taken(e: io::Error) -> io::Error {
    eprintln!("secantusd-pg: could not take over a connection: {e}");
    e
}

/// The listener `options` ask for, and the address the server goes by.
/// Called inside the server's runtime.
fn listen(addr: &str, options: &ServerOptions) -> io::Result<(Listener, SocketAddr)> {
    #[cfg(unix)]
    if let Some(shared) = &options.unix_listener {
        let mut address = std::net::ToSocketAddrs::to_socket_addrs(addr)?
            .next()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    format!("no address in {addr:?}"),
                )
            })?;
        if address.port() == 0 {
            address.set_port(5432);
        }
        let listener = shared.try_clone()?;
        listener.set_nonblocking(true)?;
        let listener = tokio::net::UnixListener::from_std(listener)?;
        return Ok((Listener::Unix(listener), address));
    }
    let listener = std::net::TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    let listener = TcpListener::from_std(listener)?;
    let address = listener.local_addr()?;
    Ok((Listener::Tcp(listener), address))
}

/// What every connection's login is held to.
struct LoginRules {
    /// Read afresh for each connection, so a reload reaches the next one.
    live: Arc<crate::live::Live>,
    trust_unknown_users: bool,
}

async fn accept_loop(
    listener: Listener,
    storage: Arc<Storage>,
    databases: Arc<DatabaseRegistry>,
    login: LoginRules,
    stop_flag: Arc<AtomicBool>,
    active: Arc<Active>,
    mut shutdown: watch::Receiver<bool>,
) {
    while !stop_flag.load(Ordering::SeqCst) {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            _ = shutdown.changed() => return,
        };
        let sock = match accepted {
            Ok(v) => v,
            Err(_) => continue,
        };
        let (acceptor, policy) = login.live.tls.as_ref().map(|tls| tls.current()).unzip();
        let handler = Arc::new(
            PgHandler::new(storage.clone(), databases.clone())
                .with_tls(policy)
                .with_hba(login.live.hba.as_ref().map(|hba| hba.current()))
                .with_reloader(Some(crate::live::Reloader(login.live.clone())))
                .with_trust_unknown_users(login.trust_unknown_users),
        );
        handler.remember_self();
        let active = active.clone();
        let mut conn_shutdown = shutdown.clone();
        // One OS thread per connection, running the connection on a runtime
        // of its own -- PostgreSQL's backend-per-connection model. A
        // statement then runs synchronously on the thread that owns its
        // client, with no hand-off: under the shared multi-thread runtime
        // every statement paid `block_in_place`, whose blocking-pool mutex
        // was the largest contention at 8 inserting clients (`sample`,
        // batch 71), and a statement that ran on a worker instead held up
        // the other connections queued there. A connection that blocks
        // (a lock wait, `pg_sleep`) now blocks only itself.
        let guard = ConnGuard::new(active);
        let spawned = std::thread::Builder::new()
            .name("secantus-pg-conn".into())
            .stack_size(WORKER_STACK_BYTES)
            .spawn(move || {
                let _guard = guard;
                mark_bytea_order();
                // A ONE-worker multi-thread runtime, not a current-thread one:
                // a statement that sends a notice while it runs
                // (`live_notices`) hands the worker to another thread with
                // `block_in_place` so the socket's I/O keeps being driven. On
                // a current-thread runtime nothing drove it, and the send
                // waited forever (pgjdbc's
                // `StatementTest.concurrentWarningReadAndClear`, batch 71).
                let runtime = match Builder::new_multi_thread()
                    .worker_threads(1)
                    .thread_name("secantus-pg-conn-worker")
                    .thread_stack_size(WORKER_STACK_BYTES)
                    .on_thread_start(|| {
                        crate::mark_connection_thread(true);
                        mark_bytea_order();
                    })
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        eprintln!("secantusd-pg: could not start a connection's runtime: {e}");
                        return;
                    }
                };
                let conn = runtime.spawn(async move {
                    tokio::select! {
                        _ = serve_socket(sock, acceptor, handler) => {}
                        // The server is stopping: drop this connection rather
                        // than wait for a client that may never hang up.
                        _ = conn_shutdown.changed() => {}
                    }
                });
                let _ = runtime.block_on(conn);
            });
        if let Err(e) = spawned {
            // The connection is dropped (its socket closes) and the client
            // sees the refusal; never a silent hang.
            eprintln!("secantusd-pg: could not start a connection thread: {e}");
        }
    }
}

/// One connection's session, until its client leaves.
async fn serve_socket(
    sock: Socket,
    acceptor: Option<pgwire::tokio::TlsAcceptor>,
    handler: Arc<PgHandler>,
) {
    let handlers = Arc::new(HandlerFactory(handler));
    // An error here is the client's going away; the statements' own errors
    // were answered on the connection.
    let registered = match sock {
        Socket::Tcp(s) => match TcpStream::from_std(s) {
            Ok(s) => {
                let _ = pgwire::tokio::process_socket(s, acceptor, handlers).await;
                Ok(())
            }
            Err(e) => Err(e),
        },
        #[cfg(unix)]
        Socket::Unix(s) => match tokio::net::UnixStream::from_std(s) {
            Ok(s) => {
                let _ = pgwire::tokio::process_socket_unix(s, handlers).await;
                Ok(())
            }
            Err(e) => Err(e),
        },
    };
    if let Err(e) = registered {
        eprintln!("secantusd-pg: could not register a connection: {e}");
    }
}

/// Every thread this server runs statements on compares and keys BinData as
/// PostgreSQL orders `bytea`: byte by byte, a shorter prefix first. The
/// storage and query engine it shares with the MongoDB server default to
/// mongod's order (`secantus_core::order::BinDataOrder`); one Python process
/// can host both servers, so the order is set per thread.
pub(crate) fn mark_bytea_order() {
    secantus_core::order::set_thread_bindata_order(secantus_core::order::BinDataOrder::Bytes);
}

#[cfg(test)]
mod sync_tests {
    use super::{
        commit_sync_method, large_transactions, sync_on_commit, wt_config, zero_filled_log,
        ZERO_FILL_SYNCED_LOG,
    };

    /// The raised eviction triggers reach the config (RP-256), ahead of
    /// anything `SECANTUS_WT_CONFIG_EXTRA` appends after them.
    #[test]
    fn large_transactions_raises_the_eviction_triggers() {
        let cfg = large_transactions("create,statistics=(fast),cache_size=1G");
        assert_eq!(
            cfg,
            "create,statistics=(fast),eviction_dirty_trigger=50,eviction_updates_trigger=50,cache_size=1G"
        );
        assert!(large_transactions(&wt_config("4G", 1000, true, "128MB"))
            .contains("eviction_dirty_trigger=50,eviction_updates_trigger=50"));
    }

    /// Durable (the shipped default) syncs per commit; the test suite's fast
    /// mode does not; `SECANTUS_FORCE_DURABLE=1` wins over fast mode.
    #[test]
    fn sync_on_commit_follows_the_durable_precedence() {
        assert!(sync_on_commit(false, false));
        assert!(!sync_on_commit(false, true));
        assert!(sync_on_commit(true, true));
        assert!(sync_on_commit(true, false));
    }

    /// macOS commits with `O_DSYNC` (PostgreSQL's `open_datasync`), not
    /// WiredTiger's `F_FULLFSYNC`; elsewhere the config is untouched.
    #[test]
    fn commit_sync_method_matches_postgres_default() {
        let cfg = wt_config("4G", 1000, true, "128MB");
        let got = commit_sync_method(&cfg);
        if cfg!(target_os = "macos") {
            assert!(got.contains("transaction_sync=(enabled=true,method=dsync)"));
        } else {
            assert_eq!(got, cfg);
        }
    }

    /// The log is zero-filled only where commits sync, and only on Linux.
    #[test]
    fn the_log_is_zero_filled_only_when_commits_sync() {
        let synced = wt_config("4G", 1000, true, "16MB");
        let got = zero_filled_log(&synced, true);
        if ZERO_FILL_SYNCED_LOG {
            assert!(got.contains("log=(enabled=true,file_max=16MB,prealloc=false,zero_fill=true)"));
        } else {
            assert_eq!(got, synced);
        }
        let unsynced = wt_config("4G", 1000, false, "128MB");
        assert_eq!(zero_filled_log(&unsynced, false), unsynced);
    }
}
