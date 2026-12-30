//! TOML-based configuration loader for the `secantusd-mdb` daemon.
//!
//! A faithful Rust port of `src/secantus/config.py` (the oracle). The config
//! file is a thin convenience over the CLI flag surface plus a handful of
//! previously-hard-coded WiredTiger / oplog knobs. Passing **no** `--config`
//! and having **no** `secantusd.toml` on the auto-discovery path leaves the
//! original behaviour untouched.
//!
//! Precedence (low → high):
//!
//! ```text
//! ResolvedConfig defaults  <  TOML file values  <  explicit CLI flag
//! ```
//!
//! Auto-discovery path order (first hit wins), walked only when `--config`
//! was not passed. The legacy `secantusdb.toml` is probed at each location
//! immediately after the new name, so old-named configs keep working:
//!
//! 1. `./secantusd.toml`                (cwd — per-checkout)
//! 2. `~/.secantus/secantusd.toml`      (per-user)
//! 3. `/etc/secantus/secantusd.toml`    (system-wide)
//!
//! This module is WiredTiger-free (it only parses text and resolves values),
//! so it lives in the clean-workspace `secantus-server` crate next to the arg
//! parser and is unit-testable via `cargo test -p secantus-server`.

use std::path::{Path, PathBuf};

/// The valid `log_level` choices (mirrors cli.py's `choices=`).
pub const LOG_LEVELS: [&str; 4] = ["DEBUG", "INFO", "WARNING", "ERROR"];

/// A fully-resolved daemon configuration. Field defaults match
/// `SecantusConfig` in `config.py` exactly, so a `ResolvedConfig::default()`
/// (no file, no flags) behaves identically to what `secantusd-mdb` with zero
/// arguments used to do.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedConfig {
    // ---- [server] ----------------------------------------------------
    pub host: String,
    /// Whether the file or a flag gave `host`: mongod warns that it is bound
    /// to localhost only when no bind option is given.
    pub host_given: bool,
    pub port: u16,
    pub storage_path: String,
    pub log_level: String,
    pub auth: bool,
    /// `false` ⇒ advertise as single-node replica set (the default that lets
    /// pymongo's change-stream topology checks pass). `true` ⇒ STANDALONE.
    pub standalone: bool,

    /// `configureFailPoint` and friends, mongod's `enableTestCommands`.
    ///
    /// **Off by default on the standalone daemon**, as mongod is: an
    /// unauthenticated client that can reach the port could otherwise arm a
    /// server-wide `failCommand` that closes every connection (W6 in
    /// `docs/security-reports/2026-08-10.md`). The embedded test handles turn
    /// it ON, because starting a server in a test is the entire use case.
    ///
    /// When false no `FailPointRegistry` is wired, and the registry's absence
    /// is what makes the command not exist — see
    /// `secantus_commands::is_test_only_command`.
    pub enable_test_commands: bool,

    // ---- [oplog] -----------------------------------------------------
    pub oplog_min_retention_hours: f64,
    pub oplog_size_mb: Option<u64>,
    pub oplog_archive_dir: Option<String>,
    pub noop_heartbeat_seconds: f64,

    // ---- [storage] ---------------------------------------------------
    pub cache_size: String,
    /// WiredTiger WAL log `file_max` (unit-suffixed, e.g. "128MB"; 2GB is
    /// WiredTiger's cap). 128MB, as the embedded handle has. WiredTiger
    /// allocates a log file in full when it creates one, so this is the size
    /// of a store that has taken no write. It was 2GB until 2026-10-13, from
    /// a loopback sweep that measured 13-19% more throughput at 4-8 writers.
    /// On a droplet with the clients on other droplets, 16 and 64 writers
    /// got the same rate at 32MB, 128MB, 512MB and 2GB
    /// (`bench/results/mdb-droplet/2026-10-13-log-file-max/`).
    pub log_file_max: String,
    pub session_max: u32,
    pub ttl_sweep_seconds: f64,
    pub sync_on_commit: bool,
    /// Rust-server storage write-path modes (no Python-daemon counterpart —
    /// `config.py` has no equivalents). `None` defers to the matching
    /// `SECANTUS_*` env var via `StorageOptions`; a set value wins for this
    /// daemon only.
    pub oplog_nonlogged: Option<bool>,
    pub data_nonlogged: Option<bool>,
    pub checkpoint_seconds: Option<u64>,
    pub write_tickets: Option<usize>,
    /// The block compressor for NEWLY CREATED data tables (`lz4`, `zlib` or
    /// `none`); an existing store keeps the compressor it was created with.
    /// `None` keeps the default, lz4.
    pub block_compressor: Option<String>,

    // ---- [tls] -------------------------------------------------------
    pub tls_cert_file: Option<String>,
    pub tls_key_file: Option<String>,
    pub tls_ca_file: Option<String>,
    pub tls_require_client_cert: bool,

    /// `--setParameter name=value`, as given (checked by `CliArgs`).
    pub set_parameters: Vec<String>,

    /// The Unix domain socket; `None` is `--nounixsocket`.
    pub unix_socket: Option<crate::UnixSocketOptions>,

    /// `--maxConns`, as given.
    pub max_conns: Option<i32>,
}

/// The memory the machine, or the container's limit, gives this process.
#[cfg(unix)]
fn memory_bytes() -> Option<u64> {
    // SAFETY: `sysconf` takes no pointers.
    let (pages, size) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    let physical = u64::try_from(pages)
        .ok()?
        .checked_mul(u64::try_from(size).ok()?)?;
    // A container's limit, as mongod's `ProcessInfo` reads it (cgroup v2,
    // then v1): the smaller of it and the machine's memory.
    let limit = [
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ]
    .iter()
    .find_map(|path| {
        std::fs::read_to_string(path)
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    });
    Some(limit.map_or(physical, |l| l.min(physical)))
}

#[cfg(not(unix))]
fn memory_bytes() -> Option<u64> {
    None
}

/// How many connections may be open at once, `asked` being `--maxConns`.
///
/// mongod allows 0.8 of the smaller of half the open-file limit and one for
/// each 64 KiB of memory, the container's limit included, and takes a
/// request above that, or a negative one, as that (measured 8.2.12,
/// 2026-12-30: 1024 files give 409 and 65,536 give 26,214; 1,048,576 files
/// give 49,981 with 3,998,492 kB of memory and 13,107 with 1 GiB).
pub(crate) fn max_connections(asked: Option<i32>) -> usize {
    let allowed = connection_allowance(open_file_limit(), memory_bytes());
    match asked.and_then(|n| usize::try_from(n).ok()) {
        Some(n) => n.min(allowed),
        None => allowed,
    }
}

fn connection_allowance(files: Option<u64>, memory: Option<u64>) -> usize {
    // mongod's documented ceiling where the system sets none.
    const NO_LIMIT: usize = 1_000_000;
    // Half the files is a whole number (1023 files give 408); the memory's
    // share is not.
    let by_files = files.map(|n| (n / 2) as f64);
    let by_memory = memory.map(|n| n as f64 / (64.0 * 1024.0));
    match by_files.into_iter().chain(by_memory).reduce(f64::min) {
        Some(n) => (n * 0.8) as usize,
        None => NO_LIMIT,
    }
}

/// The soft limit on open files; `None` where there is none.
#[cfg(unix)]
fn open_file_limit() -> Option<u64> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a live `rlimit` for the call to fill.
    let read = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
    (read == 0 && limit.rlim_cur != libc::RLIM_INFINITY).then_some(limit.rlim_cur)
}

#[cfg(not(unix))]
fn open_file_limit() -> Option<u64> {
    None
}

/// mongod 8.2's default WiredTiger cache (`WiredTigerUtil::getCacheSizeMB`
/// with no `--wiredTigerCacheSizeGB`): half of the memory left after the
/// first gigabyte, and at least 256 MB. WiredTiger's eviction threads begin
/// writing dirty pages out at 5% of the cache, and a read of a page they are
/// writing waits for the disk. With a 4G cache that is 205 MB, which the
/// 9,000 documents and keys of RM-688's batch test held dirty: with the disk
/// busy, a batch's seek in its index stood for 0.4 to 3.6 s (measured
/// 2026-12-15; mongod's own cache is 15 GB on that machine). Without a way
/// to read the memory it is the 4G it was before.
pub fn mongod_default_cache_size() -> String {
    match memory_bytes() {
        Some(bytes) => {
            let mb = bytes / (1024 * 1024);
            format!("{}M", (mb.saturating_sub(1024) / 2).max(256))
        }
        None => "4G".to_string(),
    }
}

impl Default for ResolvedConfig {
    fn default() -> Self {
        ResolvedConfig {
            host: "127.0.0.1".to_string(),
            host_given: false,
            port: 27017,
            storage_path: "./secantus-data".to_string(),
            log_level: "INFO".to_string(),
            auth: false,
            standalone: false,
            // OFF by default, as mongod is. See the field's doc comment.
            enable_test_commands: false,
            oplog_min_retention_hours: 0.0,
            oplog_size_mb: None,
            oplog_archive_dir: None,
            noop_heartbeat_seconds: 0.0,
            cache_size: mongod_default_cache_size(),
            log_file_max: "128MB".to_string(),
            session_max: 1000,
            ttl_sweep_seconds: 60.0,
            sync_on_commit: false,
            oplog_nonlogged: None,
            data_nonlogged: None,
            checkpoint_seconds: None,
            write_tickets: None,
            block_compressor: None,
            tls_cert_file: None,
            tls_key_file: None,
            tls_ca_file: None,
            tls_require_client_cert: false,
            set_parameters: Vec::new(),
            unix_socket: Some(crate::UnixSocketOptions::default()),
            max_conns: None,
        }
    }
}

/// Overrides sourced from a TOML file or the CLI: `Some` = "this value was
/// set", `None` = "not set, defer to the lower-precedence layer". The two
/// layers (TOML then CLI) are applied on top of [`ResolvedConfig::default`] in
/// that order by [`resolve`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ConfigOverrides {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub storage_path: Option<String>,
    pub log_level: Option<String>,
    pub auth: Option<bool>,
    pub standalone: Option<bool>,
    pub enable_test_commands: Option<bool>,
    pub oplog_min_retention_hours: Option<f64>,
    pub oplog_size_mb: Option<u64>,
    pub oplog_archive_dir: Option<String>,
    pub noop_heartbeat_seconds: Option<f64>,
    pub cache_size: Option<String>,
    pub log_file_max: Option<String>,
    pub session_max: Option<u32>,
    pub ttl_sweep_seconds: Option<f64>,
    pub sync_on_commit: Option<bool>,
    pub oplog_nonlogged: Option<bool>,
    pub data_nonlogged: Option<bool>,
    pub checkpoint_seconds: Option<u64>,
    pub write_tickets: Option<usize>,
    pub block_compressor: Option<String>,
    pub tls_cert_file: Option<String>,
    pub tls_key_file: Option<String>,
    pub tls_ca_file: Option<String>,
    pub tls_require_client_cert: Option<bool>,
    pub set_parameters: Option<Vec<String>>,
    /// The Unix socket the command line asks for (`Some(None)` is none).
    pub unix_socket: Option<Option<crate::UnixSocketOptions>>,
    /// `--maxConns` / `[server] max_conns`.
    pub max_conns: Option<i32>,
}

impl ConfigOverrides {
    /// Apply the `Some` fields on top of `base`, mutating it in place. `None`
    /// fields leave the base untouched (the precedence rule).
    fn apply_to(&self, base: &mut ResolvedConfig) {
        macro_rules! set {
            ($field:ident) => {
                if let Some(v) = &self.$field {
                    base.$field = v.clone();
                }
            };
        }
        macro_rules! set_copy {
            ($field:ident) => {
                if let Some(v) = self.$field {
                    base.$field = v;
                }
            };
        }
        set!(host);
        base.host_given |= self.host.is_some();
        set_copy!(port);
        set!(storage_path);
        set!(log_level);
        set_copy!(auth);
        set_copy!(standalone);
        set_copy!(enable_test_commands);
        set_copy!(oplog_min_retention_hours);
        // Option-valued in the base too: `Some(v)` sets, `None` defers.
        if let Some(v) = self.oplog_size_mb {
            base.oplog_size_mb = Some(v);
        }
        // oplog_archive_dir is Option-valued; `Some(dir)` sets it.
        if let Some(v) = &self.oplog_archive_dir {
            base.oplog_archive_dir = Some(v.clone());
        }
        set_copy!(noop_heartbeat_seconds);
        set!(cache_size);
        set!(log_file_max);
        set_copy!(session_max);
        set_copy!(ttl_sweep_seconds);
        set_copy!(sync_on_commit);
        // Option-valued in the base too: `Some(v)` sets, `None` defers.
        if let Some(v) = self.oplog_nonlogged {
            base.oplog_nonlogged = Some(v);
        }
        if let Some(v) = self.data_nonlogged {
            base.data_nonlogged = Some(v);
        }
        if let Some(v) = self.write_tickets {
            base.write_tickets = Some(v);
        }
        if let Some(v) = self.checkpoint_seconds {
            base.checkpoint_seconds = Some(v);
        }
        if let Some(v) = &self.block_compressor {
            base.block_compressor = Some(v.clone());
        }
        if let Some(v) = &self.set_parameters {
            base.set_parameters.extend(v.iter().cloned());
        }
        if let Some(v) = &self.tls_cert_file {
            base.tls_cert_file = Some(v.clone());
        }
        if let Some(v) = &self.tls_key_file {
            base.tls_key_file = Some(v.clone());
        }
        if let Some(v) = &self.tls_ca_file {
            base.tls_ca_file = Some(v.clone());
        }
        set_copy!(tls_require_client_cert);
        if let Some(v) = self.max_conns {
            base.max_conns = Some(v);
        }
        if let Some(v) = &self.unix_socket {
            base.unix_socket = v.clone();
        }
    }
}

/// Auto-discovery candidates, in order. The launcher walks this list only when
/// `--config` was not passed. Each location is probed for the new
/// `secantusd.toml` first, then the legacy `secantusdb.toml`, so configs written
/// for the old daemon name keep working while the new name wins on a tie.
fn auto_discovery_paths() -> Vec<PathBuf> {
    const NAMES: [&str; 2] = ["secantusd.toml", "secantusdb.toml"];
    let mut paths = Vec::new();
    for name in NAMES {
        paths.push(PathBuf::from(name));
    }
    if let Some(home) = home_dir() {
        for name in NAMES {
            paths.push(home.join(".secantus").join(name));
        }
    }
    for name in NAMES {
        paths.push(PathBuf::from(format!("/etc/secantus/{name}")));
    }
    paths
}

/// The user's home directory, from `$HOME` (POSIX) or `%USERPROFILE%`
/// (Windows). Avoids pulling in a crate just for this.
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Walk the auto-discovery list and return the first existing path, or `None`.
pub fn discover_config_path() -> Option<PathBuf> {
    auto_discovery_paths().into_iter().find(|p| p.is_file())
}

/// Load and resolve the TOML config, then layer the CLI overrides on top.
///
/// * `explicit_path` — the value of `--config`, if passed. When `Some`, the
///   file **must** exist (missing → error) and auto-discovery is skipped.
/// * `cli` — the overrides the user actually typed on the command line.
///
/// Returns `(config, source_path)`, where `source_path` is the TOML file that
/// was loaded (for a "loaded config from X" log line), or `None` if none was.
pub fn resolve(
    explicit_path: Option<&Path>,
    cli: &ConfigOverrides,
) -> Result<(ResolvedConfig, Option<PathBuf>), String> {
    let (toml_overrides, source) = load_toml(explicit_path)?;
    let mut cfg = ResolvedConfig::default();
    toml_overrides.apply_to(&mut cfg);
    cli.apply_to(&mut cfg);
    Ok((cfg, source))
}

/// Resolve the TOML file (explicit or discovered) and parse it into overrides.
fn load_toml(explicit_path: Option<&Path>) -> Result<(ConfigOverrides, Option<PathBuf>), String> {
    let path = match explicit_path {
        Some(p) => {
            if !p.is_file() {
                return Err(format!("config file not found: {}", p.display()));
            }
            p.to_path_buf()
        }
        None => match discover_config_path() {
            Some(p) => p,
            None => return Ok((ConfigOverrides::default(), None)),
        },
    };
    let overrides = parse_file(&path)?;
    Ok((overrides, Some(path)))
}

/// Read and parse a TOML config file into [`ConfigOverrides`]. Mirrors
/// `config.py::_parse` — strict on unknown tables and unknown keys.
pub fn parse_file(path: &Path) -> Result<ConfigOverrides, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("{}: cannot read config: {e}", path.display()))?;
    parse_str(&text, &path.display().to_string())
}

/// Parse a TOML string into [`ConfigOverrides`]. `label` is used in error
/// messages (a path, or "<config>" in tests). Faithfully replicates
/// `config.py::_parse`: only the four known tables and their allowed keys are
/// accepted; anything else is a hard error.
pub fn parse_str(text: &str, label: &str) -> Result<ConfigOverrides, String> {
    let value: toml::Value =
        toml::from_str(text).map_err(|e| format!("{label}: invalid TOML: {e}"))?;
    let table = match value {
        toml::Value::Table(t) => t,
        _ => return Err(format!("{label}: top level must be a table")),
    };

    // Known top-level tables (mirrors config.py's _TABLE_FIELDS keys).
    const KNOWN_TABLES: [&str; 4] = ["server", "oplog", "storage", "tls"];
    let mut unknown_tables: Vec<String> = table
        .keys()
        .filter(|k| !KNOWN_TABLES.contains(&k.as_str()))
        .cloned()
        .collect();
    if !unknown_tables.is_empty() {
        unknown_tables.sort();
        return Err(format!(
            "{label}: unknown top-level table(s): {unknown_tables:?} (valid: {:?})",
            {
                let mut v = KNOWN_TABLES.to_vec();
                v.sort();
                v
            }
        ));
    }

    let mut out = ConfigOverrides::default();

    // ---- [server] ----------------------------------------------------
    if let Some(server) = get_table(&table, "server", label)? {
        for (key, val) in server {
            match key.as_str() {
                "max_conns" => {
                    let n = as_u32(val, "server", key, label)?;
                    let n =
                        i32::try_from(n).map_err(|_| format!("{label}: max_conns is too large"))?;
                    out.max_conns = Some(crate::args::check_max_conns(n)?);
                }
                "host" => out.host = Some(as_string(val, "server", key, label)?),
                "port" => out.port = Some(as_u16(val, "server", key, label)?),
                "storage_path" => out.storage_path = Some(as_string(val, "server", key, label)?),
                "log_level" => {
                    let lvl = as_string(val, "server", key, label)?;
                    validate_log_level(&lvl, label)?;
                    out.log_level = Some(lvl);
                }
                "auth" => out.auth = Some(as_bool(val, "server", key, label)?),
                "standalone" => out.standalone = Some(as_bool(val, "server", key, label)?),
                "enable_test_commands" => {
                    out.enable_test_commands = Some(as_bool(val, "server", key, label)?)
                }
                other => return Err(unknown_key("server", other, label)),
            }
        }
    }

    // ---- [oplog] -----------------------------------------------------
    // NOTE: `archive_dir` is intentionally NOT allowed here — config.py has a
    // vestigial rename entry for it but the allowed-key set excludes it, so a
    // `[oplog] archive_dir` MUST be rejected as an unknown key. Replicated.
    if let Some(oplog) = get_table(&table, "oplog", label)? {
        for (key, val) in oplog {
            match key.as_str() {
                "min_retention_hours" => {
                    let hours = as_f64(val, "oplog", key, label)?;
                    if !hours.is_finite() || hours < 0.0 {
                        return Err(format!(
                            "{label}: [oplog].min_retention_hours must not be negative"
                        ));
                    }
                    out.oplog_min_retention_hours = Some(hours)
                }
                "size_mb" => {
                    let mb = as_usize(val, "oplog", key, label)? as u64;
                    if mb == 0 {
                        return Err(format!("{label}: [oplog].size_mb must be positive"));
                    }
                    out.oplog_size_mb = Some(mb)
                }
                "noop_heartbeat_seconds" => {
                    out.noop_heartbeat_seconds = Some(as_f64(val, "oplog", key, label)?)
                }
                other => return Err(unknown_key("oplog", other, label)),
            }
        }
    }

    // ---- [storage] ---------------------------------------------------
    if let Some(storage) = get_table(&table, "storage", label)? {
        for (key, val) in storage {
            match key.as_str() {
                "cache_size" => out.cache_size = Some(as_string(val, "storage", key, label)?),
                "log_file_max" => out.log_file_max = Some(as_string(val, "storage", key, label)?),
                "session_max" => out.session_max = Some(as_u32(val, "storage", key, label)?),
                "ttl_sweep_seconds" => {
                    out.ttl_sweep_seconds = Some(as_f64(val, "storage", key, label)?)
                }
                "sync_on_commit" => out.sync_on_commit = Some(as_bool(val, "storage", key, label)?),
                "oplog_nonlogged" => {
                    out.oplog_nonlogged = Some(as_bool(val, "storage", key, label)?)
                }
                "data_nonlogged" => out.data_nonlogged = Some(as_bool(val, "storage", key, label)?),
                "write_tickets" => {
                    out.write_tickets = Some(as_u64(val, "storage", key, label)? as usize)
                }
                "checkpoint_seconds" => {
                    out.checkpoint_seconds = Some(as_u64(val, "storage", key, label)?)
                }
                "block_compressor" => {
                    out.block_compressor =
                        Some(block_compressor(&as_string(val, "storage", key, label)?)?)
                }
                other => return Err(unknown_key("storage", other, label)),
            }
        }
    }

    // ---- [tls] -------------------------------------------------------
    if let Some(tls) = get_table(&table, "tls", label)? {
        for (key, val) in tls {
            match key.as_str() {
                "cert_file" => out.tls_cert_file = Some(as_string(val, "tls", key, label)?),
                "key_file" => out.tls_key_file = Some(as_string(val, "tls", key, label)?),
                "ca_file" => out.tls_ca_file = Some(as_string(val, "tls", key, label)?),
                "require_client_cert" => {
                    out.tls_require_client_cert = Some(as_bool(val, "tls", key, label)?)
                }
                other => return Err(unknown_key("tls", other, label)),
            }
        }
    }

    Ok(out)
}

/// Validate a `log_level` against the allowed choices (both TOML and CLI go
/// through here). Mirrors argparse's `choices=` rejection.
pub fn validate_log_level(level: &str, label: &str) -> Result<(), String> {
    if LOG_LEVELS.contains(&level) {
        Ok(())
    } else {
        Err(format!(
            "{label}: invalid log_level {level:?} (valid: {LOG_LEVELS:?})"
        ))
    }
}

// --- small helpers --------------------------------------------------------

fn get_table<'a>(
    root: &'a toml::value::Table,
    name: &str,
    label: &str,
) -> Result<Option<&'a toml::value::Table>, String> {
    match root.get(name) {
        None => Ok(None),
        Some(toml::Value::Table(t)) => Ok(Some(t)),
        Some(other) => Err(format!(
            "{label}: [{name}] must be a table, not {}",
            other.type_str()
        )),
    }
}

fn unknown_key(table: &str, key: &str, label: &str) -> String {
    format!("{label}: unknown key [{table}].{key:?}")
}

/// The collection compressors mongod 8.2.11 takes
/// (`--wiredTigerCollectionBlockCompressor`,
/// `storage.wiredTiger.collectionConfig.blockCompressor`), all built into
/// the bundled WiredTiger on every platform, as mongod's are.
pub const MONGOD_BLOCK_COMPRESSORS: [&str; 4] = ["none", "snappy", "zlib", "zstd"];

/// mongod 8.2.11's refusal of any other value, word for word.
pub const MONGOD_COMPRESSOR_REFUSAL: &str =
    "Compression option must be one of: 'none', 'snappy', 'zlib', or 'zstd'";

/// A block compressor the bundled WiredTiger has built in: mongod's four
/// (snappy, the default, zlib, zstd and none) and, off Windows, lz4, which
/// mongod does not offer (`--block-compressor`, `[storage] block_compressor`).
pub fn block_compressor(name: &str) -> Result<String, String> {
    if MONGOD_BLOCK_COMPRESSORS.contains(&name) || (name == "lz4" && !cfg!(windows)) {
        return Ok(name.to_string());
    }
    let offered = if cfg!(windows) {
        "none, snappy, zlib, zstd"
    } else {
        "lz4, none, snappy, zlib, zstd"
    };
    Err(format!(
        "block_compressor must be one of {offered}; got {name:?}"
    ))
}

fn as_string(v: &toml::Value, table: &str, key: &str, label: &str) -> Result<String, String> {
    v.as_str()
        .map(str::to_string)
        .ok_or_else(|| format!("{label}: [{table}].{key} must be a string"))
}

fn as_bool(v: &toml::Value, table: &str, key: &str, label: &str) -> Result<bool, String> {
    v.as_bool()
        .ok_or_else(|| format!("{label}: [{table}].{key} must be a boolean"))
}

/// Accept a TOML integer OR float for a seconds field (mirrors config.py's
/// permissive `float` fields).
fn as_f64(v: &toml::Value, table: &str, key: &str, label: &str) -> Result<f64, String> {
    if let Some(f) = v.as_float() {
        Ok(f)
    } else if let Some(i) = v.as_integer() {
        Ok(i as f64)
    } else {
        Err(format!("{label}: [{table}].{key} must be a number"))
    }
}

fn as_integer(v: &toml::Value, table: &str, key: &str, label: &str) -> Result<i64, String> {
    v.as_integer()
        .ok_or_else(|| format!("{label}: [{table}].{key} must be an integer"))
}

fn as_u16(v: &toml::Value, table: &str, key: &str, label: &str) -> Result<u16, String> {
    let i = as_integer(v, table, key, label)?;
    u16::try_from(i)
        .map_err(|_| format!("{label}: [{table}].{key} out of range for a port (0..=65535)"))
}

fn as_u32(v: &toml::Value, table: &str, key: &str, label: &str) -> Result<u32, String> {
    let i = as_integer(v, table, key, label)?;
    u32::try_from(i).map_err(|_| format!("{label}: [{table}].{key} out of range (0..=4294967295)"))
}

fn as_u64(v: &toml::Value, table: &str, key: &str, label: &str) -> Result<u64, String> {
    let i = as_integer(v, table, key, label)?;
    u64::try_from(i).map_err(|_| format!("{label}: [{table}].{key} must be a non-negative integer"))
}

fn as_usize(v: &toml::Value, table: &str, key: &str, label: &str) -> Result<usize, String> {
    let i = as_integer(v, table, key, label)?;
    usize::try_from(i)
        .map_err(|_| format!("{label}: [{table}].{key} must be a non-negative integer"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The limits mongod 8.2.12 reported under each (2026-12-30).
    #[test]
    fn the_connection_allowance_is_mongods() {
        let gib = 1024 * 1024 * 1024;
        for (files, memory, want) in [
            (Some(256), Some(32 * gib), 102),
            (Some(1000), Some(32 * gib), 400),
            (Some(1023), Some(32 * gib), 408),
            (Some(1024), Some(32 * gib), 409),
            (Some(4096), Some(32 * gib), 1638),
            (Some(65_536), Some(3_998_492 * 1024), 26_214),
            (Some(1_048_576), Some(3_998_492 * 1024), 49_981),
            (Some(1_048_576), Some(gib), 13_107),
            (Some(1_048_576), Some(32 * gib), 419_430),
            (None, None, 1_000_000),
        ] {
            assert_eq!(
                connection_allowance(files, memory),
                want,
                "{files:?} {memory:?}"
            );
        }
        assert_eq!(max_connections(Some(7)), 7);
        assert_eq!(max_connections(Some(-1)), max_connections(None));
        assert_eq!(max_connections(Some(i32::MAX)), max_connections(None));
    }

    #[test]
    fn max_conns_in_the_file_is_checked_as_the_flag_is() {
        assert_eq!(
            parse("[server]\nmax_conns = 7\n").unwrap().max_conns,
            Some(7)
        );
        let err = parse("[server]\nmax_conns = 4\n").unwrap_err();
        assert!(err.contains("at least 5"), "{err}");
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// Write `text` to a fresh temp file and return its path. Uses an explicit
    /// path in the temp dir (never an auto-discovery location) so parallel test
    /// runs don't collide and never trip auto-discovery.
    fn temp_toml(text: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("secantus-cfg-{nanos}-{n}"));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("secantusd.toml");
        std::fs::write(&path, text).unwrap();
        path
    }

    fn parse(text: &str) -> Result<ConfigOverrides, String> {
        parse_str(text, "<config>")
    }

    #[test]
    fn defaults_match_config_py() {
        let c = ResolvedConfig::default();
        assert_eq!(c.host, "127.0.0.1");
        assert_eq!(c.port, 27017);
        assert_eq!(c.storage_path, "./secantus-data");
        assert_eq!(c.log_level, "INFO");
        assert!(!c.auth);
        assert!(!c.standalone);
        assert_eq!(c.oplog_min_retention_hours, 0.0);
        assert_eq!(c.oplog_size_mb, None);
        assert_eq!(c.oplog_archive_dir, None);
        assert_eq!(c.noop_heartbeat_seconds, 0.0);
        assert_eq!(c.cache_size, mongod_default_cache_size());
        assert_eq!(c.session_max, 1000);
        assert_eq!(c.ttl_sweep_seconds, 60.0);
        assert!(!c.sync_on_commit);
        assert!(!c.tls_require_client_cert);
    }

    #[test]
    fn precedence_default_lt_toml_lt_cli() {
        // TOML sets cache_size + port; CLI overrides only port.
        let toml_over = parse("[server]\nport = 5000\n[storage]\ncache_size = \"512M\"\n").unwrap();
        let mut cfg = ResolvedConfig::default();
        toml_over.apply_to(&mut cfg);
        // TOML applied.
        assert_eq!(cfg.port, 5000);
        assert_eq!(cfg.cache_size, "512M");
        // Now CLI overrides port only.
        let cli = ConfigOverrides {
            port: Some(6000),
            ..Default::default()
        };
        cli.apply_to(&mut cfg);
        assert_eq!(cfg.port, 6000); // CLI wins
        assert_eq!(cfg.cache_size, "512M"); // TOML still stands
        assert_eq!(cfg.host, "127.0.0.1"); // default untouched
    }

    #[test]
    fn resolve_explicit_path_applies_toml() {
        let path = temp_toml("[storage]\ncache_size = \"700M\"\n");
        let (cfg, source) = resolve(Some(&path), &ConfigOverrides::default()).unwrap();
        assert_eq!(cfg.cache_size, "700M");
        assert_eq!(source.as_deref(), Some(path.as_path()));
    }

    #[test]
    fn resolve_explicit_missing_file_errors() {
        let missing = std::env::temp_dir().join("secantus-does-not-exist-xyz.toml");
        let err = resolve(Some(&missing), &ConfigOverrides::default()).unwrap_err();
        assert!(err.contains("config file not found"), "{err}");
    }

    #[test]
    fn unknown_key_rejected() {
        let err = parse("[storage]\ncache_seize = \"1G\"\n").unwrap_err();
        assert!(err.contains("unknown key"), "{err}");
        assert!(err.contains("cache_seize"), "{err}");
    }

    #[test]
    fn unknown_table_rejected() {
        let err = parse("[bogus]\nx = 1\n").unwrap_err();
        assert!(err.contains("unknown top-level table"), "{err}");
        assert!(err.contains("bogus"), "{err}");
    }

    #[test]
    fn vestigial_oplog_archive_dir_rejected() {
        // config.py has a rename entry for oplog.archive_dir but excludes it
        // from the allowed set, so it must be rejected as unknown.
        let err = parse("[oplog]\narchive_dir = \"/tmp/x\"\n").unwrap_err();
        assert!(err.contains("unknown key"), "{err}");
        assert!(err.contains("archive_dir"), "{err}");
    }

    #[test]
    fn log_level_validation() {
        assert!(parse("[server]\nlog_level = \"DEBUG\"\n").is_ok());
        let err = parse("[server]\nlog_level = \"TRACE\"\n").unwrap_err();
        assert!(err.contains("invalid log_level"), "{err}");
    }

    #[test]
    fn renames_applied() {
        let o = parse(
            "[oplog]\nmin_retention_hours = 2\nsize_mb = 42\n\
             [tls]\ncert_file = \"c.pem\"\nkey_file = \"k.pem\"\n\
             ca_file = \"ca.pem\"\nrequire_client_cert = true\n",
        )
        .unwrap();
        assert_eq!(o.oplog_min_retention_hours, Some(2.0));
        assert_eq!(o.oplog_size_mb, Some(42));
        assert_eq!(o.tls_cert_file.as_deref(), Some("c.pem"));
        assert_eq!(o.tls_key_file.as_deref(), Some("k.pem"));
        assert_eq!(o.tls_ca_file.as_deref(), Some("ca.pem"));
        assert_eq!(o.tls_require_client_cert, Some(true));
    }

    #[test]
    fn seconds_accepts_int_or_float() {
        let a = parse("[oplog]\nmin_retention_hours = 90\n").unwrap();
        assert_eq!(a.oplog_min_retention_hours, Some(90.0));
        let b = parse("[oplog]\nmin_retention_hours = 90.5\n").unwrap();
        assert_eq!(b.oplog_min_retention_hours, Some(90.5));
        let err = parse("[oplog]\nretention_seconds = 90\n").unwrap_err();
        assert!(err.contains("retention_seconds"), "{err}");
        assert!(parse("[oplog]\nmin_retention_hours = -1\n").is_err());
    }

    #[test]
    fn storage_knobs_resolve() {
        let o = parse(
            "[storage]\ncache_size = \"2G\"\nsession_max = 200\n\
             ttl_sweep_seconds = 30\nsync_on_commit = true\n",
        )
        .unwrap();
        assert_eq!(o.cache_size.as_deref(), Some("2G"));
        assert_eq!(o.session_max, Some(200));
        assert_eq!(o.ttl_sweep_seconds, Some(30.0));
        assert_eq!(o.sync_on_commit, Some(true));
    }

    #[test]
    fn storage_mode_keys_parse() {
        let o = parse(
            "[storage]\noplog_nonlogged = true\n\
             data_nonlogged = false\ncheckpoint_seconds = 30\n",
        )
        .unwrap();
        assert_eq!(o.oplog_nonlogged, Some(true));
        assert_eq!(o.data_nonlogged, Some(false));
        assert_eq!(o.checkpoint_seconds, Some(30));
    }

    #[test]
    fn storage_mode_keys_reject_bad_types() {
        assert!(parse("[storage]\noplog_nonlogged = \"yes\"\n").is_err());
        assert!(parse("[storage]\ncheckpoint_seconds = -1\n").is_err());
        assert!(parse("[storage]\ncheckpoint_seconds = 1.5\n").is_err());
    }

    #[test]
    fn standalone_from_toml() {
        let o = parse("[server]\nstandalone = true\n").unwrap();
        assert_eq!(o.standalone, Some(true));
        let mut cfg = ResolvedConfig::default();
        o.apply_to(&mut cfg);
        assert!(cfg.standalone);
        // and false is honoured (distinct from "unset")
        let o2 = parse("[server]\nstandalone = false\n").unwrap();
        assert_eq!(o2.standalone, Some(false));
    }

    #[test]
    fn malformed_toml_errors() {
        let err = parse("this is not = = valid toml").unwrap_err();
        assert!(err.contains("invalid TOML"), "{err}");
    }

    #[test]
    fn non_table_section_errors() {
        let err = parse("server = 5\n").unwrap_err();
        assert!(err.contains("must be a table"), "{err}");
    }

    #[test]
    fn wrong_type_rejected() {
        let err = parse("[server]\nport = \"nope\"\n").unwrap_err();
        assert!(err.contains("integer"), "{err}");
    }
}
