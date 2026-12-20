//! CLI argument parsing for the standalone `secantusd-mdb` binary (R7).
//!
//! Lives here — not in the bin crate — so it is WT-free and unit-testable in
//! the clean workspace (`cargo test -p secantus-server`). The WT-linked
//! `crates/secantusdb` bin consumes [`parse_args`], resolves the TOML config
//! (see [`crate::config`]), and maps the [`ResolvedConfig`] onto
//! `secantus_storage::Storage` + `secantus_server::bind`.
//!
//! Mirrors `src/secantus/cli.py`'s flag surface. Every value-bearing flag is
//! optional at the CLI layer: a flag the user did **not** pass stays `None` in
//! the emitted [`ConfigOverrides`], so it can defer to the TOML file / built-in
//! defaults (the precedence rule enforced in [`crate::config::resolve`]).
//! Boolean flags (`--auth`, `--standalone`, `--sync-on-commit`,
//! `--tls-require-client-cert`) are `store_true`: the CLI can only flip them to
//! `true` (TOML can set either value). Hand-rolled (no `clap`) to keep the
//! dependency tree flat; both `--flag value` and `--flag=value` spellings work.

use std::path::PathBuf;

use crate::config::{validate_log_level, ConfigOverrides, ResolvedConfig};
use crate::{ServerConfig, TlsOptions};

/// The raw result of parsing the command line: the config-file path (if
/// `--config` was passed) and the set of overrides the user actually typed.
/// The bin crate hands this to [`crate::config::resolve`] to layer the TOML
/// file underneath and produce a [`ResolvedConfig`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ParsedRun {
    /// The `--config PATH` value, if passed (disables auto-discovery).
    pub config_path: Option<PathBuf>,
    /// The CLI flags the user actually passed (highest precedence).
    pub overrides: ConfigOverrides,
    /// `--repair`: repair the store and exit instead of serving (mongod's
    /// `--repair`). Command line only, as mongod's is.
    pub repair: bool,
    /// The options given on the command line, as mongod's `getCmdLineOpts`
    /// reports them under `parsed`: each under its configuration-file path
    /// (`--port 27031 --dbpath D` is `{net: {port: 27031}, storage: {dbPath:
    /// D}}`), keys in order (mongod builds it from an ordered map). Only the
    /// flags with a mongod option appear (RM-425).
    pub cmd_line: bson::Document,
    /// A value mongod takes as an argument but refuses when it initialises,
    /// with exit code 1 rather than an argument error's 2: mongod's message
    /// for it (`--wiredTigerCollectionBlockCompressor lz4`, RM-10014).
    pub startup_error: Option<String>,
    /// mongod's `--wiredTigerJournalCompressor`: the compressor of the
    /// journal's log records (snappy by default). Command line only.
    pub journal_compressor: Option<String>,
    /// mongod's `--wiredTigerIndexPrefixCompression`: whether a new index's
    /// table is made with prefix compression (on by default). Command line
    /// only.
    pub index_prefix_compression: Option<bool>,
    /// mongod's `--logpath`: the file the server's output goes to.
    pub log_path: Option<String>,
    /// mongod's `--logappend`: add to an existing log file rather than
    /// renaming it aside.
    pub log_append: bool,
    /// mongod's Windows service options (RM-10021), when any is given.
    /// Windows only, as mongod's are.
    pub windows_service: Option<crate::service::MongodService>,
}

/// Put `value` at the dotted configuration path `path` in `doc`, creating
/// the sub-documents on the way.
fn set_option(doc: &mut bson::Document, path: &[&str], value: bson::Bson) {
    let (last, parents) = path.split_last().expect("non-empty path");
    let mut cur = doc;
    for key in parents {
        if !matches!(cur.get(*key), Some(bson::Bson::Document(_))) {
            cur.insert(*key, bson::Document::new());
        }
        cur = cur.get_document_mut(*key).expect("just inserted");
    }
    cur.insert(*last, value);
}

/// Sort every level of `doc` by key, as mongod's option map is ordered.
fn sort_options(doc: bson::Document) -> bson::Document {
    let mut pairs: Vec<(String, bson::Bson)> = doc.into_iter().collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    pairs
        .into_iter()
        .map(|(k, v)| match v {
            bson::Bson::Document(d) => (k, bson::Bson::Document(sort_options(d))),
            other => (k, other),
        })
        .collect()
}

/// A fully-resolved run configuration: where to bind, the WiredTiger home, and
/// the storage/oplog/logging knobs. Built from a [`ResolvedConfig`] by
/// [`CliArgs::from_resolved`] after TOML + CLI precedence has been applied. The
/// `--standalone` → `replica_set_name` derivation happens here (post-precedence)
/// so a TOML `[server] standalone = true/false` is honoured and a CLI
/// `--standalone` forces STANDALONE.
#[derive(Debug, Clone, PartialEq)]
pub struct CliArgs {
    pub host: String,
    /// Whether `host` was given (a flag or the file), not defaulted.
    pub host_given: bool,
    pub port: u16,
    pub storage_path: String,
    pub replica_set_name: Option<String>,
    pub require_auth: bool,
    /// `--enable-test-commands` / `[server] enable_test_commands`.
    pub enable_test_commands: bool,
    pub tls: Option<CliTls>,
    /// PITR v2: archive pruned oplog rows to this directory (off by default).
    pub oplog_archive_dir: Option<String>,
    pub log_level: String,
    pub cache_size: String,
    pub log_file_max: String,
    pub session_max: u32,
    pub sync_on_commit: bool,
    pub noop_heartbeat_seconds: f64,
    /// `--oplogMinRetentionHours`: no oplog entry younger than this many
    /// hours is truncated, whatever the oplog's size (mongod's default is 0,
    /// off).
    pub oplog_min_retention_hours: f64,
    /// The oplog's size in megabytes (mongod's `--oplogSize`); `None` takes
    /// mongod's default for the platform.
    pub oplog_size_mb: Option<u64>,
    pub ttl_sweep_seconds: f64,
    /// Storage write-path modes (`--oplog-nonlogged` /
    /// `--data-nonlogged` / `--checkpoint-seconds`). `None` defers to the
    /// matching `SECANTUS_*` env var via `StorageOptions`.
    pub oplog_nonlogged: Option<bool>,
    pub data_nonlogged: Option<bool>,
    pub checkpoint_seconds: Option<u64>,
    /// `--block-compressor` / `[storage] block_compressor`: the compressor for
    /// newly created data tables.
    pub block_compressor: Option<String>,
    /// `--setParameter name=value`, each checked as mongod checks it.
    pub startup_parameters: Vec<(String, bson::Bson)>,
    /// The Unix domain socket; `None` is `--nounixsocket`.
    pub unix_socket: Option<crate::UnixSocketOptions>,
    /// The admin console (`--admin-port` / `--admin-bind`, `[admin]`), when
    /// a port was given; `None` serves none.
    pub admin: Option<crate::AdminOptions>,
}

/// An integer as mongod reads `--filePermissions`, with C's prefixes: a
/// leading `0` is octal and `0x` hexadecimal, so `0777` is 511 and `777` is
/// seven hundred and seventy-seven (measured 8.2.11, 2026-12-01, but for
/// `0x`, which is `strtol`'s).
fn parse_c_int(text: &str) -> Option<i32> {
    let (sign, digits) = match text.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", text),
    };
    let hex = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"));
    let (digits, radix) = match hex {
        Some(hex) => (hex, 16),
        None if digits.len() > 1 && digits.starts_with('0') => (&digits[1..], 8),
        None => (digits, 10),
    };
    if !digits.starts_with(|c: char| c.is_ascii_hexdigit()) {
        return None;
    }
    i32::from_str_radix(&format!("{sign}{digits}"), radix).ok()
}

/// The `--setParameter`s, each parsed as mongod parses it in the order
/// given. `--write-tickets N` is `storageEngineConcurrentWriteTransactions=N`,
/// mongod's own cap on concurrent writes, given first.
fn startup_parameters(cfg: &ResolvedConfig) -> Result<Vec<(String, bson::Bson)>, String> {
    let tickets = cfg
        .write_tickets
        .map(|n| format!("storageEngineConcurrentWriteTransactions={n}"));
    let mut out = Vec::new();
    for arg in tickets.iter().chain(cfg.set_parameters.iter()) {
        let parsed = secantus_commands::params::parse_startup_parameter(
            arg,
            cfg.enable_test_commands,
            &out,
        )?;
        out.push(parsed);
    }
    Ok(out)
}

/// TLS options in plain-data form (the lib's [`TlsOptions`] is not `PartialEq`,
/// which the parser tests want).
#[derive(Debug, Clone, PartialEq)]
pub struct CliTls {
    pub cert_file: String,
    pub key_file: String,
    pub ca_file: Option<String>,
    pub require_client_cert: bool,
}

impl CliArgs {
    /// Build resolved run args from a [`ResolvedConfig`] (TOML + CLI already
    /// layered). Applies the TLS pairing rules and derives `replica_set_name`
    /// from `standalone`. Returns an error string if the TLS options are
    /// inconsistent (mirrors `server.py`'s constructor checks).
    pub fn from_resolved(cfg: &ResolvedConfig) -> Result<Self, String> {
        let tls = build_tls(
            cfg.tls_cert_file.clone(),
            cfg.tls_key_file.clone(),
            cfg.tls_ca_file.clone(),
            cfg.tls_require_client_cert,
        )?;
        Ok(CliArgs {
            host: cfg.host.clone(),
            host_given: cfg.host_given,
            port: cfg.port,
            storage_path: cfg.storage_path.clone(),
            replica_set_name: if cfg.standalone {
                None
            } else {
                Some("secantus".to_string())
            },
            require_auth: cfg.auth,
            enable_test_commands: cfg.enable_test_commands,
            tls,
            oplog_archive_dir: cfg.oplog_archive_dir.clone(),
            log_level: cfg.log_level.clone(),
            cache_size: cfg.cache_size.clone(),
            log_file_max: cfg.log_file_max.clone(),
            session_max: cfg.session_max,
            sync_on_commit: cfg.sync_on_commit,
            noop_heartbeat_seconds: cfg.noop_heartbeat_seconds,
            oplog_min_retention_hours: cfg.oplog_min_retention_hours,
            oplog_size_mb: cfg.oplog_size_mb,
            ttl_sweep_seconds: cfg.ttl_sweep_seconds,
            oplog_nonlogged: cfg.oplog_nonlogged,
            data_nonlogged: cfg.data_nonlogged,
            checkpoint_seconds: cfg.checkpoint_seconds,
            block_compressor: cfg.block_compressor.clone(),
            startup_parameters: startup_parameters(cfg)?,
            unix_socket: cfg.unix_socket.clone(),
            admin: cfg.admin_port.map(|port| crate::AdminOptions {
                bind: cfg.admin_bind.clone(),
                port,
            }),
        })
    }

    /// The `ServerConfig` for `bind`.
    pub fn server_config(&self) -> ServerConfig {
        ServerConfig {
            db_path: Some(self.storage_path.clone()),
            default_bind: !self.host_given,
            replica_set_name: self.replica_set_name.clone(),
            require_auth: self.require_auth,
            enable_test_commands: self.enable_test_commands,
            tls: self.tls.as_ref().map(|t| TlsOptions {
                cert_file: t.cert_file.clone(),
                key_file: t.key_file.clone(),
                ca_file: t.ca_file.clone(),
                require_client_cert: t.require_client_cert,
            }),
            startup_parameters: self.startup_parameters.clone(),
            unix_socket: self.unix_socket.clone(),
            ..ServerConfig::default()
        }
    }

    /// The `host:port` string for `bind`.
    pub fn bind_addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// Apply the TLS pairing rules (cert+key both-or-neither; CA / mandatory-mTLS
/// need cert+key; mandatory-mTLS needs a CA). Shared between CLI-only parsing
/// and the full resolved-config path.
fn build_tls(
    cert_file: Option<String>,
    key_file: Option<String>,
    ca_file: Option<String>,
    require_client_cert: bool,
) -> Result<Option<CliTls>, String> {
    let tls = match (cert_file, key_file) {
        (Some(cert_file), Some(key_file)) => Some(CliTls {
            cert_file,
            key_file,
            ca_file,
            require_client_cert,
        }),
        (None, None) => {
            if ca_file.is_some() {
                return Err("--tls-ca-file requires --tls-cert-file and --tls-key-file".to_string());
            }
            if require_client_cert {
                return Err(
                    "--tls-require-client-cert requires --tls-cert-file and --tls-key-file"
                        .to_string(),
                );
            }
            None
        }
        _ => return Err("--tls-cert-file and --tls-key-file must be passed together".to_string()),
    };
    if let Some(t) = &tls {
        if t.require_client_cert && t.ca_file.is_none() {
            return Err("--tls-require-client-cert requires --tls-ca-file".to_string());
        }
    }
    Ok(tls)
}

/// Outcome of parsing: run the server (with the raw CLI overrides + config
/// path), or print a text and exit cleanly.
/// `--version` output: the version, and the source tree it was built from.
///
/// Two lines on purpose. Line 1 is what almost everyone wants — "what did I
/// install?" — and welding a 40-character hash onto it would punish that
/// common case. Line 2 is for a bug report, where "0.1.0-beta.0" is nearly
/// useless on its own: this repo forbids version bumps in feature PRs, so
/// hundreds of commits share one version string. The tree hash answers
/// "which source produced this binary" exactly.
///
/// The second line is OMITTED, not blank, when the binary was built without
/// git (an sdist, a release tarball) — a `tree:` label with nothing after it
/// would read as a bug rather than an absence.
pub fn version_text(binary: &str) -> String {
    let version = env!("CARGO_PKG_VERSION");
    let tree = option_env!("SECANTUS_SOURCE_TREE").unwrap_or("");
    let origin = option_env!("SECANTUS_SOURCE_ORIGIN").unwrap_or("");
    version_lines(binary, version, tree, origin)
}

/// `version_text` over explicit stamps, so the three shapes are testable.
/// A packaged build has no git tree; it says `source: crates.io` instead, so a
/// bug report still says where the binary came from.
fn version_lines(binary: &str, version: &str, tree: &str, origin: &str) -> String {
    match (tree, origin) {
        ("", "") => format!("{binary} {version}\n"),
        ("", origin) => format!("{binary} {version}\nsource: {origin}\n"),
        (tree, _) => format!("{binary} {version}\ntree: {tree}\n"),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Parsed {
    Run(Box<ParsedRun>),
    /// `--help`: the usage text to print to stdout.
    Help(String),
    /// `--version`: the version line to print to stdout.
    Version(String),
}

/// Parse `args` (NOT including the binary name, i.e. `env::args().skip(1)`).
///
/// Emits a [`ParsedRun`] carrying only the flags the user passed — the TOML
/// file is layered underneath by [`crate::config::resolve`] afterwards.
///
/// Errors are user-facing strings; the bin prints them to stderr with the
/// usage hint and exits 2 (argparse's exit code for bad args).
pub fn parse_args(args: &[String]) -> Result<Parsed, String> {
    let mut config_path: Option<PathBuf> = None;
    let mut o = ConfigOverrides::default();
    // TLS bits are parsed piecemeal, then validated by the resolved-config path;
    // but a CLI-only inconsistency (e.g. `--tls-cert-file` alone) must still be
    // caught here so a bad command line fails before TOML is even read.
    let mut tls_cert_file: Option<String> = None;
    let mut tls_key_file: Option<String> = None;
    let mut tls_ca_file: Option<String> = None;
    let mut tls_require_client_cert = false;
    let mut repair = false;
    let mut bind_ip_all = false;
    let mut no_unix_socket = false;
    let mut unix_socket = crate::UnixSocketOptions::default();
    let mut cmd_line = bson::Document::new();
    let mut startup_error: Option<String> = None;
    let mut journal_compressor: Option<String> = None;
    let mut index_prefix_compression: Option<bool> = None;
    let mut log_path: Option<String> = None;
    let mut log_append = false;
    let mut svc = crate::service::MongodService::default();

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        // Split --flag=value into (--flag, Some(value)).
        let (flag, inline): (&str, Option<String>) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (arg.as_str(), None),
        };
        // A value-bearing flag takes its inline form or the next arg.
        let mut take_value = |name: &str| -> Result<String, String> {
            match &inline {
                Some(v) => Ok(v.clone()),
                None => iter
                    .next()
                    .cloned()
                    .ok_or_else(|| format!("{name} requires a value")),
            }
        };

        match flag {
            "--help" | "-h" => return Ok(Parsed::Help(usage())),
            "--version" => return Ok(Parsed::Version(version_text("secantusd-mdb"))),
            "--config" => {
                let v = take_value("--config")?;
                set_option(&mut cmd_line, &["config"], v.clone().into());
                config_path = Some(PathBuf::from(v));
            }
            // `--bind_ip` is mongod's spelling; a list binds each of its
            // addresses (`bind_listeners`).
            "--host" | "--bind_ip" => {
                let v = take_value(flag)?;
                set_option(&mut cmd_line, &["net", "bindIp"], v.clone().into());
                o.host = Some(v);
            }
            "--bind_ip_all" => bind_ip_all = true,
            "--nounixsocket" => {
                no_unix_socket = true;
                set_option(
                    &mut cmd_line,
                    &["net", "unixDomainSocket", "enabled"],
                    false.into(),
                );
            }
            "--unixSocketPrefix" => {
                let v = take_value(flag)?;
                set_option(
                    &mut cmd_line,
                    &["net", "unixDomainSocket", "pathPrefix"],
                    v.clone().into(),
                );
                unix_socket.prefix = PathBuf::from(v);
            }
            "--filePermissions" => {
                let mode = parse_c_int(&take_value(flag)?).ok_or_else(|| {
                    "Error parsing option \"filePermissions\" as int: \
                     Did not consume whole string."
                        .to_string()
                })?;
                set_option(
                    &mut cmd_line,
                    &["net", "unixDomainSocket", "filePermissions"],
                    mode.into(),
                );
                // `chmod` takes the mode's low twelve bits: -1 is 07777.
                unix_socket.permissions = mode as u32 & 0o7777;
            }
            "--port" => {
                let raw = take_value("--port")?;
                o.port =
                    Some(raw.parse::<u16>().map_err(|_| {
                        format!("--port expects an integer in 0..=65535, got {raw:?}")
                    })?);
                set_option(
                    &mut cmd_line,
                    &["net", "port"],
                    bson::Bson::Int32(i32::from(o.port.unwrap_or_default())),
                );
            }
            // `--dbpath` is mongod's spelling.
            "--storage-path" | "--dbpath" => {
                let v = take_value(flag)?;
                set_option(&mut cmd_line, &["storage", "dbPath"], v.clone().into());
                o.storage_path = Some(v);
            }
            "--log-level" => {
                let lvl = take_value("--log-level")?;
                validate_log_level(&lvl, "secantusd-mdb").map_err(|_| {
                    format!("--log-level must be one of DEBUG/INFO/WARNING/ERROR, got {lvl:?}")
                })?;
                o.log_level = Some(lvl);
            }
            "--cache-size" => o.cache_size = Some(take_value("--cache-size")?),
            "--log-file-max" => o.log_file_max = Some(take_value("--log-file-max")?),
            "--write-tickets" => {
                let raw = take_value("--write-tickets")?;
                o.write_tickets = Some(
                    raw.parse::<usize>()
                        .map_err(|_| format!("--write-tickets: {raw:?} is not a number"))?,
                );
            }
            "--session-max" => {
                let raw = take_value("--session-max")?;
                o.session_max = Some(raw.parse::<u32>().map_err(|_| {
                    format!("--session-max expects a non-negative integer, got {raw:?}")
                })?);
            }
            "--sync-on-commit" => o.sync_on_commit = Some(true),
            "--oplog-nonlogged" => o.oplog_nonlogged = Some(true),
            "--data-nonlogged" => o.data_nonlogged = Some(true),
            "--data-logged" => o.data_nonlogged = Some(false),
            "--checkpoint-seconds" => {
                let raw = take_value("--checkpoint-seconds")?;
                o.checkpoint_seconds = Some(raw.parse::<u64>().map_err(|_| {
                    format!("--checkpoint-seconds expects a non-negative integer, got {raw:?}")
                })?);
            }
            "--block-compressor" => {
                let raw = take_value("--block-compressor")?;
                o.block_compressor = Some(crate::config::block_compressor(&raw)?);
            }
            // mongod's own spelling (RM-10014): the compressor a new
            // collection's table is made with. mongod 8.2.11 takes any value
            // as an argument and refuses all but its four at initialisation:
            // "Compression option must be one of: ...", exit 1.
            "--wiredTigerCollectionBlockCompressor" => {
                let raw = take_value(flag)?;
                if crate::config::MONGOD_BLOCK_COMPRESSORS.contains(&raw.as_str()) {
                    o.block_compressor = Some(raw.clone());
                } else {
                    startup_error.get_or_insert_with(|| {
                        crate::config::MONGOD_COMPRESSOR_REFUSAL.to_string()
                    });
                }
                set_option(
                    &mut cmd_line,
                    &[
                        "storage",
                        "wiredTiger",
                        "collectionConfig",
                        "blockCompressor",
                    ],
                    raw.into(),
                );
            }
            // The journal's compressor, refused as the collection's is.
            "--wiredTigerJournalCompressor" => {
                let raw = take_value(flag)?;
                if crate::config::MONGOD_BLOCK_COMPRESSORS.contains(&raw.as_str()) {
                    journal_compressor = Some(raw.clone());
                } else {
                    startup_error.get_or_insert_with(|| {
                        crate::config::MONGOD_COMPRESSOR_REFUSAL.to_string()
                    });
                }
                set_option(
                    &mut cmd_line,
                    &["storage", "wiredTiger", "engineConfig", "journalCompressor"],
                    raw.into(),
                );
            }
            // A boolean in boost's spellings, refused as a command-line
            // error (mongod 8.2.11's exit code 2, and its message).
            "--wiredTigerIndexPrefixCompression" => {
                let raw = take_value(flag)?;
                let on = match raw.as_str() {
                    "on" | "yes" | "1" | "true" => true,
                    "off" | "no" | "0" | "false" => false,
                    _ => {
                        return Err(format!(
                            "Error parsing command line: the argument ('{raw}') for option \
                             '--wiredTigerIndexPrefixCompression' is invalid. Valid choices \
                             are 'on|off', 'yes|no', '1|0' and 'true|false'"
                        ))
                    }
                };
                index_prefix_compression = Some(on);
                set_option(
                    &mut cmd_line,
                    &["storage", "wiredTiger", "indexConfig", "prefixCompression"],
                    on.into(),
                );
            }
            "--noop-heartbeat-seconds" => {
                let raw = take_value("--noop-heartbeat-seconds")?;
                o.noop_heartbeat_seconds = Some(raw.parse::<f64>().map_err(|_| {
                    format!("--noop-heartbeat-seconds expects a number, got {raw:?}")
                })?);
            }
            "--oplogMinRetentionHours" => {
                let raw = take_value(flag)?;
                let hours = raw
                    .parse::<f64>()
                    .ok()
                    .filter(|h| h.is_finite() && *h >= 0.0)
                    .ok_or_else(|| {
                        format!(
                            "Error parsing option \"oplogMinRetentionHours\" as double: \
                             {raw:?}"
                        )
                    })?;
                o.oplog_min_retention_hours = Some(hours);
                set_option(
                    &mut cmd_line,
                    &["storage", "oplogMinRetentionHours"],
                    bson::Bson::Double(hours),
                );
            }
            "--oplog-size-mb" => {
                let raw = take_value("--oplog-size-mb")?;
                let mb = raw
                    .parse::<u64>()
                    .ok()
                    .filter(|mb| *mb > 0)
                    .ok_or_else(|| {
                        format!("--oplog-size-mb expects a positive integer, got {raw:?}")
                    })?;
                o.oplog_size_mb = Some(mb);
                set_option(
                    &mut cmd_line,
                    &["replication", "oplogSizeMB"],
                    bson::Bson::Int32(i32::try_from(mb).unwrap_or(i32::MAX)),
                );
            }
            "--auth" => {
                set_option(
                    &mut cmd_line,
                    &["security", "authorization"],
                    "enabled".into(),
                );
                o.auth = Some(true);
            }
            "--standalone" => o.standalone = Some(true),
            "--repair" => {
                set_option(&mut cmd_line, &["repair"], true.into());
                repair = true;
            }
            "--enable-test-commands" => o.enable_test_commands = Some(true),
            "--setParameter" => {
                let v = take_value("--setParameter")?;
                if let Some((name, value)) = v.split_once('=') {
                    set_option(&mut cmd_line, &["setParameter", name], value.into());
                }
                o.set_parameters.get_or_insert_with(Vec::new).push(v);
            }
            "--logpath" => {
                let v = take_value(flag)?;
                set_option(&mut cmd_line, &["systemLog", "destination"], "file".into());
                set_option(&mut cmd_line, &["systemLog", "path"], v.clone().into());
                log_path = Some(v);
            }
            "--logappend" => {
                set_option(&mut cmd_line, &["systemLog", "logAppend"], true.into());
                log_append = true;
            }
            // mongod's Windows service options exist on Windows alone; on
            // another platform mongod does not know them, nor does this.
            "--install" if cfg!(windows) => svc.install = true,
            "--reinstall" if cfg!(windows) => svc.reinstall = true,
            "--remove" if cfg!(windows) => svc.remove = true,
            "--service" if cfg!(windows) => svc.service = true,
            "--serviceName"
            | "--serviceDisplayName"
            | "--serviceDescription"
            | "--serviceUser"
            | "--servicePassword"
                if cfg!(windows) =>
            {
                let v = take_value(flag)?;
                let (slot, key) = match flag {
                    "--serviceName" => (&mut svc.name, "serviceName"),
                    "--serviceDisplayName" => (&mut svc.display_name, "displayName"),
                    "--serviceDescription" => (&mut svc.description, "description"),
                    "--serviceUser" => (&mut svc.user, "serviceUser"),
                    _ => (&mut svc.password, "servicePassword"),
                };
                set_option(
                    &mut cmd_line,
                    &["processManagement", "windowsService", key],
                    v.clone().into(),
                );
                *slot = Some(v);
            }
            "--tls-cert-file" => tls_cert_file = Some(take_value("--tls-cert-file")?),
            "--tls-key-file" => tls_key_file = Some(take_value("--tls-key-file")?),
            "--tls-ca-file" => tls_ca_file = Some(take_value("--tls-ca-file")?),
            "--tls-require-client-cert" => tls_require_client_cert = true,
            "--admin-port" => {
                let raw = take_value("--admin-port")?;
                o.admin_port = Some(raw.parse::<u16>().map_err(|_| {
                    format!("--admin-port expects an integer in 0..=65535, got {raw:?}")
                })?);
            }
            "--admin-bind" => {
                let v = take_value("--admin-bind")?;
                if v.trim().is_empty() {
                    return Err("--admin-bind expects an address".to_string());
                }
                o.admin_bind = Some(v);
            }
            "--oplog-archive-dir" => o.oplog_archive_dir = Some(take_value("--oplog-archive-dir")?),
            other => return Err(format!("unknown argument: {other}")),
        }
        // Reject `--auth=yes`-style inline values on boolean / no-value flags.
        if inline.is_some()
            && matches!(
                flag,
                "--auth"
                    | "--bind_ip_all"
                    | "--nounixsocket"
                    | "--standalone"
                    | "--repair"
                    | "--enable-test-commands"
                    | "--sync-on-commit"
                    | "--oplog-nonlogged"
                    | "--data-nonlogged"
                    | "--data-logged"
                    | "--tls-require-client-cert"
                    | "--logappend"
                    | "--install"
                    | "--reinstall"
                    | "--remove"
                    | "--service"
                    | "--help"
                    | "--version"
            )
        {
            return Err(format!("{flag} does not take a value"));
        }
    }

    if no_unix_socket {
        o.unix_socket = Some(None);
    } else if unix_socket != crate::UnixSocketOptions::default() {
        o.unix_socket = Some(Some(unix_socket));
    }

    // mongod's `--bind_ip_all` is `--bind_ip "*"`, whatever `--bind_ip` says
    // and wherever it stands (measured 8.2.11, 2026-11-30).
    if bind_ip_all {
        set_option(&mut cmd_line, &["net", "bindIp"], "*".into());
        o.host = Some("*".to_string());
    }

    // Validate the CLI-only TLS combination up front (a bad command line fails
    // before TOML is read). The resolved-config path re-validates the merged
    // result (a TOML-supplied cert/key still gets checked).
    let cli_tls = build_tls(
        tls_cert_file.clone(),
        tls_key_file.clone(),
        tls_ca_file.clone(),
        tls_require_client_cert,
    )?;
    if let Some(t) = cli_tls {
        o.tls_cert_file = Some(t.cert_file);
        o.tls_key_file = Some(t.key_file);
        o.tls_ca_file = t.ca_file;
        if t.require_client_cert {
            o.tls_require_client_cert = Some(true);
        }
    }

    Ok(Parsed::Run(Box::new(ParsedRun {
        config_path,
        overrides: o,
        repair,
        cmd_line: sort_options(cmd_line),
        startup_error,
        journal_compressor,
        index_prefix_compression,
        log_path,
        log_append,
        windows_service: (svc != crate::service::MongodService::default()).then_some(svc),
    })))
}

/// The `--help` text. Mirrors the wording of `src/secantus/cli.py`.
pub fn usage() -> String {
    format!(
        "\
secantusd-mdb {} — standalone single-node MongoDB-compatible server (Rust)

Flags override values in secantusd.toml; secantusd.toml overrides built-in
defaults.

USAGE:
    secantusd-mdb [OPTIONS]
    secantusd-mdb service install|uninstall|status [...]
                                 Run the server as a background service for
                                 this user (launchd on macOS, systemd on
                                 Linux); see secantusd-mdb service --help
    secantusd-mdb restore [...]  Point-in-time recovery; see
                                 secantusd-mdb restore --help

OPTIONS:
    --config PATH                Path to a secantusd.toml config file. When
                                 omitted, auto-discovers ./secantusd.toml,
                                 ~/.secantus/secantusd.toml,
                                 /etc/secantus/secantusd.toml (and the legacy
                                 secantusdb.toml at each). Passing this flag
                                 disables auto-discovery.
    --host HOST                  Bind address (default: 127.0.0.1); also
                                 --bind_ip, mongod's spelling (a comma list)
    --bind_ip_all                Bind every IPv4 address, whatever --bind_ip
                                 says; the same as --bind_ip '*'
    --nounixsocket               Do not listen on the Unix domain socket
    --unixSocketPrefix DIR       Directory of the Unix domain socket,
                                 mongodb-<port>.sock (default: /tmp)
    --filePermissions MODE       The socket file's mode; octal with a
                                 leading 0 (default: 0700)
    --port PORT                  Bind port; 0 picks an ephemeral port and
                                 prints it on startup (default: 27017)
    --storage-path PATH          WiredTiger home directory; created if missing,
                                 reopened intact across restarts
                                 (default: ./secantus-data); also --dbpath,
                                 mongod's spelling
    --log-level LEVEL            One of DEBUG/INFO/WARNING/ERROR (default: INFO)
    --auth                       Require SCRAM-SHA-256 authentication for
                                 non-handshake commands
    --standalone                 Drop the single-node replica-set advertisement
                                 from the hello reply (drivers see a STANDALONE
                                 topology; change streams need the default)
    --setParameter NAME=VALUE    A server parameter mongod takes only at
                                 startup: localLogicalSessionTimeoutMinutes,
                                 logicalSessionRefreshMillis,
                                 disableLogicalSessionCacheRefresh,
                                 TransactionRecordMinimumLifetimeMinutes.
                                 Repeatable.
    --cache-size SIZE            WiredTiger cache size, unit-suffixed string like
                                 '256M', '1G', '8G' (default: mongod's,
                                 half of the memory left after the first
                                 1 GB and at least 256M; 4G where the
                                 memory cannot be read)
    --log-file-max SIZE          WiredTiger WAL log file_max, unit-suffixed like
                                 '128MB', '1GB', '2GB' (default: 128MB; 2GB is
                                 WT's cap. A log file is allocated in full, so
                                 this is the size of an empty store.)
    --session-max N              WiredTiger session_max — concurrent WT session
                                 cap (default: 1000)
    --block-compressor NAME      Compressor for newly created data tables:
                                 snappy (default, as mongod's), zlib, zstd,
                                 none, or (not on Windows) lz4. An existing
                                 table keeps the one it was created with.
    --wiredTigerCollectionBlockCompressor NAME
                                 mongod's spelling of --block-compressor:
                                 none, snappy, zlib or zstd.
    --wiredTigerJournalCompressor NAME
                                 The journal's compressor, as mongod's:
                                 none, snappy (default), zlib or zstd.
    --wiredTigerIndexPrefixCompression BOOL
                                 Prefix compression for new indexes' tables
                                 (default true), as mongod's.
    --logpath FILE               Write the server's output to FILE, as
                                 mongod's; an existing FILE is renamed aside
                                 with the time unless --logappend is given.
    --logappend                  Add to an existing --logpath file.

Windows service options (Windows only), as mongod's:
    --install                    Register this binary as a Service Control
                                 Manager service that runs the server with
                                 the other options given, and exit. Needs
                                 --logpath, an absolute --dbpath (when one is
                                 given) and an elevated prompt.
    --remove                     Stop and remove the service.
    --reinstall                  --remove, then --install.
    --serviceName NAME           The service's name (default secantusd-mdb).
    --serviceDisplayName NAME    Its display name.
    --serviceDescription TEXT    Its description.
    --serviceUser USER           The account it runs as (default
                                 LocalSystem); a name with no domain is a
                                 local account.
    --servicePassword PASSWORD   That account's password.
    (`secantusd-mdb service install` is the other way to make one.)
    --write-tickets N            The write ticket pool's size, fixed:
                                 --setParameter
                                 storageEngineConcurrentWriteTransactions=N.
                                 By default mongod's throughput probing sizes
                                 the read and write pools.
    --sync-on-commit             Fsync the WT log on every transaction commit
                                 (closes the writeConcern j:true durability gap
                                 at a throughput cost; off by default)
    --oplog-nonlogged            Create oplog tables log=(enabled=false) —
                                 checkpoint-durable only. Measurement/ephemeral
                                 use; a crash can lose the oplog tail. Needs
                                 --data-logged: refused on the default store,
                                 whose data is recovered from the oplog
                                 (default: off, or SECANTUS_OPLOG_NONLOGGED)
    --data-nonlogged             mongod's split: WAL-log only the oplog; data
                                 tables recover by oplog replay from the last
                                 stable checkpoint, and keep the history a
                                 snapshot read at a past time reads. Create-time
                                 for fresh stores; an existing store keeps its
                                 recorded mode (default: on)
    --data-logged                WAL-log the data tables too: no oplog replay
                                 on recovery, and no history, so a snapshot
                                 read at a past time is refused
    --checkpoint-seconds S       Seconds between checkpoints. A checkpoint is
                                 what trims the log, and under --data-nonlogged
                                 what makes the data durable
                                 (default: 60, or SECANTUS_CHECKPOINT_SECONDS)
    --noop-heartbeat-seconds S   Emit a periodic {{op:'n'}} oplog heartbeat every
                                 S seconds so quiet change-stream cursors keep
                                 their resume token inside the retention window.
                                 0 = disabled (default)
    --oplogMinRetentionHours H   Hours of oplog to keep whatever its size
                                 (mongod's flag; fractions allowed; default: 0,
                                 off: the oplog is held to its size alone)
    --oplog-size-mb N            Oplog size in megabytes, a new store's only
                                 (mongod's --oplogSize; default: 192 on macOS,
                                 else 5% of the free disk, 990 to 51200)
    --oplog-archive-dir DIR      PITR v2: archive pruned oplog rows here before
                                 they are dropped, so recovery can reach a time
                                 before the live oplog floor (off by default)
    --tls-cert-file PATH         PEM server certificate chain (with
                                 --tls-key-file, enables TLS)
    --tls-key-file PATH          PEM private key matching --tls-cert-file
    --tls-ca-file PATH           PEM CA bundle to verify client certs (mTLS)
    --tls-require-client-cert    Reject clients without a valid X.509 cert;
                                 requires --tls-ca-file
    --admin-port PORT            Serve the admin console (a web page for
                                 browsing this server) on PORT; 0 picks an
                                 ephemeral port. Its address is printed on
                                 startup with the token that opens it, made
                                 anew each start. With --auth the console
                                 then asks for a database user and password,
                                 and shows what that user may see. Off
                                 unless given
    --admin-bind ADDR            The address the admin console binds
                                 (default: 127.0.0.1). It is plain HTTP: keep
                                 it on loopback, or behind something that is
                                 not. No effect without --admin-port
    --repair                     Repair the store at --storage-path and exit:
                                 verify every table, salvage one that fails,
                                 rebuild the indexes of the collections it held,
                                 as mongod --repair does. Exits 0 when done
    --version                    Print the version and exit
    -h, --help                   Print this help and exit
",
        env!("CARGO_PKG_VERSION")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_lines_say_where_the_build_came_from() {
        assert_eq!(version_lines("b", "1", "", ""), "b 1\n");
        assert_eq!(version_lines("b", "1", "abc", ""), "b 1\ntree: abc\n");
        assert_eq!(
            version_lines("b", "1", "", "crates.io"),
            "b 1\nsource: crates.io\n"
        );
        // A checkout's tree hash wins: it is the more specific answer.
        assert_eq!(
            version_lines("b", "1", "abc", "crates.io"),
            "b 1\ntree: abc\n"
        );
    }

    fn parse(words: &[&str]) -> Result<Parsed, String> {
        let owned: Vec<String> = words.iter().map(|s| s.to_string()).collect();
        parse_args(&owned)
    }

    #[test]
    fn cmd_line_names_each_option_under_its_mongod_path() {
        let pr = match parse(&[
            "--storage-path",
            "D",
            "--port=27031",
            "--auth",
            "--oplog-nonlogged",
        ])
        .unwrap()
        {
            Parsed::Run(pr) => pr,
            other => panic!("expected Run, got {other:?}"),
        };
        assert_eq!(
            pr.cmd_line,
            bson::doc! {
                "net": {"port": 27031},
                "security": {"authorization": "enabled"},
                "storage": {"dbPath": "D"},
            }
        );
    }

    #[test]
    fn mongods_dbpath_and_bind_ip_spellings() {
        let a = run(&["--dbpath", "/d", "--bind_ip=127.0.0.2"]);
        assert_eq!(a.storage_path, "/d");
        assert_eq!(a.host, "127.0.0.2");
        let pr = match parse(&["--dbpath=/d", "--bind_ip", "127.0.0.2"]).unwrap() {
            Parsed::Run(pr) => pr,
            other => panic!("expected Run, got {other:?}"),
        };
        // Reported under the same mongod paths as --storage-path / --host.
        assert_eq!(
            pr.cmd_line,
            bson::doc! {"net": {"bindIp": "127.0.0.2"}, "storage": {"dbPath": "/d"}}
        );
        // A list is taken whole, as mongod takes it; `bind` binds each.
        assert_eq!(run(&["--bind_ip", "127.0.0.1,::1"]).host, "127.0.0.1,::1");
        assert!(parse(&["--dbpath"])
            .unwrap_err()
            .contains("--dbpath requires a value"));
    }

    /// mongod 8.2.11's own answers (measured 2026-12-01).
    #[test]
    fn file_permissions_are_read_as_c_reads_an_integer() {
        for (text, want) in [
            ("0777", Some(0o777)),
            ("777", Some(777)),
            ("0", Some(0)),
            ("01000", Some(512)),
            ("-1", Some(-1)),
            ("0o700", None),
            ("abc", None),
            ("", None),
            ("-", None),
            ("08", None),
        ] {
            assert_eq!(parse_c_int(text), want, "{text:?}");
        }
    }

    /// mongod 8.2.11 (measured 2026-11-30): `--bind_ip_all` is `bindIp: "*"`
    /// on either side of a `--bind_ip`, and takes no value.
    #[test]
    fn bind_ip_all_wins_over_bind_ip() {
        for words in [
            &["--bind_ip_all"][..],
            &["--bind_ip_all", "--bind_ip", "127.0.0.1"],
            &["--bind_ip", "127.0.0.1", "--bind_ip_all"],
        ] {
            assert_eq!(run(words).host, "*");
            match parse(words).unwrap() {
                Parsed::Run(pr) => assert_eq!(pr.cmd_line, bson::doc! {"net": {"bindIp": "*"}}),
                other => panic!("expected Run, got {other:?}"),
            }
        }
        assert!(parse(&["--bind_ip_all=true"])
            .unwrap_err()
            .contains("does not take a value"));
    }

    /// Any bind option, the default address included, turns mongod's
    /// bound-to-localhost warning off.
    #[test]
    fn a_bind_option_is_not_the_default_bind() {
        assert!(run(&[]).server_config().default_bind);
        for words in [
            &["--bind_ip_all"][..],
            &["--bind_ip", "127.0.0.1"],
            &["--host", "localhost"],
        ] {
            assert!(!run(words).server_config().default_bind, "{words:?}");
        }
    }

    /// Parse into a [`ParsedRun`], then resolve with no TOML file so the result
    /// reflects CLI-over-defaults (the common test path).
    fn run(words: &[&str]) -> CliArgs {
        let pr = match parse(words).expect("parse should succeed") {
            Parsed::Run(pr) => pr,
            other => panic!("expected Run, got {other:?}"),
        };
        let mut cfg = ResolvedConfig::default();
        pr.overrides.apply_to_for_test(&mut cfg);
        CliArgs::from_resolved(&cfg).expect("resolved config should be valid")
    }

    // A tiny test shim so we don't need to expose `ConfigOverrides::apply_to`.
    impl ConfigOverrides {
        fn apply_to_for_test(&self, base: &mut ResolvedConfig) {
            // Re-use the real precedence application via config::resolve would
            // need a file; instead round-trip through resolve with no file by
            // constructing directly. Simplest: mirror the public resolve path.
            let (cfg, _src) = crate::config::resolve(None, self).expect("resolve without file");
            *base = cfg;
        }
    }

    #[test]
    fn defaults() {
        let a = run(&[]);
        assert_eq!(a.host, "127.0.0.1");
        assert_eq!(a.port, 27017);
        assert_eq!(a.storage_path, "./secantus-data");
        assert_eq!(a.replica_set_name.as_deref(), Some("secantus"));
        assert!(!a.require_auth);
        assert!(a.tls.is_none());
        assert_eq!(a.log_level, "INFO");
        assert_eq!(a.cache_size, crate::config::mongod_default_cache_size());
        assert_eq!(a.session_max, 1000);
        assert!(!a.sync_on_commit);
        assert_eq!(a.noop_heartbeat_seconds, 0.0);
        assert_eq!(a.oplog_min_retention_hours, 0.0);
        assert_eq!(a.oplog_size_mb, None);
        assert_eq!(a.ttl_sweep_seconds, 60.0);
    }

    #[test]
    fn the_admin_console_is_asked_for_by_its_port() {
        assert_eq!(run(&[]).admin, None);
        // An address alone asks for no console.
        assert_eq!(run(&["--admin-bind", "0.0.0.0"]).admin, None);
        assert_eq!(
            run(&["--admin-port", "0"]).admin,
            Some(crate::AdminOptions {
                bind: "127.0.0.1".to_string(),
                port: 0,
            })
        );
        assert_eq!(
            run(&["--admin-port=8081", "--admin-bind=::1"]).admin,
            Some(crate::AdminOptions {
                bind: "::1".to_string(),
                port: 8081,
            })
        );
        for bad in [
            &["--admin-port"][..],
            &["--admin-port", "x"],
            &["--admin-port", "70000"],
            &["--admin-port", "-1"],
            &["--admin-bind"],
            &["--admin-bind", ""],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        // The flags are in the help.
        let Ok(Parsed::Help(help)) = parse(&["--help"]) else {
            panic!("--help did not parse");
        };
        assert!(help.contains("--admin-port PORT"));
        assert!(help.contains("--admin-bind ADDR"));
        assert!(help.contains("With --auth the console"));
    }

    #[test]
    fn space_and_equals_forms() {
        let a = run(&["--host", "0.0.0.0", "--port=27018", "--storage-path=/tmp/x"]);
        assert_eq!(a.host, "0.0.0.0");
        assert_eq!(a.port, 27018);
        assert_eq!(a.storage_path, "/tmp/x");
    }

    #[test]
    fn port_zero_is_ephemeral() {
        assert_eq!(run(&["--port", "0"]).port, 0);
    }

    #[test]
    fn bad_port_rejected() {
        assert!(parse(&["--port", "notaport"]).is_err());
        assert!(parse(&["--port", "70000"]).is_err());
        assert!(parse(&["--port"]).is_err());
    }

    #[test]
    fn auth_and_standalone_flags() {
        let a = run(&["--auth", "--standalone"]);
        assert!(a.require_auth);
        assert_eq!(a.replica_set_name, None);
    }

    #[test]
    fn boolean_flag_rejects_inline_value() {
        assert!(parse(&["--auth=yes"]).is_err());
        assert!(parse(&["--standalone=1"]).is_err());
        assert!(parse(&["--sync-on-commit=1"]).is_err());
        assert!(
            parse(&["--oplog-async"]).is_err(),
            "the asynchronous oplog is gone"
        );
        assert!(parse(&["--oplog-nonlogged=1"]).is_err());
        assert!(parse(&["--data-nonlogged=1"]).is_err());
    }

    #[test]
    fn storage_mode_flags_default_to_env_deferral() {
        // No flag passed → None → StorageOptions defers to the SECANTUS_* env.
        let a = run(&[]);
        assert_eq!(a.oplog_nonlogged, None);
        assert_eq!(a.data_nonlogged, None);
        assert_eq!(a.checkpoint_seconds, None);
    }

    #[test]
    fn storage_mode_flags_resolve() {
        let a = run(&[
            "--oplog-nonlogged",
            "--data-nonlogged",
            "--checkpoint-seconds",
            "15",
        ]);
        assert_eq!(a.oplog_nonlogged, Some(true));
        assert_eq!(a.data_nonlogged, Some(true));
        assert_eq!(a.checkpoint_seconds, Some(15));
        assert_eq!(run(&["--data-logged"]).data_nonlogged, Some(false));
    }

    #[test]
    fn block_compressor_flag_is_validated() {
        let a = run(&["--block-compressor", "zlib"]);
        assert_eq!(a.block_compressor.as_deref(), Some("zlib"));
        assert_eq!(run(&[]).block_compressor, None);
        assert_eq!(
            run(&["--block-compressor", "zstd"])
                .block_compressor
                .as_deref(),
            Some("zstd")
        );
        assert_eq!(
            parse(&["--block-compressor", "lz4"]).is_ok(),
            !cfg!(windows),
            "lz4 is linked everywhere but Windows"
        );
        assert!(parse(&["--block-compressor", "brotli"]).is_err());
    }

    /// mongod's `--logpath` / `--logappend` (everywhere) and its Windows
    /// service options (Windows only), under mongod's option paths.
    #[test]
    fn logpath_and_the_windows_service_options() {
        let pr = match parse(&["--logpath", "L", "--logappend"]).unwrap() {
            Parsed::Run(pr) => pr,
            other => panic!("{other:?}"),
        };
        assert_eq!(pr.log_path.as_deref(), Some("L"));
        assert!(pr.log_append);
        assert_eq!(
            pr.cmd_line,
            bson::doc! {"systemLog": {"destination": "file", "logAppend": true, "path": "L"}}
        );
        assert!(parse(&["--logappend=1"]).is_err());
        let svc = parse(&["--install", "--serviceName", "db1", "--servicePassword=p"]);
        if cfg!(windows) {
            let pr = match svc.unwrap() {
                Parsed::Run(pr) => pr,
                other => panic!("{other:?}"),
            };
            let svc = pr.windows_service.expect("the service options");
            assert!(svc.install);
            assert_eq!(svc.name.as_deref(), Some("db1"));
            assert_eq!(svc.password.as_deref(), Some("p"));
            assert_eq!(
                pr.cmd_line,
                bson::doc! {"processManagement": {"windowsService": {
                "serviceName": "db1", "servicePassword": "p"}}}
            );
        } else {
            assert_eq!(svc.unwrap_err(), "unknown argument: --install");
        }
    }

    /// mongod's `--wiredTigerCollectionBlockCompressor` (RM-10014): its four
    /// values set the compressor; any other parses and is refused at
    /// initialisation with mongod 8.2.11's message.
    #[test]
    fn mongods_collection_block_compressor_flag() {
        for name in ["none", "snappy", "zlib", "zstd"] {
            let pr = match parse(&["--wiredTigerCollectionBlockCompressor", name]).unwrap() {
                Parsed::Run(pr) => pr,
                other => panic!("{other:?}"),
            };
            assert_eq!(pr.overrides.block_compressor.as_deref(), Some(name));
            assert_eq!(pr.startup_error, None);
            assert_eq!(
                pr.cmd_line,
                bson::doc! {"storage": {"wiredTiger": {"collectionConfig": {"blockCompressor": name}}}}
            );
        }
        for name in ["lz4", "bogus", ""] {
            let pr =
                match parse(&[&format!("--wiredTigerCollectionBlockCompressor={name}")]).unwrap() {
                    Parsed::Run(pr) => pr,
                    other => panic!("{other:?}"),
                };
            assert_eq!(
                pr.startup_error.as_deref(),
                Some("Compression option must be one of: 'none', 'snappy', 'zlib', or 'zstd'")
            );
        }
    }

    #[test]
    fn bad_checkpoint_seconds_rejected() {
        assert!(parse(&["--checkpoint-seconds", "-5"]).is_err());
        assert!(parse(&["--checkpoint-seconds", "abc"]).is_err());
        assert!(parse(&["--checkpoint-seconds"]).is_err());
    }

    #[test]
    fn unknown_flag_rejected() {
        let err = parse(&["--bogus"]).unwrap_err();
        assert!(err.contains("--bogus"), "{err}");
    }

    #[test]
    fn new_scalar_flags_resolve() {
        let a = run(&[
            "--log-level",
            "DEBUG",
            "--cache-size",
            "512M",
            "--session-max",
            "200",
            "--sync-on-commit",
            "--noop-heartbeat-seconds",
            "1.5",
            "--oplogMinRetentionHours",
            "1.5",
            "--oplog-size-mb",
            "500",
        ]);
        assert_eq!(a.log_level, "DEBUG");
        assert_eq!(a.cache_size, "512M");
        assert_eq!(a.session_max, 200);
        assert!(a.sync_on_commit);
        assert_eq!(a.noop_heartbeat_seconds, 1.5);
        assert_eq!(a.oplog_min_retention_hours, 1.5);
        assert_eq!(a.oplog_size_mb, Some(500));
    }

    #[test]
    fn bad_log_level_rejected() {
        assert!(parse(&["--log-level", "TRACE"]).is_err());
    }

    #[test]
    fn bad_numeric_flags_rejected() {
        assert!(parse(&["--session-max", "-1"]).is_err());
        assert!(parse(&["--oplog-size-mb", "x"]).is_err());
        assert!(parse(&["--oplog-size-mb", "0"]).is_err());
        assert!(parse(&["--noop-heartbeat-seconds", "abc"]).is_err());
    }

    #[test]
    fn config_flag_captured() {
        let pr = match parse(&["--config", "/tmp/foo.toml"]).unwrap() {
            Parsed::Run(pr) => pr,
            other => panic!("expected Run, got {other:?}"),
        };
        assert_eq!(
            pr.config_path.as_deref(),
            Some(PathBuf::from("/tmp/foo.toml").as_path())
        );
    }

    #[test]
    fn tls_pairing_enforced() {
        assert!(parse(&["--tls-cert-file", "c.pem"]).is_err());
        assert!(parse(&["--tls-key-file", "k.pem"]).is_err());
        assert!(parse(&["--tls-ca-file", "ca.pem"]).is_err());
        assert!(parse(&["--tls-require-client-cert"]).is_err());
        assert!(parse(&[
            "--tls-cert-file",
            "c.pem",
            "--tls-key-file",
            "k.pem",
            "--tls-require-client-cert",
        ])
        .is_err());
    }

    #[test]
    fn tls_full_set() {
        let a = run(&[
            "--tls-cert-file",
            "c.pem",
            "--tls-key-file",
            "k.pem",
            "--tls-ca-file",
            "ca.pem",
            "--tls-require-client-cert",
        ]);
        let cfg = a.server_config();
        assert!(cfg.tls.is_some());
        let t = a.tls.expect("tls should be configured");
        assert_eq!(t.cert_file, "c.pem");
        assert_eq!(t.key_file, "k.pem");
        assert_eq!(t.ca_file.as_deref(), Some("ca.pem"));
        assert!(t.require_client_cert);
    }

    #[test]
    fn help_and_version() {
        assert!(matches!(parse(&["--help"]).unwrap(), Parsed::Help(_)));
        assert!(matches!(parse(&["-h"]).unwrap(), Parsed::Help(_)));
        match parse(&["--version"]).unwrap() {
            Parsed::Version(v) => assert!(v.starts_with("secantusd-mdb ")),
            other => panic!("expected Version, got {other:?}"),
        }
    }

    #[test]
    fn bind_addr_formats() {
        assert_eq!(run(&["--port", "0"]).bind_addr(), "127.0.0.1:0");
        assert_eq!(
            run(&["--host", "0.0.0.0", "--port", "27018"]).bind_addr(),
            "0.0.0.0:27018"
        );
    }

    /// `--setParameter` takes mongod's startup-only session parameters,
    /// repeated, in either form, and reaches the server's configuration.
    #[test]
    fn set_parameter_reaches_the_server_config() {
        let args = run(&[
            "--setParameter",
            "TransactionRecordMinimumLifetimeMinutes=0",
            "--setParameter=disableLogicalSessionCacheRefresh=true",
        ]);
        assert_eq!(
            args.server_config().startup_parameters,
            vec![
                (
                    "TransactionRecordMinimumLifetimeMinutes".to_string(),
                    bson::Bson::Int32(0)
                ),
                (
                    "disableLogicalSessionCacheRefresh".to_string(),
                    bson::Bson::Boolean(true)
                ),
            ]
        );
        let pr = match parse(&["--setParameter", "nope=1"]).unwrap() {
            Parsed::Run(pr) => pr,
            other => panic!("expected Run, got {other:?}"),
        };
        let (cfg, _) = crate::config::resolve(None, &pr.overrides).unwrap();
        assert_eq!(
            CliArgs::from_resolved(&cfg),
            Err("Unknown --setParameter 'nope'".to_string())
        );
    }
}
