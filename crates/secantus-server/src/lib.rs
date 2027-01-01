//! `secantus-server` — the standalone SecantusDB Rust server (R4).
//!
//! A port of `src/secantus/server.py`'s accept loop + connection handling: a TCP
//! accept loop on a background thread, one thread per connection, each reading
//! wire frames via [`secantus_wire`], dispatching through
//! [`secantus_commands`], and writing replies. A request flows
//! `socket bytes → wire parse → merge kind-1 sequences → dispatch → BSON reply →
//! socket bytes`, never entering Python.
//!
//! The connection loop is **generic over the command [`Storage`] trait**, so
//! this crate is WiredTiger-free and runs over real TCP with any backend (the
//! WT adapter lands separately, R4b). [`RunningServer`] is also the core the
//! embedded Python lifecycle handle (R6) wraps: `bind` → an address pymongo
//! connects to, `stop` → clean shutdown.
//!
//! TLS / mTLS (rustls), auth state + `peer_cert_dn` threading (MONGODB-X509,
//! mongod-form RFC 4514 DNs), metrics / sessions / failpoints, and the
//! connection registry all ship here; see `tasks/rust-server-plan.md` for the
//! phase history.

pub mod args;
pub mod config;
pub mod service;
mod transport;

pub use config::{ConfigOverrides, ResolvedConfig};

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use transport::{Conn, Listener, SocketFile};
pub use transport::{UnixSocketError, UnixSocketOptions};

use bson::{doc, Bson, Document};
use secantus_commands::logbuf::{LogBuffer, LogEntry};
use secantus_commands::supervise::supervise;
use secantus_commands::{
    dispatch, CommandContext, ConnectionAuth, ConnectionKiller, CursorRegistry, PendingBatch,
    Storage,
};
use secantus_wire::{
    build_op_msg_reply, build_op_reply, compress_frame, parse_op_compressed, Compressor, Header,
    Op, OpMsg, WireError, HEADER_SIZE, OP_COMPRESSED, OP_COMPRESSED_PREFIX_LEN,
    OP_MSG_FLAG_EXHAUST_ALLOWED, OP_MSG_FLAG_MORE_TO_COME,
};

/// How long a connection read blocks before re-checking the shutdown flag, so
/// idle connection threads are reaped promptly on `stop`.
const READ_POLL: Duration = Duration::from_millis(250);

/// The longest the accept loop waits in its listeners before it looks at
/// the stop flag again. A connection wakes it at once (RM-960), as does `stop`.
const ACCEPT_WAIT: Duration = Duration::from_millis(250);
/// Default for [`ServerConfig::message_read_timeout`]: an in-progress message
/// must fully arrive within 10 minutes of its first byte. Generous enough that
/// no legitimate message ever hits it (a real message's bytes are already
/// buffered by the kernel and delivered in milliseconds), tight enough to reap
/// a slow-loris connection that dribbles a partial frame forever.
const DEFAULT_MESSAGE_READ_TIMEOUT: Duration = Duration::from_secs(600);

/// TLS / mTLS options (R5c). Mirrors `server.py`'s `tls_*` constructor knobs:
/// `cert_file` + `key_file` enable server-side TLS; adding `ca_file` (and
/// optionally `require_client_cert`) layers on mTLS client-certificate
/// verification.
#[derive(Clone, Debug)]
pub struct TlsOptions {
    /// PEM server certificate chain.
    pub cert_file: String,
    /// PEM private key for `cert_file`.
    pub key_file: String,
    /// PEM CA bundle to verify client certs against (enables mTLS).
    pub ca_file: Option<String>,
    /// Require a verified client cert (mandatory mTLS) vs. accept-if-present.
    pub require_client_cert: bool,
}

/// Server configuration that shapes the handshake and (later) auth.
#[derive(Clone)]
pub struct ServerConfig {
    /// Advertised replica-set name (`Some` ⇒ the single-node `secantus`
    /// replica-set `hello`; `None` ⇒ a plain standalone reply).
    pub replica_set_name: Option<String>,
    /// Whether access control is on (drives `accessControlEnabled`).
    pub require_auth: bool,
    /// Wire a `FailPointRegistry`, enabling `configureFailPoint`. Off by
    /// default as mongod is; the embedded test handles set it. The registry's
    /// absence is what makes the command report `CommandNotFound`.
    pub enable_test_commands: bool,
    /// TLS / mTLS options. `None` ⇒ plaintext connections.
    pub tls: Option<TlsOptions>,
    /// Once a wire message *starts* arriving, how long the whole message
    /// (header + body) may take to fully arrive before the connection is
    /// dropped. `None` disables the bound. This is a slow-loris defense: a
    /// client that dribbles a single message a byte at a time would otherwise
    /// pin a connection thread indefinitely. It does **not** bound how long a
    /// connection may sit idle *between* messages — an idle pooled connection
    /// (which mongod never closes on its own) is untouched, preserving the
    /// conformance contract. Defaults to 10 minutes via [`Default`].
    pub message_read_timeout: Option<Duration>,
    /// The store's directory, as mongod's `MongoDB starting` line names it
    /// (`dbPath`); left out when the embedder does not say.
    pub db_path: Option<String>,
    /// The address is the default, no bind option having been given: mongod
    /// then warns that it is bound to localhost. Off for an embedder, which
    /// has no bind option to give.
    pub default_bind: bool,
    /// Server parameters given at startup (mongod's `--setParameter`),
    /// already checked by `secantus_commands::params::parse_startup_parameter`.
    pub startup_parameters: Vec<(String, bson::Bson)>,
    /// What the `shutdown` command calls to stop the process cleanly (the
    /// binary's SIGTERM path). `None` leaves `shutdown` unregistered.
    pub shutdown_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    /// The Unix domain socket to listen on beside TCP, on by default as
    /// mongod's is, an embedded server's included (Joe, 2026-12-01).
    /// `None` (`--nounixsocket`) listens on none. Ignored off Unix.
    pub unix_socket: Option<UnixSocketOptions>,
    /// Serve the connections that reach this Unix socket, bound by the
    /// caller, INSTEAD of any TCP port and of `unix_socket`'s: the address
    /// `bind` is given is then only the one the server names itself by
    /// (port 0 as 27017), and nothing is bound there. The server shares the
    /// socket and never removes its file; a client that connected before
    /// the server started waits in the socket's backlog and is served.
    #[cfg(unix)]
    pub unix_listener: Option<Arc<std::os::unix::net::UnixListener>>,
    /// `--maxConns` (mongod's `net.maxIncomingConnections`): how many
    /// connections may be open at once. `None`, a negative number and one
    /// past what the open-file limit allows all mean that allowance.
    pub max_conns: Option<i32>,
    /// Open the spill engine as the server starts, as mongod does. Without
    /// it the first spill does (or the first `serverStatus`), and the startup
    /// log has no line of its opening.
    pub spill_at_start: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            db_path: None,
            default_bind: false,
            startup_parameters: Vec::new(),
            shutdown_hook: None,
            replica_set_name: None,
            require_auth: false,
            enable_test_commands: false,
            tls: None,
            message_read_timeout: Some(DEFAULT_MESSAGE_READ_TIMEOUT),
            unix_socket: Some(UnixSocketOptions::default()),
            #[cfg(unix)]
            unix_listener: None,
            max_conns: None,
            spill_at_start: true,
        }
    }
}

/// Shared state every connection thread reads.
struct Shared {
    config: ServerConfig,
    storage: Arc<dyn Storage>,
    /// Where a stage past its budget spills, as mongod: `<dbpath>/_tmp`,
    /// which a start empties of what a killed server left. `None` for a store
    /// with no directory.
    spill_dir: Option<std::path::PathBuf>,
    cursors: Arc<CursorRegistry>,
    transactions: Arc<secantus_commands::transactions::TransactionRegistry>,
    /// mongod's lock manager: statement lock chains, transaction-held
    /// collection locks, and the counts behind `serverStatus.locks`.
    locks: Arc<secantus_commands::lock_manager::LockManager>,
    /// Server-wide `configureFailPoint` registry, shared across connections.
    /// `None` when `enable_test_commands` is off — its absence is the gate.
    failpoints: Option<Arc<secantus_commands::failpoints::FailPointRegistry>>,
    server_params: Arc<secantus_commands::params::ServerParams>,
    step_down: Arc<secantus_commands::stepdown::StepDownState>,
    /// Server-wide per-namespace operation accounting, reported by `top`.
    top_stats: Arc<secantus_commands::topstats::TopStats>,
    /// The server-wide slow-operation threshold, set by `profile`.
    slow_ops: Arc<secantus_commands::slowop::SlowOpSettings>,
    /// Every database's profiling level and filter, set by `profile`.
    profiler: Arc<secantus_commands::profiler::Profiler>,
    /// The latest FTDC sample, taken by `ftdc_loop`.
    ftdc: Arc<secantus_commands::ftdc::Ftdc>,
    /// The query settings, as last read or written.
    cluster_params: Option<Arc<secantus_commands::cluster_params::ClusterParameters>>,
    address: SocketAddr,
    /// The host this member names itself by in `hello` and the set's
    /// configuration (see `advertised_host`).
    advertised_host: String,
    /// The Unix socket's file while the server listens on it; `stop`
    /// removes it.
    socket_file: Mutex<Option<SocketFile>>,
    next_conn_id: AtomicI64,
    monitors: Monitors,
    /// How many connections may be open at once (`config::max_connections`).
    max_conns: usize,
    /// The connections closed for being over `max_conns`.
    rejected_conns: AtomicI64,
    next_reply_id: AtomicI64,
    stop: Arc<AtomicBool>,
    /// Wakes the accept loop from its wait in the listeners when `stop` is
    /// set: a byte written to one end makes the other readable.
    accept_wake: transport::Waker,
    /// Live per-connection threads. `stop` waits for this to reach zero before
    /// returning, so every connection thread has released its `Arc<Storage>` and
    /// the WiredTiger connection can close cleanly (its final checkpoint must not
    /// race a data-dir removal / reopen — see `ConnGuard`). Held behind its own
    /// `Arc` (not via `Shared`) so a connection thread can drop its `Shared`
    /// ref — and thus the storage ref — *before* it decrements the count.
    active: Arc<Active>,
    /// Where the periodic jobs and the FTDC collector sleep.
    naps: Naps,
    /// The built rustls server config when TLS is on (shared across
    /// connections), replaced by `rotateCertificates`.
    tls: Option<Arc<TlsState>>,
    /// Live-connection registry: `conn_id → a clone of the connection's socket`,
    /// so `killOp` can close a connection by its id. Each connection registers
    /// on accept and unregisters on exit (`ConnEntryGuard`). Poison-tolerant.
    conns: Arc<Mutex<HashMap<i64, Conn>>>,
    /// The `ConnectionKiller` handed to each request's `CommandContext` so the
    /// `killOp` handler can reach `conns` without depending on server internals.
    conn_killer: Arc<dyn ConnectionKiller>,
    /// The running operations, for `currentOp` and `killOp`.
    ops: Arc<secantus_commands::ops::OpRegistry>,
    /// In-memory log ring buffer surfaced by `getLog`; the server appends
    /// connection-lifecycle lines and hands it to each request's context.
    logs: Arc<LogBuffer>,
}

/// Closes a connection by `conn_id` on behalf of `killOp`, by shutting down the
/// registered socket clone. Backs [`ConnectionKiller`].
struct ConnRegistry {
    conns: Arc<Mutex<HashMap<i64, Conn>>>,
}

impl ConnectionKiller for ConnRegistry {
    fn kill(&self, conn_id: i64) -> bool {
        let conns = self.conns.lock().unwrap_or_else(|e| e.into_inner());
        match conns.get(&conn_id) {
            Some(sock) => {
                // Best-effort: `shutdown` makes the peer's read return 0 and the
                // connection thread exit (which unregisters the entry). An
                // already-closed socket erroring here is harmless.
                let _ = sock.shutdown(Shutdown::Both);
                true
            }
            None => false,
        }
    }
}

/// RAII: removes a connection's entry from the registry when its thread exits.
struct ConnEntryGuard {
    conns: Arc<Mutex<HashMap<i64, Conn>>>,
    conn_id: i64,
    logs: Arc<LogBuffer>,
    /// The connection's attributes for its `Connection ended` line.
    connection: Document,
}

impl Drop for ConnEntryGuard {
    fn drop(&mut self) {
        let left = {
            let mut conns = self.conns.lock().unwrap_or_else(|e| e.into_inner());
            conns.remove(&self.conn_id);
            conns.len() as i64
        };
        let mut ended = std::mem::take(&mut self.connection);
        ended.insert("connectionCount", left);
        self.logs.log(
            LogEntry::new(
                "I",
                "NETWORK",
                22944,
                format!("conn{}", self.conn_id),
                "Connection ended",
            )
            .attr(ended),
        );
    }
}

/// The Rust server's own version, embedded at compile time from the crate
/// version (`crates/*/Cargo.toml`, bumped in lockstep). This is the canonical
/// "Rust server version" — distinct from the Python server's `0.5.2bN` PyPI
/// version (the two diverged at `0.5.2`; see the project `CLAUDE.md`). The
/// `secantusd-mdb` binary's `--version`, the embedded Python handle's `.version`,
/// and `buildInfo.secantusVersion` all surface this value.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// A running server: a bound address + a handle to stop the accept loop. Drop
/// (or [`RunningServer::stop`]) shuts it down.
pub struct RunningServer {
    shared: Arc<Shared>,
    accept: Option<JoinHandle<()>>,
}

impl RunningServer {
    /// The bound local address (use `port=0` to get an OS-assigned port).
    pub fn address(&self) -> SocketAddr {
        self.shared.address
    }

    /// `host:port` as this member names itself: the machine's host name
    /// when it is bound to every address (RM-940).
    pub fn member_host(&self) -> String {
        format!(
            "{}:{}",
            self.shared.advertised_host,
            self.shared.address.port()
        )
    }

    /// The transactions clients have open.
    pub fn open_transactions(&self) -> i64 {
        let counts = self.shared.transactions.counts();
        counts.current_active + counts.current_inactive
    }

    /// The cursors clients have open.
    pub fn open_cursors(&self) -> usize {
        self.shared.cursors.len()
    }

    /// The `mongodb://` URI a driver can connect with.
    pub fn uri(&self) -> String {
        format!("mongodb://{}", self.shared.address)
    }

    /// Signal shutdown, join the accept loop, and **wait for the connection
    /// threads to drain** before returning. Connection threads are detached, but
    /// each holds an `Arc<Storage>`; if `stop` returned while one was still alive,
    /// the WiredTiger connection wouldn't close until that thread later exited —
    /// and its final close-checkpoint would then race the caller removing or
    /// reopening the data dir (observed as `WT_PANIC: ... the system must
    /// restart` when `WiredTigerHS.wt` vanished mid-checkpoint). Draining makes
    /// teardown synchronous and the data dir quiescent on return. Mirrors the
    /// Python server's "drain active connections before storage.close()".
    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.naps.end();
        self.shared.server_params.wake();
        self.shared.accept_wake.wake();
        if let Some(handle) = self.accept.take() {
            if handle.join().is_err() {
                eprintln!("the accept loop panicked");
            }
        }
        // Nothing listens now: the Unix socket's file goes, as mongod's does.
        drop(
            self.shared
                .socket_file
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take(),
        );
        // A `dbCheck` in progress reads and writes the store: each ends
        // between two documents, and none starts after this.
        self.shared.server_params.db_checks().shutdown();
        // An idle connection is in a read: ending its read side wakes it now
        // rather than when READ_POLL lapses. The write side stays open, so a
        // command about to answer sends its reply. One that registers after
        // this sees the flag before it reads.
        self.shut_connections(Shutdown::Read);
        self.shared.active.wait_for_none(REPLY_GRACE);
        // What is left is closed whole: a thread writing a reply to a client
        // that does not read waits in the write, where neither the flag nor
        // the end of the reads reaches it, and held up the store's close for
        // the whole wait below (#1743).
        self.shut_connections(Shutdown::Both);
        // Connection threads notice the flag within READ_POLL at most, or
        // wake from a tailable getMore's ~1s oplog wait, then drop their storage
        // ref. Wait until none remain; bounded so a wedged thread can't hang stop.
        self.shared.active.wait_for_none(Duration::from_secs(10));
    }

    fn shut_connections(&self, how: Shutdown) {
        let conns = self.shared.conns.lock().unwrap_or_else(|e| e.into_inner());
        for conn in conns.values() {
            // It fails only for a socket that is already closed.
            let _ = conn.shutdown(how);
        }
    }
}

/// How long a stopping server lets the replies under way go out before it
/// closes the connections.
const REPLY_GRACE: Duration = Duration::from_millis(500);

/// How many threads hold the store (connections, the periodic jobs, the
/// FTDC collector), and a wait for there to be none.
#[derive(Default)]
struct Active {
    count: Mutex<usize>,
    none: Condvar,
}

impl Active {
    fn wait_for_none(&self, timeout: Duration) {
        let count = self.count.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self
            .none
            .wait_timeout_while(count, timeout, |n| *n > 0)
            .unwrap_or_else(|e| e.into_inner());
    }
}

/// Where a background thread sleeps between its runs, so that
/// `stop` wakes it at once.
#[derive(Default)]
struct Naps {
    state: Mutex<NapState>,
    wake: Condvar,
}

#[derive(Default)]
struct NapState {
    over: bool,
    /// How often the sleepers were told to look at their periods again.
    looks: u64,
}

impl Naps {
    fn looks(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).looks
    }

    /// Sleep `time`, or until the server stops or [`Naps::look`]. `looks` is
    /// what [`Naps::looks`] said before the period was read, so a change
    /// between the two ends the sleep at once.
    fn nap(&self, time: Duration, looks: u64) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self
            .wake
            .wait_timeout_while(state, time, |s| !s.over && s.looks == looks)
            .unwrap_or_else(|e| e.into_inner());
    }

    /// A period may have changed: each sleeper reads its own again.
    fn look(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).looks += 1;
        self.wake.notify_all();
    }

    fn end(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).over = true;
        self.wake.notify_all();
    }
}

/// Increments the live-connection count for a connection thread's lifetime and
/// decrements on drop — so an early `?` return or a panic still releases the
/// slot. Holds only the counter `Arc` (never `Shared`), so it must be created
/// *after* the thread already owns its `Shared`/storage ref and dropped *after*
/// that ref is released: the decrement then signals "this thread holds no
/// storage", which is exactly the invariant `stop`'s drain relies on.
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

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Bind `addr` (e.g. `"127.0.0.1:0"`), start the accept loop on a background
/// thread, and return the running server. The accept loop spawns one thread per
/// connection.
/// Monotonic-ish wall-clock seconds for the transaction lifetime reaper
/// (injected as the registry's clock). Drift is irrelevant — only elapsed time
/// since a transaction's last use matters.
fn now_secs_f64() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn bind(
    addr: &str,
    mut config: ServerConfig,
    storage: Arc<dyn Storage>,
    cursors: Arc<CursorRegistry>,
) -> io::Result<RunningServer> {
    let bind_started = Instant::now();
    // A store whose set has a name of its own (one mongod initiated) is
    // served as that set's member, under its name: the store's
    // configuration is the set's (storage-model phase 7c).
    if let Some(configured) = config.replica_set_name.clone() {
        if let Some(stored) = secantus_commands::serverinfo::stored_set_name(storage.as_ref()) {
            if stored != configured {
                eprintln!(
                    "secantusd-mdb: the store's replica set is {stored:?}: serving it under \
                     that name, not {configured:?}"
                );
                config.replica_set_name = Some(stored);
            }
        }
    }
    let Listening {
        listeners,
        names: listening,
        address,
        socket_file,
        skipped,
    } = listen(addr, &config)?;
    let advertised_host = advertised_host(&address, config.default_bind);
    // How long each step of the start took, for `mongod startup complete`.
    let opening = storage.opening();
    // mongod opens its spill engine as it creates the storage engine. It is
    // a WiredTiger of its own, which shares nothing with the store's: it
    // opens on a thread of its own, and the start waits for it where it
    // first needs what the opening did.
    let spill = config
        .spill_at_start
        .then(|| SpillOpen::start(&storage))
        .transpose()?;
    // mongod then loads its durable catalog: one record per collection.
    let mut catalog_entries = 0i64;
    for db in storage
        .list_databases()
        .map_err(|e| io::Error::other(format!("reading the catalog: {e:?}")))?
    {
        catalog_entries += storage
            .list_collections(&db)
            .map_err(|e| io::Error::other(format!("reading the catalog: {e:?}")))?
            .len() as i64;
    }
    let mut times = secantus_commands::diagnostics::StartupTimes {
        clean: !matches!(&opening, Some(o) if matches!(o.lock_file, Some((_, true, _)))),
        new_store: opening.as_ref().is_some_and(|o| o.new_store),
        replica_set: config.replica_set_name.is_some(),
        set_up_transport_layer: bind_started.elapsed(),
        create_lock_file: opening
            .as_ref()
            .and_then(|o| o.lock_file.as_ref())
            .map_or(Duration::ZERO, |(_, _, took)| *took),
        create_storage_engine: opening.as_ref().map_or(Duration::ZERO, |o| o.open),
        ..Default::default()
    };
    let start_of_start = opening.as_ref().map_or(bind_started, |o| o.started);

    // mongod writes the feature compatibility version when it starts on a
    // new store, so `admin` is always there.
    let step = Instant::now();
    secantus_commands::cluster_admin::record_initial_fcv(storage.as_ref())
        .map_err(|e| io::Error::other(format!("recording the FCV: {e:?}")))?;
    times.initialize_fcv = step.elapsed();
    let server_params = Arc::new(secantus_commands::params::ServerParams::new());
    if let Some(file) = &socket_file {
        server_params.set_unix_socket(file.path().display().to_string());
    }
    for (name, value) in &config.startup_parameters {
        server_params.set_startup(name, value.clone());
    }
    storage.set_batched_delete_targets(server_params.batched_delete_targets());
    storage.set_transaction_too_large_for_cache_threshold(
        server_params.transaction_too_large_for_cache_threshold(),
    );
    // ... and a standalone sets up `config.system.sessions` as it starts, so
    // `config` is there too, with the session timeout it was started with. A
    // replica-set member leaves it to its logical session cache's first
    // refresh, a `logicalSessionRefreshMillis` after it steps up (mongod
    // 8.2.11, measured 2026-10-28: a standalone lists it within seconds, a
    // one-member set at 299 s under the default 300,000).
    let standalone = config.replica_set_name.is_none();
    let sessions_before =
        secantus_commands::logical_sessions::sessions_state(storage.as_ref(), &server_params)
            .map_err(|e| io::Error::other(format!("reading config.system.sessions: {e:?}")))?;
    if config.replica_set_name.is_none() {
        secantus_commands::cluster_admin::record_sessions_collection_ttl(
            storage.as_ref(),
            secantus_commands::logical_sessions::session_timeout_seconds(&server_params),
        )
        .map_err(|e| io::Error::other(format!("creating config.system.sessions: {e:?}")))?;
    }
    // A replica-set primary keeps its sessions' state in `config.transactions`
    // and `config.image_collection`, which mongod creates as it steps up.
    let step = Instant::now();
    if config.replica_set_name.is_some() {
        secantus_commands::cluster_admin::record_session_state_collections(storage.as_ref())
            .map_err(|e| io::Error::other(format!("creating the session collections: {e:?}")))?;
    }
    times.start_up_repl_coord = step.elapsed();
    // The cluster parameters, and how long pre-images are kept, which
    // `changeStreamOptions` sets.
    let step = Instant::now();
    let cluster_params = secantus_commands::cluster_params::ClusterParameters::open(&storage)
        .map_err(|e| io::Error::other(format!("reading the cluster parameters: {e:?}")))?;
    times.standalone_cluster_params = step.elapsed();
    // A set member keeps its configuration in `local.system.replset`, as
    // mongod does, so its `replicaSetId` outlives the process.
    let mut replset_writes = 0;
    let mut election_writes = 0;
    let mut key_work = secantus_commands::signing_keys::KeyWork::default();
    if let Some(set_name) = &config.replica_set_name {
        let step = Instant::now();
        // Each start of a set member after its initiation is an election,
        // which raises the term (RM-735).
        storage
            .step_up()
            .map_err(|e| io::Error::other(format!("electing the member: {e:?}")))?;
        replset_writes = secantus_commands::serverinfo::record_replset_config(
            storage.as_ref(),
            set_name,
            &advertised_host,
            address.port(),
        )
        .map_err(|e| io::Error::other(format!("recording the replica-set configuration: {e:?}")))?;
        // `step_up` wrote the member's vote to `local.replset.election`:
        // twice as the set is initiated, once at each later start, which
        // is how mongod's `top` counts them (RM-1082).
        election_writes = if replset_writes == 2 { 2 } else { 1 };
        // As it becomes primary the member generates its signing keys, as
        // mongod's key manager does (RM-1082).
        key_work = secantus_commands::signing_keys::start_key_manager(
            storage.as_ref(),
            replset_writes == 2,
        )
        .map_err(|e| io::Error::other(format!("generating the signing keys: {e:?}")))?;
        times.start_up_repl_coord += step.elapsed();
    }

    // ... and records each start in `local.startup_log`.
    let step = Instant::now();
    secantus_commands::serverinfo::record_startup(storage.as_ref(), config.require_auth)
        .map_err(|e| io::Error::other(format!("recording the start: {e:?}")))?;
    times.log_startup_options = step.elapsed();

    // Build the rustls config up front so a bad cert / key fails `bind`, not the
    // first connection.
    let tls = match &config.tls {
        Some(opts) => Some(Arc::new(TlsState {
            options: opts.clone(),
            config: std::sync::RwLock::new(build_tls_config(opts)?),
        })),
        None => None,
    };

    // The multi-document-transaction registry: commit/rollback close over the
    // storage so the registry can drive the WT transaction for each handle.
    let transactions = {
        use secantus_commands::transactions::{Transaction, TransactionRegistry};
        let s_commit = storage.clone();
        let s_rollback = storage.clone();
        Arc::new(TransactionRegistry::new(
            Box::new(move |txn: &mut Transaction| match txn.handle.as_mut() {
                Some(h) => s_commit.commit_user_transaction(h.as_mut()),
                None => Ok(()),
            }),
            Box::new(move |txn: &mut Transaction| {
                if let Some(h) = txn.handle.as_mut() {
                    let _ = s_rollback.rollback_user_transaction(h.as_mut());
                }
            }),
            secantus_commands::transactions::DEFAULT_LIFETIME_SECONDS,
            Box::new(now_secs_f64),
        ))
    };

    let conns: Arc<Mutex<HashMap<i64, Conn>>> = Arc::new(Mutex::new(HashMap::new()));
    let conn_killer: Arc<dyn ConnectionKiller> = Arc::new(ConnRegistry {
        conns: conns.clone(),
    });
    let logs = Arc::new(LogBuffer::new());
    for host in &skipped {
        logs.log(
            LogEntry::new(
                "W",
                "NETWORK",
                23021,
                "initandlisten",
                "Found no addresses for peer",
            )
            .attr(doc! {"peer": {
                "code": 7,
                "codeName": "HostNotFound",
                "errmsg": format!(
                    "Could not find address for {}:{}: SocketException: resolve :: \
                     caused by :: Host not found (authoritative)",
                    if host == "*" {
                        host.clone()
                    } else {
                        format!("[{}]", host.trim_matches(['[', ']']))
                    },
                    address.port()
                ),
            }}),
        );
    }
    // mongod's first lines (measured 8.2.11, 2026-10-24): what it is starting
    // on, and the port it then waits on.
    let mut starting = doc! {
        "pid": i64::from(std::process::id()),
        "port": i32::from(address.port()),
    };
    if let Some(path) = &config.db_path {
        starting.insert("dbPath", path.clone());
    }
    starting.insert("architecture", "64-bit");
    starting.insert("host", secantus_commands::dbhash::host_name());
    logs.log(
        LogEntry::new("I", "CONTROL", 4615611, "initandlisten", "MongoDB starting").attr(starting),
    );
    for entry in secantus_commands::diagnostics::startup_details(config.require_auth) {
        logs.log(entry);
    }
    // ... then how the store opened.
    if let Some(opening) = &opening {
        for entry in secantus_commands::diagnostics::storage_opening_lines(opening) {
            logs.log(entry);
        }
    }
    let (spill_opening, spill_took) = match spill {
        Some(opening) => opening.finish()?,
        None => (None, Duration::ZERO),
    };
    times.create_storage_engine += spill_took;
    if let Some(spill) = &spill_opening {
        for entry in secantus_commands::diagnostics::spill_opening_lines(spill) {
            logs.log(entry);
        }
    }
    for entry in secantus_commands::diagnostics::durable_catalog_lines(catalog_entries) {
        logs.log(entry);
    }
    // A set's member restarting starts its oplog visibility thread here; a
    // new set starts it on `ReplCoord-0` as it is initiated.
    if times.replica_set && !times.new_store {
        logs.log(secantus_commands::diagnostics::oplog_visibility_thread_line("initandlisten"));
    }
    if !config.require_auth {
        logs.log(secantus_commands::diagnostics::access_control_off_line());
    }
    if config.default_bind {
        logs.log(secantus_commands::diagnostics::bound_to_localhost_line());
    }
    // FCV, as mongod has it at this point: a new set has none until it is
    // initiated, and a new standalone has just written its own.
    let stored_fcv = storage
        .find(
            "admin",
            "system.version",
            &doc! {"_id": "featureCompatibilityVersion"},
            None,
            None,
        )
        .map_err(|e| io::Error::other(format!("reading the FCV: {e:?}")))?
        .first()
        .map(|raw| secantus_commands::bsondoc::from_bytes(raw))
        .transpose()
        .map_err(|e| io::Error::other(format!("decoding the FCV: {e}")))?
        .and_then(|d| d.get_str("version").ok().map(str::to_string))
        .unwrap_or_else(|| "unset".to_string());
    let new_set = times.new_store && times.replica_set;
    let new_standalone = times.new_store && !times.replica_set;
    if new_standalone {
        for line in secantus_commands::diagnostics::initial_fcv_lines("initandlisten", &stored_fcv)
        {
            logs.log(line);
        }
    }
    let fcv = if new_set { "unset" } else { &stored_fcv };
    // Only an FCV that is set moves the wire specification.
    if fcv != "unset" {
        logs.log(secantus_commands::diagnostics::wire_specification_line(
            "initandlisten",
            new_standalone,
        ));
    }
    logs.log(secantus_commands::diagnostics::fcv_startup_line(fcv));
    // mongod empties `<dbpath>/_tmp` (keeping the spill engine's `spilldb`,
    // which is open) after loading its catalog and before dropping the spill
    // idents.
    if let Some(dbpath) = storage.data_path().filter(|p| !p.is_empty()) {
        clear_temp_directory(std::path::Path::new(&dbpath), config.spill_at_start)
            .map_err(|e| io::Error::other(format!("clearing the temp directory: {e}")))?;
        logs.log(secantus_commands::diagnostics::clearing_temp_directory_line());
    }
    if let Some(spill) = &spill_opening {
        logs.log(secantus_commands::diagnostics::spill_idents_line(
            spill.dropped_idents,
        ));
    }
    logs.log(secantus_commands::diagnostics::flow_control_line());
    // FTDC writes `diagnostic.data` only for a store with a directory.
    if let Some(dbpath) = storage.data_path() {
        logs.log(secantus_commands::diagnostics::ftdc_initializing_line(
            &dbpath,
        ));
    }
    for line in secantus_commands::diagnostics::topology_version_observer_lines() {
        logs.log(line);
    }
    logs.log(secantus_commands::diagnostics::mirroring_host_list_deferred_line());
    for address in &listening {
        logs.log(
            LogEntry::new("I", "NETWORK", 23015, "listener", "Listening on")
                .attr(doc! {"address": address.as_str()}),
        );
    }
    logs.log(
        LogEntry::new("I", "NETWORK", 23016, "listener", "Waiting for connections").attr(doc! {
            "port": i32::from(address.port()),
            "ssl": if config.tls.is_some() { "on" } else { "off" },
        }),
    );
    let failpoints = config
        .enable_test_commands
        .then(|| Arc::new(secantus_commands::failpoints::FailPointRegistry::new()));
    let locks = Arc::new(secantus_commands::lock_manager::LockManager::new());
    // mongod's execution admission control: the read and write ticket
    // pools each global lock takes from (RM-355).
    locks.set_execution(server_params.start_execution_control(Some(logs.clone())));
    transactions.set_locks(locks.clone());
    let spill_dir = storage
        .data_path()
        .filter(|p| !p.is_empty())
        .map(|p| std::path::Path::new(&p).join("_tmp"));
    let max_conns = config::max_connections(config.max_conns);
    let shared = Arc::new(Shared {
        config,
        spill_dir,
        storage,
        cursors,
        transactions,
        locks,
        failpoints,
        server_params,
        step_down: Arc::new(secantus_commands::stepdown::StepDownState::new()),
        top_stats: Arc::new(secantus_commands::topstats::TopStats::new()),
        slow_ops: Arc::new(secantus_commands::slowop::SlowOpSettings::new()),
        profiler: Arc::new(secantus_commands::profiler::Profiler::new()),
        ftdc: Arc::new(secantus_commands::ftdc::Ftdc::new()),
        cluster_params,
        address,
        advertised_host,
        socket_file: Mutex::new(socket_file),
        next_conn_id: AtomicI64::new(1),
        monitors: Monitors::default(),
        max_conns,
        rejected_conns: AtomicI64::new(0),
        next_reply_id: AtomicI64::new(1),
        stop: Arc::new(AtomicBool::new(false)),
        accept_wake: transport::Waker::new()?,
        active: Arc::new(Active::default()),
        naps: Naps::default(),
        tls,
        conns,
        conn_killer,
        ops: Arc::new(secantus_commands::ops::OpRegistry::new()),
        logs,
    });
    // mongod's `top` counts the writes of the set's configuration it made
    // starting up (RM-1082).
    for _ in 0..replset_writes {
        shared
            .top_stats
            .record_internal_write("local.system.replset", 0);
    }
    for _ in 0..election_writes {
        shared
            .top_stats
            .record_internal_write("local.replset.election", 0);
    }
    // ... and the logical session cache's two jobs, which run as it starts
    // (RM-1082).
    secantus_commands::logical_sessions::count_startup(
        &shared.top_stats,
        sessions_before,
        standalone,
    );
    // ... the `config` collections its replication machinery reads as it
    // steps up (RM-1082).
    if !standalone {
        shared
            .top_stats
            .count_replset_startup_namespaces(replset_writes == 2);
    }
    // ... and the reads and inserts of its key manager (RM-1082).
    for _ in 0..key_work.key_reads {
        shared
            .top_stats
            .record_internal_query("admin.system.keys", 0);
    }
    for _ in 0..key_work.external_reads {
        shared
            .top_stats
            .record_internal_query("config.external_validation_keys", 0);
    }
    for _ in 0..key_work.inserts {
        shared
            .top_stats
            .record_internal_insert("admin.system.keys", 0);
    }

    // Counted before it starts, so a `stop` straight after this cannot
    // miss it: the collector holds the storage until it exits.
    let ftdc_guard = ConnGuard::new(shared.active.clone());
    let ftdc_shared = shared.clone();
    thread::spawn(move || {
        supervise("FTDC", || ftdc_loop(&ftdc_shared));
        drop(ftdc_shared);
        drop(ftdc_guard);
    });

    let step = Instant::now();
    let accept_shared = shared.clone();
    start_periodic_jobs(&shared);
    let accept = thread::spawn(move || {
        supervise("accept", || accept_loop(&listeners, &accept_shared));
    });
    times.start_up_transport_layer = step.elapsed();
    // mongod ends its start with a summary of each step's time (RM-305).
    times.total = start_of_start.elapsed();
    shared
        .logs
        .log(secantus_commands::diagnostics::startup_complete(&times));
    // A new set's FCV lines come with its initiation, which mongod runs on
    // `ReplCoord-0` once it is up. The store was initiated as it opened, so
    // the lines are written here, where mongod's log has them.
    // The initiation's own lines frame them (RM-305): the configuration
    // state moving to `ConfigInitiating`, the FCV, the parsed config and the
    // oplog's creation, then `ConfigSteady`.
    if new_set {
        use secantus_commands::diagnostics as d;
        shared.logs.log(d::config_state_line(
            "ConfigUninitialized",
            "ConfigInitiating",
        ));
        let table = |db: &str, coll: &str| table_created(shared.storage.as_ref(), db, coll);
        if let Some(t) = table("admin", "system.version") {
            let options = bson::doc! {"uuid": bson::Binary {
                subtype: bson::spec::BinarySubtype::Uuid,
                bytes: bson::uuid::Uuid::parse_str(&t.uuid).map(|u| u.bytes().to_vec()).unwrap_or_default(),
            }};
            for line in d::created_table_lines("ReplCoord-0", &t, true, options) {
                shared.logs.log(line);
            }
        }
        for line in d::initial_fcv_lines("ReplCoord-0", &stored_fcv) {
            shared.logs.log(line);
        }
        if let Some(bytes) = shared.storage.oplog_max_bytes() {
            for line in d::initiate_oplog_lines(1, bytes) {
                shared.logs.log(line);
            }
        }
        // The initiate entry: the oplog's first, whose timestamp and wall
        // time the checkpoint lines carry.
        let initiate_entry = shared
            .storage
            .find("local", "oplog.rs", &bson::doc! {}, None, None)
            .ok()
            .and_then(|rows| rows.into_iter().next())
            .and_then(|raw| secantus_commands::bsondoc::from_bytes(&raw).ok());
        if let (Some(entry), Some(bytes), Some(oplog), Some(replset)) = (
            &initiate_entry,
            shared.storage.oplog_max_bytes(),
            table("local", "oplog.rs"),
            table("local", "system.replset"),
        ) {
            if let (Ok(ts), Ok(wall)) = (entry.get_timestamp("ts"), entry.get_datetime("wall")) {
                for line in d::initiate_storage_lines(&oplog, bytes, &replset, ts, *wall) {
                    shared.logs.log(line);
                }
            }
        }
        shared
            .logs
            .log(d::config_state_line("ConfigInitiating", "ConfigSteady"));
        // The member takes its config and elects itself (RM-305). The lines
        // carry the initiate entry's timestamp: with no such entry, or no
        // stored config, none are written, rather than lines with a made-up one.
        let initiate_ts = shared
            .storage
            .find("local", "oplog.rs", &bson::doc! {}, None, None)
            .ok()
            .and_then(|rows| rows.into_iter().next())
            .and_then(|raw| secantus_commands::bsondoc::from_bytes(&raw).ok())
            .and_then(|e| e.get_timestamp("ts").ok());
        let config = shared.config.replica_set_name.clone().and_then(|n| {
            secantus_commands::serverinfo::stored_replset_config(shared.storage.as_ref(), &n)
        });
        if let (Some(ts), Some(config)) = (initiate_ts, config) {
            let host_port = format!("{}:{}", shared.advertised_host, shared.address.port());
            let initial_sync_id = table("local", "replset.initialSyncId")
                .map(|t| d::created_table_lines("ReplCoord-0", &t, false, bson::doc! {}))
                .unwrap_or_default();
            for line in d::initiate_election_lines(&config, &host_port, ts, initial_sync_id) {
                shared.logs.log(line);
            }
            let collections = step_up_collections(shared.storage.as_ref());
            for line in d::step_up_lines(&config, &host_port, 1, &collections) {
                shared.logs.log(line);
            }
        }
    }

    Ok(RunningServer {
        shared,
        accept: Some(accept),
    })
}

/// A table the store holds, as the initiation's log lines name it: its
/// UUID and the idents of its collection and `_id_` index tables. `None`
/// when the store lacks any of them, so no line is written with a made-up
/// one.
fn table_created(
    storage: &dyn secantus_commands::storage::Storage,
    db: &str,
    coll: &str,
) -> Option<secantus_commands::diagnostics::CreatedTable> {
    let ident = |t: String| t.strip_prefix("table:").map(str::to_string).unwrap_or(t);
    let uuid = <[u8; 16]>::try_from(storage.collection_uuid(db, coll).ok()?.as_slice()).ok()?;
    Some(secantus_commands::diagnostics::CreatedTable {
        ns: format!("{db}.{coll}"),
        uuid: bson::uuid::Uuid::from_bytes(uuid).to_string(),
        ident: ident(storage.collection_ident(db, coll)?),
        // The oplog has no `_id_` index; any other collection without one is
        // not a table to describe.
        id_index_ident: match storage.index_ident(db, coll, "_id_") {
            Some(i) => Some(ident(i)),
            None if (db, coll) == ("local", "oplog.rs") => None,
            None => return None,
        },
    })
}

/// The collections mongod's step up to primary creates, with the oplog
/// entries that created them in this store and the idents of their tables
/// (RM-305), in the order mongod creates them. One a store lacks is left out
/// rather than printed with a made-up figure.
fn step_up_collections(
    storage: &dyn secantus_commands::storage::Storage,
) -> Vec<secantus_commands::diagnostics::StepUpCollection> {
    use secantus_commands::diagnostics as d;
    let oplog: Vec<bson::Document> = storage
        .find(
            "local",
            "oplog.rs",
            &bson::doc! {"ns": "config.$cmd"},
            None,
            None,
        )
        .unwrap_or_default()
        .iter()
        .filter_map(|raw| secantus_commands::bsondoc::from_bytes(raw).ok())
        .collect();
    let entry = |e: &bson::Document| -> Option<d::StepUpEntry> {
        Some(d::StepUpEntry {
            ts: e.get_timestamp("ts").ok()?,
            term: e.get_i64("t").ok()?,
            object: e.get_document("o").ok()?.clone(),
        })
    };
    let ident = |t: String| t.strip_prefix("table:").map(str::to_string).unwrap_or(t);
    let mut out = Vec::new();
    for name in [
        "transactions",
        "image_collection",
        "system.indexBuilds",
        "system.preimages",
    ] {
        let created = oplog.iter().find(|e| {
            e.get_document("o")
                .is_ok_and(|o| o.get_str("create") == Ok(name))
        });
        let Some(created) = created else { continue };
        let Some(create) = entry(created) else {
            continue;
        };
        let Ok(uuid) = storage.collection_uuid("config", name) else {
            continue;
        };
        let Ok(uuid) = <[u8; 16]>::try_from(uuid.as_slice()) else {
            continue;
        };
        let Some(coll_ident) = storage.collection_ident("config", name) else {
            continue;
        };
        let mut indexes = Vec::new();
        // A clustered collection has no `_id_` table of its own.
        if create.object.get_bool("clusteredIndex") != Ok(true) {
            if let Some(i) = storage.index_ident("config", name, "_id_") {
                indexes.push(("_id_".to_string(), ident(i), None));
            }
        }
        for e in &oplog {
            let Ok(o) = e.get_document("o") else { continue };
            if o.get_str("createIndexes") != Ok(name) {
                continue;
            }
            let (Ok(index), Some(en)) = (o.get_str("name"), entry(e)) else {
                continue;
            };
            if let Some(i) = storage.index_ident("config", name, index) {
                indexes.push((index.to_string(), ident(i), Some(en)));
            }
        }
        out.push(d::StepUpCollection {
            ns: format!("config.{name}"),
            uuid: bson::uuid::Uuid::from_bytes(uuid).to_string(),
            ident: ident(coll_ident),
            create,
            indexes,
        });
    }
    out
}

/// mongod's FTDC collector: a sample on every period boundary until the
/// server stops, the latest kept for `getDiagnosticData`.
///
/// `diagnosticDataCollectionPeriodMillis` and `diagnosticDataCollectionEnabled`
/// are read on every wake, and a change wakes it: a changed period moves the next sample to its
/// own next boundary, and while sampling is off the boundaries pass with no
/// sample taken (mongod's `FTDCController::doLoop`).
fn ftdc_loop(shared: &Arc<Shared>) {
    use secantus_commands::ftdc::{next_boundary, schedule};
    let now_ms = || bson::DateTime::now().timestamp_millis();
    let auth = Arc::new(Mutex::new(ConnectionAuth::new()));
    let (_, mut period) = schedule(&shared.server_params);
    let mut next = next_boundary(now_ms(), period);
    while !shared.stop.load(Ordering::SeqCst) {
        let seen = shared.server_params.changes();
        // Looked at once more: a stop between the two is in `seen`.
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        let (enabled, now_period) = schedule(&shared.server_params);
        if now_period != period {
            period = now_period;
            next = next_boundary(now_ms(), period);
        }
        let now = now_ms();
        if now >= next {
            if enabled {
                let mut ctx = make_context(0, shared, &auth, &None);
                shared.ftdc.collect(&mut ctx);
            }
            next = next_boundary(now_ms(), period);
        } else {
            shared
                .server_params
                .wait_for_change(seen, Duration::from_millis((next - now) as u64));
        }
    }
    // mongod writes the chunk in progress to `diagnostic.data` as it stops.
    shared.ftdc.close();
}

/// The spill engine being opened, by a thread that holds the store: dropped
/// before [`SpillOpen::finish`], it waits for the thread, so a start that
/// fails returns with the store let go.
struct SpillOpen(Option<JoinHandle<SpillOpened>>);

type SpillOpened = (
    Result<Option<secantus_commands::storage::SpillOpening>, String>,
    Duration,
);

impl SpillOpen {
    fn start(storage: &Arc<dyn Storage>) -> io::Result<SpillOpen> {
        let storage = storage.clone();
        let thread = thread::Builder::new()
            .name("spill-open".into())
            .spawn(move || {
                let step = Instant::now();
                (storage.open_spill_engine(), step.elapsed())
            })?;
        Ok(SpillOpen(Some(thread)))
    }

    /// What opening it did, and how long it took.
    fn finish(
        mut self,
    ) -> io::Result<(Option<secantus_commands::storage::SpillOpening>, Duration)> {
        let (opened, took) = match self.0.take().map(JoinHandle::join) {
            Some(Ok(done)) => done,
            Some(Err(panic)) => std::panic::resume_unwind(panic),
            None => (Ok(None), Duration::ZERO),
        };
        let opened =
            opened.map_err(|e| io::Error::other(format!("opening the spill engine: {e}")))?;
        Ok((opened, took))
    }
}

impl Drop for SpillOpen {
    fn drop(&mut self) {
        if let Some(thread) = self.0.take() {
            let _ = thread.join();
        }
    }
}

/// What [`listen`] set up.
struct Listening {
    listeners: Vec<Listener>,
    /// Every address listened on, as mongod lists them: the Unix socket
    /// first.
    names: Vec<String>,
    /// The address the server goes by.
    address: SocketAddr,
    socket_file: Option<SocketFile>,
    /// The hosts of `addr` that were passed over (see [`bind_listeners`]).
    skipped: Vec<String>,
}

/// Listen where `addr` and `config` say.
fn listen(addr: &str, config: &ServerConfig) -> io::Result<Listening> {
    #[cfg(unix)]
    if let Some(shared) = &config.unix_listener {
        let listener = shared.try_clone()?;
        listener.set_nonblocking(true)?;
        let name = listener.local_addr()?.as_pathname().map_or_else(
            || "anonymous unix socket".into(),
            |p| p.display().to_string(),
        );
        return Ok(Listening {
            listeners: vec![Listener::Unix(listener)],
            names: vec![name],
            address: named_address(addr)?,
            socket_file: None,
            skipped: Vec::new(),
        });
    }
    let (tcp_listeners, skipped) = bind_listeners(addr)?;
    let address = tcp_listeners[0].local_addr()?;
    let mut names: Vec<String> = Vec::new();
    let mut listeners: Vec<Listener> = Vec::new();
    // The Unix socket is bound after TCP (see `bind_unix`).
    #[cfg(unix)]
    let socket_file = match &config.unix_socket {
        Some(options) => {
            let (listener, file) = transport::bind_unix(options, address.port())?;
            names.push(file.path().display().to_string());
            listeners.push(listener);
            Some(file)
        }
        None => None,
    };
    #[cfg(not(unix))]
    let socket_file: Option<SocketFile> = None;
    for listener in tcp_listeners {
        // Only now, with the Unix socket in place and its mode set, does a
        // TCP client get through, as mongod binds every socket before it
        // listens on any (RM-1094).
        start_listening(&listener)?;
        names.push(listener.local_addr()?.to_string());
        listeners.push(Listener::Tcp(listener));
    }
    Ok(Listening {
        listeners,
        names,
        address,
        socket_file,
        skipped,
    })
}

/// The address a server that binds none goes by: the first `addr` names,
/// at mongod's port when it gives 0.
#[cfg(unix)]
fn named_address(addr: &str) -> io::Result<SocketAddr> {
    let mut address = std::net::ToSocketAddrs::to_socket_addrs(addr)?
        .next()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("no address in {addr:?}"),
            )
        })?;
    if address.port() == 0 {
        address.set_port(27017);
    }
    Ok(address)
}

/// The host a member bound at `address` names itself by. Bound to every
/// address (`--bind_ip_all`, `0.0.0.0`, `::`), mongod 8.2.11 initiated
/// without a configuration names the machine's host name, never the
/// wildcard, which a remote client following the member list would take
/// for itself (measured 2026-11-30, RM-940). With no bind option at all it
/// names `localhost`, though bound only to 127.0.0.1; an explicit
/// `--bind_ip 127.0.0.1` names the address (mongod 8.2.11, measured
/// 2026-11-30 and 2026-12-07, RM-1090).
fn advertised_host(address: &SocketAddr, default_bind: bool) -> String {
    if default_bind {
        "localhost".to_string()
    } else if address.ip().is_unspecified() {
        secantus_commands::dbhash::host_name()
    } else {
        address.ip().to_string()
    }
}

/// Bind every address of `addr`, `host[,host...]:port`, as mongod binds
/// each address of a `--bind_ip` list. The first binds `port` (an
/// ephemeral one under 0) and the rest the port it got. Without `--ipv6`,
/// which this server does not take, mongod resolves only IPv4 addresses:
/// an IPv6 address in a list of more than one is passed over, and its
/// "Found no addresses for peer" warning is returned to be logged
/// (mongod 8.2.11 with `--bind_ip 127.0.0.1,::1`, measured 2026-11-20).
/// A lone address is bound whatever its family, as before. `*` alone
/// (`--bind_ip_all`) is every IPv4 address; in a list mongod looks it up as
/// a name, finds none and passes it over (measured 8.2.11, 2026-11-30).
/// A TCP socket bound to `addr` (the first address it resolves to that
/// binds), not yet listening: a client is refused until
/// [`start_listening`], so nothing reaches the server before every socket
/// it serves is set up (RM-1094). `SO_REUSEADDR` as std sets it.
#[cfg(unix)]
fn bind_tcp(addr: &str) -> io::Result<TcpListener> {
    use std::net::{SocketAddr, ToSocketAddrs};
    use std::os::fd::{FromRawFd, OwnedFd};
    let mut last = io::Error::new(io::ErrorKind::InvalidInput, "no address to bind");
    for sa in addr.to_socket_addrs()? {
        let family = if sa.is_ipv4() {
            libc::AF_INET
        } else {
            libc::AF_INET6
        };
        // SAFETY: plain socket calls on a descriptor owned from here on.
        let fd = unsafe { libc::socket(family, libc::SOCK_STREAM, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        let one: libc::c_int = 1;
        let set = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_REUSEADDR,
                (&one as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if set != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let len = match sa {
            SocketAddr::V4(v4) => {
                let sin = (&mut storage as *mut libc::sockaddr_storage).cast::<libc::sockaddr_in>();
                unsafe {
                    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
                    {
                        (*sin).sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
                    }
                    (*sin).sin_family = libc::AF_INET as libc::sa_family_t;
                    (*sin).sin_port = v4.port().to_be();
                    (*sin).sin_addr = libc::in_addr {
                        s_addr: u32::from_ne_bytes(v4.ip().octets()),
                    };
                }
                std::mem::size_of::<libc::sockaddr_in>()
            }
            SocketAddr::V6(v6) => {
                let sin6 =
                    (&mut storage as *mut libc::sockaddr_storage).cast::<libc::sockaddr_in6>();
                unsafe {
                    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
                    {
                        (*sin6).sin6_len = std::mem::size_of::<libc::sockaddr_in6>() as u8;
                    }
                    (*sin6).sin6_family = libc::AF_INET6 as libc::sa_family_t;
                    (*sin6).sin6_port = v6.port().to_be();
                    (*sin6).sin6_flowinfo = v6.flowinfo();
                    (*sin6).sin6_addr = libc::in6_addr {
                        s6_addr: v6.ip().octets(),
                    };
                    (*sin6).sin6_scope_id = v6.scope_id();
                }
                std::mem::size_of::<libc::sockaddr_in6>()
            }
        };
        let bound = unsafe {
            libc::bind(
                fd,
                (&storage as *const libc::sockaddr_storage).cast(),
                len as libc::socklen_t,
            )
        };
        if bound == 0 {
            return Ok(TcpListener::from(owned));
        }
        last = io::Error::last_os_error();
    }
    Err(last)
}

#[cfg(not(unix))]
fn bind_tcp(addr: &str) -> io::Result<TcpListener> {
    TcpListener::bind(addr)
}

/// Let clients through to a socket [`bind_tcp`] bound, with std's backlog.
#[cfg(unix)]
fn start_listening(listener: &TcpListener) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: `listen` on a descriptor the listener owns.
    if unsafe { libc::listen(listener.as_raw_fd(), 128) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(unix))]
fn start_listening(_: &TcpListener) -> io::Result<()> {
    Ok(())
}

fn bind_listeners(addr: &str) -> io::Result<(Vec<TcpListener>, Vec<String>)> {
    let Some((hosts, port)) = addr.rsplit_once(':').filter(|(h, _)| h.contains(',')) else {
        let listener = match addr.strip_prefix("*:") {
            Some(port) => bind_tcp(&format!("0.0.0.0:{port}"))?,
            None => bind_tcp(addr)?,
        };
        listener.set_nonblocking(true)?;
        return Ok((vec![listener], Vec::new()));
    };
    let mut listeners: Vec<TcpListener> = Vec::new();
    let mut skipped = Vec::new();
    for host in hosts.split(',').map(str::trim).filter(|h| !h.is_empty()) {
        if host == "*"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::Ipv6Addr>()
                .is_ok()
        {
            skipped.push(host.to_string());
            continue;
        }
        let port = match listeners.first() {
            Some(l) => l.local_addr()?.port().to_string(),
            None => port.to_string(),
        };
        let listener = bind_tcp(&format!("{host}:{port}"))?;
        listener.set_nonblocking(true)?;
        listeners.push(listener);
    }
    if listeners.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            format!("no IPv4 address to bind in {hosts:?}"),
        ));
    }
    Ok((listeners, skipped))
}

/// A connection thread's stack: room for a document of
/// `secantus_core::depth::MAX_BUILT` levels in a debug build. Only what a
/// connection touches is ever resident.
const CONNECTION_STACK_BYTES: usize = 16 * 1024 * 1024;

/// mongod's `PeriodicRunner` job: `run` every `period` until the server
/// stops, on a thread of its own, so the accept loop only accepts. The
/// period is read after each run, as `PeriodicJobAnchor::setPeriod` moves it.
fn spawn_periodic_job(
    shared: &Arc<Shared>,
    name: &str,
    period: impl Fn(&Shared) -> Duration + Send + 'static,
    run: impl Fn(&Shared) + Send + 'static,
) {
    // Counted before it starts, so a `stop` straight after cannot miss it:
    // the job holds the storage until it exits.
    let guard = ConnGuard::new(shared.active.clone());
    let shared = shared.clone();
    let job = name.to_string();
    let spawned = thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            supervise(&job, || {
                // The period is read again at every look, so a parameter that
                // changes it changes the wait already under way, as mongod's
                // `PeriodicJob::setPeriod` does.
                let mut last = Instant::now();
                while !shared.stop.load(Ordering::SeqCst) {
                    let looks = shared.naps.looks();
                    let now = Instant::now();
                    let next = last + period(&shared);
                    if now < next {
                        shared.naps.nap(next - now, looks);
                        continue;
                    }
                    run(&shared);
                    last = Instant::now();
                }
            });
            drop(shared);
            drop(guard);
        });
    if let Err(e) = spawned {
        eprintln!("cannot start the {name} job: {e}");
    }
}

/// The log id of a search index job that failed; mongod has no such job.
const SEARCH_INDEX_LOG_ID: i32 = 1_000_100;

/// mongod's periodic jobs, each on its own thread as `PeriodicRunner` runs
/// them: `abortExpiredTransactions` (every `transactionLifetimeLimitSeconds`
/// / 2, between 1 and 60 seconds), and the logical session cache's
/// `LogicalSessionCacheRefresh` and `LogicalSessionCacheReap`, both every
/// `logicalSessionRefreshMillis` and neither started under
/// `disableLogicalSessionCacheRefresh`. A failure is logged, as mongod logs
/// it, and the next run tries again.
fn start_periodic_jobs(shared: &Arc<Shared>) {
    // A set member's noop writer (mongod's `NoopWriter`, RM-700): every
    // `periodicNoopIntervalSecs` it writes `{msg: "periodic noop"}` to the
    // oplog if nothing has moved it since the last look, so the oplog's
    // newest time keeps up with the clock. Its first look only notes where
    // the oplog stands (mongod's last known optime starts null), and
    // `writePeriodicNoops: false` leaves it looking without writing.
    if shared.config.replica_set_name.is_some() {
        let known = std::sync::Mutex::new(0_u64);
        spawn_periodic_job(
            shared,
            "NoopWriter",
            |shared| {
                let secs = shared
                    .server_params
                    .number(secantus_commands::params::PERIODIC_NOOP_INTERVAL, 10);
                Duration::from_secs(secs.clamp(1, 10) as u64)
            },
            move |shared| {
                let mut known = known.lock().unwrap_or_else(|e| e.into_inner());
                let last = shared.storage.latest_oplog_entry();
                if last == *known
                    && shared
                        .server_params
                        .flag(secantus_commands::params::WRITE_PERIODIC_NOOPS, true)
                {
                    if let Err(e) = shared
                        .storage
                        .append_oplog_note(bson::doc! { "msg": "periodic noop" })
                    {
                        eprintln!("the noop writer could not write a periodic noop: {e:?}");
                    }
                }
                *known = shared.storage.latest_oplog_entry();
            },
        );
    }
    // A transaction nobody ends is aborted when its lifetime runs out,
    // whether or not another request ever touches the registry: a writer
    // blocked on one of its documents is waiting for exactly that.
    spawn_periodic_job(
        shared,
        "abortExpiredTransactions",
        |shared| {
            let half = Duration::from_secs_f64(shared.transactions.lifetime_seconds() / 2.0);
            half.clamp(Duration::from_secs(1), Duration::from_secs(60))
        },
        |shared| shared.transactions.reap(),
    );
    // What `mongot` does beside mongod: builds the search indexes a command
    // left to it, and rids them of the entries of documents that are gone.
    // One that fails is not tried again at once: it may read a whole
    // collection.
    let first = AtomicBool::new(true);
    let failed = Arc::new(AtomicBool::new(false));
    let slow = failed.clone();
    spawn_periodic_job(
        shared,
        "SearchIndexes",
        move |_| match slow.load(Ordering::SeqCst) {
            true => Duration::from_secs(60),
            false => Duration::from_millis(500),
        },
        move |shared| {
            let first = first.swap(false, Ordering::SeqCst);
            let done = shared.storage.tend_search_indexes(first, &shared.stop);
            failed.store(done.is_err(), Ordering::SeqCst);
            if let Err(e) = done {
                shared.logs.log(
                    LogEntry::new(
                        "E",
                        "INDEX",
                        SEARCH_INDEX_LOG_ID,
                        "SearchIndexes",
                        "Failed to build or tend a search index, will try again",
                    )
                    .attr(doc! {"error": format!("{e:?}")}),
                );
            }
        },
    );
    let refresh_period = |shared: &Shared| {
        let every = shared
            .server_params
            .number(
                "logicalSessionRefreshMillis",
                secantus_commands::logical_sessions::DEFAULT_REFRESH_MILLIS,
            )
            .max(1);
        Duration::from_millis(every as u64)
    };
    if shared
        .server_params
        .flag("disableLogicalSessionCacheRefresh", false)
    {
        return;
    }
    spawn_periodic_job(
        shared,
        "LogicalSessionCacheRefresh",
        refresh_period,
        |shared| {
            if let Err(e) = secantus_commands::logical_sessions::refresh(
                shared.storage.as_ref(),
                &shared.server_params,
                Some(&shared.cursors),
                Some(&shared.top_stats),
            ) {
                shared.logs.log(
                    LogEntry::new(
                        "W",
                        "CONTROL",
                        20710,
                        "LogicalSessionCacheRefresh",
                        "Failed to refresh session cache, will try again at the next refresh interval",
                    )
                    .attr(doc! {"error": format!("{e:?}")}),
                );
            }
        },
    );
    spawn_periodic_job(
        shared,
        "LogicalSessionCacheReap",
        refresh_period,
        |shared| {
            if let Err(e) = secantus_commands::logical_sessions::reap(
                shared.storage.as_ref(),
                &shared.server_params,
                Some(&shared.transactions),
                Some(&shared.top_stats),
            ) {
                shared.logs.log(
                    LogEntry::new(
                        "W",
                        "CONTROL",
                        20711,
                        "LogicalSessionCacheReap",
                        "Failed to reap transaction table",
                    )
                    .attr(doc! {"error": format!("{e:?}")}),
                );
            }
        },
    );
}

fn accept_loop(listeners: &[Listener], shared: &Arc<Shared>) {
    use secantus_commands::failpoints::{HANG_BEFORE_ACCEPT, HANG_DURING_ACCEPT};
    let pause = |name: &str| {
        if let Some(failpoints) = &shared.failpoints {
            failpoints.pause_while_set(name, || shared.stop.load(Ordering::SeqCst));
        }
    };
    // Whether each listener's accept has started and has no connection yet.
    let mut started = vec![false; listeners.len()];
    #[cfg(target_os = "linux")]
    let first_tcp = listeners.iter().position(|l| l.tcp().is_some());
    while !shared.stop.load(Ordering::SeqCst) {
        // Every listener is polled in turn; the loop sleeps only when none
        // had a connection waiting.
        let mut idle = true;
        for (i, listener) in listeners.iter().enumerate() {
            // mongod starts an accept once and waits in it; polling it again
            // is the same accept, so it measures nothing again. FTDC lists
            // the first TCP listener.
            if !started[i] {
                pause(HANG_BEFORE_ACCEPT);
                #[cfg(target_os = "linux")]
                if let Some(tcp) = listener.tcp().filter(|_| Some(i) == first_tcp) {
                    match secantus_commands::accepted::backlog_depth(std::os::fd::AsFd::as_fd(tcp))
                    {
                        Ok(depth) => shared.server_params.set_backlog_depth(depth),
                        Err(e) => eprintln!("cannot read the listener's backlog depth: {e}"),
                    }
                }
                started[i] = true;
            }
            match listener.accept() {
                Ok(stream) => {
                    idle = false;
                    started[i] = false;
                    pause(HANG_DURING_ACCEPT);
                    // mongod's pessimistic check, which only its Linux build
                    // makes: a client that left while it queued gets no
                    // thread, connection id or log line.
                    #[cfg(target_os = "linux")]
                    if shared
                        .server_params
                        .flag(secantus_commands::accepted::PARAMETER, false)
                        && secantus_commands::accepted::client_left(std::os::fd::AsFd::as_fd(
                            &stream,
                        ))
                    {
                        shared.server_params.count_discarded_connection();
                        continue;
                    }
                    // Disable Nagle: reply paths write small frames back-to-back
                    // and with Nagle on the second write waits for the peer's
                    // delayed ACK — ~40ms per round trip on Linux CI, invisible
                    // on macOS loopback. The Python servers' identical fix took
                    // pgjdbc's generated-keys batch tests from 41.5s to 0.2s
                    // each; mongod and PostgreSQL both set TCP_NODELAY
                    // unconditionally. Best-effort: a failed setsockopt on an
                    // already-dying socket must not kill the accept loop.
                    let _ = stream.set_nodelay();
                    let conn_shared = shared.clone();
                    // Counter Arc is independent of `Shared`, so the guard can outlive
                    // `conn_shared`'s drop (which releases this thread's storage ref).
                    // Counted before it starts, so a `stop` straight after the
                    // accept waits for it: one counted by its own thread left
                    // `stop` finding none, and the store open behind it.
                    let guard = ConnGuard::new(shared.active.clone());
                    // Detached: the thread exits on EOF or when the stop flag is set
                    // (its blocking reads use READ_POLL timeouts). `stop` waits on the
                    // count, not a JoinHandle.
                    let spawned = thread::Builder::new()
                        .stack_size(CONNECTION_STACK_BYTES)
                        .spawn(move || {
                            // mongod's connection-establishment rate limiter: a
                            // connection over the rate waits its turn or is closed
                            // unanswered (`ServerParams::admit_connection`); one
                            // whose client goes while it waits is let go.
                            if !conn_shared
                                .server_params
                                .admit_connection(stream.peer_ip(), &mut || {
                                    client_disconnected(&stream)
                                })
                            {
                                refuse_unanswered(stream);
                                drop(conn_shared);
                                drop(guard);
                                return;
                            }
                            let _ = handle_connection(stream, conn_shared);
                            // `conn_shared` (and every per-request storage clone) is now
                            // dropped; only then decrement, so a zero count guarantees no
                            // connection thread still references storage.
                            drop(guard);
                        });
                    // The closure, and so the connection and its count, went
                    // with the failed spawn: mongod closes one too.
                    if let Err(e) = spawned {
                        eprintln!("secantusd-mdb: cannot start a connection thread: {e}");
                    }
                }
                Err(ref e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
        // mongod waits in its listeners' accept and takes a connection the
        // moment it arrives; this waits on their descriptors the same way,
        // waking for `stop`.
        if idle {
            transport::wait_for_connection(listeners, &shared.accept_wake, ACCEPT_WAIT);
        }
    }
}

/// Whether the client of a connection that has not yet been served has
/// gone, as mongod's `isConnected` asks of a session: a socket that reads
/// end-of-file, or fails, has; one with nothing to read, or with bytes
/// waiting, has not. Nothing is consumed.
fn client_disconnected(stream: &Conn) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return true;
    }
    let mut probe = [0u8; 1];
    let gone = match stream.peek(&mut probe) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e) => e.kind() != io::ErrorKind::WouldBlock,
    };
    // The listener's sockets start non-blocking; `refuse_unanswered` and
    // `handle_connection` set the mode they need themselves.
    gone
}

/// Close a connection the rate limiter refused, as mongod does: with no
/// reply, and a FIN rather than a reset. What the client already sent is
/// read and discarded first, because closing a socket with unread data in
/// it resets the connection.
fn refuse_unanswered(stream: Conn) {
    use std::io::Read;
    let mut stream = stream;
    if stream.set_nonblocking(true).is_ok() {
        let mut sink = [0u8; 4096];
        while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
    }
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

/// Per-connection setup: read-timeout (for shutdown polling), then either the
/// TLS handshake (extracting the client cert DN) or plaintext, before driving
/// the request loop in [`serve`].
fn handle_connection(tcp: Conn, shared: Arc<Shared>) -> io::Result<()> {
    // The listener is non-blocking and (on macOS/BSD) the accepted socket
    // inherits O_NONBLOCK. Put it back to blocking so a large `write_all` (a
    // reply bigger than the kernel send buffer, ~1 MB) blocks until drained
    // instead of failing with WouldBlock and dropping the connection. Reads
    // still get a timeout via `set_read_timeout` (blocking-with-timeout).
    tcp.set_nonblocking(false)?;
    tcp.set_read_timeout(Some(READ_POLL))?;
    let conn_id = shared.next_conn_id.fetch_add(1, Ordering::SeqCst);
    // Register a killable handle (a clone of this socket) under `conn_id` so a
    // `killOp` from another connection can `shutdown` it; the guard unregisters
    // when this thread exits. Cloning failure is non-fatal — the connection just
    // isn't killable (better than refusing it). The clone shares the OS socket,
    // so a `shutdown` on it tears down this connection (TLS included, since the
    // underlying TCP is what closes).
    let over = {
        let mut conns = shared.conns.lock().unwrap_or_else(|e| e.into_inner());
        let open = conns.len();
        if open < shared.max_conns {
            if let Ok(kill_handle) = tcp.try_clone() {
                conns.insert(conn_id, kill_handle);
            }
            None
        } else {
            Some(open)
        }
    };
    // The accept, and on the way out the end, as mongod logs them (measured
    // 8.2.11, 2026-10-24): the peer, a UUID for the connection, its id and
    // how many are open.
    let peer = tcp.peer().unwrap_or_else(|| "unknown".to_string());
    let connection = doc! {
        "remote": peer,
        "isLoadBalanced": false,
        "uuid": {"uuid": bson::Binary {
            subtype: bson::spec::BinarySubtype::Uuid,
            bytes: bson::uuid::Uuid::new().bytes().to_vec(),
        }},
        "connectionId": conn_id,
    };
    // mongod closes a connection over its limit unanswered (measured 8.2.12,
    // 2026-12-30): it uses up an id, and counts as rejected, not created.
    if let Some(open) = over {
        shared.rejected_conns.fetch_add(1, Ordering::SeqCst);
        let mut refused = connection;
        refused.insert("connectionCount", open as i64);
        shared.logs.log(
            LogEntry::new(
                "I",
                "NETWORK",
                22942,
                "listener",
                "Connection refused because there are too many open connections",
            )
            .attr(refused),
        );
        refuse_unanswered(tcp);
        return Ok(());
    }
    let open =
        |conns: &Mutex<HashMap<i64, Conn>>| conns.lock().map(|c| c.len() as i64).unwrap_or(0);
    let mut accepted = connection.clone();
    accepted.insert("connectionCount", open(&shared.conns));
    shared.logs.log(
        LogEntry::new("I", "NETWORK", 22943, "listener", "Connection accepted").attr(accepted),
    );
    let _conn_entry = ConnEntryGuard {
        conns: shared.conns.clone(),
        conn_id,
        logs: shared.logs.clone(),
        connection,
    };
    // Per-connection auth state, shared across every request on this socket so a
    // SCRAM conversation (saslStart → saslContinue) and the authenticated
    // principals persist for the connection's lifetime.
    let mut auth_state = ConnectionAuth::new();
    auth_state.peer_loopback = tcp.is_local();
    auth_state.peer_address = tcp.peer();
    let conn_auth = Arc::new(Mutex::new(auth_state));
    // Listed by `$currentOp`'s `idleConnections` between its commands.
    let _listed = shared.ops.connection_opened(conn_id, conn_auth.clone());

    match shared.tls.as_ref().map(|t| t.current()) {
        Some(tls_config) => {
            let mut tcp = tcp;
            let mut conn = match rustls::ServerConnection::new(tls_config) {
                Ok(c) => c,
                Err(_) => return Ok(()),
            };
            // Drive the handshake, tolerating the shutdown-poll read timeout.
            while conn.is_handshaking() {
                if shared.stop.load(Ordering::SeqCst) {
                    return Ok(());
                }
                match conn.complete_io(&mut tcp) {
                    Ok(_) => {}
                    Err(ref e) if is_read_poll(e) => continue,
                    // Handshake failure / peer hung up — drop the connection.
                    Err(_) => return Ok(()),
                }
            }
            let peer_cert_dn = conn
                .peer_certificates()
                .and_then(|certs| certs.first())
                .and_then(|cert| cert_subject_dn(cert.as_ref()));
            let mut stream = rustls::StreamOwned::new(conn, tcp);
            serve(&mut stream, peer_cert_dn, conn_id, &conn_auth, &shared)
        }
        None => {
            let mut stream = tcp;
            serve(&mut stream, None, conn_id, &conn_auth, &shared)
        }
    }
}

/// The request loop, generic over the transport (a `Conn` or a rustls
/// `StreamOwned`). Reads framed wire messages, dispatches, writes replies.
fn serve<S: Read + Write>(
    stream: &mut S,
    peer_cert_dn: Option<String>,
    conn_id: i64,
    conn_auth: &Arc<Mutex<ConnectionAuth>>,
    shared: &Arc<Shared>,
) -> io::Result<()> {
    loop {
        // A fresh per-message deadline: `None` until the first byte of this
        // message arrives, so an idle connection waiting between requests is
        // never bounded — only an in-progress message is. It's threaded through
        // both the header and body reads (the body inherits the armed deadline)
        // so the *whole* message must complete within the timeout of its first
        // byte, then reset on the next loop iteration.
        let mut deadline: Option<Instant> = None;

        // Header.
        let mut header_buf = [0u8; HEADER_SIZE];
        match read_full(stream, &mut header_buf, shared, &mut deadline)? {
            ReadOutcome::Filled => {}
            ReadOutcome::Closed => return Ok(()),
        }
        let header = match Header::unpack(&header_buf) {
            Ok(h) => h,
            // A malformed header is unframeable — drop the connection.
            Err(_) => return Ok(()),
        };
        let body_len = match header.body_len() {
            Ok(n) => n,
            Err(_) => return Ok(()),
        };

        // Body. No message waits for another connection's: mongod has no
        // budget across connections, and one here let a few clients that
        // declared large messages and sent none of them stop every other.
        // The buffer is zeroed lazily by the system, so it costs what has
        // arrived, as mongod's does.
        let mut body = vec![0u8; body_len];
        match read_full(stream, &mut body, shared, &mut deadline)? {
            ReadOutcome::Filled => {}
            ReadOutcome::Closed => return Ok(()),
        }
        shared.top_stats.count_received(HEADER_SIZE + body_len);

        // OP_COMPRESSED: unwrap it, and answer under the same compressor. The
        // declared size is bounded before anything is allocated for it, and
        // any fault in the wrapper drops the connection, as mongod does.
        let mut req = Inbound {
            request_id: header.request_id,
            compressor: None,
            checksum: false,
            op_query: false,
            no_reply: false,
        };
        let (header, body) = if header.op_code == OP_COMPRESSED {
            let wrapped = match parse_op_compressed(&body) {
                Ok(w) => w,
                Err(_) => return Ok(()),
            };
            // `decompress` refuses a size out of bounds before it allocates.
            let (compressor, inflated) = match wrapped.decompress() {
                Ok(d) => d,
                Err(_) => return Ok(()),
            };
            shared.top_stats.count_decompressed(
                compressor.name(),
                wrapped.data.len(),
                inflated.len(),
            );
            req.compressor = Some(compressor);
            (wrapped.original_header(&header), inflated)
        } else {
            (header, body)
        };
        shared.top_stats.count_request(HEADER_SIZE + body.len());

        // A frame mongod would not read -- an unknown required flag bit, a
        // checksum that does not match -- ends the connection unanswered.
        if header.op_code == secantus_wire::OP_MSG {
            if secantus_wire::op_msg_frame_problem(&header, &body).is_some() {
                return Ok(());
            }
            req.checksum = body.first().is_some_and(|f| f & 1 != 0);
            req.no_reply = body
                .first()
                .is_some_and(|f| u32::from(*f) & OP_MSG_FLAG_MORE_TO_COME != 0);
        }
        req.op_query = header.op_code == secantus_wire::OP_QUERY;
        match secantus_wire::parse_body(header.op_code, &body) {
            Ok(Op::Msg(msg)) => {
                let more_to_come = msg.flags & OP_MSG_FLAG_MORE_TO_COME != 0;
                let exhaust_allowed = msg.flags & OP_MSG_FLAG_EXHAUST_ALLOWED != 0;
                let (request, raw_insert_docs) = match merge_op_msg_body(&msg) {
                    Ok(d) => d,
                    Err(e) => {
                        // A kind-0/kind-1 doc failed BSON validation — recoverable.
                        send_bad_value(stream, &req, shared, &e)?;
                        continue;
                    }
                };
                // An OP_MSG names its database in `$db`; one without it, or
                // with something that is not a string there, is refused the
                // way mongod's parser refuses it.
                let (reply, close_conn, pending) =
                    match secantus_commands::db_field_problem(&request) {
                        Some(refused) => (refused, false, None),
                        None => run_dispatch(
                            &request,
                            raw_insert_docs,
                            conn_id,
                            shared,
                            conn_auth,
                            &peer_cert_dn,
                        ),
                    };
                // A `closeConnection` failpoint drops the socket without replying,
                // so the driver observes a network error.
                if close_conn {
                    return Ok(());
                }
                if more_to_come {
                    // Fire-and-forget request (`w: 0` write): spec forbids a reply.
                    continue;
                }
                // OP_MSG exhaust: a getMore with `exhaustAllowed` set streams every
                // remaining batch back over the same socket with `moreToCome`,
                // instead of one reply per getMore. mongod only streams on getMore
                // (the find/aggregate reply that opens the cursor is sent normally).
                if exhaust_allowed
                    && request.contains_key("getMore")
                    && matches!(reply.get("cursor"), Some(Bson::Document(_)))
                {
                    // The streamer splices pending blobs straight onto the
                    // wire per frame — no decode→re-encode of the batch.
                    if !stream_exhaust_getmore(
                        stream,
                        &req,
                        shared,
                        &request,
                        conn_id,
                        conn_auth,
                        &peer_cert_dn,
                        reply,
                        pending,
                    )? {
                        return Ok(());
                    }
                } else if exhaust_allowed
                    && is_hello_command(&request)
                    && request.contains_key("maxAwaitTimeMS")
                    && reply_ok(&reply)
                {
                    // Streaming-SDAM monitor: an awaitable `hello`/`isMaster`
                    // (carries `maxAwaitTimeMS`) sent with `exhaustAllowed` wants
                    // a continuous `moreToCome` hello stream. Honour it so the
                    // driver's monitor doesn't raise "Server ended moreToCome
                    // unexpectedly" on teardown.
                    if !stream_awaitable_hello(
                        stream,
                        &req,
                        shared,
                        &request,
                        conn_id,
                        conn_auth,
                        &peer_cert_dn,
                        reply,
                    )? {
                        return Ok(());
                    }
                } else if is_hello_command(&request)
                    && request.contains_key("maxAwaitTimeMS")
                    && request.contains_key("topologyVersion")
                    && reply_ok(&reply)
                {
                    // An AWAITABLE hello WITHOUT `exhaustAllowed`. The streaming
                    // branch above is an optimisation on top of this, not the
                    // whole feature: a client that sends `topologyVersion` plus
                    // `maxAwaitTimeMS` is asking the server to HOLD the reply
                    // until the topology changes or the budget expires, and then
                    // send exactly one.
                    //
                    // We answered immediately -- 0.3ms where mongod took the
                    // full 502ms (measured 2026-09-29) -- which makes a driver
                    // that polls this way spin instead of waiting.
                    //
                    // Only a client naming the CURRENT topology is held; a stale
                    // one is answered at once so it can catch up (mongod,
                    // 2026-09-30). And when the topology moves during the hold,
                    // the reply is rebuilt: the one produced before the wait
                    // describes the topology the client already had.
                    let counter = shared.step_down.topology_counter();
                    let reply = if secantus_commands::handshake::awaitable_topology_is_current(
                        &request, counter,
                    ) && await_hello_reply(shared, &request, counter)
                    {
                        let (fresh, close, _) =
                            run_dispatch(&request, None, conn_id, shared, conn_auth, &peer_cert_dn);
                        if close {
                            return Ok(());
                        }
                        fresh
                    } else {
                        reply
                    };
                    write_op_msg(stream, &req, shared, &reply, None)?;
                } else {
                    write_op_msg(stream, &req, shared, &reply, pending)?;
                }
            }
            Ok(Op::Query(query)) => {
                // Legacy OP_QUERY — the pymongo handshake. Decode the query doc,
                // dispatch, reply with OP_REPLY. One that is not on a
                // database's `$cmd` is the query mongod no longer runs.
                let Some(db_name) = legacy_command_db(query.full_collection_name) else {
                    write_removed_op(stream, &req, shared, secantus_wire::OP_QUERY_REMOVED_ERRMSG)?;
                    continue;
                };
                let request = match secantus_commands::bsondoc::from_bytes(query.query) {
                    Ok(d) => d,
                    Err(e) => {
                        send_bad_value(
                            stream,
                            &req,
                            shared,
                            &WireError::MalformedBody(e.to_string()),
                        )?;
                        continue;
                    }
                };
                let mut ctx = make_context(conn_id, shared, conn_auth, &peer_cert_dn);
                ctx.db_name = db_name.to_string();
                ctx.op_query = true;
                let reply = guarded_dispatch(&request, &mut ctx);
                // A `closeConnection` failpoint drops the socket without
                // replying -- on the legacy handshake too, which is where the
                // SDAM spec tests aim it (pymongo's `{ismaster: 1}`). Replying
                // sent the failpoint's placeholder `{ok: 1}` as a hello, which a
                // driver rejects as "wire version 0" instead of a network error.
                if ctx.close_connection {
                    return Ok(());
                }
                write_op_reply(stream, &req, shared, &reply)?;
            }
            Ok(Op::LegacyGetMore) => {
                write_removed_op(
                    stream,
                    &req,
                    shared,
                    secantus_wire::OP_GET_MORE_REMOVED_ERRMSG,
                )?;
            }
            // An opcode the server does not serve: mongod 8.2.11 sends nothing
            // back and reads the next message on the same connection.
            Ok(Op::Ignored(_)) => {}
            Err(e) if e.is_recoverable() => {
                send_bad_value(stream, &req, shared, &e)?;
            }
            // Fatal protocol fault (unsupported op_code, etc.) — drop.
            Err(_) => return Ok(()),
        }
    }
}

/// The TLS options and the config built from them, which
/// `rotateCertificates` rebuilds from the same files.
struct TlsState {
    options: TlsOptions,
    config: std::sync::RwLock<Arc<rustls::ServerConfig>>,
}

impl TlsState {
    fn current(&self) -> Arc<rustls::ServerConfig> {
        self.config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl secantus_commands::CertificateRotator for TlsState {
    fn rotate(&self) -> Result<(), String> {
        // Each file is read first so a failure names the one that failed, in
        // mongod's words; a new connection keeps the old config until the
        // whole set loads.
        let mut files = vec![
            self.options.cert_file.as_str(),
            self.options.key_file.as_str(),
        ];
        if let Some(ca) = &self.options.ca_file {
            files.push(ca);
        }
        for file in files {
            let shown = std::path::absolute(file)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| file.to_string());
            let readable = std::fs::read(file)
                .map_err(|_| "Failed opening file".to_string())
                .and_then(|bytes| {
                    let mut reader = std::io::BufReader::new(bytes.as_slice());
                    let any = rustls_pemfile::read_all(&mut reader).any(|item| item.is_ok());
                    any.then_some(())
                        .ok_or_else(|| "no PEM data found in file".to_string())
                });
            if let Err(why) = readable {
                return Err(format!("Unable to load PEM from '{shown}': {why}"));
            }
        }
        let built = build_tls_config(&self.options).map_err(|e| e.to_string())?;
        *self.config.write().unwrap_or_else(|e| e.into_inner()) = built;
        Ok(())
    }
}

/// Build the shared rustls server config from [`TlsOptions`]: the server cert
/// chain and key, plus (when `ca_file` is set) a client-cert verifier —
/// mandatory under `require_client_cert`, accept-if-present otherwise.
fn build_tls_config(opts: &TlsOptions) -> io::Result<Arc<rustls::ServerConfig>> {
    use rustls::server::WebPkiClientVerifier;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let certs = load_certs(&opts.cert_file)?;
    let key = load_key(&opts.key_file)?;

    let builder = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

    let config = if let Some(ca) = &opts.ca_file {
        let mut roots = rustls::RootCertStore::empty();
        for cert in load_certs(ca)? {
            roots
                .add(cert)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        }
        let roots = Arc::new(roots);
        let verifier_builder = WebPkiClientVerifier::builder_with_provider(roots, provider);
        let verifier = if opts.require_client_cert {
            verifier_builder.build()
        } else {
            verifier_builder.allow_unauthenticated().build()
        }
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        builder.with_client_cert_verifier(verifier)
    } else {
        builder.with_no_client_auth()
    };

    let config = config
        .with_single_cert(certs, key)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    Ok(Arc::new(config))
}

/// Load a PEM certificate chain.
fn load_certs(path: &str) -> io::Result<Vec<rustls::pki_types::CertificateDer<'static>>> {
    let mut reader = std::io::BufReader::new(std::fs::File::open(path)?);
    rustls_pemfile::certs(&mut reader).collect::<Result<Vec<_>, _>>()
}

/// Load the first PEM private key (PKCS#8 / PKCS#1 / SEC1).
fn load_key(path: &str) -> io::Result<rustls::pki_types::PrivateKeyDer<'static>> {
    let mut reader = std::io::BufReader::new(std::fs::File::open(path)?);
    rustls_pemfile::private_key(&mut reader)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no private key in key file"))
}

/// Extract a peer certificate's subject DN as an RFC 4514 string
/// (most-specific-first, short OID names), for `MONGODB-X509`.
/// The verified client cert's subject as a mongod-style RFC 4514 DN string:
/// most-specific-first (CN before OU before O …), comma-separated with NO
/// space, short OID names, and the RFC 4514 value escaping — byte-for-byte
/// the string `secantus.auth.subject_dn_from_peercert` produces on the
/// Python server, so a user record provisioned against either server
/// authenticates on the other. (x509-parser's own `Display` is
/// least-specific-first with `", "` separators — the raw certificate order —
/// which never matches the stored DN username.)
fn cert_subject_dn(der: &[u8]) -> Option<String> {
    use x509_parser::prelude::FromDer;
    let (_, cert) = x509_parser::certificate::X509Certificate::from_der(der).ok()?;
    let mut rdn_strs: Vec<String> = Vec::new();
    // Iterate in reverse so the resulting string is most-specific-first.
    let rdns: Vec<_> = cert.subject().iter().collect();
    for rdn in rdns.into_iter().rev() {
        let mut attrs: Vec<String> = Vec::new();
        for attr in rdn.iter() {
            let oid = attr.attr_type().to_id_string();
            let short = dn_short_name(&oid);
            let value = attr.as_str().map(str::to_string).unwrap_or_else(|_| {
                // Non-UTF8 / unusual encodings: fall back to lossy bytes,
                // mirroring Python's str() of whatever ssl decoded.
                String::from_utf8_lossy(attr.attr_value().data).into_owned()
            });
            attrs.push(format!("{short}={}", escape_dn_value(&value)));
        }
        rdn_strs.push(attrs.join("+"));
    }
    if rdn_strs.is_empty() {
        return None;
    }
    Some(rdn_strs.join(","))
}

/// RFC 4514 short names for the common subject attribute OIDs — the same set
/// `secantus.auth._DN_SHORT_NAMES` maps (an unknown OID keeps its dotted id).
fn dn_short_name(oid: &str) -> &str {
    match oid {
        "2.5.4.3" => "CN",
        "2.5.4.10" => "O",
        "2.5.4.11" => "OU",
        "2.5.4.7" => "L",
        "2.5.4.8" => "ST",
        "2.5.4.6" => "C",
        "2.5.4.9" => "STREET",
        "0.9.2342.19200300.100.1.25" => "DC",
        "0.9.2342.19200300.100.1.1" => "UID",
        "2.5.4.5" => "serialNumber",
        "1.2.840.113549.1.9.1" => "emailAddress",
        other => other,
    }
}

/// RFC 4514 value escaping, mirroring `secantus.auth._escape_dn_value`.
fn escape_dn_value(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::with_capacity(value.len());
    for (i, ch) in chars.iter().enumerate() {
        let special = matches!(ch, ',' | '+' | '"' | '\\' | '<' | '>' | ';' | '=' | '#')
            || (i == 0 && *ch == ' ')
            || (i == chars.len() - 1 && *ch == ' ');
        if special {
            out.push('\\');
        }
        out.push(*ch);
    }
    out
}

/// Build the request document: the kind-0 body with each kind-1 document
/// sequence merged in under its identifier (`server.py::_merge_op_msg_body`).
/// Returns the merged command document and, for the raw-BSON write path, the
/// `insert` documents kept as un-decoded byte slices. For an `insert` whose
/// `documents` arrived as a kind-1 sequence (the common driver shape) that
/// sequence is **not** decoded/merged into the body — the raw slices are returned
/// separately so the handler can store the client's bytes verbatim, skipping the
/// merge-decode → re-encode → storage-decode round-trip. Every other command (and
/// an insert whose docs are inline in the kind-0 body) merges as before with a
/// `None` raw side-channel.
/// The raw (un-decoded) BSON byte slices of an `insert`'s kind-1 `documents`
/// sequence — the raw-BSON write side-channel.
type RawInsertDocs = Vec<Vec<u8>>;

fn merge_op_msg_body(msg: &OpMsg) -> Result<(Document, Option<RawInsertDocs>), WireError> {
    let mut body = secantus_commands::bsondoc::from_bytes(msg.body)
        .map_err(|e| WireError::MalformedBody(e.to_string()))?;
    let is_insert = body.keys().next().map(String::as_str) == Some("insert");
    let mut raw_insert: Option<Vec<Vec<u8>>> = None;
    for seq in &msg.document_sequences {
        if is_insert && seq.identifier == "documents" {
            // Divert un-decoded: the insert handler stores these bytes directly.
            raw_insert = Some(seq.documents.iter().map(|d| d.to_vec()).collect());
            continue;
        }
        let mut docs = Vec::with_capacity(seq.documents.len());
        for d in &seq.documents {
            let parsed = secantus_commands::bsondoc::from_bytes(&d[..])
                .map_err(|e| WireError::MalformedBody(e.to_string()))?;
            docs.push(Bson::Document(parsed));
        }
        body.insert(seq.identifier.to_string(), docs);
    }
    Ok((body, raw_insert))
}

/// `dispatch`, with a panic in a handler answered as an `InternalError`
/// rather than unwinding the connection's thread and dropping the socket with
/// no reply. Every handler is contracted to return a `CommandError` instead,
/// so this is for the one that breaks it.
fn guarded_dispatch(request: &Document, ctx: &mut CommandContext) -> Document {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| dispatch(request, ctx)))
        .unwrap_or_else(|_| {
            doc! {
                "ok": 0.0,
                "errmsg": "internal server error",
                "code": 1,
                "codeName": "InternalError",
            }
        })
}

/// Dispatch one request, returning the reply plus whether the connection should
/// be dropped (a `closeConnection` failpoint fired — the reply is discarded).
fn run_dispatch(
    request: &Document,
    raw_insert_docs: Option<RawInsertDocs>,
    conn_id: i64,
    shared: &Arc<Shared>,
    conn_auth: &Arc<Mutex<ConnectionAuth>>,
    peer_cert_dn: &Option<String>,
) -> (Document, bool, Option<PendingBatch>) {
    let mut ctx = make_context(conn_id, shared, conn_auth, peer_cert_dn);
    ctx.raw_insert_documents = raw_insert_docs;
    if let Ok(db) = request.get_str("$db") {
        ctx.db_name = db.to_string();
    }
    let started = std::time::Instant::now();
    secantus_commands::query_stats::before_operation(request, &ctx);
    secantus_commands::lock_manager::begin_operation();
    // The absl seeds mongod's connection thread draws around this command
    // (RM-721).
    secantus_commands::seed_model::begin(request);
    secantus_commands::spill_into(shared.spill_dir.clone());
    let reply = guarded_dispatch(request, &mut ctx);
    secantus_commands::seed_model::end(request, &reply);
    // A periodic job's period is a server parameter, and a new one changes
    // the wait already under way, as mongod's `PeriodicJob::setPeriod` does.
    if request.keys().next().map(String::as_str) == Some("setParameter") {
        shared.naps.look();
    }
    // The slow-operation log: mongod writes one `Slow query` line for every
    // operation that ran for `slowms` or longer, at any profiling level. It is
    // the only record of WHERE a stall was -- a client sees one slow call and
    // nothing else. Time an awaitData `getMore` spent blocked is not work.
    // A database with a profile filter logs what the filter matches,
    // whatever `slowms` says (mongod 8.2.11).
    let total = started.elapsed();
    let worked = total.saturating_sub(ctx.awaited.get());
    // The query stats store (RM-215): what the query counted, recorded now
    // or held until its cursor closes.
    secantus_commands::query_stats::after_operation(request, &reply, &ctx, worked);
    // A command refused as it parses never ran, and mongod writes no line
    // for it (RM-386, measured 8.2.11).
    let slow = ctx.parsed
        && match ctx.slow_log {
            Some(matched) => matched,
            None => ctx.slow_sampled.get().unwrap_or_else(|| {
                worked.as_millis() >= shared.slow_ops.slow_ms().max(0) as u128
                    && shared.slow_ops.should_log(worked, rand::random::<f64>())
            }),
        };
    if slow {
        // mongod reads the operation's storage statistics for the line
        // under the global lock in IS, when the operation took the global
        // lock at all (RM-299). Its execution ticket is one more of the
        // operation's admissions, and its wait part of the operation's,
        // which the line then prints (`queues.execution`,
        // `storageExecutionMicros`); its `locks` were read before (RM-355).
        if secantus_commands::lock_manager::committing() {
            // A commit's line reads its storage statistics under the
            // barrier and the global lock in IS, on the operation's own
            // locker and its own execution ticket (RM-355, traced on
            // mongod 8.2.11).
            let _admitted =
                secantus_commands::lock_manager::admission_scope(ctx.execution_admission.clone());
            let _in_txn = secantus_commands::lock_manager::nested_in_txn(true);
            secantus_commands::lock_manager::log_lock(&shared.locks);
        } else if secantus_commands::lock_manager::in_transaction_command() {
            // A transaction's statement reads its storage statistics on
            // an operation that holds none of the transaction's locks:
            // mongod 8.2.11 counts no global lock and no admission for it
            // in `serverStatus` or the line, only the check that read makes
            // (RM-355, measured 2026-12-11).
            secantus_commands::lock_manager::note_statement_finished();
        } else if secantus_commands::lock_manager::took_global() {
            let _admitted =
                secantus_commands::lock_manager::admission_scope(ctx.execution_admission.clone());
            secantus_commands::lock_manager::log_lock(&shared.locks);
        }
        let read = secantus_commands::slowop::read_attributes(request, &reply, &ctx);
        let attr = secantus_commands::slowop::attributes(
            request,
            &reply,
            read,
            &ctx.db_name,
            worked,
            total,
        );
        let attr = secantus_commands::slowop::with_interrupt_checks(request, &ctx, attr);
        let entry = LogEntry::new(
            "I",
            "COMMAND",
            secantus_commands::slowop::SLOW_QUERY_ID,
            format!("conn{conn_id}"),
            "Slow query",
        )
        .attr(attr);
        log::info!("{}", entry.render());
        shared.logs.log(entry);
    }
    // `pending_batch` is set by `find` / `getMore` to hand the reply's document
    // batch to the wire as pre-encoded blobs (spliced by `write_op_msg` /
    // `materialize_batch`) instead of an owned `Bson::Array` in the reply.
    (reply, ctx.close_connection, ctx.pending_batch.take())
}

fn make_context(
    conn_id: i64,
    shared: &Arc<Shared>,
    conn_auth: &Arc<Mutex<ConnectionAuth>>,
    peer_cert_dn: &Option<String>,
) -> CommandContext {
    let mut ctx = CommandContext::new(conn_id)
        .with_storage(shared.storage.clone())
        .with_cursors(shared.cursors.clone())
        .with_transactions(shared.transactions.clone())
        .with_locks(shared.locks.clone())
        .with_server_params(shared.server_params.clone())
        .with_step_down(shared.step_down.clone())
        .with_failpoints_opt(shared.failpoints.clone())
        .with_conn_auth(conn_auth.clone())
        .with_conn_killer(shared.conn_killer.clone())
        .with_shutdown_hook(shared.config.shutdown_hook.clone())
        .with_cert_rotator(
            shared
                .tls
                .clone()
                .map(|t| t as Arc<dyn secantus_commands::CertificateRotator>),
        )
        .with_ops(shared.ops.clone())
        .with_logs(shared.logs.clone())
        .with_top_stats(shared.top_stats.clone())
        .with_slow_ops(shared.slow_ops.clone())
        .with_profiler(shared.profiler.clone())
        .with_ftdc(shared.ftdc.clone())
        .with_cluster_params(shared.cluster_params.clone())
        // `next_conn_id` starts at 1 and is bumped per accepted connection, so
        // it is the lifetime total plus one; `conns` holds the live sockets.
        // A refused connection took an id and is not among the created.
        .with_conn_stats({
            let current = shared.conns.lock().map(|c| c.len() as i64).unwrap_or(0);
            let rejected = shared.rejected_conns.load(Ordering::SeqCst);
            secantus_commands::ConnStats {
                current,
                available: shared.max_conns as i64 - current,
                total_created: shared.next_conn_id.load(Ordering::SeqCst) - 1 - rejected,
                rejected,
                awaiting_topology_changes: shared.monitors.awaiting.load(Ordering::Relaxed),
                exhaust_hello: shared.monitors.exhaust_hello.load(Ordering::Relaxed),
                exhaust_is_master: shared.monitors.exhaust_is_master.load(Ordering::Relaxed),
            }
        });
    ctx.server_address = Some((shared.advertised_host.clone(), shared.address.port()));
    ctx.listen_host = Some(shared.address.ip().to_string());
    ctx.replica_set_name = shared.config.replica_set_name.clone();
    ctx.require_auth = shared.config.require_auth;
    ctx.peer_cert_dn = peer_cert_dn.clone();
    ctx
}

/// The database a legacy `OP_QUERY` runs a command on, from its
/// `<database>.$cmd`; `None` for any other namespace.
fn legacy_command_db(ns: &str) -> Option<&str> {
    ns.strip_suffix(".$cmd").filter(|db| !db.contains('.'))
}

/// mongod 8.2 refuses a legacy operation it no longer runs with an OP_REPLY
/// (QueryFailure, cursor 0) and keeps the connection.
fn write_removed_op<S: Write>(
    stream: &mut S,
    req: &Inbound,
    shared: &Arc<Shared>,
    message: &str,
) -> io::Result<()> {
    let refusal = doc! {
        "$err": message,
        "code": secantus_wire::OP_GET_MORE_REMOVED_CODE,
        "ok": 0.0,
    };
    write_op_reply_flags(
        stream,
        req,
        shared,
        &refusal,
        secantus_wire::OP_REPLY_FLAG_QUERY_FAILURE,
    )
}

/// The request a reply answers: its id, and the compressor it arrived under.
/// mongod answers a compressed request compressed, by the same compressor, on
/// every frame it sends for it -- an exhaust stream's too.
#[derive(Debug, Clone, Copy)]
struct Inbound {
    request_id: i32,
    compressor: Option<Compressor>,
    /// The request carried an `OP_MSG` checksum, so the reply does too.
    checksum: bool,
    /// The request was an `OP_QUERY`, answered with an `OP_REPLY`.
    op_query: bool,
    /// The request asked for no reply (`moreToCome`), a refusal included.
    no_reply: bool,
}

/// Write one reply frame, compressed when the request was.
fn send_frame<S: Write>(
    stream: &mut S,
    req: &Inbound,
    shared: &Arc<Shared>,
    frame: &[u8],
) -> io::Result<()> {
    let stamped;
    let frame = if req.checksum {
        stamped = secantus_wire::with_op_msg_checksum(frame);
        stamped.as_slice()
    } else {
        frame
    };
    match req.compressor {
        None => {
            shared.top_stats.count_reply(frame.len(), frame.len());
            stream.write_all(frame)
        }
        Some(compressor) => {
            let wrapped = compress_frame(frame, compressor)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            // mongod counts the message body in and the compressed bytes out,
            // neither header nor the OP_COMPRESSED prefix.
            shared.top_stats.count_compressed(
                compressor.name(),
                frame.len().saturating_sub(HEADER_SIZE),
                wrapped
                    .len()
                    .saturating_sub(HEADER_SIZE + OP_COMPRESSED_PREFIX_LEN),
            );
            shared.top_stats.count_reply(frame.len(), wrapped.len());
            stream.write_all(&wrapped)
        }
    }
}

fn next_reply_id(shared: &Arc<Shared>) -> i32 {
    shared.next_reply_id.fetch_add(1, Ordering::SeqCst) as i32
}

fn write_op_msg<S: Write>(
    stream: &mut S,
    req: &Inbound,
    shared: &Arc<Shared>,
    reply: &Document,
    batch: Option<PendingBatch>,
) -> io::Result<()> {
    let ids = (req.request_id, next_reply_id(shared));
    let frame = reply_frame(ids, reply, batch, 0)?;
    if frame.len() > MAX_REPLY_MESSAGE {
        let refused = oversized_reply(reply, frame.len());
        let ids = (req.request_id, next_reply_id(shared));
        return send_frame(stream, req, shared, &reply_frame(ids, &refused, None, 0)?);
    }
    send_frame(stream, req, shared, &frame)
}

/// The largest message mongod answers with. Past 48,000,000 bytes a driver
/// drops the connection.
const MAX_REPLY_MESSAGE: usize = 33_619_968;

/// What mongod answers in place of a `reply` whose message would be `size`
/// bytes: `top` and an error's text have no bound of their own (measured
/// 8.2.12, 2026-12-30).
fn oversized_reply(reply: &Document, size: usize) -> Document {
    let mut refused = doc! {
        "ok": 0.0,
        "errmsg": format!(
            "Building Message failed. Size {size} exceeds maximum {MAX_REPLY_MESSAGE}"
        ),
        "code": 10334,
        "codeName": "BSONObjectTooLarge",
    };
    for time in ["$clusterTime", "operationTime"] {
        if let Some(v) = reply.get(time) {
            refused.insert(time, v.clone());
        }
    }
    refused
}

/// The reply's frame, its ids `(response_to, request_id)`: when a
/// `PendingBatch` is present the batch blobs are spliced into
/// `cursor.<field>` without decoding (`build_cursor_reply`); otherwise the
/// reply document is serialized as-is.
fn reply_frame(
    (response_to, request_id): (i32, i32),
    reply: &Document,
    batch: Option<PendingBatch>,
    flags: u32,
) -> io::Result<Vec<u8>> {
    let mut body = Vec::with_capacity(256);
    secantus_commands::bsondoc::write(reply, &mut body)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let Some(PendingBatch { batch_field, batch }) = batch else {
        return Ok(build_op_msg_reply(response_to, request_id, &body, flags));
    };
    secantus_wire::build_cursor_reply(response_to, request_id, flags, &body, batch_field, batch)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

/// Write one OP_MSG reply with the given flag bits (e.g. `moreToCome` for an
/// exhaust-stream batch).
fn write_op_msg_flags<S: Write>(
    stream: &mut S,
    req: &Inbound,
    shared: &Arc<Shared>,
    reply: &Document,
    flags: u32,
) -> io::Result<()> {
    let mut body_bytes = Vec::with_capacity(256);
    secantus_commands::bsondoc::write(reply, &mut body_bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let frame = build_op_msg_reply(req.request_id, next_reply_id(shared), &body_bytes, flags);
    send_frame(stream, req, shared, &frame)
}

/// Stream the rest of an exhaust cursor over one socket. Called when a getMore
/// arrives with the OP_MSG `exhaustAllowed` flag set: `first_reply` (the getMore
/// handler's reply) and every subsequent batch are sent with `moreToCome` set,
/// pulling further batches with synthetic getMores, until the cursor drains.
/// The getMore reply that closes the cursor (`id: 0`) is sent as it is, with
/// `moreToCome` clear, and ends the stream: measured on mongod 8.2.11, a short
/// last batch is that final frame, and an empty final frame appears only when
/// the cursor drained on a full batch. `Ok(true)` = stream written (connection
/// survives); `Ok(false)` = a write failed mid-stream (drop the connection).
#[allow(clippy::too_many_arguments)]
fn stream_exhaust_getmore<S: Write>(
    stream: &mut S,
    req: &Inbound,
    shared: &Arc<Shared>,
    request: &Document,
    conn_id: i64,
    conn_auth: &Arc<Mutex<ConnectionAuth>>,
    peer_cert_dn: &Option<String>,
    first_reply: Document,
    first_pending: Option<PendingBatch>,
) -> io::Result<bool> {
    let target_id = match request.get("getMore") {
        Some(b) => b.clone(),
        None => return Ok(true),
    };
    let coll = request.get_str("collection").unwrap_or("").to_string();
    let db = request.get_str("$db").unwrap_or("admin").to_string();

    // `pending` batches splice onto the wire undecoded (`reply_frame`),
    // exactly like the non-exhaust reply path. The first frame answers the
    // client's getMore; each later one answers the frame before it -- its
    // `responseTo` is the previous frame's `requestID`, as mongod 8.2.11 sends.
    let mut response_to = req.request_id;
    let mut send = |stream: &mut S,
                    doc: &Document,
                    pending: Option<PendingBatch>,
                    more: bool|
     -> io::Result<bool> {
        let flags = if more { OP_MSG_FLAG_MORE_TO_COME } else { 0 };
        let reply_id = next_reply_id(shared);
        let frame = reply_frame((response_to, reply_id), doc, pending, flags)?;
        response_to = reply_id;
        match send_frame(stream, req, shared, &frame) {
            Ok(()) => Ok(true),
            Err(_) => Ok(false),
        }
    };

    let mut doc = first_reply;
    let mut pending = first_pending;
    loop {
        let (drained, batch_empty) = match doc.get("cursor") {
            Some(Bson::Document(c)) => {
                let empty = match &pending {
                    Some(p) => p.batch.is_empty(),
                    // Materialized fallback (a handler that didn't splice).
                    None => c
                        .get_array("nextBatch")
                        .or_else(|_| c.get_array("firstBatch"))
                        .map(|a| a.is_empty())
                        .unwrap_or(true),
                };
                (c.get_i64("id").unwrap_or(0) == 0, empty)
            }
            // An error reply (ok: 0) mid-stream — deliver it without moreToCome.
            _ => return send(stream, &doc, None, false),
        };
        if drained {
            // The reply that closes the cursor ends the stream, batch and all:
            // mongod 8.2.11 sends a short last batch with id 0 and no
            // `moreToCome`, and only a cursor that drained on a full batch
            // ends with an empty frame -- which is the getMore reply itself.
            return send(stream, &doc, pending.take(), false);
        }
        if batch_empty {
            // A live cursor that yielded nothing (tailable/awaitData wait expired):
            // deliver this empty batch without moreToCome and stop streaming so we
            // don't spin. Normal cursors never reach here (empty drains id to 0).
            return send(stream, &doc, pending.take(), false);
        }
        if !send(stream, &doc, pending.take(), true)? {
            return Ok(false);
        }
        let mut getmore = doc! {"getMore": target_id.clone(), "collection": &coll, "$db": &db};
        if let Some(bs) = request.get("batchSize") {
            getmore.insert("batchSize", bs.clone());
        }
        if let Some(mt) = request.get("maxTimeMS") {
            getmore.insert("maxTimeMS", mt.clone());
        }
        // The stream continues the client's getMore, in its session and
        // transaction: a cursor is read on only by the session that opened it.
        for field in ["lsid", "txnNumber", "autocommit"] {
            if let Some(v) = request.get(field) {
                getmore.insert(field, v.clone());
            }
        }
        let (reply, close, p) =
            run_dispatch(&getmore, None, conn_id, shared, conn_auth, peer_cert_dn);
        if close {
            // `closeConnection` failpoint mid-stream: drop, as on the first frame.
            return Ok(false);
        }
        doc = reply;
        pending = p;
    }
}

/// True if `request` is a `hello` / `isMaster` / `ismaster` handshake command.
fn is_hello_command(request: &Document) -> bool {
    matches!(
        request.keys().next().map(String::as_str),
        Some("hello") | Some("isMaster") | Some("ismaster")
    )
}

/// True if `reply.ok` is truthy (1.0 / nonzero int).
fn reply_ok(reply: &Document) -> bool {
    matches!(reply.get("ok"), Some(Bson::Double(d)) if *d != 0.0)
        || matches!(reply.get("ok"), Some(Bson::Int32(n)) if *n != 0)
        || matches!(reply.get("ok"), Some(Bson::Int64(n)) if *n != 0)
}

/// The connections that monitor this server, for `serverStatus.connections`.
#[derive(Default)]
struct Monitors {
    awaiting: AtomicI64,
    exhaust_hello: AtomicI64,
    exhaust_is_master: AtomicI64,
}

/// One more in a count until dropped.
struct Counted<'a>(&'a AtomicI64);

impl<'a> Counted<'a> {
    fn one(count: &'a AtomicI64) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Counted(count)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Stream awaitable (streaming-SDAM) `hello` replies over an exhaust monitor
/// connection. Once a driver sees `topologyVersion` it switches its monitor to
/// the streaming protocol: it sends `hello` with `maxAwaitTimeMS` and the
/// `exhaustAllowed` flag and keeps the connection open expecting a *continuous*
/// stream of `moreToCome` replies (mongod holds each until the topology changes
/// or `maxAwaitTimeMS` elapses). If the server answers with a single
/// `moreToCome`-clear reply, the driver's monitor still treats the connection as
/// a live stream and, when the socket later closes, raises "Server ended
/// moreToCome unexpectedly" and clears the pool. Our topology changes only on a
/// `replSetStepDown`, so we re-emit the same hello state every `maxAwaitTimeMS`
/// with `moreToCome` set AND immediately whenever that happens;
/// the wait polls `shared.stop` so shutdown is prompt, and on shutdown we send a
/// final `moreToCome`-clear reply (a clean end the driver accepts silently).
/// Mirrors `server.py::_stream_awaitable_hello`. `Ok(true)` = ended cleanly,
/// `Ok(false)` = a write failed (drop the connection).
/// Hold an awaitable `hello` until the topology changes or `maxAwaitTimeMS`
/// expires. Returns true when the topology MOVED, so the caller rebuilds the
/// reply rather than sending the pre-wait one.
///
/// The non-streaming half of the SDAM awaitable-hello protocol: one request,
/// one reply, but the reply is DELAYED. `shared.stop` is polled so shutdown
/// stays prompt, and the socket is left alone -- unlike the streaming case there
/// is no `moreToCome` sequence to police, and the client is simply waiting.
fn await_hello_reply(shared: &Arc<Shared>, request: &Document, counter_at_entry: i64) -> bool {
    let _awaiting = Counted::one(&shared.monitors.awaiting);
    let max_await_ms = secantus_commands::handshake::max_await_time_ms(request)
        .unwrap_or(0)
        .clamp(0, 60_000) as u64;
    let deadline = Instant::now() + Duration::from_millis(max_await_ms);
    while Instant::now() < deadline {
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        if shared.step_down.topology_counter() != counter_at_entry {
            return true;
        }
        std::thread::sleep(
            Duration::from_millis(20).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn stream_awaitable_hello<S: Read + Write>(
    stream: &mut S,
    req: &Inbound,
    shared: &Arc<Shared>,
    request: &Document,
    conn_id: i64,
    conn_auth: &Arc<Mutex<ConnectionAuth>>,
    peer_cert_dn: &Option<String>,
    first_reply: Document,
) -> io::Result<bool> {
    let max_await_ms = secantus_commands::handshake::max_await_time_ms(request)
        .unwrap_or(10_000)
        .max(0) as u64;

    let streams = if request.contains_key("hello") {
        &shared.monitors.exhaust_hello
    } else {
        &shared.monitors.exhaust_is_master
    };
    // The topology counter as of the reply we are about to send; the wait below
    // ends early when it moves.
    let mut topology_counter_at_send = shared.step_down.topology_counter();
    // A client that names the CURRENT topology gets nothing until the wait
    // ends -- the first frame too. Only an out-of-date client (another process,
    // an older counter) is answered at once. We used to send the first frame
    // immediately regardless, one extra reply per stream: the Go driver's
    // `TestSDAMProse/heartbeats_processed_more_frequently` counted 12 monitor
    // messages in 2s against a ceiling of 10, and mongod held that frame for
    // the full 500ms (measured 8.2.11, 2026-09-30).
    // Counted from the first reply of the stream it sends.
    let mut _streaming = None;
    if !secantus_commands::handshake::awaitable_topology_is_current(
        request,
        topology_counter_at_send,
    ) {
        if write_op_msg_flags(stream, req, shared, &first_reply, OP_MSG_FLAG_MORE_TO_COME).is_err()
        {
            return Ok(false);
        }
        _streaming = Some(Counted::one(streams));
    }
    let _awaiting = Counted::one(&shared.monitors.awaiting);
    loop {
        // Hold up to maxAwaitTimeMS, or until the topology moves. Each iteration
        // probes the socket (its read timeout is `READ_POLL`): a 0-byte read is
        // EOF — the client closed it or a kill shut it down — and any bytes mid-
        // stream are an unexpected client message; either way we drop the stream.
        // `shared.stop` is checked too so the monitor thread is reaped promptly
        // on shutdown, ending the stream with a clean `moreToCome`-clear reply.
        let deadline = Instant::now() + Duration::from_millis(max_await_ms);
        loop {
            if shared.stop.load(Ordering::SeqCst) {
                let _ = write_op_msg_flags(stream, req, shared, &first_reply, 0);
                return Ok(true);
            }
            if Instant::now() >= deadline {
                break;
            }
            // A TOPOLOGY CHANGE ends the wait early. That is the whole point of
            // the streaming protocol -- mongod pushes the new state the instant
            // it changes rather than making the client wait out the budget.
            //
            // Without it a `replSetStepDown` was invisible to the driver until
            // its next heartbeat, so the driver still believed this node was
            // primary when the refused write arrived; the 10107's NEWER
            // topologyVersion then marked the server UNKNOWN and a read issued
            // straight after failed server selection. Against mongod the same
            // read succeeded instantly, because the driver had already been
            // told (measured 3 of 3, 2026-09-29).
            if shared.step_down.topology_counter() != topology_counter_at_send {
                break;
            }
            let mut probe = [0u8; 1];
            match stream.read(&mut probe) {
                // `stop` ends the read side: the clean end, above.
                Ok(0) if shared.stop.load(Ordering::SeqCst) => {}
                Ok(0) => return Ok(false), // EOF: client closed / killed
                Ok(_) => return Ok(false), // unexpected data mid-stream: drop
                Err(ref e) if is_read_poll(e) => {}
                Err(_) => return Ok(false), // socket error: drop
            }
        }
        // Streaming `hello` never sets `pending_batch` (no cursor), so ignore it.
        let (reply, close, _pending) =
            run_dispatch(request, None, conn_id, shared, conn_auth, peer_cert_dn);
        if close {
            // `closeConnection` failpoint on a streamed heartbeat: the monitor
            // must see the socket drop (SDAM "Failing heartbeat" tests).
            return Ok(false);
        }
        topology_counter_at_send = shared.step_down.topology_counter();
        if write_op_msg_flags(stream, req, shared, &reply, OP_MSG_FLAG_MORE_TO_COME).is_err() {
            return Ok(false);
        }
        _streaming.get_or_insert_with(|| Counted::one(streams));
    }
}

fn write_op_reply<S: Write>(
    stream: &mut S,
    req: &Inbound,
    shared: &Arc<Shared>,
    reply: &Document,
) -> io::Result<()> {
    write_op_reply_flags(
        stream,
        req,
        shared,
        reply,
        secantus_wire::OP_REPLY_FLAG_AWAIT_CAPABLE,
    )
}

/// Write one OP_REPLY holding `reply`, with the given response flags.
fn write_op_reply_flags<S: Write>(
    stream: &mut S,
    req: &Inbound,
    shared: &Arc<Shared>,
    reply: &Document,
    response_flags: u32,
) -> io::Result<()> {
    let mut body_bytes = Vec::with_capacity(256);
    secantus_commands::bsondoc::write(reply, &mut body_bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let frame = build_op_reply(
        req.request_id,
        next_reply_id(shared),
        &[&body_bytes],
        0,
        0,
        response_flags,
    );
    send_frame(stream, req, shared, &frame)
}

/// Refuse a request whose BSON cannot be read, keeping the connection: a
/// document that is malformed or nested past mongod's limit as mongod does,
/// anything else with `{ok:0, code:2 BadValue}` (`server.py`'s `MalformedBodyError` path). The errmsg
/// carries "invalid BSON" to match what `tests/test_wire_malformed.py` asserts.
fn send_bad_value<S: Write>(
    stream: &mut S,
    req: &Inbound,
    shared: &Arc<Shared>,
    err: &WireError,
) -> io::Result<()> {
    // mongod says nothing to a request that asked for no reply; an answer
    // would be read as the next request's.
    if req.no_reply {
        return Ok(());
    }
    let (code, name, message) = match err {
        WireError::TooDeep(deep) => {
            let id = printed_id(deep.id.as_deref());
            (15, "Overflow", deep.message(id.as_deref()))
        }
        WireError::Malformed(fault) => {
            let id = printed_id(fault.id.as_deref());
            let (code, name) = fault.code();
            (code, name, fault.message(id.as_deref()))
        }
        _ => (2, "BadValue", format!("invalid BSON in body: {err}")),
    };
    // An `OP_QUERY` is answered in kind, whatever is wrong with it.
    if req.op_query {
        let refused = doc! {
            "ok": 0.0,
            "errmsg": format!("Client Error: bad object in message: {message}"),
            "code": 22,
            "codeName": "InvalidBSON",
        };
        return write_op_reply(stream, req, shared, &refused);
    }
    let refused = doc! {
        "ok": 0.0,
        "errmsg": message,
        "code": code,
        "codeName": name,
    };
    write_op_msg(stream, req, shared, &refused, None)
}

/// The `_id` of a document mongod refuses to read, printed as it prints a
/// value (a UUID by name). `only`: a document of that one field.
fn printed_id(only: Option<&[u8]>) -> Option<String> {
    let id = only
        .and_then(|one| secantus_commands::bsondoc::from_bytes(one).ok())
        .and_then(|d| d.get("_id").cloned())
        .map(|id| match &id {
            Bson::Binary(b) if b.subtype == bson::spec::BinarySubtype::Uuid => match b.to_uuid() {
                Ok(uuid) => format!("UUID(\"{uuid}\")"),
                Err(_) => secantus_commands::bson_value_repr(&id),
            },
            _ => secantus_commands::bson_value_repr(&id),
        });
    // mongod escapes the value it prints.
    id.map(|id| id.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Whether a failed read on a connection socket is only the poll ending
/// rather than the connection failing: the read timeout (`READ_POLL`) lapsing,
/// or `Interrupted`. A stop and continue of the server (SIGSTOP/SIGCONT, a
/// container pause, a debugger attach) fails a read that has a timeout with
/// EINTR on Linux whatever the signal handlers (signal(7)), and the
/// connection must go on, as mongod's does (RM-836; found by RM-372's
/// ingress limiter test, which stops the server).
fn is_read_poll(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

enum ReadOutcome {
    Filled,
    Closed,
}

/// Fill `buf` from `stream`, tolerating the read-timeout (re-checking the stop
/// flag between waits) and treating EOF as `Closed`.
///
/// `deadline` arms the message-read timeout (`ServerConfig::message_read_timeout`):
/// it stays `None` while no byte has arrived (an idle wait is never bounded), is
/// set to `now + timeout` on the first byte read, and is honoured on every
/// subsequent poll. Passing the same `deadline` to the header read and then the
/// body read makes the whole message subject to one timeout measured from its
/// first byte. A lapsed deadline returns `Closed` (the connection is dropped),
/// matching how EOF and the stop flag are handled.
fn read_full<S: Read>(
    stream: &mut S,
    buf: &mut [u8],
    shared: &Arc<Shared>,
    deadline: &mut Option<Instant>,
) -> io::Result<ReadOutcome> {
    let timeout = shared.config.message_read_timeout;
    let mut filled = 0;
    while filled < buf.len() {
        if shared.stop.load(Ordering::SeqCst) {
            return Ok(ReadOutcome::Closed);
        }
        // An armed deadline bounds an in-progress message even while the read is
        // blocked with no further progress (a client that sends a partial frame
        // then stalls). Checked before each poll so a stalled body — whose
        // deadline was armed during the header read — is reaped too.
        if let Some(dl) = *deadline {
            if Instant::now() >= dl {
                return Ok(ReadOutcome::Closed);
            }
        }
        match stream.read(&mut buf[filled..]) {
            Ok(0) => return Ok(ReadOutcome::Closed), // EOF
            Ok(n) => {
                filled += n;
                // First byte of this message: arm the completion deadline.
                if deadline.is_none() {
                    if let Some(t) = timeout {
                        *deadline = Some(Instant::now() + t);
                    }
                }
            }
            Err(ref e) if is_read_poll(e) => {
                // Read timeout: loop to re-check the stop flag and deadline. (If
                // we got a partial read before timing out, `filled` is preserved.)
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(ReadOutcome::Filled)
}

#[cfg(test)]
mod read_poll_tests {
    use super::is_read_poll;
    use std::io::{Error, ErrorKind};

    /// RM-836: EINTR from a read with a timeout, after a SIGSTOP/SIGCONT,
    /// is a poll ending and not a failed connection.
    #[test]
    fn an_interrupted_read_is_a_poll_not_a_failure() {
        for kind in [
            ErrorKind::WouldBlock,
            ErrorKind::TimedOut,
            ErrorKind::Interrupted,
        ] {
            assert!(is_read_poll(&Error::from(kind)), "{kind:?}");
        }
        for kind in [
            ErrorKind::ConnectionReset,
            ErrorKind::BrokenPipe,
            ErrorKind::UnexpectedEof,
            ErrorKind::InvalidData,
        ] {
            assert!(!is_read_poll(&Error::from(kind)), "{kind:?}");
        }
    }
}

/// Empty `<dbpath>/_tmp` as mongod 8.2 does at startup
/// (`clearTempFilesExceptForResumableBuilds`, log line 5071100): everything
/// in it goes except the spill engine's `spilldb` if it is open by then
/// (`keep_spilldb`). This server keeps no resumable index builds, so nothing
/// else is kept.
fn clear_temp_directory(dbpath: &std::path::Path, keep_spilldb: bool) -> io::Result<()> {
    let tmp = dbpath.join("_tmp");
    let entries = match std::fs::read_dir(&tmp) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        if keep_spilldb && entry.file_name() == "spilldb" {
            continue;
        }
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(&path)?;
        } else {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod clear_temp_directory_tests {
    use super::*;

    #[test]
    fn keeps_spilldb_and_removes_the_rest() {
        let dir = std::env::temp_dir().join(format!("secantus-rm305-{}", std::process::id()));
        let tmp = dir.join("_tmp");
        std::fs::create_dir_all(tmp.join("spilldb")).unwrap();
        std::fs::create_dir_all(tmp.join("leftover-sorter")).unwrap();
        std::fs::write(tmp.join("extsort-index.1"), b"x").unwrap();
        let left = || -> Vec<_> {
            std::fs::read_dir(&tmp)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect()
        };
        clear_temp_directory(&dir, true).unwrap();
        assert_eq!(left(), vec![std::ffi::OsString::from("spilldb")]);
        // One that is not open is a killed server's.
        clear_temp_directory(&dir, false).unwrap();
        assert!(left().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
        // A store with no `_tmp` is left as it is.
        clear_temp_directory(&dir, true).unwrap();
    }
}
