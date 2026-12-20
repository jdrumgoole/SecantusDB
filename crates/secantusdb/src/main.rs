//! `secantusd-mdb` — the standalone Rust server binary (R7).
//!
//! The non-Python entry point over the same crates the embedded
//! `_secantus_server` handle (R6) uses: parse args → open the WiredTiger
//! `secantus_storage::Storage` → wrap in the R4b `StorageAdapter` →
//! `secantus_server::bind` → print the bound address → block until
//! SIGINT/SIGTERM → clean stop. Startup mirrors `secantus-server-py`'s
//! constructor so both entry points drive an identical server.

// Fast global allocator — BSON materialization drives heavy alloc churn
// (tasks/rust-perf-findings.md, Finding 1); mimalloc cuts it across all paths.
// Behind the default `mimalloc` feature so the PGO **instrumented** stage-1 build
// can be built with `--no-default-features` (system allocator). Instrumenting
// mimalloc's own allocator internals crashes on arm64 macOS: the LLVM profiling
// counter update (`__llvm_profile_instrument_target`) runs *inside* mimalloc's
// first page allocation and re-enters the half-initialized global allocator
// (EXC_BAD_ACCESS). The optimized stage-3 build (and the shipped binary) keep
// mimalloc; the collected profile is only a hint, so the allocator mismatch
// between the stages is harmless.
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bson::Timestamp;
use secantus_commands::{CursorRegistry, Storage as CmdStorage};
use secantus_server::args::{parse_args, CliArgs, Parsed};
use secantus_server::config::resolve;
use secantus_server::{bind, UnixSocketError};
use secantus_storage::{
    mongod_engine_config, mongod_message_config, wt_config, Storage, StorageOptions,
};
use secantus_storage_adapter::StorageAdapter;

const RESTORE_HELP: &str = "\
Usage: secantusd-mdb restore --source PATH --target-dir PATH [--to-timestamp SECS[,ORD]]

Point-in-time recovery: rebuild a fresh data directory as the database was at a
target time by replaying a stopped server's oplog forward. The source must be a
stopped server's data directory or an extracted backup (a live data directory
can't be opened — WiredTiger holds a single-writer lock). Start a new server on
--target-dir afterwards.

  --source PATH         Stopped server's data dir (or extracted backup archive).
  --target-dir PATH     Fresh directory to rebuild into.
  --to-timestamp S[,O]  Recover to this cluster timestamp (seconds, optional
                        ordinal). Omit to replay the whole oplog ('latest').
  --preserve-oplog      Carry the replayed oplog onto the restored directory so a
                        change stream there can resume from before the restore
                        point. Default: a fresh oplog timeline (like mongorestore).
  --help                Show this help.
";

/// Unblock SIGINT / SIGTERM in the calling thread and give them their
/// default disposition (the `ctrlc` handler installed next replaces it).
/// POSIX only: Windows has no signal mask or inherited dispositions.
#[cfg(unix)]
fn reset_stop_signals() {
    // SAFETY: plain libc calls on a zeroed sigset, made before any other
    // thread exists.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in [libc::SIGINT, libc::SIGTERM] {
            libc::sigaddset(&mut set, sig);
            libc::signal(sig, libc::SIG_DFL);
        }
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
}

#[cfg(not(unix))]
fn reset_stop_signals() {}

/// How the server is run: by hand (a console Ctrl event or a signal stops
/// it), or as the Windows service, whose control handler owns the stop
/// channel and is told when the server is listening.
#[derive(Default)]
struct Hooks {
    /// The service's stop channel; `None` installs the `ctrlc` handler.
    stop: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    /// Called once the server is listening.
    ready: Option<Box<dyn FnOnce() + Send>>,
}

/// The Windows service's body: the server with the SCM's stop channel. No
/// `ctrlc` handler is installed: a service gets the console's LOGOFF event
/// when any user logs off, and `ctrlc` answers every console event, so it
/// would stop the database; mongod removes its Ctrl handler as a service.
#[cfg(windows)]
fn serve_as_service(args: &[String], run: secantus_server::service::scm::ServiceRun) -> u8 {
    serve(
        args,
        Hooks {
            stop: Some(run.stop),
            ready: Some(run.ready),
        },
    )
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    // `service run`: how the Windows Service Control Manager starts the
    // service `service install` registered.
    #[cfg(windows)]
    if argv.first().map(String::as_str) == Some("service")
        && argv.get(1).map(String::as_str) == Some("run")
    {
        return match secantus_server::service::scm::run_service(&argv[2..], serve_as_service) {
            Ok(code) => ExitCode::from(code),
            Err(msg) => {
                eprintln!("secantusd-mdb service run: {msg}");
                ExitCode::FAILURE
            }
        };
    }
    // `--service`: how the SCM starts a service mongod's `--install`
    // registered (RM-10021). The server's own options follow, as mongod's.
    #[cfg(windows)]
    if argv.iter().any(|a| a == "--service") {
        return match secantus_server::service::scm::run_mongod_service(&argv, serve_as_service) {
            Ok(code) => ExitCode::from(code),
            Err(msg) => {
                eprintln!("secantusd-mdb --service: {msg}");
                ExitCode::FAILURE
            }
        };
    }
    // `service install|uninstall|status`: run this binary as a background
    // service under launchd / systemd / the Windows Service Control Manager
    // (secantus_server::service).
    if argv.first().map(String::as_str) == Some("service") {
        return match secantus_server::service::run(&argv[1..]) {
            Ok(code) => ExitCode::from(code),
            Err(msg) => {
                eprintln!("secantusd-mdb service: {msg}");
                ExitCode::FAILURE
            }
        };
    }
    if argv.first().map(String::as_str) == Some("restore") {
        return match run_restore(&argv[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("secantusd-mdb restore: {msg}");
                ExitCode::from(2)
            }
        };
    }
    ExitCode::from(serve(&argv, Hooks::default()))
}

/// Run the server with these options; the process's exit code.
fn serve(argv: &[String], hooks: Hooks) -> u8 {
    let parsed = match parse_args(argv) {
        Ok(Parsed::Run(pr)) => pr,
        Ok(Parsed::Help(text)) | Ok(Parsed::Version(text)) => {
            print!("{text}");
            return 0;
        }
        Err(msg) => {
            eprintln!("secantusd-mdb: {msg}");
            eprintln!("Try 'secantusd-mdb --help' for usage.");
            // argparse's exit code for bad arguments, matching the Python CLI.
            return 2;
        }
    };
    // A value mongod parses but refuses when it initialises: its message,
    // and its exit code 1 (RM-10014).
    if let Some(msg) = &parsed.startup_error {
        eprintln!("secantusd-mdb: {msg}");
        return 1;
    }
    // mongod's journal compressor and index prefix compression, through the
    // storage layer's create-time hooks (RM-10014), written before the
    // server starts a thread, as `--block-compressor`'s is in `run`.
    if let Some(name) = &parsed.journal_compressor {
        std::env::set_var("SECANTUS_JOURNAL_COMPRESSOR", name);
    }
    if let Some(on) = parsed.index_prefix_compression {
        std::env::set_var("SECANTUS_INDEX_PREFIX_COMPRESSION", on.to_string());
    }

    // What `getCmdLineOpts` reports: the command line as the process was
    // started, and the options it gave (RM-425).
    secantus_commands::diagnostics::set_command_line(
        std::env::args().collect(),
        parsed.cmd_line.clone(),
    );

    // Layer the TOML file (explicit --config or auto-discovered) underneath the
    // CLI flags, then derive the resolved run args (TLS pairing + standalone →
    // replica_set_name). A config error (missing file, unknown key/table,
    // malformed TOML, inconsistent TLS) exits 2 like a bad argument.
    let (cfg, source) = match resolve(parsed.config_path.as_deref(), &parsed.overrides) {
        Ok(pair) => pair,
        Err(msg) => {
            eprintln!("secantusd-mdb: {msg}");
            return 2;
        }
    };
    let cli = match CliArgs::from_resolved(&cfg) {
        Ok(cli) => cli,
        Err(msg) => {
            eprintln!("secantusd-mdb: {msg}");
            return 2;
        }
    };

    // mongod's `--logpath`: the output goes to the file from here on. As
    // mongod sets up its log before it acts on a service option, an
    // install's own lines go there too; a relative store is refused first.
    let refused_store = parsed.windows_service.as_ref().is_some_and(|svc| {
        secantus_server::service::relative_store(svc, parsed.overrides.storage_path.as_deref())
    });
    if let Some(path) = parsed.log_path.as_ref().filter(|_| !refused_store) {
        if let Err(msg) =
            secantus_server::service::log_to_file(std::path::Path::new(path), parsed.log_append)
        {
            eprintln!("secantusd-mdb: {msg}");
            return 1;
        }
    }
    // mongod's `--install` / `--reinstall` / `--remove` (RM-10021): act on
    // the service and exit, as mongod does. `--service` runs on as the
    // server.
    if let Some(svc) = &parsed.windows_service {
        use secantus_server::service::MongodServiceVerb;
        if svc.verb().is_some_and(|v| v != MongodServiceVerb::Run) {
            let default_store = std::env::current_dir()
                .map(|d| d.join(&cli.storage_path))
                .unwrap_or_else(|_| std::path::PathBuf::from(&cli.storage_path));
            return secantus_server::service::mongod_service(
                svc,
                argv,
                parsed.log_path.is_some(),
                parsed.overrides.storage_path.as_deref(),
                &default_store,
            );
        }
    }

    // Initialise logging to the resolved level BEFORE opening storage, so any
    // startup log records honour --log-level. `env_logger`'s default filter is
    // the resolved level; an explicit RUST_LOG still wins if the user sets it.
    init_logger(&cli.log_level);
    if let Some(src) = &source {
        log::info!("loaded config from {}", src.display());
    }

    if parsed.repair {
        return match run_repair(&cli) {
            Ok(()) => 0,
            Err(msg) => {
                eprintln!("secantusd-mdb: {msg}");
                // mongod's exit code for a repair that could not finish
                // (`EXIT_UNCAUGHT`, measured 8.2.11 on a missing --dbpath).
                100
            }
        };
    }

    match run(cli, hooks) {
        Ok(()) => 0,
        Err(Failure { message, code }) => {
            eprintln!("secantusd-mdb: {message}");
            code
        }
    }
}

/// Why the server did not start, or did not stop cleanly, and the code to
/// exit with: 1 unless mongod's own is known.
struct Failure {
    message: String,
    code: u8,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Failure { message, code: 1 }
    }
}

/// Initialise `env_logger` with `level` (DEBUG/INFO/WARNING/ERROR from
/// --log-level) as the default filter. `RUST_LOG`, if set, overrides. Maps the
/// Python `logging` level names onto `log::LevelFilter` (`WARNING` → `Warn`).
fn init_logger(level: &str) {
    let filter = match level {
        "DEBUG" => log::LevelFilter::Debug,
        "INFO" => log::LevelFilter::Info,
        "WARNING" => log::LevelFilter::Warn,
        "ERROR" => log::LevelFilter::Error,
        // Unreachable — validated at parse time — but default to Info.
        _ => log::LevelFilter::Info,
    };
    env_logger::Builder::from_env(env_logger::Env::default())
        .filter_level(filter)
        .format_timestamp_secs()
        .init();
}

fn run(cli: CliArgs, hooks: Hooks) -> Result<(), Failure> {
    // mongod checks this, and exits 1, before it opens its store (8.2.11,
    // measured 2026-12-01).
    #[cfg(unix)]
    if let Some(socket) = cli.unix_socket.as_ref().filter(|s| !s.prefix.is_dir()) {
        return Err(format!("{} must be a directory", socket.prefix.display()).into());
    }
    // `--block-compressor`: the compressor for newly created data tables, set
    // through the storage layer's `SECANTUS_DATA_TABLE_EXTRA` create-time hook
    // (WiredTiger takes the last duplicate key, so this overrides the lz4
    // default). Done FIRST, while this is the only thread: the signal handler
    // below starts one, and the environment is not to be written once another
    // thread may read it. An explicit SECANTUS_DATA_TABLE_EXTRA is kept and
    // the compressor appended after it.
    if let Some(compressor) = &cli.block_compressor {
        // `none` verbatim, as mongod writes it into the table's creation
        // string; WiredTiger reads it as no compressor (RM-10014).
        let clause = format!("block_compressor={compressor}");
        let merged = match std::env::var("SECANTUS_DATA_TABLE_EXTRA") {
            Ok(prior) if !prior.is_empty() => format!("{prior},{clause}"),
            _ => clause,
        };
        std::env::set_var("SECANTUS_DATA_TABLE_EXTRA", merged);
    }
    // Take back SIGINT / SIGTERM, then install the stop handler, BEFORE
    // opening storage or announcing readiness. A parent may leave SIGTERM
    // blocked or ignored (both survive exec), and with the handler installed
    // after the "listening on" line a SIGTERM sent the moment a harness saw
    // that line hit the default disposition and killed the process with no
    // close-checkpoint -- the window `secantusd-pg` had until batch 57. A stop
    // requested during startup is honoured once the server is up.
    reset_stop_signals();
    let (tx, rx) = match hooks.stop {
        Some(channel) => channel,
        None => {
            let (tx, rx) = mpsc::channel::<()>();
            let handler_tx = tx.clone();
            ctrlc::set_handler(move || {
                let _ = handler_tx.send(());
            })
            .map_err(|e| format!("failed to install signal handler: {e}"))?;
            (tx, rx)
        }
    };
    // The `shutdown` command stops the server the way a signal does (RM-724).
    let command_tx = tx;

    // WiredTiger requires the home directory to exist; create it so any path
    // "just works" (matching the embedded handle).
    std::fs::create_dir_all(&cli.storage_path)
        .map_err(|e| format!("failed to create storage dir {}: {e}", cli.storage_path))?;

    let opts = storage_options(&cli);
    let mut storage = Storage::open_with_options(&cli.storage_path, &opts)
        .map_err(|e| format!("failed to open storage at {}: {e:?}", cli.storage_path))?;
    // SECANTUS_DISABLE_OPLOG=1 turns oplog emission off entirely (no change
    // streams / PITR — the "drop the oplog for ~2× multi-writer throughput"
    // lever from docs/concurrency.md, previously embedded-only).
    storage.set_enable_oplog(std::env::var_os("SECANTUS_DISABLE_OPLOG").is_none());
    // The oplog is held to its size (`StorageOptions::oplog_size_bytes`, read
    // from its catalog entry once the store exists) and mongod's
    // `--oplogMinRetentionHours` floor, as mongod holds its own: no age limit.
    storage
        .set_oplog_min_retention_seconds((cli.oplog_min_retention_hours * 3600.0).round() as i64);
    if let Some(dir) = &cli.oplog_archive_dir {
        storage.set_oplog_archive_dir(Some(dir.clone()));
    }

    // Keep an `Arc<Storage>` clone for the background maintenance threads
    // BEFORE the adapter takes ownership. The adapter, the threads, and (via
    // the adapter) every connection all share the one WiredTiger connection.
    let storage = Arc::new(storage);
    let adapter: Arc<dyn CmdStorage> = Arc::new(StorageAdapter::new(storage.clone()));
    // A time-series collection whose bucket collection a kill left
    // uncreated gets it before anyone is answered.
    secantus_commands::create_missing_buckets(adapter.as_ref())
        .map_err(|e| format!("repairing the store's time-series collections: {e:?}"))?;
    let cursors = Arc::new(CursorRegistry::new());
    let addr = cli.bind_addr();
    let mut config = cli.server_config();
    config.shutdown_hook = Some(Arc::new(move || {
        let _ = command_tx.send(());
    }));
    let mut running =
        bind(&addr, config, adapter, cursors).map_err(|e| match UnixSocketError::of(&e) {
            Some(socket) => Failure {
                message: format!("failed to listen on the Unix socket {socket}"),
                code: socket.exit_code(),
            },
            None => format!("failed to bind {addr}: {e}").into(),
        })?;

    // Where this member is, for an index build's `commitReadyMembers`.
    storage.set_member_host(&running.member_host());

    // The admin console (`--admin-port`), on its own port. A port it cannot
    // have is a failure to start, as the server's own port is: `running`
    // stops as this returns.
    let admin_url = match &cli.admin {
        Some(options) => {
            let url = running.start_admin(options).map_err(|e| {
                format!(
                    "failed to start the admin console on {}:{}: {e}",
                    options.bind, options.port
                )
            })?;
            if running
                .admin_address()
                .is_some_and(|address| !address.ip().is_loopback())
            {
                // Said once, where the operator will see it: the console is
                // plain HTTP, and its token is all that guards it.
                eprintln!(
                    "secantusd-mdb: warning: the admin console is bound to {}, not loopback: \
                     it is plain HTTP, so its token and everything it shows cross the \
                     network unencrypted",
                    options.bind
                );
            }
            Some(url)
        }
        None => None,
    };

    // Background maintenance threads observe this flag and exit promptly (they
    // sleep in small increments) once shutdown is signalled.
    let shutdown = Arc::new(AtomicBool::new(false));
    let mut workers: Vec<JoinHandle<()>> = Vec::new();

    // Periodic noop heartbeats: keep quiet change-stream cursors' resume tokens
    // inside the oplog window. 0 = disabled (the default, matching Python). The
    // same thread also opportunistically prunes the oplog to the retention /
    // count bounds — there is no other sweeper.
    if cli.noop_heartbeat_seconds > 0.0 {
        workers.push(spawn_interval(
            cli.noop_heartbeat_seconds,
            shutdown.clone(),
            {
                let storage = storage.clone();
                move || {
                    if let Err(e) = storage.emit_noop_heartbeat() {
                        log::warn!("noop heartbeat failed: {e:?}");
                    }
                    if let Err(e) = storage.prune_oplog(None) {
                        log::warn!("oplog prune failed: {e:?}");
                    }
                }
            },
        ));
    }

    // TTL sweeper: prune expired docs across all collections every N seconds
    // (mongod's default is 60s). 0 starts it switched off (below).
    // The monitor is TICKED twice a second and decides for itself whether a
    // pass is due, so `setParameter ttlMonitorSleepSecs` takes effect without a
    // restart.
    //
    // A server started with the sweep off has a monitor that is switched off,
    // as mongod's is with `ttlMonitorEnabled=false`, so `setParameter
    // ttlMonitorEnabled: true` can turn it on (at mongod's 60-second cadence).
    {
        let swept = cli.ttl_sweep_seconds > 0.0;
        let seconds = if swept { cli.ttl_sweep_seconds } else { 60.0 };
        let period = Duration::from_secs_f64(seconds);
        storage.set_ttl_started_period(period);
        if !swept {
            storage.set_ttl_monitor(None, Some(false));
        }
        workers.push(spawn_interval(seconds.min(0.5), shutdown.clone(), {
            let storage = storage.clone();
            move || {
                if let Err(e) = storage.ttl_monitor_tick(period) {
                    log::warn!("TTL sweep failed: {e:?}");
                }
            }
        }));
    }

    // The smoke test (and any wrapping launcher) reads this line to learn the
    // bound address, so it must hit stdout before we block.
    println!("secantusd-mdb listening on {}", running.address());
    // After it, never in place of it: launchers parse the line above. The
    // token in this URL is what opens the console, for this run only.
    if let Some(url) = &admin_url {
        println!("admin console on {url}");
    }
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
    if let Some(ready) = hooks.ready {
        ready();
    }

    // Block until SIGINT (Ctrl-C) or SIGTERM -- the handler was installed at
    // the top of `run`, before startup -- then stop cleanly so WiredTiger
    // closes via drop.
    let _ = rx.recv();

    // Signal the maintenance threads first and join them so they've released
    // their storage refs (and aren't mid-write) before the server drains and
    // WiredTiger closes.
    shutdown.store(true, Ordering::SeqCst);
    for w in workers {
        let _ = w.join();
    }
    running.stop();
    // Write the PGO profile to a KNOWN path before exit. On the arm64-macOS CI
    // runner the profiling runtime never wires up its env-driven (LLVM_PROFILE_FILE)
    // at-exit write — even a clean `--version` exit produces no `.profraw` — so we
    // set the filename programmatically and flush the counters ourselves. Compiled
    // in only for the instrumented stage-1 build (the `pgo-instrument` feature);
    // the symbols exist only under `-Cprofile-generate`. Path comes from
    // `SECANTUS_PGO_OUT` (set by the release workflow); no-op if unset.
    #[cfg(feature = "pgo-instrument")]
    if let Ok(path) = std::env::var("SECANTUS_PGO_OUT") {
        if let Ok(cpath) = std::ffi::CString::new(path) {
            extern "C" {
                fn __llvm_profile_set_filename(name: *const std::os::raw::c_char);
                fn __llvm_profile_write_file() -> std::os::raw::c_int;
            }
            unsafe {
                __llvm_profile_set_filename(cpath.as_ptr());
                __llvm_profile_write_file();
            }
        }
    }
    // Close the store here rather than in a drop, so that a failed final
    // checkpoint is the exit status and not a line on stderr (RM-189).
    storage
        .close()
        .map_err(|e| format!("failed to close storage at {}: {e:?}", cli.storage_path))?;
    Ok(())
}

/// The store's options from the resolved run configuration: what `run`
/// serves with and what `--repair` repairs with.
fn storage_options(cli: &CliArgs) -> StorageOptions {
    // Open with the resolved WiredTiger knobs (--cache-size / --session-max /
    // --sync-on-commit). The daemon default is `1G` (matching the Python
    // server); the engine/library default via `Storage::open` stays `256M`.
    let wt = format!(
        "{},{},{}",
        wt_config(
            &cli.cache_size,
            cli.session_max,
            cli.sync_on_commit,
            &cli.log_file_max,
        ),
        mongod_engine_config(),
        mongod_message_config()
    );
    // Storage write-path modes (--oplog-nonlogged /
    // --data-nonlogged / --checkpoint-seconds): `None` defers to the matching
    // SECANTUS_* env var, so env-driven runs are unchanged.
    StorageOptions {
        wt_config: Some(wt),
        oplog_nonlogged: cli.oplog_nonlogged,
        // mongod's split, so writes carry the timestamps a snapshot read at a
        // past time reads by (RM-210); `--data-logged` opts out.
        data_nonlogged: cli.data_nonlogged,
        // mongod's `setTableLogging`: the tables follow the mode the server
        // starts in, a replica-set member's unlogged and a standalone's
        // logged (RM-808); an explicit `--data-(non)logged` overrides.
        replica_set: Some(cli.replica_set_name.is_some()),
        checkpoint_seconds: cli.checkpoint_seconds,
        oplog_size_bytes: cli.oplog_size_mb.map(|mb| mb as i64 * 1024 * 1024),
        // mongod's lock file: a clean shutdown empties it, and the next
        // start reads an unclean one from it (RM-305).
        lock_file: Some("mongod.lock".to_string()),
        // mongod's own end to an oversized transaction: WiredTiger rolls
        // it back under a stuck cache, with no budget ahead of it.
        txn_dirty_budget: Some(false),
        ..StorageOptions::default()
    }
}

/// `--repair`: mongod's `--repair` over this store
/// (`secantus_storage::repair`): every table verified and a damaged one
/// salvaged, the indexes of the collections it held rebuilt, then exit.
/// Unlike a server start, a missing storage path is an error, as mongod's
/// missing `--dbpath` is.
fn run_repair(cli: &CliArgs) -> Result<(), String> {
    log::info!("repairing the store at {}", cli.storage_path);
    let report =
        secantus_storage::repair::repair(&cli.storage_path, &storage_options(cli), &mut |line| {
            log::info!("{line}")
        })
        .map_err(|e| format!("repair of {} failed: {e}", cli.storage_path))?;
    println!(
        "secantusd-mdb repaired {}: {} tables verified, {} salvaged{}, {} collections' \
         indexes rebuilt",
        cli.storage_path,
        report.verified.len() + report.salvaged.len(),
        report.salvaged.len(),
        if report.metadata_salvaged {
            " (and WiredTiger's metadata)"
        } else {
            ""
        },
        report.rebuilt.len(),
    );
    Ok(())
}

/// Spawn a background thread that runs `task` every `period_seconds`, waking
/// every 200ms to check `shutdown` so teardown is prompt. The first run fires
/// one full period after start (matching the Python daemon's timer). Returns a
/// `JoinHandle` so `run` can join it on shutdown.
fn spawn_interval<F>(period_seconds: f64, shutdown: Arc<AtomicBool>, mut task: F) -> JoinHandle<()>
where
    F: FnMut() + Send + 'static,
{
    let period = Duration::from_secs_f64(period_seconds);
    let tick = Duration::from_millis(200);
    thread::spawn(move || {
        let mut next = Instant::now() + period;
        while !shutdown.load(Ordering::SeqCst) {
            if Instant::now() >= next {
                task();
                next = Instant::now() + period;
            }
            thread::sleep(tick);
        }
    })
}

/// Parse `SECS[,ORD]` into a BSON `Timestamp` (ordinal defaults to 0).
fn parse_ts(s: &str) -> Result<Timestamp, String> {
    let (secs, ord) = s.split_once(',').unwrap_or((s, "0"));
    let bad = || "--to-timestamp must be SECS[,ORD]".to_string();
    Ok(Timestamp {
        time: secs.trim().parse().map_err(|_| bad())?,
        increment: ord.trim().parse().map_err(|_| bad())?,
    })
}

/// Resolve a flag's value: the inline `--flag=value`, or else the next argv slot
/// (`--flag value`), advancing `i` past it.
fn flag_value(
    args: &[String],
    i: &mut usize,
    inline: Option<String>,
    key: &str,
) -> Result<String, String> {
    if let Some(v) = inline {
        return Ok(v);
    }
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("{key} requires a value"))
}

/// `secantusd-mdb restore` — replay a stopped source's oplog into a fresh target.
/// Hand-rolled arg parsing (like the server), accepting both `--flag value` and
/// `--flag=value`.
fn run_restore(args: &[String]) -> Result<(), String> {
    let mut source: Option<String> = None;
    let mut target_dir: Option<String> = None;
    let mut to_ts: Option<Timestamp> = None;
    let mut preserve_oplog = false;
    let mut i = 0;
    while i < args.len() {
        let (key, inline) = match args[i].split_once('=') {
            Some((k, v)) => (k.to_string(), Some(v.to_string())),
            None => (args[i].clone(), None),
        };
        match key.as_str() {
            "--source" => source = Some(flag_value(args, &mut i, inline, &key)?),
            "--target-dir" => target_dir = Some(flag_value(args, &mut i, inline, &key)?),
            "--to-timestamp" => to_ts = Some(parse_ts(&flag_value(args, &mut i, inline, &key)?)?),
            "--preserve-oplog" => preserve_oplog = true,
            "--help" | "-h" => {
                print!("{RESTORE_HELP}");
                return Ok(());
            }
            other => return Err(format!("unknown restore option: {other}")),
        }
        i += 1;
    }
    let source = source.ok_or("--source is required")?;
    let target_dir = target_dir.ok_or("--target-dir is required")?;
    // A directory of base snapshots + oplog segments is a PITR v2 archive;
    // anything else (a backup dir / stopped data dir) is a v1 source.
    let stats = if secantus_storage::pitr_archive::is_archive_dir(&source) {
        secantus_storage::pitr_archive::restore_from_archive_dir(
            &source,
            &target_dir,
            to_ts,
            None,
            preserve_oplog,
        )
    } else {
        secantus_storage::replay::restore_to_timestamp(
            &source,
            &target_dir,
            to_ts,
            None,
            preserve_oplog,
        )
    }
    .map_err(|e| format!("{e:?}"))?;
    println!(
        "Restored {} operations (through oplog seq {}) into {}.\n\
         Start a server on it: secantusd-mdb --storage-path {}",
        stats.ops_applied, stats.last_seq, target_dir, target_dir
    );
    Ok(())
}
