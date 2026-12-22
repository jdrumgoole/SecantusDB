//! `secantus-mdb-admin`: the admin console for a SecantusDB MongoDB server,
//! as a program of its own.
//!
//! It connects to a running server as a driver does (`secantus_admin::wire`)
//! and serves the console's pages over plain HTTP, on loopback unless told
//! otherwise, behind a token made for this launch. It needs nothing of the
//! server's but its address: no store, no configuration file, and it can
//! run on another machine.
//!
//! ```text
//! secantus-mdb-admin [OPTIONS] [URI]
//! ```
//!
//! The line `admin console on http://...` on stdout carries the URL that
//! opens it, token included, once it is listening.

use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc;
use std::sync::Arc;

use secantus_admin::wire::{Target, WireBackend, DEFAULT_PORT};
use secantus_admin::{AdminOptions, AdminServer, VERSION};

const NAME: &str = "secantus-mdb-admin";

fn usage() -> String {
    format!(
        "\
{NAME} {VERSION}
The admin console for a SecantusDB MongoDB server (secantusd-mdb).

Usage: {NAME} [OPTIONS] [URI]

Arguments:
  [URI]  The server to administer: mongodb://host[:port], with
         ?tls=true&tlsCAFile=<pem> for a server that speaks TLS
         [default: mongodb://127.0.0.1:{DEFAULT_PORT}]

Options:
      --port <PORT>       The port the console listens on; 0 takes a free one [default: 0]
      --bind <ADDRESS>    The address the console listens on [default: 127.0.0.1]
      --state-dir <DIR>   Where the query page's history is kept
                          [default: a SecantusDB folder in your own data directory]
      --no-history        Keep no query history
      --log-level <LEVEL> DEBUG, INFO, WARNING or ERROR [default: WARNING]
  -h, --help              Print this help
  -V, --version           Print the version

The console prints its URL, which carries the token that opens it for this
run. On a server started with --auth, log in on the console's page with a
database user's name and password: the console can do what that user may.

TLS options of the URI: tls, tlsCAFile, tlsCertificateKeyFile,
tlsAllowInvalidCertificates, tlsAllowInvalidHostnames, tlsInsecure.
"
    )
}

#[derive(Debug, PartialEq, Eq)]
struct Cli {
    uri: String,
    options: AdminOptions,
    state_dir: Option<PathBuf>,
    history: bool,
    log_level: log::LevelFilter,
}

#[derive(Debug, PartialEq, Eq)]
enum Parsed {
    Run(Cli),
    Help,
    Version,
}

/// Read the arguments after the program's name. `Err` is a message for the
/// operator: what was wrong with which argument.
fn parse(args: &[String]) -> Result<Parsed, String> {
    let mut cli = Cli {
        uri: format!("mongodb://127.0.0.1:{DEFAULT_PORT}"),
        options: AdminOptions::default(),
        state_dir: None,
        history: true,
        log_level: log::LevelFilter::Warn,
    };
    let mut uri_given = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        // `--name value` and `--name=value` both.
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value.to_string())),
            _ => (arg.as_str(), None),
        };
        let mut value = |name: &str| -> Result<String, String> {
            match &inline {
                Some(value) => Ok(value.clone()),
                None => args
                    .next()
                    .cloned()
                    .ok_or_else(|| format!("{name} needs a value")),
            }
        };
        match name {
            "-h" | "--help" => return Ok(Parsed::Help),
            "-V" | "--version" => return Ok(Parsed::Version),
            "--port" => {
                let text = value(name)?;
                cli.options.port = text
                    .parse()
                    .map_err(|_| format!("--port: {text:?} is not a port"))?;
            }
            "--bind" => cli.options.bind = value(name)?,
            "--state-dir" => cli.state_dir = Some(PathBuf::from(value(name)?)),
            "--no-history" if inline.is_none() => cli.history = false,
            "--log-level" => {
                let text = value(name)?;
                cli.log_level = match text.as_str() {
                    "DEBUG" => log::LevelFilter::Debug,
                    "INFO" => log::LevelFilter::Info,
                    "WARNING" => log::LevelFilter::Warn,
                    "ERROR" => log::LevelFilter::Error,
                    _ => {
                        return Err(format!(
                            "--log-level: {text:?} is not DEBUG, INFO, WARNING or ERROR"
                        ))
                    }
                };
            }
            _ if arg.starts_with('-') => return Err(format!("unknown option {arg}")),
            _ if uri_given => {
                return Err(format!("one server at a time: {arg:?} is a second address"))
            }
            _ => {
                cli.uri = arg.clone();
                uri_given = true;
            }
        }
    }
    Ok(Parsed::Run(cli))
}

/// Where the console keeps what is its own when the operator names no
/// place: a `SecantusDB/admin` folder in the user's own data directory, as
/// the platform has it.
fn default_state_dir() -> Option<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    let base = if cfg!(windows) {
        var("LOCALAPPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|home| PathBuf::from(home).join("Library/Application Support"))
    } else {
        var("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| var("HOME").map(|home| PathBuf::from(home).join(".local/state")))
    };
    base.map(|base| base.join("SecantusDB").join("admin"))
}

fn run(cli: Cli) -> Result<(), String> {
    env_logger::Builder::from_env(env_logger::Env::default())
        .filter_level(cli.log_level)
        .format_timestamp_secs()
        .init();

    let target = Target::parse(&cli.uri)?;
    let history_dir = if cli.history {
        let dir = cli.state_dir.clone().or_else(default_state_dir);
        if dir.is_none() {
            eprintln!(
                "{NAME}: warning: no data directory of yours was found, so no query history \
                 is kept (name one with --state-dir)"
            );
        }
        dir.map(|dir| dir.join("history"))
    } else {
        None
    };
    let backend = WireBackend::open(target, history_dir).map_err(|e| e.to_string())?;

    let mut server = AdminServer::start(&cli.options, Arc::new(backend)).map_err(|e| {
        format!(
            "failed to start the admin console on {}:{}: {e}",
            cli.options.bind, cli.options.port
        )
    })?;
    if !server.address().ip().is_loopback() {
        // Said once, where the operator will see it: the console is plain
        // HTTP, and its token is all that guards it.
        eprintln!(
            "{NAME}: warning: the admin console is bound to {}, not loopback: it is plain \
             HTTP, so its token and everything it shows cross the network unencrypted",
            cli.options.bind
        );
    }

    // A stop request (Ctrl-C, SIGTERM, a console's close) ends the wait.
    let (stop, stopped) = mpsc::channel();
    ctrlc::set_handler(move || {
        let _ = stop.send(());
    })
    .map_err(|e| format!("no handler for a stop request could be set: {e}"))?;

    // Whatever starts the console reads this line for its URL, so it is on
    // stdout before the wait. The token in it opens the console, for this
    // run only.
    println!("admin console on {}", server.url());
    let _ = std::io::stdout().flush();

    let _ = stopped.recv();
    server.stop();
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse(&args) {
        Ok(Parsed::Help) => {
            print!("{}", usage());
            ExitCode::SUCCESS
        }
        Ok(Parsed::Version) => {
            println!("{NAME} {VERSION}");
            ExitCode::SUCCESS
        }
        Ok(Parsed::Run(cli)) => match run(cli) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{NAME}: {e}");
                ExitCode::FAILURE
            }
        },
        Err(e) => {
            eprintln!("{NAME}: {e}\n\nTry '{NAME} --help'.");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    fn cli(text: &str) -> Cli {
        match parse(&args(text)) {
            Ok(Parsed::Run(cli)) => cli,
            other => panic!("{text}: {other:?}"),
        }
    }

    #[test]
    fn with_nothing_said_it_is_the_local_server_on_loopback() {
        let cli = cli("");
        assert_eq!(cli.uri, "mongodb://127.0.0.1:27017");
        assert_eq!(cli.options, AdminOptions::default());
        assert_eq!(cli.options.bind, "127.0.0.1");
        assert_eq!(cli.options.port, 0);
        assert!(cli.history);
        assert_eq!(cli.state_dir, None);
        assert_eq!(cli.log_level, log::LevelFilter::Warn);
    }

    #[test]
    fn the_options_are_read_in_either_form() {
        let cli = cli(
            "--port 8081 mongodb://db.example:27018 --bind=0.0.0.0 --state-dir=/var/console \
             --no-history --log-level INFO",
        );
        assert_eq!(cli.uri, "mongodb://db.example:27018");
        assert_eq!(cli.options.port, 8081);
        assert_eq!(cli.options.bind, "0.0.0.0");
        assert_eq!(cli.state_dir, Some(PathBuf::from("/var/console")));
        assert!(!cli.history);
        assert_eq!(cli.log_level, log::LevelFilter::Info);
        // A connection string's own `=` is not an option's.
        let cli = cli_of("mongodb://h/?tls=true&tlsInsecure=true");
        assert_eq!(cli.uri, "mongodb://h/?tls=true&tlsInsecure=true");
    }

    fn cli_of(text: &str) -> Cli {
        cli(text)
    }

    #[test]
    fn help_and_version_are_asked_for_anywhere() {
        assert_eq!(parse(&args("--help")), Ok(Parsed::Help));
        assert_eq!(parse(&args("--port 1 -h")), Ok(Parsed::Help));
        assert_eq!(parse(&args("-V")), Ok(Parsed::Version));
        assert_eq!(parse(&args("--version")), Ok(Parsed::Version));
        assert!(usage().contains("--state-dir"));
    }

    #[test]
    fn what_is_wrong_is_said() {
        for (text, why) in [
            ("--port", "--port needs a value"),
            ("--port many", "is not a port"),
            ("--port 70000", "is not a port"),
            ("--admin-port 1", "unknown option --admin-port"),
            ("--no-history=yes", "unknown option --no-history=yes"),
            ("--log-level LOUD", "is not DEBUG"),
            ("mongodb://a mongodb://b", "one server at a time"),
        ] {
            let refused = parse(&args(text)).expect_err(text);
            assert!(refused.contains(why), "{text}: {refused}");
        }
    }
}
