//! [`PgServer`]: the one-line embedding API, the PostgreSQL counterpart of
//! `secantus_mdb::Server`.
//!
//! It is the assembly a caller of [`bind`] would otherwise write by hand --
//! create the store's directory, [`open_storage_on`], a
//! [`DatabaseRegistry`], [`bind`] -- plus a temporary store that is removed
//! once the server has stopped and the store is closed.

use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::server::{bind_with, open_storage_with, RunningPgServer, ServerOptions, StoreOptions};
use crate::{DatabaseRegistry, TlsConfig};

/// The WiredTiger cache cap for an embedded server. Smaller than the daemon's
/// 4G because a test suite starts many of these; WiredTiger fills it lazily
/// either way.
pub const DEFAULT_CACHE_SIZE: &str = "256M";

/// The database and user a client connects as by default, as on a fresh
/// PostgreSQL cluster.
pub const DEFAULT_DATABASE: &str = "postgres";

/// Why a server could not start.
#[derive(Debug)]
pub enum Error {
    /// Creating the storage directory, or binding the socket, failed.
    Io(std::io::Error),
    /// WiredTiger refused to open the store.
    Storage(String),
    /// The builder was given an inconsistent configuration.
    Config(String),
    /// [`PgServer::close`]: the store did not close cleanly.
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

/// A running SecantusDB PostgreSQL server. Dropping it stops the server,
/// closes the store (WiredTiger's close-checkpoint) and, for a temporary
/// store, removes the store.
///
/// Safe to start and drop inside a `#[tokio::test]`, either flavour: the
/// server runs on a runtime of its own.
pub struct PgServer {
    running: Option<RunningPgServer>,
    address: SocketAddr,
    storage_path: PathBuf,
    temporary: bool,
}

impl PgServer {
    /// Start a server on `127.0.0.1` with an OS-assigned port and a temporary
    /// store that is removed when the server is dropped.
    pub fn start() -> Result<PgServer, Error> {
        PgServer::builder().start()
    }

    /// A builder for a server with a persistent store, a fixed port, extra
    /// databases or a different cache size.
    pub fn builder() -> PgBuilder {
        PgBuilder::default()
    }

    /// The bound address.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// The bound port.
    pub fn port(&self) -> u16 {
        self.address.port()
    }

    /// A libpq key/value connection string (`host=... port=... dbname=postgres
    /// user=postgres`), the form `tokio_postgres::connect` and psycopg take.
    pub fn dsn(&self) -> String {
        format!(
            "host={} port={} dbname={DEFAULT_DATABASE} user={DEFAULT_DATABASE}",
            self.address.ip(),
            self.address.port()
        )
    }

    /// The same connection as a URL (`postgresql://postgres@host:port/postgres`),
    /// for clients that take only the URL form (sqlx, JDBC-style tooling).
    pub fn url(&self) -> String {
        format!(
            "postgresql://{DEFAULT_DATABASE}@{}/{DEFAULT_DATABASE}",
            self.address
        )
    }

    /// The store's directory.
    pub fn storage_path(&self) -> &Path {
        &self.storage_path
    }

    /// Read the login files again: the TLS certificate and key, the CA
    /// file and revocation list, the `pg_hba.conf` and the user name map. A
    /// connection made from here on gets what they hold now. On an error
    /// the server keeps what it had. Nothing to do, and no error, for a
    /// server started with none of them.
    pub fn reload(&self) -> std::io::Result<()> {
        match &self.running {
            Some(running) => running.reloader().reload(),
            None => Ok(()),
        }
    }

    /// Stop the server: close the listener, drain the connections, and close
    /// the store (WiredTiger's final checkpoint). Called by `Drop`; calling it
    /// first makes the moment explicit. Idempotent.
    pub fn stop(&mut self) {
        // What failed is on stderr already.
        let _ = self.stop_store();
    }

    /// [`PgServer::stop`], and whether the store closed cleanly. After `Ok`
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
        running.stop();
        let closed = running.store_closed();
        let result = running.close().map_err(Error::Close);
        self.remove_temporary(closed);
        result
    }

    /// Remove a temporary store once it is `closed`.
    fn remove_temporary(&self, closed: bool) {
        if !self.temporary {
            return;
        }
        if !closed {
            // The drain gave up with the store still open (already reported
            // by `stop`). Removing files from under an open WiredTiger is how
            // a WT_PANIC happens, so leave the directory and say so.
            eprintln!(
                "secantus-pg: not removing {} -- the store is still open",
                self.storage_path.display()
            );
            return;
        }
        if let Err(e) = std::fs::remove_dir_all(&self.storage_path) {
            eprintln!(
                "secantus-pg: could not remove {}: {e}",
                self.storage_path.display()
            );
        }
    }
}

impl Drop for PgServer {
    fn drop(&mut self) {
        self.stop();
    }
}

impl fmt::Debug for PgServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PgServer")
            .field("address", &self.address)
            .field("storage_path", &self.storage_path)
            .field("temporary", &self.temporary)
            .field("running", &self.running.is_some())
            .finish()
    }
}

/// Configures a [`PgServer`]. Every setting has the default
/// [`PgServer::start`] uses.
#[derive(Debug, Clone)]
pub struct PgBuilder {
    storage_path: Option<PathBuf>,
    host: String,
    port: u16,
    databases: Vec<String>,
    cache_size: String,
    transaction_memory: Option<u64>,
    tls: Option<TlsConfig>,
    trust_unknown_users: bool,
    hba_file: Option<PathBuf>,
    ident_file: Option<PathBuf>,
    files: Option<secantus_storage::Files>,
    preallocate_log: bool,
    #[cfg(unix)]
    unix_listener: Option<Arc<std::os::unix::net::UnixListener>>,
}

impl Default for PgBuilder {
    fn default() -> Self {
        PgBuilder {
            storage_path: None,
            host: "127.0.0.1".to_string(),
            port: 0,
            databases: Vec::new(),
            cache_size: DEFAULT_CACHE_SIZE.to_string(),
            transaction_memory: None,
            tls: None,
            trust_unknown_users: false,
            hba_file: None,
            ident_file: None,
            files: None,
            preallocate_log: true,
            #[cfg(unix)]
            unix_listener: None,
        }
    }
}

impl PgBuilder {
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

    /// Extra databases a client may connect to without a `CREATE DATABASE`
    /// first. `postgres` and `template1` always exist.
    pub fn databases<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.databases = names.into_iter().map(Into::into).collect();
        self
    }

    /// The WiredTiger cache cap, in WiredTiger's syntax (`"256M"`, `"1G"`).
    pub fn cache_size(mut self, size: impl Into<String>) -> Self {
        self.cache_size = size.into();
        self
    }

    /// The memory one transaction may take, in bytes: about 2 KB a row and
    /// four times its data. The cache grows for one that needs it to and is
    /// given back when it ends. Without this, a transaction is refused when it
    /// has filled 3/8 of `cache_size`.
    pub fn transaction_memory(mut self, bytes: u64) -> Self {
        self.transaction_memory = Some(bytes);
        self
    }

    /// Offer TLS with this PEM certificate chain and private key. A client
    /// that asks for TLS gets it; one that does not is still served in the
    /// clear. Without this the server answers a TLS request with "not
    /// supported", as PostgreSQL does with `ssl = off`.
    pub fn tls(mut self, cert_file: impl Into<PathBuf>, key_file: impl Into<PathBuf>) -> Self {
        self.tls = Some(TlsConfig::new(cert_file, key_file));
        self
    }

    /// [`PgBuilder::tls`] with everything a [`TlsConfig`] can say: a CA for
    /// client certificates, whether one is required, and whether a
    /// connection that is not TLS is refused.
    pub fn tls_config(mut self, tls: TlsConfig) -> Self {
        self.tls = Some(tls);
        self
    }

    /// Trust a user there is no role for: it connects without a password,
    /// as a role with no password does. By default such a user is asked for
    /// one, as PostgreSQL asks, and none it gives is right; connect as
    /// `postgres` (a role with no password, so it needs none), create the
    /// role first, or set this.
    pub fn trust_unknown_users(mut self, trust: bool) -> Self {
        self.trust_unknown_users = trust;
        self
    }

    /// Refuse a user there is no role for: the default since 0.1.0-beta.17,
    /// so `refuse_unknown_users(true)` changes nothing and `(false)` is
    /// [`PgBuilder::trust_unknown_users`].
    #[deprecated(note = "unknown users are refused by default; use trust_unknown_users")]
    pub fn refuse_unknown_users(mut self, refuse: bool) -> Self {
        self.trust_unknown_users = !refuse;
        self
    }

    /// Decide every login by the `pg_hba.conf` at `path`, as PostgreSQL
    /// does: the first line that matches a connection says how it must
    /// prove who it is, and a connection no line matches is refused. In
    /// place of [`PgBuilder::trust_unknown_users`] and of a [`TlsConfig`]'s
    /// `require_tls`, `client_cert`, `client_name` and `user_map`.
    pub fn hba_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.hba_file = Some(path.into());
        self
    }

    /// The `pg_ident.conf` for a `map=` in the `pg_hba.conf`.
    pub fn ident_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.ident_file = Some(path.into());
        self
    }

    /// Keep the engine's files here rather than in the store's directory
    /// ([`secantus_storage::StorageOptions::files`]).
    pub fn files(mut self, files: secantus_storage::Files) -> Self {
        self.files = Some(files);
        self
    }

    /// Whether each log file is written full of zeros before it is used,
    /// which makes a durable commit cheaper and every open some tens of
    /// milliseconds dearer. Default on. Turn it off for a store opened and
    /// closed often; commits are as durable either way. See
    /// [`crate::StoreOptions::preallocate_log`].
    pub fn preallocate_log(mut self, on: bool) -> Self {
        self.preallocate_log = on;
        self
    }

    /// Serve the connections that reach `listener`, a Unix socket the caller
    /// has bound, instead of a TCP port. The host and port are then only
    /// what [`PgServer::address`] answers, and nothing is bound there. The
    /// server never removes the socket's file, and a client that connected
    /// before the start waits in the socket's backlog and is served. See
    /// [`ServerOptions::unix_listener`].
    #[cfg(unix)]
    pub fn unix_listener(
        mut self,
        listener: impl Into<Arc<std::os::unix::net::UnixListener>>,
    ) -> Self {
        self.unix_listener = Some(listener.into());
        self
    }

    /// Open the store and start serving.
    pub fn start(self) -> Result<PgServer, Error> {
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
            // Nothing holds the store open on the error path: a failed bind
            // dropped the storage, which closed it.
            let _ = std::fs::remove_dir_all(&storage_path);
        }
        started
    }

    fn start_in(&self, storage_path: &Path, temporary: bool) -> Result<PgServer, Error> {
        let home = storage_path
            .to_str()
            .ok_or_else(|| Error::Config(format!("{} is not UTF-8", storage_path.display())))?;
        let mut options = StoreOptions::default()
            .cache_size(&self.cache_size)
            .transaction_memory(self.transaction_memory)
            .preallocate_log(self.preallocate_log);
        options.files.clone_from(&self.files);
        let storage =
            open_storage_with(home, &options).map_err(|e| Error::Storage(format!("{e:?}")))?;
        let databases = Arc::new(DatabaseRegistry::new(
            DEFAULT_DATABASE,
            self.databases.clone(),
        ));
        let addr = format!("{}:{}", self.host, self.port);
        let options = ServerOptions::default()
            .tls(self.tls.clone())
            .trust_unknown_users(self.trust_unknown_users);
        let options = match &self.hba_file {
            Some(path) => options.hba_file(path),
            None => options,
        };
        let options = match &self.ident_file {
            Some(path) => options.ident_file(path),
            None => options,
        };
        #[cfg(unix)]
        let options = match &self.unix_listener {
            Some(listener) => options.unix_listener(listener.clone()),
            None => options,
        };
        let running =
            bind_with(&addr, storage, databases, &options).map_err(|e| match e.kind() {
                // A certificate or key that could not be used, not a socket.
                std::io::ErrorKind::InvalidData | std::io::ErrorKind::InvalidInput => {
                    Error::Config(e.to_string())
                }
                _ => Error::Io(e),
            })?;
        Ok(PgServer {
            address: running.address(),
            running: Some(running),
            storage_path: storage_path.to_path_buf(),
            temporary,
        })
    }
}

/// A new, empty directory under the system temp dir, unique to this process
/// and call.
pub(crate) fn temporary_dir() -> std::io::Result<PathBuf> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    loop {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("secantus-pg-{}-{nanos}-{n}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}
