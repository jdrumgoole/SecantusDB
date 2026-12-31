//! What the gateway is told at its start: its flags.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use crate::keepers::link::{self, Address, Token};
use crate::keepers::{server, store};

/// The least `--worker-disk-mb`: half of it is the database's cache.
const LEAST_DISK_MB: u32 = 256;

pub const USAGE: &str = "\
secantusd-cloud: serve very many MongoDB and PostgreSQL databases from one host

USAGE:
    secantusd-cloud --data-dir DIR --store URL --api-token-file FILE [OPTIONS]

    A database nobody is using has no process. A connection to it, from an
    ordinary driver, wakes it.

OPTIONS:
    --data-dir DIR           The catalogue of databases (created if missing)
    --store URL              Where the volumes are: file:///path, s3://bucket/prefix
    --api-token-file FILE    The bearer token of the control API
    --mongodb-listen ADDR    Default 127.0.0.1:27017; port 0 picks one
    --postgresql-listen ADDR Default 127.0.0.1:5432
    --api-listen ADDR        The HTTP control API. Default 127.0.0.1:8080
    --public-host HOST       The name clients reach this host by, for connection
                             strings and for `hello` (default: the address the
                             client connected to)
    --domain DOMAIN          With TLS, <database>.DOMAIN names a database
    --tls-cert-file PEM      The certificate chain, for *.DOMAIN; with
    --tls-key-file PEM       its key, both wires speak TLS to a client that asks
    --tls-require            Refuse a client that does not
    --runtime-dir DIR        The workers' sockets (default: DATA-DIR/run)
    --cache-dir DIR          The workers' cached files (default: DATA-DIR/cache)
    --mongodb-worker PATH    Default: secantus-cloud-worker-mdb beside this program
    --postgresql-worker PATH Default: secantus-cloud-worker-pg beside this program
    --pool-size N            Idle workers kept ready, per engine (default 4)
    --max-awake N            Databases awake at once (default 256)
    --idle-seconds S         Sleep after this long without a request (default 60)
    --cache-mb N             The most storage engine cache an awake database may
                             use (default 256, mongod's least; with 128 or less a
                             single 15 MB insert has stalled the server)
    --worker-memory-mb N     The most memory an awake database may use, its cache
                             included; a statement that needs more is refused
                             (default 1024)
    --worker-processors N    The most processors it may use, such as 0.5 or 2
                             (default: no more than its share when others want
                             them)
    --worker-disk-mb N       The most of this host's disk an awake database may
                             use, for its cache (half, but no more than 1024)
                             and what it sorts there; a statement that needs more
                             is refused (default 4096)
    --max-connections N      The most connections logged in to one database
                             (default 500)
    --keep-history-days N    How far back a database can be branched
                             (default 1)
    --open-timeout-seconds S How long a store may take to open (default 60)
    --shutdown-grace-seconds S  How long requests in flight have at shutdown
                             (default 5)
    --log-keeper HOST:PORT   Given three times or more: a commit is answered once
                             more than half of these log keepers have it on their
                             disks, and the store gets it a little later
    --log-keeper-token-file FILE  The secret shared with them, 32 characters or
                             more
    --log-keeper-ca PEM      Speak TLS to them, and take only certificates from
                             this authority
    --log-upload-seconds S   How long a commit waits for others to go to the store
                             with it (default 2)
    -h, --help               Print this
    --version                Print the version

    secantusd-cloud keeper   One log keeper; see secantusd-cloud keeper --help
";

pub const KEEPER_USAGE: &str = "\
secantusd-cloud keeper: hold commits on this host's disk until the store has them

USAGE:
    secantusd-cloud keeper --data-dir DIR --token-file FILE [OPTIONS]

    Run three, each on a host of its own, and name them to the gateway with
    --log-keeper. Its directory must not be copied or put back from a backup.

OPTIONS:
    --data-dir DIR           What it holds (created if missing)
    --token-file FILE        The secret shared with the gateway, 32 characters or
                             more
    --listen ADDR            Default 127.0.0.1:7070; port 0 picks one
    --tls-cert-file PEM      The certificate chain, for the name the gateway is
    --tls-key-file PEM       given; with its key, it speaks only TLS
    -h, --help               Print this
";

#[derive(Clone, Debug)]
pub struct Config {
    pub data_dir: PathBuf,
    pub store: String,
    pub api_token: String,
    pub mongodb_listen: SocketAddr,
    pub postgresql_listen: SocketAddr,
    pub api_listen: SocketAddr,
    pub public_host: Option<String>,
    pub domain: Option<String>,
    pub tls: Option<TlsFiles>,
    pub tls_require: bool,
    pub runtime_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub mongodb_worker: PathBuf,
    pub postgresql_worker: PathBuf,
    pub pool_size: usize,
    pub max_awake: usize,
    pub idle: Duration,
    pub cache_mb: u32,
    pub worker_memory_mb: u32,
    pub worker_processors: Option<f64>,
    /// Of this host's disk, for one awake database's cache and temporary
    /// files.
    pub worker_disk_mb: u32,
    /// To one database.
    pub max_connections: usize,
    pub keep_history: Duration,
    pub open_timeout: Duration,
    pub sleep_timeout: Duration,
    pub shutdown_grace: Duration,
    pub log: Option<store::Settings>,
}

#[derive(Clone, Debug)]
pub struct TlsFiles {
    pub cert: PathBuf,
    pub key: PathBuf,
}

#[derive(Debug)]
pub enum Parsed {
    Run(Box<Config>),
    Keeper(server::Config),
    Print(String),
}

pub fn now_ms() -> i64 {
    bson::DateTime::now().timestamp_millis()
}

fn seconds(name: &str, s: &str) -> Result<Duration, String> {
    s.parse()
        .ok()
        .and_then(|s| Duration::try_from_secs_f64(s).ok())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| format!("{name} takes a number of seconds above 0, not {s:?}"))
}

fn number<T: std::str::FromStr>(name: &str, s: &str) -> Result<T, String> {
    s.parse()
        .map_err(|_| format!("{name} takes a whole number, not {s:?}"))
}

fn address(name: &str, s: &str) -> Result<SocketAddr, String> {
    s.parse()
        .map_err(|_| format!("{name} takes an address and port such as 127.0.0.1:0, not {s:?}"))
}

fn tls_files(cert: Option<PathBuf>, key: Option<PathBuf>) -> Result<Option<TlsFiles>, String> {
    match (cert, key) {
        (Some(cert), Some(key)) => Ok(Some(TlsFiles { cert, key })),
        (None, None) => Ok(None),
        _ => Err("--tls-cert-file and --tls-key-file go together".into()),
    }
}

pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Parsed, String> {
    let mut args = args.into_iter().peekable();
    if args.next_if(|first| first == "keeper").is_some() {
        return parse_keeper(args);
    }
    let mut data_dir = None;
    let mut store = None;
    let (mut keepers, mut keeper_token, mut keeper_ca) = (Vec::new(), None, None);
    let mut upload_after = None;
    let mut token_file = None;
    let mut mongodb_listen = address("", "127.0.0.1:27017")?;
    let mut postgresql_listen = address("", "127.0.0.1:5432")?;
    let mut api_listen = address("", "127.0.0.1:8080")?;
    let (mut public_host, mut domain, mut cert, mut key) = (None, None, None, None);
    let mut tls_require = false;
    let (mut runtime_dir, mut cache_dir) = (None, None);
    let (mut mongodb_worker, mut postgresql_worker) = (None, None);
    let (mut pool_size, mut max_awake, mut cache_mb) = (4, 256, 256_u32);
    let (mut worker_memory_mb, mut worker_processors) = (1024, None);
    let (mut max_connections, mut worker_disk_mb) = (500, 4096);
    let mut keep_days: u32 = 1;
    let mut idle = Duration::from_secs(60);
    let mut open_timeout = Duration::from_secs(60);
    let mut shutdown_grace = Duration::from_secs(5);
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "-h" | "--help" => return Ok(Parsed::Print(USAGE.into())),
            "--version" => {
                return Ok(Parsed::Print(format!(
                    "secantusd-cloud {}\n",
                    env!("CARGO_PKG_VERSION")
                )))
            }
            "--tls-require" => tls_require = true,
            "--data-dir" => data_dir = Some(PathBuf::from(value()?)),
            "--store" => store = Some(value()?),
            "--api-token-file" => token_file = Some(PathBuf::from(value()?)),
            "--mongodb-listen" => mongodb_listen = address(&flag, &value()?)?,
            "--postgresql-listen" => postgresql_listen = address(&flag, &value()?)?,
            "--api-listen" => api_listen = address(&flag, &value()?)?,
            "--public-host" => public_host = Some(value()?),
            "--domain" => domain = Some(value()?.trim_matches('.').to_ascii_lowercase()),
            "--tls-cert-file" => cert = Some(PathBuf::from(value()?)),
            "--tls-key-file" => key = Some(PathBuf::from(value()?)),
            "--runtime-dir" => runtime_dir = Some(PathBuf::from(value()?)),
            "--cache-dir" => cache_dir = Some(PathBuf::from(value()?)),
            "--mongodb-worker" => mongodb_worker = Some(PathBuf::from(value()?)),
            "--postgresql-worker" => postgresql_worker = Some(PathBuf::from(value()?)),
            "--pool-size" => pool_size = number(&flag, &value()?)?,
            "--max-awake" => max_awake = number(&flag, &value()?)?,
            "--cache-mb" => cache_mb = number(&flag, &value()?)?,
            "--worker-memory-mb" => worker_memory_mb = number(&flag, &value()?)?,
            "--worker-processors" => {
                let s = value()?;
                worker_processors = Some(
                    s.parse()
                        .ok()
                        .filter(|n: &f64| (0.01..=1024.0).contains(n))
                        .ok_or_else(|| format!("{flag} takes a number such as 0.5, not {s:?}"))?,
                );
            }
            "--worker-disk-mb" => worker_disk_mb = number(&flag, &value()?)?,
            "--max-connections" => max_connections = number(&flag, &value()?)?,
            "--keep-history-days" => keep_days = number(&flag, &value()?)?,
            "--idle-seconds" => idle = seconds(&flag, &value()?)?,
            "--open-timeout-seconds" => open_timeout = seconds(&flag, &value()?)?,
            "--shutdown-grace-seconds" => shutdown_grace = seconds(&flag, &value()?)?,
            "--log-keeper" => keepers.push(value()?),
            "--log-keeper-token-file" => keeper_token = Some(PathBuf::from(value()?)),
            "--log-keeper-ca" => keeper_ca = Some(PathBuf::from(value()?)),
            "--log-upload-seconds" => upload_after = Some(seconds(&flag, &value()?)?),
            _ => return Err(format!("unknown option {flag:?}")),
        }
    }
    if keepers.is_empty()
        && (keeper_token.is_some() || keeper_ca.is_some() || upload_after.is_some())
    {
        return Err(
            "--log-keeper-token-file, --log-keeper-ca and --log-upload-seconds need --log-keeper"
                .into(),
        );
    }
    let log = if keepers.is_empty() {
        None
    } else {
        Some(log_settings(
            keepers,
            keeper_token,
            keeper_ca,
            upload_after,
        )?)
    };
    let data_dir = data_dir.ok_or("--data-dir is required")?;
    let store = store.ok_or("--store is required")?;
    let token_file = token_file.ok_or("--api-token-file is required")?;
    let api_token = std::fs::read_to_string(&token_file)
        .map_err(|e| format!("--api-token-file {}: {e}", token_file.display()))?
        .trim()
        .to_owned();
    if api_token.is_empty() {
        return Err(format!(
            "--api-token-file {} is empty",
            token_file.display()
        ));
    }
    let tls = tls_files(cert, key)?;
    if tls.is_none() && (tls_require || domain.is_some()) {
        return Err("--tls-require and --domain need --tls-cert-file and --tls-key-file".into());
    }
    for (flag, n) in [
        ("--max-awake", max_awake),
        ("--max-connections", max_connections),
    ] {
        if n == 0 {
            return Err(format!("{flag} must be at least 1"));
        }
    }
    if worker_memory_mb < cache_mb.saturating_add(128) {
        return Err(format!(
            "--worker-memory-mb must leave 128 above --cache-mb: at least {}",
            cache_mb.saturating_add(128)
        ));
    }
    if worker_disk_mb < LEAST_DISK_MB {
        return Err(format!("--worker-disk-mb must be at least {LEAST_DISK_MB}"));
    }
    let beside = |name: &str| -> Result<PathBuf, String> {
        let me = std::env::current_exe().map_err(|e| format!("where this program is: {e}"))?;
        Ok(me.with_file_name(name))
    };
    Ok(Parsed::Run(Box::new(Config {
        runtime_dir: runtime_dir.unwrap_or_else(|| data_dir.join("run")),
        cache_dir: cache_dir.unwrap_or_else(|| data_dir.join("cache")),
        mongodb_worker: match mongodb_worker {
            Some(path) => path,
            None => beside("secantus-cloud-worker-mdb")?,
        },
        postgresql_worker: match postgresql_worker {
            Some(path) => path,
            None => beside("secantus-cloud-worker-pg")?,
        },
        data_dir,
        store,
        api_token,
        mongodb_listen,
        postgresql_listen,
        api_listen,
        public_host,
        domain,
        tls,
        tls_require,
        pool_size,
        max_awake,
        idle,
        cache_mb,
        worker_memory_mb,
        worker_processors,
        worker_disk_mb,
        max_connections,
        keep_history: Duration::from_secs(86_400 * u64::from(keep_days)),
        open_timeout,
        sleep_timeout: Duration::from_secs(60),
        shutdown_grace,
        log,
    })))
}

fn log_settings(
    keepers: Vec<String>,
    token: Option<PathBuf>,
    ca: Option<PathBuf>,
    upload_after: Option<Duration>,
) -> Result<store::Settings, String> {
    if keepers.len() < store::FEWEST {
        return Err(format!(
            "--log-keeper must be given {} times or more: with fewer, losing one would stop \
             every write",
            store::FEWEST
        ));
    }
    let token = token.ok_or("--log-keeper needs --log-keeper-token-file")?;
    let token = Token::read("--log-keeper-token-file", &token)?;
    let tls = ca
        .map(|ca| link::tls(&ca).map_err(|e| format!("--log-keeper-ca {e}")))
        .transpose()?;
    for (i, at) in keepers.iter().enumerate() {
        let port = at.rsplit_once(':').map(|(_, port)| port.parse::<u16>());
        if !matches!(port, Some(Ok(1..))) {
            return Err(format!("--log-keeper takes HOST:PORT, not {at:?}"));
        }
        if keepers[..i].contains(at) {
            return Err(format!("--log-keeper {at} is given twice"));
        }
    }
    let address = |at| Address {
        at,
        token: token.clone(),
        tls: tls.clone(),
    };
    Ok(store::Settings {
        keepers: keepers.into_iter().map(address).collect(),
        upload_after: upload_after.unwrap_or(Duration::from_secs(2)),
    })
}

fn parse_keeper(mut args: impl Iterator<Item = String>) -> Result<Parsed, String> {
    let (mut data_dir, mut token, mut cert, mut key) = (None, None, None, None);
    let mut listen = address("", "127.0.0.1:7070")?;
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "-h" | "--help" => return Ok(Parsed::Print(KEEPER_USAGE.into())),
            "--data-dir" => data_dir = Some(PathBuf::from(value()?)),
            "--token-file" => token = Some(PathBuf::from(value()?)),
            "--listen" => listen = address(&flag, &value()?)?,
            "--tls-cert-file" => cert = Some(PathBuf::from(value()?)),
            "--tls-key-file" => key = Some(PathBuf::from(value()?)),
            _ => return Err(format!("unknown option {flag:?} of a keeper")),
        }
    }
    let token = token.ok_or("--token-file is required")?;
    Ok(Parsed::Keeper(server::Config {
        data_dir: data_dir.ok_or("--data-dir is required")?,
        listen,
        token: Token::read("--token-file", &token)?,
        tls: tls_files(cert, key)?,
    }))
}
