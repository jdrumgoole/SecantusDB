//! `secantusd-cloud`: see `secantus_cloud`.

use std::io::Write;
use std::process::ExitCode;

use secantus_cloud::config::{self, Parsed};
use secantus_cloud::gateway::Gateway;
use secantus_cloud::keepers::server::{self, Keeper};

/// One line an event on standard error. There is none per message.
struct Log;

impl log::Log for Log {
    fn enabled(&self, m: &log::Metadata<'_>) -> bool {
        m.target().starts_with("secantus") && m.level() <= log::max_level()
    }

    fn log(&self, r: &log::Record<'_>) {
        if self.enabled(r.metadata()) {
            let now = bson::DateTime::now()
                .try_to_rfc3339_string()
                .unwrap_or_default();
            // Standard error is the only place to say that it cannot be
            // written to.
            let _ = writeln!(std::io::stderr(), "{now} {:<5} {}", r.level(), r.args());
        }
    }

    fn flush(&self) {}
}

/// One descriptor per client and one per attached worker: take all that the
/// limits allow.
fn raise_file_limit() {
    // SAFETY: both calls take a pointer to a struct that outlives them.
    unsafe {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
            limit.rlim_cur = limit.rlim_max;
            if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) == 0 {
                return;
            }
        }
    }
    log::warn!(
        "the limit on open files stays as it is: {}",
        std::io::Error::last_os_error()
    );
}

fn main() -> ExitCode {
    let parsed = match config::parse(std::env::args().skip(1)) {
        Ok(Parsed::Print(text)) => {
            print!("{text}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("secantusd-cloud: {e}; see --help");
            return ExitCode::from(2);
        }
        Ok(run) => run,
    };
    log::set_logger(&Log).expect("the only logger");
    log::set_max_level(match std::env::var("SECANTUS_LOG").as_deref() {
        Ok("debug") => log::LevelFilter::Debug,
        Ok("error") => log::LevelFilter::Error,
        _ => log::LevelFilter::Info,
    });
    raise_file_limit();
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("secantusd-cloud: {e}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async {
        let ended = match parsed {
            Parsed::Keeper(config) => keep(config).await,
            Parsed::Run(config) => run(*config).await,
            Parsed::Print(_) => Ok(()),
        };
        match ended {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("secantusd-cloud: {e}");
                ExitCode::FAILURE
            }
        }
    })
}

async fn keep(config: server::Config) -> std::io::Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let keeper = Keeper::start(config).await?;
    println!("{}", serde_json::json!({"keeper": keeper.address}));
    std::io::stdout().flush()?;
    // What it has answered is on its disk: there is nothing to finish.
    tokio::select! {
        _ = terminate.recv() => Ok(()),
        _ = interrupt.recv() => Ok(()),
        why = keeper.failed() => Err(why),
    }
}

async fn run(config: config::Config) -> std::io::Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let gateway = Gateway::start(config).await?;
    // For whoever started it with port 0.
    println!("{}", serde_json::to_string(&gateway.addresses())?);
    std::io::stdout().flush()?;
    tokio::select! {
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
        () = gateway.taken_over() => log::error!("another gateway has taken over the store"),
    }
    log::info!("shutting down: every database goes to sleep");
    gateway.shutdown().await;
    log::info!("shut down");
    Ok(())
}
