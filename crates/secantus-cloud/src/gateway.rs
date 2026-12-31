//! The running gateway: its listeners, and what every connection shares.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use secantus_auth::StoredCredentials;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::auth::Decoys;
use crate::catalogue::{Catalogue, DbId, Engine, Record};
use crate::config::Config;
use crate::manager::Manager;
use crate::net::{name_database, Tls};
use crate::pg::Cancels;
use crate::volumes::Volumes;
use crate::{api, mongo, pg};

/// How long a client has to finish a TLS handshake or a PostgreSQL login:
/// PostgreSQL's `authentication_timeout`.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(60);

/// How often the gateway looks whether another has taken its store.
const CLAIM_EVERY: Duration = Duration::from_secs(5);
/// After the store failed to say what it has.
const RECOVER_AGAIN: Duration = Duration::from_secs(5);

pub struct Shared {
    pub config: Arc<Config>,
    pub manager: Arc<Manager>,
    pub tls: Option<Tls>,
    pub cancels: Cancels,
    /// Turns true once, when the gateway begins to shut down.
    pub stopping: watch::Receiver<bool>,
    pub addresses: Addresses,
    decoys: Decoys,
    /// A record as good as any, read in place of one that does not exist.
    sample: Vec<u8>,
    next_connection: AtomicI64,
}

/// Where the gateway listens.
#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct Addresses {
    pub mongodb: SocketAddr,
    pub postgresql: SocketAddr,
    pub api: SocketAddr,
}

/// What a login is checked against.
pub struct Found {
    /// `None`: there is no such database, or no such user of it, and the
    /// login is to fail however good its proof.
    pub database: Option<DbId>,
    pub user: String,
    pub credentials: StoredCredentials,
    /// Whether the client named a database at all, by any of the ways.
    pub named: bool,
}

pub async fn in_time<T>(what: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    tokio::time::timeout(LOGIN_TIMEOUT, what)
        .await
        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
}

impl Shared {
    /// The database a client names and the credentials to check it with. One
    /// that does not exist takes the same path and the same time.
    pub async fn look_up(
        &self,
        engine: Engine,
        server_name: Option<&str>,
        user: &str,
        option: Option<&str>,
    ) -> Found {
        let named = name_database(server_name, self.config.domain.as_deref(), user, option);
        let known = match &named.database {
            None => None,
            Some(id) => self.manager.record(id).await.unwrap_or_else(|e| {
                self.manager.trouble(id, e);
                None
            }),
        };
        let record = known.or_else(|| {
            let sample: Result<Record, _> = serde_json::from_slice(&self.sample);
            sample.ok().map(|r| Record {
                deleting: true,
                ..r
            })
        });
        let real = record
            .filter(|r| !r.deleting && r.engine == engine && r.user == named.user)
            .and_then(|r| match r.verifier.credentials() {
                Ok(credentials) => Some((r.id, credentials)),
                Err(e) => {
                    self.manager.trouble(&r.id, format!("its verifier: {e}"));
                    None
                }
            });
        let (id, credentials) = real.unzip();
        let key = match &named.database {
            Some(id) => format!("{}.{id}", named.user),
            None => named.user.clone(),
        };
        let (credentials, _) = self.decoys.or_real(&key, credentials);
        Found {
            named: named.database.is_some(),
            database: id,
            user: named.user,
            credentials,
        }
    }
}

pub struct Gateway {
    shared: Arc<Shared>,
    stop: watch::Sender<bool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// This run's claim to the store.
    claim: String,
}

fn named(what: &str, at: impl std::fmt::Display, e: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("{what} {at}: {e}"))
}

impl Gateway {
    pub async fn start(config: Config) -> io::Result<Gateway> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        #[cfg(target_os = "linux")]
        crate::process::adopt_orphans()?;
        for dir in [&config.data_dir, &config.runtime_dir, &config.cache_dir] {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|e| named("the directory", dir.display(), e))?;
        }
        // A Unix socket's address has room for 107 bytes.
        let longest = config.runtime_dir.join("m18446744073709551615/s.sock");
        if longest.as_os_str().len() > 107 {
            return Err(named(
                "the directory",
                config.runtime_dir.display(),
                "its path is too long to hold the workers' sockets; --runtime-dir names another",
            ));
        }
        // The workers' sockets take anybody who can reach them for the
        // database's owner.
        std::fs::set_permissions(&config.runtime_dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| named("the directory", config.runtime_dir.display(), e))?;
        let path = config.data_dir.join("catalogue.redb");
        let catalogue =
            Catalogue::open(&path).map_err(|e| named("the catalogue", path.display(), e))?;
        // The catalogue is locked, so no other gateway runs here: what is in
        // the directory was left by one that was killed. So may its workers be.
        #[cfg(target_os = "linux")]
        {
            // One that was only just being started is still this program.
            let own = std::env::current_exe()?;
            let programs = [&*config.mongodb_worker, &*config.postgresql_worker, &*own];
            let ended = crate::process::end_those_left(&config.runtime_dir, &programs)
                .map_err(|e| named("the workers in", config.runtime_dir.display(), e))?;
            if ended > 0 {
                log::info!("{ended} workers of the gateway before this one ended");
            }
        }
        clear(&config.runtime_dir)
            .map_err(|e| named("the directory", config.runtime_dir.display(), e))?;
        let volumes = Volumes::open(&config.store).map_err(io::Error::other)?;
        volumes
            .check()
            .await
            .map_err(|e| named("the store", &config.store, e))?;
        // First whether this one can serve it at all: whoever does stops once
        // it is claimed.
        let volumes = volumes
            .ready(config.log.clone())
            .await
            .map_err(|e| named("the store", &config.store, e))?;
        let claim = volumes
            .claim()
            .await
            .map_err(|e| named("the store", &config.store, e))?;
        let secret = catalogue
            .secret()
            .map_err(|e| named("the catalogue", path.display(), e))?;
        let tls = config.tls.as_ref().map(Tls::load).transpose()?;
        let listen = |what: &'static str, at: SocketAddr| async move {
            TcpListener::bind(at).await.map_err(|e| named(what, at, e))
        };
        let mongodb = listen("the MongoDB listener", config.mongodb_listen).await?;
        let postgresql = listen("the PostgreSQL listener", config.postgresql_listen).await?;
        let api = listen("the control API", config.api_listen).await?;
        let addresses = Addresses {
            mongodb: mongodb.local_addr()?,
            postgresql: postgresql.local_addr()?,
            api: api.local_addr()?,
        };
        let (stop, stopping) = watch::channel(false);
        let config = Arc::new(config);
        let manager = Manager::new(config.clone(), catalogue, volumes);
        let shared = Arc::new(Shared {
            config,
            tls,
            cancels: Cancels::default(),
            stopping,
            addresses,
            decoys: Decoys::new(secret),
            sample: api::sample_record(),
            next_connection: AtomicI64::new(1),
            manager,
        });
        let mut tasks: Vec<_> = Engine::ALL
            .iter()
            .map(|e| tokio::spawn(shared.manager.pool(*e).clone().keep_full()))
            .collect();
        if !shared.manager.catalogue.is_complete() {
            tasks.push(tokio::spawn(recover(shared.clone())));
        }
        tasks.push(tokio::spawn(accept(
            shared.clone(),
            mongodb,
            |m| &m.counters.mongodb_connections,
            mongo::serve,
        )));
        tasks.push(tokio::spawn(accept(
            shared.clone(),
            postgresql,
            |m| &m.counters.postgresql_connections,
            pg::serve,
        )));
        tasks.push(tokio::spawn(shared.manager.clone().clean()));
        tasks.push(tokio::spawn(api::listen(shared.clone(), api)));
        Ok(Gateway {
            shared,
            stop,
            tasks,
            claim,
        })
    }

    pub fn addresses(&self) -> Addresses {
        self.shared.addresses
    }

    /// Wait until another gateway has taken over the store. What is asleep
    /// here may since have been written there, so this one must stop.
    pub async fn taken_over(&self) {
        let refused = async {
            match self.shared.manager.volumes.log() {
                // The log keepers know at once.
                Some(log) => {
                    if log.taken_over().wait_for(|over| *over).await.is_err() {
                        std::future::pending().await
                    }
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = refused => {}
            () = self.claim_lost() => {}
        }
    }

    async fn claim_lost(&self) {
        loop {
            tokio::time::sleep(CLAIM_EVERY).await;
            match self.shared.manager.volumes.lost(&self.claim).await {
                Ok(true) => return,
                Ok(false) => {}
                Err(e) => log::error!("whether this host still has the store: {e}"),
            }
        }
    }

    /// Stop taking connections, put every database to sleep, stop every
    /// worker.
    pub async fn shutdown(self) {
        for task in &self.tasks {
            task.abort();
        }
        for task in self.tasks {
            if let Err(e) = task.await {
                if !e.is_cancelled() {
                    log::error!("a listener had failed: {e}");
                }
            }
        }
        self.stop.send_replace(true);
        self.shared.manager.shutdown().await;
        if let Err(e) = self.shared.manager.volumes.finish().await {
            log::error!("{e}");
        }
    }
}

/// Learn of every database in the store. Until this is done one that is named
/// is looked for there ([`Manager::record`]).
async fn recover(shared: Arc<Shared>) {
    let started = std::time::Instant::now();
    let manager = &shared.manager;
    loop {
        match manager
            .volumes
            .recover(&manager.catalogue, manager.history_due())
            .await
        {
            Ok(0) => return,
            Ok(found) => {
                let took = started.elapsed().as_secs_f64();
                return log::info!("{found} databases found in the store, in {took:.1} s");
            }
            Err(e) => log::error!("what databases the store has: {e}"),
        }
        tokio::time::sleep(RECOVER_AGAIN).await;
    }
}

fn clear(dir: &std::path::Path) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        } else {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Counts a connection for as long as it is held.
struct Counted {
    shared: Arc<Shared>,
    of: fn(&Manager) -> &AtomicU64,
}

impl Drop for Counted {
    fn drop(&mut self) {
        (self.of)(&self.shared.manager).fetch_sub(1, Ordering::Relaxed);
    }
}

/// Take the next connection. A process out of file descriptors keeps its
/// listener and tries again.
pub async fn next_connection(listener: &TcpListener) -> TcpStream {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => return stream,
            // The client left before it was taken.
            Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => {}
            Err(e) => {
                log::error!("a connection was not accepted: {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

async fn accept<F>(
    shared: Arc<Shared>,
    listener: TcpListener,
    of: fn(&Manager) -> &AtomicU64,
    serve: fn(Arc<Shared>, i64, TcpStream) -> F,
) where
    F: Future<Output = io::Result<()>> + Send + 'static,
{
    loop {
        let stream = next_connection(&listener).await;
        let id = shared.next_connection.fetch_add(1, Ordering::Relaxed);
        of(&shared.manager).fetch_add(1, Ordering::Relaxed);
        let counted = Counted {
            shared: shared.clone(),
            of,
        };
        let serving = serve(shared.clone(), id, stream);
        tokio::spawn(async move {
            // A client that goes away without a word is not an error here.
            if let Err(e) = serving.await {
                log::debug!("connection {id}: {e}");
            }
            drop(counted);
        });
    }
}
