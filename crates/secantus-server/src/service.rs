//! `secantusd-mdb service install | uninstall | status`: run the server as a
//! background service under the operating system's own service manager, the
//! way mongod's packages run mongod (a systemd unit on Linux, the launchd
//! plist `brew services` writes on macOS, `mongod --install` on Windows). On
//! macOS and Linux it is a per-user service: the server stays a foreground
//! process, and the service manager starts it, captures its output and stops
//! it with SIGTERM, which closes WiredTiger cleanly.
//!
//! On Windows it is a Service Control Manager service, as `mongod --install`
//! makes one (Joe, 2026-12-14: the SCM, not a per-user logon task): own
//! process, started automatically at boot, run as LocalSystem, no restart on
//! failure, a 10-minute preshutdown timeout. Installing one needs an elevated
//! prompt, as mongod's does. The service runs `secantusd-mdb service run`,
//! which answers the SCM's STOP and PRESHUTDOWN with the same clean close a
//! console Ctrl event gives, and writes the server's output to the log. Its
//! binary goes under `%ProgramFiles%\SecantusDB\bin`, where only
//! administrators can replace it: a LocalSystem service running a file in the
//! user's profile would hand SYSTEM to any program the user runs. The store,
//! config and log stay under the installing user's `~/.secantus`.
//!
//! Everything lives under `~/.secantus`:
//!
//! | path | what |
//! | --- | --- |
//! | `~/.secantus/bin/secantusd-mdb` | the binary the service runs, copied there by `install` (Windows: `%ProgramFiles%\SecantusDB\bin\secantusd-mdb.exe`) |
//! | `~/.secantus/data` | the store, unless the install names another `--storage-path` / `--dbpath` |
//! | `~/.secantus/secantusd-mdb.log` | the server's output |
//! | `~/.secantus/secantusd.toml` | the config file the server already auto-discovers (optional) |
//!
//! The service file itself goes where the service manager looks:
//! `~/Library/LaunchAgents/com.secantusdb.secantusd-mdb.plist` (a launchd
//! LaunchAgent) or `~/.config/systemd/user/secantusd-mdb.service` (a systemd
//! user unit); a Windows service is registered with the SCM as
//! `secantusd-mdb`. `uninstall` removes the service and the copied binary
//! and keeps the data, the config and the log.
//!
//! Like mongod's own unit and Homebrew's plist, the service does not restart
//! the server when it exits: a database that crashed stays down where its
//! log can be read, rather than being restarted over the cause.
//!
//! Lives here, WT-free, so the files it writes are unit-tested in the clean
//! workspace; the `secantusd-mdb` binary only dispatches to [`run`].

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::args::{parse_args, Parsed};

/// The launchd label, reverse-DNS of secantusdb.com.
pub const LAUNCHD_LABEL: &str = "com.secantusdb.secantusd-mdb";
/// The systemd user unit's name.
pub const SYSTEMD_UNIT: &str = "secantusd-mdb.service";
/// The open-file limit the service raises: mongod's packaged unit and
/// Homebrew's mongod plist both set 64000. launchd's own default is 256, too
/// few for a store with a table per collection and per index.
pub const OPEN_FILES: u32 = 64000;
/// Seconds launchd waits for a clean stop before SIGKILL. Its default for
/// a user agent is 5 (measured 2026-11-20: an agent without `ExitTimeOut`
/// prints `exit timeout = 5`), too short for a final checkpoint, and it caps
/// `ExitTimeOut` at 60 (Homebrew's postgresql@15 plist asks for 120 and
/// `launchctl print` reports 60), so 60 is the most there is.
pub const LAUNCHD_STOP_SECS: u32 = 60;
/// Seconds systemd waits for a clean stop before SIGKILL: its own default,
/// written out so the unit says it.
pub const SYSTEMD_STOP_SECS: u32 = 90;
/// The Windows service's name (`sc.exe query secantusd-mdb`).
pub const SCM_SERVICE: &str = "secantusd-mdb";
/// Its display name in services.msc.
pub const SCM_DISPLAY: &str = "SecantusDB (secantusd-mdb)";
/// Its description: the systemd unit's.
pub const SCM_DESCRIPTION: &str = "SecantusDB MongoDB-compatible server (secantusd-mdb)";
/// Milliseconds the SCM gives a service at system shutdown: mongod sets 10
/// minutes (`SERVICE_CONFIG_PRESHUTDOWN_INFO`, ntservice.cpp, r8.2.11).
pub const SCM_PRESHUTDOWN_MS: u32 = 600_000;
/// The wait hint reported while stopping, renewed every half of it until the
/// store has closed: mongod's `kStopWaitHintMillis`.
pub const SCM_STOP_WAIT_HINT_MS: u32 = 30_000;
/// How long `install` waits for the server to report it is listening.
const READY_TIMEOUT: Duration = Duration::from_secs(60);
/// The line the server prints once it accepts connections.
const LISTENING: &str = "secantusd-mdb listening on ";

/// The service flags that name a file or directory: made absolute at install
/// time, since the service runs in `~/.secantus`, not where `install` ran.
const PATH_FLAGS: [&str; 7] = [
    "--config",
    "--storage-path",
    "--dbpath",
    "--tls-cert-file",
    "--tls-key-file",
    "--tls-ca-file",
    "--oplog-archive-dir",
];

const HELP: &str = "\
Usage:
  secantusd-mdb service install [--dry-run] [SERVER OPTIONS...]
  secantusd-mdb service uninstall [--dry-run]
  secantusd-mdb service status

Run secantusd-mdb as a background service under the operating system's
service manager: for this user, started at login, as a launchd LaunchAgent on
macOS or a systemd user unit on Linux; on Windows as a Service Control Manager
service started at boot, as mongod --install makes one (install and uninstall
need an elevated prompt there).

  install    Copy this binary to ~/.secantus/bin (on Windows to
             %ProgramFiles%\\SecantusDB\\bin), register the service and start
             it, then wait until the server is listening.
             SERVER OPTIONS are the flags the service runs the server with
             (see secantusd-mdb --help); without --storage-path or --dbpath
             the store is ~/.secantus/data. ~/.secantus/secantusd.toml, if
             present, is read as usual. Installing again replaces the service
             (a new binary, new options) and keeps the data.
  uninstall  Stop the service and remove the service file and the copied
             binary. The data, the config file and the log are kept.
  status     Report whether the service is installed and running, where it
             listens, and where its files are. Exits 0 when it is running and
             3 when it is not (the LSB status code).

  --dry-run  Print what install or uninstall would do, and do nothing.

The server's output goes to ~/.secantus/secantusd-mdb.log. The service does
not restart a server that exits: read the log, then run install again.
On Linux a user service stops at logout unless lingering is enabled:
  loginctl enable-linger $USER
";

/// The service manager a platform has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Manager {
    /// macOS: a launchd LaunchAgent in the user's GUI domain.
    Launchd,
    /// Linux: a systemd user unit.
    Systemd,
    /// Windows: a Service Control Manager service, as `mongod --install`
    /// makes one.
    Scm,
}

impl Manager {
    /// The manager on this platform, or why there is none.
    pub fn current() -> Result<Self, String> {
        if cfg!(target_os = "macos") {
            Ok(Manager::Launchd)
        } else if cfg!(target_os = "linux") {
            Ok(Manager::Systemd)
        } else if cfg!(windows) {
            Ok(Manager::Scm)
        } else {
            Err(
                "secantusd-mdb service supports launchd (macOS), systemd (Linux) and the \
                 Windows Service Control Manager; on this platform run secantusd-mdb under \
                 your own service manager"
                    .to_string(),
            )
        }
    }

    fn name(self) -> &'static str {
        match self {
            Manager::Launchd => "launchd",
            Manager::Systemd => "systemd",
            Manager::Scm => "Service Control Manager",
        }
    }

    /// The service install made, as its report names it.
    fn kind(self) -> &'static str {
        match self {
            Manager::Launchd => "a launchd",
            Manager::Systemd => "a systemd",
            Manager::Scm => "a Windows",
        }
    }
}

/// Where the service's files live, all derived from the user's home.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    /// `~/.secantus`: the service's working directory.
    pub root: PathBuf,
    /// The binary the service runs.
    pub binary: PathBuf,
    /// The default store.
    pub data: PathBuf,
    /// The server's output.
    pub log: PathBuf,
    /// The service file the manager reads; none for the Windows SCM, which
    /// keeps its services in the registry.
    pub service_file: Option<PathBuf>,
}

impl Layout {
    /// The layout for `manager` under `home`. `xdg_config` is
    /// `$XDG_CONFIG_HOME`, which moves systemd's user unit directory;
    /// `program_files` is `%ProgramFiles%`, where a Windows service's binary
    /// goes.
    pub fn new(
        manager: Manager,
        home: &Path,
        xdg_config: Option<&Path>,
        program_files: Option<&Path>,
    ) -> Self {
        let root = home.join(".secantus");
        let (binary, service_file) = match manager {
            Manager::Launchd => (
                root.join("bin").join("secantusd-mdb"),
                Some(
                    home.join("Library")
                        .join("LaunchAgents")
                        .join(format!("{LAUNCHD_LABEL}.plist")),
                ),
            ),
            Manager::Systemd => (
                root.join("bin").join("secantusd-mdb"),
                Some(
                    xdg_config
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| home.join(".config"))
                        .join("systemd")
                        .join("user")
                        .join(SYSTEMD_UNIT),
                ),
            ),
            // Where only administrators can write: the service runs it as
            // LocalSystem.
            Manager::Scm => (
                program_files
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
                    .join("SecantusDB")
                    .join("bin")
                    .join("secantusd-mdb.exe"),
                None,
            ),
        };
        Layout {
            binary,
            data: root.join("data"),
            log: root.join("secantusd-mdb.log"),
            root,
            service_file,
        }
    }
}

/// Escape `s` for a plist `<string>`.
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The launchd LaunchAgent that runs `binary args...`.
pub fn launchd_plist(layout: &Layout, args: &[String]) -> String {
    let mut program = format!(
        "        <string>{}</string>\n",
        xml_escape(&layout.binary.to_string_lossy())
    );
    for a in args {
        program.push_str(&format!("        <string>{}</string>\n", xml_escape(a)));
    }
    let root = xml_escape(&layout.root.to_string_lossy());
    let log = xml_escape(&layout.log.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- Written by `secantusd-mdb service install`; remove with `secantusd-mdb service uninstall`. -->
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCHD_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
{program}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
    <key>WorkingDirectory</key>
    <string>{root}</string>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
    <key>ExitTimeOut</key>
    <integer>{LAUNCHD_STOP_SECS}</integer>
    <key>HardResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>{OPEN_FILES}</integer>
    </dict>
    <key>SoftResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>{OPEN_FILES}</integer>
    </dict>
</dict>
</plist>
"#
    )
}

/// Escape `s` for a systemd unit value: `%` starts a specifier and `$` an
/// environment substitution, so both are doubled.
fn systemd_value(s: &str) -> String {
    s.replace('%', "%%").replace('$', "$$")
}

/// Quote one `ExecStart=` word when systemd would otherwise split or
/// unescape it.
fn systemd_word(s: &str) -> String {
    let v = systemd_value(s);
    if !v.is_empty()
        && !v
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | ';'))
    {
        return v;
    }
    let mut out = String::from("\"");
    for c in v.chars() {
        if matches!(c, '"' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// The systemd user unit that runs `binary args...`.
pub fn systemd_unit(layout: &Layout, args: &[String]) -> String {
    let mut exec = systemd_word(&layout.binary.to_string_lossy());
    for a in args {
        exec.push(' ');
        exec.push_str(&systemd_word(a));
    }
    let root = systemd_value(&layout.root.to_string_lossy());
    let log = systemd_value(&layout.log.to_string_lossy());
    format!(
        "\
# Written by `secantusd-mdb service install`; remove with `secantusd-mdb service uninstall`.
[Unit]
Description=SecantusDB MongoDB-compatible server (secantusd-mdb)
Documentation=https://secantusdb.com/docs/running.html

[Service]
Type=simple
ExecStart={exec}
WorkingDirectory={root}
StandardOutput=append:{log}
StandardError=append:{log}
KillSignal=SIGTERM
TimeoutStopSec={SYSTEMD_STOP_SECS}
LimitNOFILE={OPEN_FILES}

[Install]
WantedBy=default.target
"
    )
}

/// Quote one argument so that `CommandLineToArgvW` and the MSVC runtime --
/// Rust's `std::env::args` among them -- read it back unchanged.
pub fn windows_arg(s: &str) -> String {
    if !s.is_empty() && !s.contains([' ', '\t', '\n', '\x0b', '"']) {
        return s.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in s.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.push_str(&"\\".repeat(backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

/// The command line the Windows service is registered with: the binary,
/// always quoted (an unquoted path with a space is how a service runs the
/// wrong program), then `service run --home <home>` and the server options.
pub fn scm_command_line(layout: &Layout, args: &[String]) -> String {
    let home = layout.root.parent().unwrap_or(&layout.root);
    let mut line = format!("\"{}\"", layout.binary.display());
    let head = [
        "service".to_string(),
        "run".to_string(),
        "--home".to_string(),
        home.to_string_lossy().into_owned(),
    ];
    for word in head.iter().chain(args) {
        line.push(' ');
        line.push_str(&windows_arg(word));
    }
    line
}

/// What `service` was asked to do.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// `install [--dry-run] [SERVER OPTIONS...]`.
    Install { args: Vec<String>, dry_run: bool },
    /// `uninstall [--dry-run]`.
    Uninstall { dry_run: bool },
    /// `status`.
    Status,
    /// `--help`, or no action.
    Help,
}

/// Parse the words after `service`.
pub fn parse_action(words: &[String]) -> Result<Action, String> {
    let Some((verb, rest)) = words.split_first() else {
        return Ok(Action::Help);
    };
    let dry_run = rest.iter().any(|w| w == "--dry-run");
    let rest: Vec<String> = rest.iter().filter(|w| *w != "--dry-run").cloned().collect();
    // A systemd unit is read line by line: a newline in a word would end the
    // command and start a directive of its own (#2948).
    if let Some(word) = rest.iter().find(|w| w.contains(char::is_control)) {
        return Err(format!("a control character in {word:?}"));
    }
    match verb.as_str() {
        "--help" | "-h" | "help" => Ok(Action::Help),
        "install" => {
            match parse_args(&rest)? {
                Parsed::Run(run) if run.repair => {
                    return Err(
                        "service install runs a server; --repair is not a server option"
                            .to_string(),
                    )
                }
                Parsed::Run(_) => {}
                Parsed::Help(_) | Parsed::Version(_) => {
                    return Err(
                        "service install takes the server's options (see secantusd-mdb --help)"
                            .to_string(),
                    )
                }
            }
            Ok(Action::Install {
                args: rest,
                dry_run,
            })
        }
        "uninstall" | "status" if !rest.is_empty() => Err(format!(
            "service {verb} takes no options but --dry-run, got {rest:?}"
        )),
        "uninstall" => Ok(Action::Uninstall { dry_run }),
        "status" if dry_run => Err("service status has no --dry-run".to_string()),
        "status" => Ok(Action::Status),
        other => Err(format!(
            "unknown service action {other:?}: expected install, uninstall or status"
        )),
    }
}

/// The server options the service runs with: `args` with every path made
/// absolute against `cwd`, and the default store added when none is named.
pub fn service_args(args: &[String], cwd: &Path, layout: &Layout) -> Vec<String> {
    let absolute = |v: &str| -> String {
        let p = Path::new(v);
        if p.is_absolute() {
            v.to_string()
        } else {
            cwd.join(p).to_string_lossy().into_owned()
        }
    };
    let mut out = Vec::with_capacity(args.len() + 2);
    let mut store_named = false;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v)),
            _ => (arg.as_str(), None),
        };
        if matches!(flag, "--storage-path" | "--dbpath") {
            store_named = true;
        }
        if PATH_FLAGS.contains(&flag) {
            match inline {
                Some(v) => out.push(format!("{flag}={}", absolute(v))),
                None => {
                    out.push(arg.clone());
                    if let Some(v) = args.get(i + 1) {
                        out.push(absolute(v));
                        i += 1;
                    }
                }
            }
        } else {
            out.push(arg.clone());
        }
        i += 1;
    }
    if !store_named {
        out.push("--storage-path".to_string());
        out.push(layout.data.to_string_lossy().into_owned());
    }
    out
}

/// One step of an install or uninstall, printed by `--dry-run` and run
/// otherwise.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Create a directory and its parents.
    MakeDir(PathBuf),
    /// Copy the running binary to the service's binary path.
    CopyBinary { from: PathBuf, to: PathBuf },
    /// Write a file.
    Write { path: PathBuf, contents: String },
    /// Remove a file, if it exists.
    Remove(PathBuf),
    /// Run a command; `may_fail` when failing only means there was nothing
    /// to stop.
    Run { argv: Vec<String>, may_fail: bool },
    /// Wait until launchd no longer knows `target`: `launchctl bootout`
    /// returns while the job is still stopping, and a `bootstrap` of the
    /// same label before it is gone fails with `5: Input/output error`.
    WaitUnloaded(String),
    /// Stop the Windows service if it runs, wait until it has stopped, and
    /// delete it, as `mongod --remove` does; nothing when not installed.
    ScmRemove(String),
    /// Register the Windows service with this command line.
    ScmCreate { name: String, command_line: String },
    /// Start the Windows service.
    ScmStart(String),
}

impl std::fmt::Display for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Step::MakeDir(p) => write!(f, "mkdir -p {}", p.display()),
            Step::CopyBinary { from, to } => write!(f, "cp {} {}", from.display(), to.display()),
            Step::Write { path, contents } => {
                write!(f, "write {}:\n{}", path.display(), contents)
            }
            Step::Remove(p) => write!(f, "rm -f {}", p.display()),
            Step::Run { argv, .. } => write!(f, "{}", argv.join(" ")),
            Step::WaitUnloaded(target) => {
                write!(
                    f,
                    "wait until `launchctl print {target}` no longer finds it"
                )
            }
            Step::ScmRemove(name) => write!(
                f,
                "sc.exe stop {name}, wait until it has stopped, sc.exe delete {name} (if installed)"
            ),
            Step::ScmCreate { name, command_line } => write!(
                f,
                "create Windows service {name} ({SCM_DISPLAY}):\n  command line: {command_line}\n  \
                 start: automatic; account: LocalSystem; on failure: no restart; \
                 preshutdown timeout: {SCM_PRESHUTDOWN_MS} ms"
            ),
            Step::ScmStart(name) => write!(f, "sc.exe start {name}"),
        }
    }
}

fn run_argv(argv: &[&str], may_fail: bool) -> Step {
    Step::Run {
        argv: argv.iter().map(|s| s.to_string()).collect(),
        may_fail,
    }
}

/// launchd's domain for this user's services.
fn launchd_domain(uid: &str) -> String {
    format!("gui/{uid}")
}

/// The steps that install the service.
pub fn install_steps(
    manager: Manager,
    layout: &Layout,
    exe: &Path,
    args: &[String],
    uid: &str,
) -> Vec<Step> {
    let mut steps = vec![
        Step::MakeDir(layout.root.clone()),
        Step::MakeDir(layout.binary.parent().expect("bin dir").to_path_buf()),
    ];
    if args
        .windows(2)
        .any(|w| w[0] == "--storage-path" && Path::new(&w[1]) == layout.data)
    {
        steps.push(Step::MakeDir(layout.data.clone()));
    }
    if manager == Manager::Scm {
        // Install replaces an installed service, and its binary cannot be
        // replaced while it runs: stop and remove it first.
        steps.push(Step::ScmRemove(SCM_SERVICE.to_string()));
    }
    if exe != layout.binary {
        steps.push(Step::CopyBinary {
            from: exe.to_path_buf(),
            to: layout.binary.clone(),
        });
    }
    if let Some(service_file) = &layout.service_file {
        steps.push(Step::MakeDir(
            service_file.parent().expect("service dir").to_path_buf(),
        ));
    }
    let service_file = || layout.service_file.clone().expect("a service file");
    match manager {
        Manager::Launchd => {
            let domain = launchd_domain(uid);
            let target = format!("{domain}/{LAUNCHD_LABEL}");
            let plist = service_file().to_string_lossy().into_owned();
            // An installed service is stopped first: install replaces it.
            steps.push(run_argv(&["launchctl", "bootout", &target], true));
            steps.push(Step::WaitUnloaded(target.clone()));
            steps.push(Step::Write {
                path: service_file(),
                contents: launchd_plist(layout, args),
            });
            steps.push(run_argv(
                &["launchctl", "bootstrap", &domain, &plist],
                false,
            ));
        }
        Manager::Systemd => {
            steps.push(Step::Write {
                path: service_file(),
                contents: systemd_unit(layout, args),
            });
            steps.push(run_argv(&["systemctl", "--user", "daemon-reload"], false));
            steps.push(run_argv(
                &["systemctl", "--user", "enable", SYSTEMD_UNIT],
                false,
            ));
            // restart, not start: install replaces a running service.
            steps.push(run_argv(
                &["systemctl", "--user", "restart", SYSTEMD_UNIT],
                false,
            ));
        }
        Manager::Scm => {
            steps.push(Step::ScmCreate {
                name: SCM_SERVICE.to_string(),
                command_line: scm_command_line(layout, args),
            });
            steps.push(Step::ScmStart(SCM_SERVICE.to_string()));
        }
    }
    steps
}

/// The steps that remove the service, keeping data, config and log.
pub fn uninstall_steps(manager: Manager, layout: &Layout, uid: &str) -> Vec<Step> {
    let mut steps = Vec::new();
    match manager {
        Manager::Launchd => {
            let target = format!("{}/{LAUNCHD_LABEL}", launchd_domain(uid));
            steps.push(run_argv(&["launchctl", "bootout", &target], true));
            steps.push(Step::WaitUnloaded(target.clone()));
            steps.extend(layout.service_file.clone().map(Step::Remove));
        }
        Manager::Systemd => {
            steps.push(run_argv(
                &["systemctl", "--user", "disable", "--now", SYSTEMD_UNIT],
                true,
            ));
            steps.extend(layout.service_file.clone().map(Step::Remove));
            steps.push(run_argv(&["systemctl", "--user", "daemon-reload"], false));
        }
        Manager::Scm => steps.push(Step::ScmRemove(SCM_SERVICE.to_string())),
    }
    steps.push(Step::Remove(layout.binary.clone()));
    steps
}

/// Run `secantusd-mdb service <words>`; returns the process exit code. A bad
/// command line is reported here and exits 2, as the server's own options
/// do; an `Err` is an operation that failed (exit 1).
pub fn run(words: &[String]) -> Result<u8, String> {
    let action = match parse_action(words) {
        Ok(action) => action,
        Err(msg) => {
            eprintln!("secantusd-mdb service: {msg}");
            eprintln!("Try 'secantusd-mdb service --help' for usage.");
            return Ok(2);
        }
    };
    if action == Action::Help {
        print!("{HELP}");
        return Ok(0);
    }
    let manager = Manager::current()?;
    let home = home_dir().ok_or("HOME is not set: the service lives under ~/.secantus")?;
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let program_files = std::env::var_os("ProgramFiles").map(PathBuf::from);
    let layout = Layout::new(manager, &home, xdg.as_deref(), program_files.as_deref());
    match action {
        Action::Install { args, dry_run } => install(manager, &layout, &args, dry_run),
        Action::Uninstall { dry_run } => uninstall(manager, &layout, dry_run),
        Action::Status => status(manager, &layout),
        Action::Help => unreachable!("handled above"),
    }
}

/// The user's home: `$HOME`, or on Windows `%USERPROFILE%`, as the config
/// file's discovery reads it.
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| {
            if cfg!(windows) {
                std::env::var_os("USERPROFILE")
            } else {
                None
            }
        })
        .map(PathBuf::from)
}

/// `path` without Windows' `\\?\` prefix where it names a plain drive path,
/// as `canonicalize` returns it: the service's paths are printed and stored.
fn plain_path(path: PathBuf) -> PathBuf {
    if cfg!(windows) {
        if let Some(rest) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
            if rest.as_bytes().get(1) == Some(&b':') {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

/// Whether the service is installed.
fn installed(manager: Manager, layout: &Layout) -> Result<bool, String> {
    match manager {
        Manager::Scm => Ok(scm::query(SCM_SERVICE)?.is_some()),
        _ => Ok(layout.service_file.as_ref().is_some_and(|p| p.exists())),
    }
}

/// The uid launchd's domain is named for; the other managers need none.
fn uid_for(manager: Manager) -> Result<String, String> {
    if manager == Manager::Launchd {
        current_uid()
    } else {
        Ok(String::new())
    }
}

fn current_uid() -> Result<String, String> {
    let out = Command::new("id")
        .arg("-u")
        .output()
        .map_err(|e| format!("running `id -u`: {e}"))?;
    if !out.status.success() {
        return Err("`id -u` failed".to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn execute(step: &Step) -> Result<(), String> {
    match step {
        Step::MakeDir(p) => {
            std::fs::create_dir_all(p).map_err(|e| format!("creating {}: {e}", p.display()))
        }
        Step::CopyBinary { from, to } => {
            // Copy beside the target and rename over it: a new inode, so a
            // running copy of the old binary is not overwritten in place.
            let tmp = to.with_extension("new");
            std::fs::copy(from, &tmp)
                .map_err(|e| format!("copying {} to {}: {e}", from.display(), tmp.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
                    .map_err(|e| format!("making {} executable: {e}", tmp.display()))?;
            }
            std::fs::rename(&tmp, to)
                .map_err(|e| format!("moving {} to {}: {e}", tmp.display(), to.display()))
        }
        Step::Write { path, contents } => {
            std::fs::write(path, contents).map_err(|e| format!("writing {}: {e}", path.display()))
        }
        Step::Remove(p) => match std::fs::remove_file(p) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("removing {}: {e}", p.display())),
        },
        Step::WaitUnloaded(target) => {
            // launchd sends SIGTERM and allows the job LAUNCHD_STOP_SECS to
            // close before SIGKILL; wait that long and a margin.
            let deadline = Instant::now() + Duration::from_secs(u64::from(LAUNCHD_STOP_SECS) + 15);
            loop {
                let found = Command::new("launchctl")
                    .args(["print", target])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .map_err(|e| format!("running launchctl: {e}"))?
                    .success();
                if !found {
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    return Err(format!("launchd still has {target} after it was stopped"));
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        }
        Step::ScmRemove(name) => scm::remove(name),
        Step::ScmCreate { name, command_line } => scm::create(name, command_line),
        Step::ScmStart(name) => scm::start(name),
        Step::Run { argv, may_fail } => {
            let out = Command::new(&argv[0])
                .args(&argv[1..])
                .output()
                .map_err(|e| format!("running {}: {e}", argv[0]))?;
            if out.status.success() || *may_fail {
                Ok(())
            } else {
                Err(format!(
                    "`{}` failed ({}): {}",
                    argv.join(" "),
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                ))
            }
        }
    }
}

fn install(
    manager: Manager,
    layout: &Layout,
    args: &[String],
    dry_run: bool,
) -> Result<u8, String> {
    let cwd = std::env::current_dir().map_err(|e| format!("reading the current directory: {e}"))?;
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map(plain_path)
        .map_err(|e| format!("finding this binary: {e}"))?;
    let args = service_args(args, &cwd, layout);
    let uid = uid_for(manager)?;
    let steps = install_steps(manager, layout, &exe, &args, &uid);
    if dry_run {
        for step in &steps {
            println!("{step}");
        }
        return Ok(0);
    }
    if manager == Manager::Scm {
        // Before anything is copied: a standard user gets mongod's refusal.
        scm::require_admin()?;
    }
    // Where the log ends now: the new server's lines start after it.
    let log_start = std::fs::metadata(&layout.log).map(|m| m.len()).unwrap_or(0);
    for step in &steps {
        execute(step)?;
    }
    match wait_listening(layout, log_start, READY_TIMEOUT) {
        Some(address) => {
            println!(
                "secantusd-mdb is running as {} service, listening on {address}",
                manager.kind()
            );
            print_where(manager, layout);
            println!("Check it with `secantusd-mdb service status`; remove it with `secantusd-mdb service uninstall`.");
            if manager == Manager::Systemd {
                println!("A user service stops at logout unless lingering is on: loginctl enable-linger $USER");
            }
            Ok(0)
        }
        None => Err(format!(
            "the service did not report it was listening within {}s; the end of {}:\n{}",
            READY_TIMEOUT.as_secs(),
            layout.log.display(),
            log_tail(&layout.log, log_start)
        )),
    }
}

/// Where the service's files are: the service file or the SCM service, the
/// binary and the log.
fn print_where(manager: Manager, layout: &Layout) {
    match &layout.service_file {
        Some(file) => println!("  service file: {}", file.display()),
        None => println!(
            "  service:      {SCM_SERVICE} ({}; sc.exe query {SCM_SERVICE})",
            manager.name()
        ),
    }
    println!("  binary:       {}", layout.binary.display());
    println!("  log:          {}", layout.log.display());
}

/// Wait for the server to print its listening line past `from` in the log,
/// and return the address it names.
fn wait_listening(layout: &Layout, from: u64, timeout: Duration) -> Option<String> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(address) = listening_address(&read_from(&layout.log, from)) {
            return Some(address);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The address in the last listening line of `log`.
pub fn listening_address(log: &str) -> Option<String> {
    log.lines()
        .rev()
        .find_map(|l| l.strip_prefix(LISTENING).map(|a| a.trim().to_string()))
}

fn read_from(path: &Path, from: u64) -> String {
    let Ok(mut f) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    // A log shorter than before was replaced: read it whole.
    let start = if len < from { 0 } else { from };
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(start)).is_ok() {
        let _ = f.read_to_end(&mut buf);
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn log_tail(path: &Path, from: u64) -> String {
    let text = read_from(path, from);
    let lines: Vec<&str> = text.lines().collect();
    let tail = &lines[lines.len().saturating_sub(20)..];
    if tail.is_empty() {
        "(nothing)".to_string()
    } else {
        tail.join("\n")
    }
}

fn uninstall(manager: Manager, layout: &Layout, dry_run: bool) -> Result<u8, String> {
    let uid = uid_for(manager)?;
    let steps = uninstall_steps(manager, layout, &uid);
    if dry_run {
        for step in &steps {
            println!("{step}");
        }
        return Ok(0);
    }
    let installed = installed(manager, layout)?;
    for step in &steps {
        execute(step)?;
    }
    if installed {
        println!("secantusd-mdb service removed.");
    } else {
        println!("secantusd-mdb service was not installed.");
    }
    println!(
        "Kept: {} (the data, any secantusd.toml and the log).",
        layout.root.display()
    );
    Ok(0)
}

/// What the service manager says about the service.
#[derive(Debug, Clone, PartialEq)]
pub struct State {
    /// Running now.
    pub running: bool,
    /// Its process id, when running.
    pub pid: Option<u32>,
}

/// Read `launchctl print`'s output.
pub fn parse_launchd_state(out: &str) -> State {
    let mut running = false;
    let mut pid = None;
    for line in out.lines() {
        // The service's own properties are indented one tab; nested blocks
        // (its endpoints, sockets) carry `state = active` lines of their own
        // two tabs in, which are not the service's state.
        let Some(line) = line.strip_prefix('\t') else {
            continue;
        };
        if line.starts_with('\t') {
            continue;
        }
        if let Some(v) = line.strip_prefix("state = ") {
            running = v.trim() == "running";
        } else if let Some(v) = line.strip_prefix("pid = ") {
            pid = v.trim().parse().ok();
        }
    }
    State {
        running,
        pid: pid.filter(|_| running),
    }
}

/// Read `systemctl --user show -p ActiveState -p MainPID`'s output.
pub fn parse_systemd_state(out: &str) -> State {
    let mut running = false;
    let mut pid = None;
    for line in out.lines() {
        if let Some(v) = line.strip_prefix("ActiveState=") {
            running = v.trim() == "active";
        } else if let Some(v) = line.strip_prefix("MainPID=") {
            pid = v.trim().parse::<u32>().ok().filter(|p| *p != 0);
        }
    }
    State {
        running,
        pid: pid.filter(|_| running),
    }
}

fn query_state(manager: Manager) -> Result<State, String> {
    if manager == Manager::Scm {
        return Ok(scm::query(SCM_SERVICE)?.unwrap_or(State {
            running: false,
            pid: None,
        }));
    }
    let out = match manager {
        Manager::Launchd => {
            let target = format!("{}/{LAUNCHD_LABEL}", launchd_domain(&current_uid()?));
            Command::new("launchctl").args(["print", &target]).output()
        }
        Manager::Systemd | Manager::Scm => Command::new("systemctl")
            .args([
                "--user",
                "show",
                "-p",
                "ActiveState",
                "-p",
                "MainPID",
                SYSTEMD_UNIT,
            ])
            .output(),
    }
    .map_err(|e| format!("asking {}: {e}", manager.name()))?;
    if !out.status.success() {
        // launchctl print fails for a service that is not loaded.
        return Ok(State {
            running: false,
            pid: None,
        });
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(match manager {
        Manager::Launchd => parse_launchd_state(&text),
        Manager::Systemd | Manager::Scm => parse_systemd_state(&text),
    })
}

fn status(manager: Manager, layout: &Layout) -> Result<u8, String> {
    if !installed(manager, layout)? {
        println!("secantusd-mdb service: not installed");
        println!("Install it with `secantusd-mdb service install [SERVER OPTIONS...]`.");
        return Ok(3);
    }
    let state = query_state(manager)?;
    let address = listening_address(&read_from(&layout.log, 0));
    if state.running {
        let pid = state.pid.map(|p| format!(", pid {p}")).unwrap_or_default();
        println!("secantusd-mdb service: running ({}{pid})", manager.name());
        if let Some(a) = address {
            println!("  listening on: {a}");
        }
    } else {
        println!(
            "secantusd-mdb service: installed, not running ({})",
            manager.name()
        );
    }
    print_where(manager, layout);
    Ok(if state.running { 0 } else { 3 })
}

/// The Windows Service Control Manager: registering, starting, stopping and
/// removing the service, and running as it (`service run`). Modelled on
/// mongod's `ntservice.cpp` (r8.2.11); the differences are named where they
/// are made.
/// mongod's own Windows service options (`mongod --help`, "Windows Service
/// Control Manager options"; RM-10021): `--install`, `--reinstall`,
/// `--remove`, the `--service` the installed service runs with, and the
/// service's name, display name, description and account.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MongodService {
    pub install: bool,
    pub reinstall: bool,
    pub remove: bool,
    pub service: bool,
    pub name: Option<String>,
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub user: Option<String>,
    pub password: Option<String>,
}

/// What a [`MongodService`] asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MongodServiceVerb {
    Install,
    Reinstall,
    Remove,
    /// `--service`: run as the service the SCM started.
    Run,
}

impl MongodService {
    /// The one thing mongod 8.2.11 does when several are given
    /// (`configureService`, ntservice.cpp): `--reinstall` over `--install`,
    /// either over `--remove`, and `--service` only alone.
    pub fn verb(&self) -> Option<MongodServiceVerb> {
        if self.reinstall {
            Some(MongodServiceVerb::Reinstall)
        } else if self.install {
            Some(MongodServiceVerb::Install)
        } else if self.remove {
            Some(MongodServiceVerb::Remove)
        } else if self.service {
            Some(MongodServiceVerb::Run)
        } else {
            None
        }
    }
}

/// The server's words an installed service runs with, as mongod's
/// `constructServiceArgv` makes them: `argv` without `--install`,
/// `--reinstall`, `--service` and the five service options with their
/// values (both `--name value` and `--name=value`), then `--service`. The
/// password is not stored in the command line; the SCM keeps it.
pub fn mongod_service_argv(argv: &[String]) -> Vec<String> {
    const SWITCHES: [&str; 3] = ["install", "reinstall", "service"];
    const VALUED: [&str; 5] = [
        "serviceName",
        "serviceUser",
        "servicePassword",
        "serviceDescription",
        "serviceDisplayName",
    ];
    let mut out = Vec::with_capacity(argv.len() + 1);
    let mut i = 0;
    while i < argv.len() {
        let word = &argv[i];
        let bare = word.strip_prefix("--").or_else(|| word.strip_prefix('-'));
        if let Some(name) = bare {
            if SWITCHES.contains(&name) {
                i += 1;
                continue;
            }
            if VALUED.contains(&name) {
                i += 2;
                continue;
            }
            if name
                .split_once('=')
                .is_some_and(|(n, _)| VALUED.contains(&n))
            {
                i += 1;
                continue;
            }
        }
        out.push(word.clone());
        i += 1;
    }
    out.push("--service".to_string());
    out
}

/// The command line a service is registered with: `exe`, always quoted,
/// then `words`.
pub fn command_line(exe: &Path, words: &[String]) -> String {
    let mut line = format!("\"{}\"", exe.display());
    for word in words {
        line.push(' ');
        line.push_str(&windows_arg(word));
    }
    line
}

/// mongod's `--install` / `--reinstall` / `--remove`: register, replace or
/// remove the service, then exit, as mongod 8.2.11 does on Windows. `argv`
/// is the server's command line (without the program); `log_given` whether
/// it names a log file (`--logpath`); `dbpath` the store it names, if any,
/// and `default_store` the one it serves when it names none. Returns the
/// exit code: mongod's 2 for a missing log file, 1 for a relative store and
/// 20 (`ntServiceError`) when the Service Control Manager refuses.
pub fn mongod_service(
    svc: &MongodService,
    argv: &[String],
    log_given: bool,
    dbpath: Option<&str>,
    default_store: &Path,
) -> u8 {
    let Some(verb) = svc.verb() else { return 0 };
    if matches!(
        verb,
        MongodServiceVerb::Install | MongodServiceVerb::Reinstall
    ) {
        let flag = if verb == MongodServiceVerb::Install {
            "--install"
        } else {
            "--reinstall"
        };
        // mongod's order: the store is checked as it initialises, before
        // its log is set up; the log file when it acts on the service.
        if relative_store(svc, dbpath) {
            eprintln!("secantusd-mdb: dbPath requires an absolute file path with Windows services");
            return 1;
        }
        if !log_given {
            eprintln!("secantusd-mdb: {flag} has to be used with a log file for server output");
            return 2;
        }
    }
    let name = svc.name.as_deref().unwrap_or(SCM_SERVICE);
    let done = (|| -> Result<(), String> {
        match verb {
            MongodServiceVerb::Remove => {
                println!("Trying to remove Windows service {name}");
                scm::connect_for_mongod()?;
                scm::remove_installed(name)?;
                println!("Service {name} removed");
            }
            MongodServiceVerb::Install | MongodServiceVerb::Reinstall => {
                if verb == MongodServiceVerb::Reinstall {
                    println!("Trying to remove Windows service {name}");
                    scm::connect_for_mongod()?;
                    scm::remove_installed(name)?;
                    println!("Service {name} removed");
                }
                println!("Trying to install Windows service {name}");
                scm::connect_for_mongod()?;
                let exe = std::env::current_exe()
                    .map(plain_path)
                    .map_err(|e| format!("finding this binary: {e}"))?;
                let mut words = mongod_service_argv(argv);
                if dbpath.is_none() {
                    // mongod's default store is absolute (`\data\db` on the
                    // current drive); this server's is relative, and a
                    // service runs in System32: name it where it was meant.
                    let at = words.len() - 1;
                    words.insert(at, default_store.to_string_lossy().into_owned());
                    words.insert(at, "--dbpath".to_string());
                }
                let line = command_line(&exe, &words);
                let display = svc.display_name.as_deref().unwrap_or(SCM_DISPLAY);
                let description = svc.description.as_deref().unwrap_or(SCM_DESCRIPTION);
                scm::create_named(name, display, description, &line)?;
                println!("Service {name} ({display}) installed with command line {line}");
                if let Some(user) = &svc.user {
                    // mongod: a user with no domain is a local account.
                    let user = if user.contains('\\') {
                        user.clone()
                    } else {
                        format!(".\\{user}")
                    };
                    println!("Setting service login credentials for user {user}");
                    if let Err(e) =
                        scm::set_account(name, &user, svc.password.as_deref().unwrap_or(""))
                    {
                        // mongod logs this and keeps the service (23305).
                        eprintln!(
                            "secantusd-mdb: Setting service login failed, service has \
                             LocalSystem permissions: {e}"
                        );
                    }
                }
                println!("Service can be started from the command line with 'net start {name}'");
            }
            MongodServiceVerb::Run => {}
        }
        Ok(())
    })();
    match done {
        Ok(()) => 0,
        Err(msg) => {
            eprintln!("secantusd-mdb: {msg}");
            20
        }
    }
}

/// An `--install` or `--reinstall` naming a relative store, which mongod
/// refuses as it initialises, before it sets up its log.
pub fn relative_store(svc: &MongodService, dbpath: Option<&str>) -> bool {
    matches!(
        svc.verb(),
        Some(MongodServiceVerb::Install | MongodServiceVerb::Reinstall)
    ) && dbpath.is_some_and(|d| !Path::new(d).is_absolute())
}

/// The `--logpath` file, once [`log_to_file`] has moved the output there.
static LOG_FILE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// mongod's `--logpath`: from here on the server's output goes to `path`.
/// Without `append` (`--logappend`) an existing file is first renamed
/// `<path>.<UTC time>`, as mongod renames it ("Renamed existing log file").
/// `logRotate` then rotates it ([`rotate_log`]).
pub fn log_to_file(path: &Path, append: bool) -> Result<(), String> {
    let mut held = LOG_FILE.lock().unwrap_or_else(|p| p.into_inner());
    if !append && path.exists() {
        let aside = rename_aside(path)?;
        // On the console, before the output moves, as mongod says it.
        println!(
            "Renamed existing log file {} to {}",
            path.display(),
            aside.display()
        );
    }
    send_output_to(path)?;
    *held = Some(path.to_path_buf());
    secantus_commands::cluster_admin::LOG_ROTATOR.get_or_init(|| rotate_log);
    Ok(())
}

/// `logRotate` with a `--logpath` file, as mongod's default
/// (`systemLog.logRotate: rename`): the file is renamed `<path>.<UTC time>`
/// and a new one takes the output. A name already taken -- a second
/// rotation within the second -- is an error and the output stays where it
/// was, as mongod's rotation fails then.
pub fn rotate_log() -> Result<(), String> {
    let held = LOG_FILE.lock().unwrap_or_else(|p| p.into_inner());
    let Some(path) = held.as_ref() else {
        return Ok(());
    };
    rename_aside(path)?;
    send_output_to(path)
}

/// Rename `path` to `<path>.<UTC time>`, never over a file already there.
fn rename_aside(path: &Path) -> Result<PathBuf, String> {
    let aside = PathBuf::from(format!("{}.{}", path.display(), utc_stamp()));
    if aside.exists() {
        return Err(format!(
            "renaming {} to {}: the target already exists",
            path.display(),
            aside.display()
        ));
    }
    std::fs::rename(path, &aside)
        .map_err(|e| format!("renaming {} to {}: {e}", path.display(), aside.display()))?;
    Ok(aside)
}

/// Point standard output and error at `path`, appending.
fn send_output_to(path: &Path) -> Result<(), String> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("opening log file {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::fd::IntoRawFd;
        let fd = file.into_raw_fd();
        // SAFETY: `fd` is ours; dup2 replaces descriptors 1 and 2 atomically
        // (closing what they named), and the original is closed after.
        unsafe {
            libc::dup2(fd, 1);
            libc::dup2(fd, 2);
            libc::close(fd);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::IntoRawHandle;
        use windows_sys::Win32::System::Console::{
            SetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
        };
        let handle = file.into_raw_handle();
        // SAFETY: a file handle owned from here to process exit. The one it
        // replaces is left open: a writer may hold it between reading the
        // standard handle and writing, and closing it there could send
        // that line to whatever reused the handle. One handle per rotation.
        unsafe {
            SetStdHandle(STD_OUTPUT_HANDLE, handle as _);
            SetStdHandle(STD_ERROR_HANDLE, handle as _);
        }
    }
    Ok(())
}

/// Now, UTC, as mongod names a renamed log: `2026-12-15T08-55-49`.
fn utc_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}-{:02}-{:02}",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

#[cfg(windows)]
pub mod scm {
    use super::{Layout, Manager, SCM_STOP_WAIT_HINT_MS};
    use super::{State, SCM_DESCRIPTION, SCM_DISPLAY, SCM_PRESHUTDOWN_MS, SCM_SERVICE};
    use std::ffi::c_void;
    use std::io;
    use std::path::PathBuf;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, AtomicUsize, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_CALL_NOT_IMPLEMENTED, ERROR_SERVICE_CANNOT_ACCEPT_CTRL,
        ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_MARKED_FOR_DELETE, ERROR_SERVICE_NOT_ACTIVE,
        ERROR_SERVICE_SPECIFIC_ERROR, HANDLE, NO_ERROR,
    };
    use windows_sys::Win32::System::Console::{SetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE};
    use windows_sys::Win32::System::Services::*;

    /// The standard `DELETE` access right.
    const DELETE: u32 = 0x0001_0000;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    /// An open SCM handle, closed on drop.
    struct Handle(SC_HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: a handle OpenSCManagerW / OpenServiceW / CreateServiceW
            // returned, closed once.
            unsafe { CloseServiceHandle(self.0) };
        }
    }

    fn manager(access: u32) -> io::Result<Handle> {
        // SAFETY: null machine and database name: the local SCM.
        let h = unsafe { OpenSCManagerW(null(), null(), access) };
        if h.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Handle(h))
        }
    }

    /// The service `name`, or `None` when it is not installed.
    fn open(m: &Handle, name: &str, access: u32) -> io::Result<Option<Handle>> {
        let n = wide(name);
        // SAFETY: a live manager handle and a NUL-terminated name.
        let h = unsafe { OpenServiceW(m.0, n.as_ptr(), access) };
        if !h.is_null() {
            return Ok(Some(Handle(h)));
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) {
            Ok(None)
        } else {
            Err(e)
        }
    }

    /// `what` failed with `e`; an access refusal names the elevated prompt
    /// it needs, as `mongod --install` is refused ("Access is denied. (5)").
    fn refused(what: &str, e: io::Error) -> String {
        if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
            format!(
                "{what} needs an elevated prompt (Run as administrator), as mongod --install \
                 does: {e}"
            )
        } else {
            format!("{what}: {e}")
        }
    }

    fn status(h: &Handle) -> io::Result<SERVICE_STATUS_PROCESS> {
        // SAFETY: a zeroed plain-data struct the call fills.
        let mut s: SERVICE_STATUS_PROCESS = unsafe { std::mem::zeroed() };
        let mut needed = 0u32;
        // SAFETY: the buffer is a SERVICE_STATUS_PROCESS of the size passed.
        let ok = unsafe {
            QueryServiceStatusEx(
                h.0,
                SC_STATUS_PROCESS_INFO,
                (&mut s as *mut SERVICE_STATUS_PROCESS).cast(),
                std::mem::size_of::<SERVICE_STATUS_PROCESS>() as u32,
                &mut needed,
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(s)
        }
    }

    /// Fails unless this process may register a service.
    pub fn require_admin() -> Result<(), String> {
        manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)
            .map(drop)
            .map_err(|e| refused("installing a Windows service", e))
    }

    /// The service's state, or `None` when it is not installed. A standard
    /// user may ask.
    pub fn query(name: &str) -> Result<Option<State>, String> {
        let m = manager(SC_MANAGER_CONNECT)
            .map_err(|e| format!("connecting to the Service Control Manager: {e}"))?;
        let Some(h) = open(&m, name, SERVICE_QUERY_STATUS)
            .map_err(|e| format!("opening Windows service {name}: {e}"))?
        else {
            return Ok(None);
        };
        let s = status(&h).map_err(|e| format!("querying Windows service {name}: {e}"))?;
        let running = s.dwCurrentState == SERVICE_RUNNING;
        Ok(Some(State {
            running,
            pid: Some(s.dwProcessId).filter(|p| running && *p != 0),
        }))
    }

    /// Stop the service if it runs and delete it, as `mongod --remove` does:
    /// STOP, then poll each second while it is stopping. Unlike mongod, a
    /// service still starting is waited for first (it accepts no STOP until
    /// it runs, and deleting it then would leave the server running), and
    /// the wait is bounded by the preshutdown timeout.
    pub fn remove(name: &str) -> Result<(), String> {
        let what = format!("removing Windows service {name}");
        let m = manager(SC_MANAGER_CONNECT).map_err(|e| refused(&what, e))?;
        let Some(h) = open(&m, name, SERVICE_QUERY_STATUS | SERVICE_STOP | DELETE)
            .map_err(|e| refused(&what, e))?
        else {
            return Ok(());
        };
        let deadline = Instant::now() + Duration::from_millis(u64::from(SCM_PRESHUTDOWN_MS));
        loop {
            let s = status(&h).map_err(|e| format!("{what}: {e}"))?;
            match s.dwCurrentState {
                SERVICE_STOPPED => break,
                SERVICE_START_PENDING | SERVICE_STOP_PENDING => {}
                _ => {
                    // SAFETY: a zeroed status the call fills.
                    let mut ss: SERVICE_STATUS = unsafe { std::mem::zeroed() };
                    // SAFETY: a live service handle opened with SERVICE_STOP.
                    if unsafe { ControlService(h.0, SERVICE_CONTROL_STOP, &mut ss) } == 0 {
                        let e = io::Error::last_os_error();
                        let benign = [ERROR_SERVICE_NOT_ACTIVE, ERROR_SERVICE_CANNOT_ACCEPT_CTRL];
                        if !benign.iter().any(|c| e.raw_os_error() == Some(*c as i32)) {
                            return Err(format!("{what}: stopping it: {e}"));
                        }
                    }
                }
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "{what}: it did not stop within {}s",
                    SCM_PRESHUTDOWN_MS / 1000
                ));
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        // SAFETY: a live service handle opened with DELETE.
        if unsafe { DeleteService(h.0) } == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(ERROR_SERVICE_MARKED_FOR_DELETE as i32) {
                return Err(format!("{what}: {e}"));
            }
        }
        drop(h);
        // The service goes when its last handle closes; mongod --reinstall
        // waits for that in 500 ms steps.
        for _ in 0..20 {
            match open(&m, name, SERVICE_QUERY_STATUS) {
                Ok(None) => return Ok(()),
                Ok(Some(_)) => std::thread::sleep(Duration::from_millis(500)),
                Err(e) => return Err(format!("{what}: {e}")),
            }
        }
        Err(format!(
            "{what}: it is marked for deletion and still present; close what holds it open \
             (services.msc, Event Viewer) and run the command again"
        ))
    }

    /// Register the service as `mongod --install` does: own process,
    /// automatic start, normal error control, LocalSystem (no account named),
    /// no failure actions, mongod's preshutdown timeout.
    pub fn create(name: &str, command_line: &str) -> Result<(), String> {
        create_named(name, SCM_DISPLAY, SCM_DESCRIPTION, command_line)
    }

    /// [`create`] with the display name and description given, as mongod's
    /// `--serviceDisplayName` and `--serviceDescription` give them.
    pub fn create_named(
        name: &str,
        display: &str,
        description: &str,
        command_line: &str,
    ) -> Result<(), String> {
        let what = format!("creating Windows service {name}");
        let m = manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)
            .map_err(|e| refused(&what, e))?;
        let (n, d, c) = (wide(name), wide(display), wide(command_line));
        // SAFETY: NUL-terminated strings that outlive the call; null load
        // order group, tag, dependencies, account (LocalSystem) and password.
        let h = unsafe {
            CreateServiceW(
                m.0,
                n.as_ptr(),
                d.as_ptr(),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                c.as_ptr(),
                null(),
                null_mut(),
                null(),
                null(),
                null(),
            )
        };
        if h.is_null() {
            return Err(refused(&what, io::Error::last_os_error()));
        }
        let h = Handle(h);
        let mut desc = wide(description);
        let description = SERVICE_DESCRIPTIONW {
            lpDescription: desc.as_mut_ptr(),
        };
        let preshutdown = SERVICE_PRESHUTDOWN_INFO {
            dwPreshutdownTimeout: SCM_PRESHUTDOWN_MS,
        };
        for (level, info, of) in [
            (
                SERVICE_CONFIG_DESCRIPTION,
                (&description as *const SERVICE_DESCRIPTIONW).cast::<c_void>(),
                "description",
            ),
            (
                SERVICE_CONFIG_PRESHUTDOWN_INFO,
                (&preshutdown as *const SERVICE_PRESHUTDOWN_INFO).cast::<c_void>(),
                "preshutdown timeout",
            ),
        ] {
            // SAFETY: `info` points at the struct `level` names, alive here.
            if unsafe { ChangeServiceConfig2W(h.0, level, info) } == 0 {
                return Err(format!(
                    "{what}: setting its {of}: {}",
                    io::Error::last_os_error()
                ));
            }
        }
        Ok(())
    }

    /// Connect to the Service Control Manager as mongod's `--install` and
    /// `--remove` do, with all access: a standard user is refused here,
    /// "Access is denied. (5)", before anything else is tried.
    pub fn connect_for_mongod() -> Result<(), String> {
        manager(SC_MANAGER_ALL_ACCESS)
            .map(drop)
            .map_err(|e| format!("Error connecting to the Service Control Manager: {e}"))
    }

    /// [`remove`], but a service that is not there is an error, as it is to
    /// mongod's `--remove` and `--reinstall`.
    pub fn remove_installed(name: &str) -> Result<(), String> {
        if query(name)?.is_none() {
            return Err(format!("Could not find a service named {name} to remove"));
        }
        remove(name)
    }

    /// Run the service as `user` with `password`, as mongod's
    /// `--serviceUser` / `--servicePassword` do (`ChangeServiceConfig`).
    pub fn set_account(name: &str, user: &str, password: &str) -> Result<(), String> {
        let what = format!("setting the account of Windows service {name}");
        let m = manager(SC_MANAGER_CONNECT).map_err(|e| refused(&what, e))?;
        let h = open(&m, name, SERVICE_CHANGE_CONFIG)
            .map_err(|e| refused(&what, e))?
            .ok_or_else(|| format!("{what}: it is not installed"))?;
        let (u, p) = (wide(user), wide(password));
        // SAFETY: a live handle opened with SERVICE_CHANGE_CONFIG and
        // NUL-terminated strings; null leaves everything else unchanged.
        let ok = unsafe {
            ChangeServiceConfigW(
                h.0,
                SERVICE_NO_CHANGE,
                SERVICE_NO_CHANGE,
                SERVICE_NO_CHANGE,
                null(),
                null(),
                null_mut(),
                null(),
                u.as_ptr(),
                p.as_ptr(),
                null(),
            )
        };
        if ok == 0 {
            return Err(format!("{what}: {}", io::Error::last_os_error()));
        }
        Ok(())
    }

    /// Start the service.
    pub fn start(name: &str) -> Result<(), String> {
        let what = format!("starting Windows service {name}");
        let m = manager(SC_MANAGER_CONNECT).map_err(|e| refused(&what, e))?;
        let h = open(&m, name, SERVICE_START)
            .map_err(|e| refused(&what, e))?
            .ok_or_else(|| format!("{what}: it is not installed"))?;
        // SAFETY: a live service handle opened with SERVICE_START; no args.
        if unsafe { StartServiceW(h.0, 0, null()) } == 0 {
            return Err(format!("{what}: {}", io::Error::last_os_error()));
        }
        Ok(())
    }

    /// What the server gets when it runs as the service.
    pub struct ServiceRun {
        /// The stop channel: the SCM's STOP and PRESHUTDOWN send on it, as a
        /// console Ctrl event does in a foreground server; the `shutdown`
        /// command sends on a clone of the sender.
        pub stop: (Sender<()>, Receiver<()>),
        /// Called once the server is listening: the service reports RUNNING.
        pub ready: Box<dyn FnOnce() + Send>,
    }

    /// The server body `service run` runs: the server's options, and the
    /// service's stop channel and readiness callback. Returns the exit code.
    pub type Serve = fn(&[String], ServiceRun) -> u8;

    struct Pending {
        serve: Serve,
        /// `service run`'s home; none for mongod's `--service`, whose
        /// output goes where its `--logpath` says.
        home: Option<PathBuf>,
        args: Vec<String>,
    }

    static PENDING: Mutex<Option<Pending>> = Mutex::new(None);
    static EXIT: AtomicU8 = AtomicU8::new(1);

    /// The service's status as the SCM is told it.
    struct Reporter {
        handle: AtomicUsize,
        state: AtomicU32,
        checkpoint: AtomicU32,
        done: AtomicBool,
        lock: Mutex<()>,
        stop: Mutex<Option<Sender<()>>>,
    }

    impl Reporter {
        /// Tell the SCM `state`. As mongod's `reportStatus`: STOP and
        /// PRESHUTDOWN are accepted except while pending or stopped, and the
        /// checkpoint advances on every pending report.
        fn report(&self, state: u32, wait_hint: u32, exit: u8) {
            let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
            if self.done.load(Ordering::SeqCst) {
                return;
            }
            let pending = !matches!(state, SERVICE_RUNNING | SERVICE_STOPPED);
            let status = SERVICE_STATUS {
                dwServiceType: SERVICE_WIN32_OWN_PROCESS,
                dwCurrentState: state,
                dwControlsAccepted: if pending || state == SERVICE_STOPPED {
                    0
                } else {
                    SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_PRESHUTDOWN
                },
                dwWin32ExitCode: if exit == 0 {
                    NO_ERROR
                } else {
                    ERROR_SERVICE_SPECIFIC_ERROR
                },
                dwServiceSpecificExitCode: u32::from(exit),
                dwCheckPoint: if pending {
                    self.checkpoint.fetch_add(1, Ordering::SeqCst) + 1
                } else {
                    0
                },
                dwWaitHint: wait_hint,
            };
            self.state.store(state, Ordering::SeqCst);
            if state == SERVICE_STOPPED {
                self.done.store(true, Ordering::SeqCst);
            }
            // SAFETY: the handle RegisterServiceCtrlHandlerExW returned,
            // valid for the life of the process.
            unsafe {
                SetServiceStatus(
                    self.handle.load(Ordering::SeqCst) as SERVICE_STATUS_HANDLE,
                    &status,
                )
            };
        }
    }

    /// Run as the installed service: `service run --home <home> [SERVER
    /// OPTIONS]`, the command line `install` registers. Connects to the SCM
    /// and returns once the service has stopped, with its exit code.
    pub fn run_service(words: &[String], serve: Serve) -> Result<u8, String> {
        let (home, args) = match words {
            [flag, home, rest @ ..] if flag == "--home" => (PathBuf::from(home), rest.to_vec()),
            _ => return Err("expected --home <dir> and the server's options".to_string()),
        };
        dispatch(Pending {
            serve,
            home: Some(home),
            args,
        })
    }

    /// Run as a service `--install` registered: the server's own command
    /// line, `--service` in it, as mongod's service runs.
    pub fn run_mongod_service(args: &[String], serve: Serve) -> Result<u8, String> {
        dispatch(Pending {
            serve,
            home: None,
            args: args.to_vec(),
        })
    }

    fn dispatch(pending: Pending) -> Result<u8, String> {
        *PENDING.lock().unwrap_or_else(|p| p.into_inner()) = Some(pending);
        let mut name = wide(SCM_SERVICE);
        let table = [
            SERVICE_TABLE_ENTRYW {
                lpServiceName: name.as_mut_ptr(),
                lpServiceProc: Some(service_main),
            },
            SERVICE_TABLE_ENTRYW {
                lpServiceName: null_mut(),
                lpServiceProc: None,
            },
        ];
        // SAFETY: a null-terminated table whose name outlives the call,
        // which returns when the service has stopped.
        if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
            return Err(format!(
                "the Service Control Manager starts the installed service with this; it is not \
                 run by hand ({})",
                io::Error::last_os_error()
            ));
        }
        Ok(EXIT.load(Ordering::SeqCst))
    }

    /// Point the process's standard output and error at the log, and give
    /// the server the installing user's home and `~/.secantus` as its
    /// working directory, as the launchd and systemd services run it: the
    /// config file is discovered there as usual.
    fn prepare(home: &PathBuf) -> Result<(), String> {
        use std::os::windows::io::IntoRawHandle;
        let layout = Layout::new(Manager::Scm, home, None, None);
        std::fs::create_dir_all(&layout.root)
            .map_err(|e| format!("creating {}: {e}", layout.root.display()))?;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&layout.log)
            .map_err(|e| format!("opening {}: {e}", layout.log.display()))?;
        let handle = log.into_raw_handle() as HANDLE;
        // SAFETY: a file handle owned from here to process exit.
        unsafe {
            SetStdHandle(STD_OUTPUT_HANDLE, handle);
            SetStdHandle(STD_ERROR_HANDLE, handle);
        }
        std::env::set_var("HOME", home);
        std::env::set_current_dir(&layout.root)
            .map_err(|e| format!("entering {}: {e}", layout.root.display()))
    }

    unsafe extern "system" fn control(
        control: u32,
        _event_type: u32,
        _event_data: *mut c_void,
        context: *mut c_void,
    ) -> u32 {
        // SAFETY: the leaked Reporter service_main registered.
        let reporter = unsafe { &*(context as *const Reporter) };
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_PRESHUTDOWN => {
                reporter.report(SERVICE_STOP_PENDING, SCM_STOP_WAIT_HINT_MS, 0);
                if let Some(tx) = reporter
                    .stop
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                {
                    let _ = tx.send(());
                }
                NO_ERROR
            }
            SERVICE_CONTROL_INTERROGATE => NO_ERROR,
            _ => ERROR_CALL_NOT_IMPLEMENTED,
        }
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut windows_sys::core::PWSTR) {
        let reporter: &'static Reporter = Box::leak(Box::new(Reporter {
            handle: AtomicUsize::new(0),
            state: AtomicU32::new(SERVICE_START_PENDING),
            checkpoint: AtomicU32::new(0),
            done: AtomicBool::new(false),
            lock: Mutex::new(()),
            stop: Mutex::new(None),
        }));
        let name = wide(SCM_SERVICE);
        // SAFETY: a NUL-terminated name; the context is the leaked Reporter.
        let handle = unsafe {
            RegisterServiceCtrlHandlerExW(
                name.as_ptr(),
                Some(control),
                (reporter as *const Reporter).cast_mut().cast(),
            )
        };
        if handle.is_null() {
            return;
        }
        reporter.handle.store(handle as usize, Ordering::SeqCst);
        reporter.report(SERVICE_START_PENDING, SCM_STOP_WAIT_HINT_MS, 0);
        // Recovery at start and the final checkpoint at stop can each take
        // longer than one wait hint: renew it every half, as mongod's stop
        // loop does, while the service is pending.
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(u64::from(SCM_STOP_WAIT_HINT_MS / 2)));
            if reporter.done.load(Ordering::SeqCst) {
                return;
            }
            let state = reporter.state.load(Ordering::SeqCst);
            if matches!(state, SERVICE_START_PENDING | SERVICE_STOP_PENDING) {
                reporter.report(state, SCM_STOP_WAIT_HINT_MS, 0);
            }
        });
        let pending = PENDING.lock().unwrap_or_else(|p| p.into_inner()).take();
        let code = match pending {
            Some(Pending { serve, home, args }) => match home.as_ref().map_or(Ok(()), prepare) {
                Ok(()) => {
                    let (tx, rx) = mpsc::channel();
                    *reporter.stop.lock().unwrap_or_else(|p| p.into_inner()) = Some(tx.clone());
                    serve(
                        &args,
                        ServiceRun {
                            stop: (tx, rx),
                            ready: Box::new(move || reporter.report(SERVICE_RUNNING, 0, 0)),
                        },
                    )
                }
                Err(msg) => {
                    eprintln!("secantusd-mdb service run: {msg}");
                    1
                }
            },
            None => 1,
        };
        EXIT.store(code, Ordering::SeqCst);
        reporter.report(SERVICE_STOPPED, 0, code);
    }
}

/// The SCM steps are never planned off Windows; these say so if they are.
#[cfg(not(windows))]
pub mod scm {
    use super::State;

    const WINDOWS_ONLY: &str = "the Service Control Manager is Windows-only";

    pub fn require_admin() -> Result<(), String> {
        Err(WINDOWS_ONLY.to_string())
    }

    pub fn query(_name: &str) -> Result<Option<State>, String> {
        Err(WINDOWS_ONLY.to_string())
    }

    pub fn remove(_name: &str) -> Result<(), String> {
        Err(WINDOWS_ONLY.to_string())
    }

    pub fn create(_name: &str, _command_line: &str) -> Result<(), String> {
        Err(WINDOWS_ONLY.to_string())
    }

    pub fn create_named(_: &str, _: &str, _: &str, _: &str) -> Result<(), String> {
        Err(WINDOWS_ONLY.to_string())
    }

    pub fn connect_for_mongod() -> Result<(), String> {
        Err(WINDOWS_ONLY.to_string())
    }

    pub fn remove_installed(_name: &str) -> Result<(), String> {
        Err(WINDOWS_ONLY.to_string())
    }

    pub fn set_account(_: &str, _: &str, _: &str) -> Result<(), String> {
        Err(WINDOWS_ONLY.to_string())
    }

    pub fn start(_name: &str) -> Result<(), String> {
        Err(WINDOWS_ONLY.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(ws: &[&str]) -> Vec<String> {
        ws.iter().map(|s| s.to_string()).collect()
    }

    fn mac() -> Layout {
        Layout::new(Manager::Launchd, Path::new("/Users/ada"), None, None)
    }

    fn linux() -> Layout {
        Layout::new(Manager::Systemd, Path::new("/home/ada"), None, None)
    }

    fn windows() -> Layout {
        Layout::new(
            Manager::Scm,
            Path::new(r"C:\Users\ada"),
            None,
            Some(Path::new(r"C:\Program Files")),
        )
    }

    #[test]
    fn the_layout_lives_under_dot_secantus() {
        let l = mac();
        assert_eq!(l.root, Path::new("/Users/ada/.secantus"));
        assert_eq!(
            l.binary,
            Path::new("/Users/ada/.secantus/bin/secantusd-mdb")
        );
        assert_eq!(l.data, Path::new("/Users/ada/.secantus/data"));
        assert_eq!(l.log, Path::new("/Users/ada/.secantus/secantusd-mdb.log"));
        assert_eq!(
            l.service_file.as_deref(),
            Some(Path::new(
                "/Users/ada/Library/LaunchAgents/com.secantusdb.secantusd-mdb.plist"
            ))
        );
        assert_eq!(
            linux().service_file.as_deref(),
            Some(Path::new(
                "/home/ada/.config/systemd/user/secantusd-mdb.service"
            ))
        );
        let xdg = Layout::new(
            Manager::Systemd,
            Path::new("/home/ada"),
            Some(Path::new("/cfg")),
            None,
        );
        assert_eq!(
            xdg.service_file.as_deref(),
            Some(Path::new("/cfg/systemd/user/secantusd-mdb.service"))
        );
        // Windows: the binary where only administrators write, the rest
        // under the user's ~/.secantus, and no service file.
        let w = windows();
        let program_files = Path::new(r"C:\Program Files");
        let home = Path::new(r"C:\Users\ada");
        assert_eq!(
            w.binary,
            program_files
                .join("SecantusDB")
                .join("bin")
                .join("secantusd-mdb.exe")
        );
        assert_eq!(w.data, home.join(".secantus").join("data"));
        assert_eq!(w.log, home.join(".secantus").join("secantusd-mdb.log"));
        assert_eq!(w.service_file, None);
    }

    #[test]
    fn windows_arguments_read_back_as_written() {
        assert_eq!(windows_arg("plain"), "plain");
        assert_eq!(windows_arg(""), "\"\"");
        assert_eq!(windows_arg(r"C:\a b\"), r#""C:\a b\\""#);
        assert_eq!(windows_arg(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(windows_arg(r#"a\"b"#), r#""a\\\"b""#);
        // A backslash not before a quote, or at the end, stays single.
        assert_eq!(windows_arg(r"C:\dir\x y"), r#""C:\dir\x y""#);
    }

    #[test]
    fn the_windows_service_runs_service_run_with_the_quoted_binary() {
        let w = windows();
        let args = service_args(&words(&["--port", "27999"]), Path::new(r"C:\work"), &w);
        assert_eq!(
            scm_command_line(&w, &args),
            format!(
                r#""{}" service run --home C:\Users\ada --port 27999 --storage-path {}"#,
                w.binary.display(),
                w.data.display()
            )
        );
        // As a Windows host joins them, the line the SCM stores.
        #[cfg(windows)]
        assert_eq!(
            scm_command_line(&w, &args),
            r#""C:\Program Files\SecantusDB\bin\secantusd-mdb.exe" service run --home C:\Users\ada --port 27999 --storage-path C:\Users\ada\.secantus\data"#
        );
        let steps = install_steps(
            Manager::Scm,
            &w,
            Path::new(r"C:\dl\secantusd-mdb.exe"),
            &args,
            "",
        );
        // An installed service is stopped and removed before its binary is
        // replaced, then the new one is registered and started.
        let order: Vec<usize> = [
            |s: &Step| matches!(s, Step::ScmRemove(_)),
            |s: &Step| matches!(s, Step::CopyBinary { .. }),
            |s: &Step| matches!(s, Step::ScmCreate { .. }),
            |s: &Step| matches!(s, Step::ScmStart(_)),
        ]
        .iter()
        .map(|f| steps.iter().position(f).expect("step present"))
        .collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
        assert!(steps.contains(&Step::MakeDir(w.data.clone())));
        assert!(!steps
            .iter()
            .any(|s| matches!(s, Step::Write { .. } | Step::Run { .. })));
        let un = uninstall_steps(Manager::Scm, &w, "");
        assert_eq!(
            un,
            [
                Step::ScmRemove(SCM_SERVICE.to_string()),
                Step::Remove(w.binary.clone())
            ]
        );
        let shown = Step::ScmCreate {
            name: SCM_SERVICE.to_string(),
            command_line: "x".to_string(),
        }
        .to_string();
        assert!(shown.contains("start: automatic; account: LocalSystem; on failure: no restart; preshutdown timeout: 600000 ms"), "{shown}");
    }

    /// mongod 8.2.11's `constructServiceArgv`: the service-only words go,
    /// in both spellings, and `--service` closes the line (RM-10021).
    #[test]
    fn the_mongod_service_argv_drops_the_service_options() {
        let argv = words(&[
            "--install",
            "--serviceName",
            "db1",
            "--serviceDisplayName=DB One",
            "--logpath",
            r"C:\logs\db1.log",
            "--serviceUser",
            "svc",
            "--servicePassword=secret",
            "--port",
            "27031",
            "--serviceDescription",
            "the db",
            "--reinstall",
            "-service",
        ]);
        assert_eq!(
            mongod_service_argv(&argv),
            words(&[
                "--logpath",
                r"C:\logs\db1.log",
                "--port",
                "27031",
                "--service"
            ])
        );
        assert_eq!(
            command_line(
                Path::new(r"C:\Program Files\x.exe"),
                &words(&["--dbpath", r"C:\a b"])
            ),
            r#""C:\Program Files\x.exe" --dbpath "C:\a b""#
        );
    }

    #[test]
    fn mongods_service_verbs_in_mongods_order() {
        let mut s = MongodService::default();
        assert_eq!(s.verb(), None);
        s.service = true;
        assert_eq!(s.verb(), Some(MongodServiceVerb::Run));
        s.remove = true;
        assert_eq!(s.verb(), Some(MongodServiceVerb::Remove));
        s.install = true;
        assert_eq!(s.verb(), Some(MongodServiceVerb::Install));
        s.reinstall = true;
        assert_eq!(s.verb(), Some(MongodServiceVerb::Reinstall));
    }

    #[test]
    fn a_log_stamp_is_mongods_shape() {
        let stamp = utc_stamp();
        assert_eq!(stamp.len(), "2026-12-15T08-55-49".len(), "{stamp}");
        assert_eq!(&stamp[10..11], "T");
        assert!(!stamp.contains(':'), "{stamp}");
    }

    #[test]
    fn parse_actions() {
        assert_eq!(parse_action(&[]).unwrap(), Action::Help);
        assert_eq!(parse_action(&words(&["--help"])).unwrap(), Action::Help);
        assert_eq!(
            parse_action(&words(&["install", "--port", "27018", "--dry-run"])).unwrap(),
            Action::Install {
                args: words(&["--port", "27018"]),
                dry_run: true
            }
        );
        assert_eq!(
            parse_action(&words(&["uninstall"])).unwrap(),
            Action::Uninstall { dry_run: false }
        );
        assert_eq!(parse_action(&words(&["status"])).unwrap(), Action::Status);
        // The server's own validation applies to install's options.
        assert!(parse_action(&words(&["install", "--port", "x"])).is_err());
        assert!(parse_action(&words(&["install", "--bogus"])).is_err());
        assert!(parse_action(&words(&["install", "--repair"])).is_err());
        for path in ["/d\nExecStartPre=/bin/true", "/d\r", "/d\0", "/d\u{7f}"] {
            let refused = parse_action(&words(&["install", "--storage-path", path]));
            assert!(refused.unwrap_err().starts_with("a control character"));
        }
        assert!(parse_action(&words(&["install", "--help"])).is_err());
        assert!(parse_action(&words(&["status", "--port", "1"])).is_err());
        assert!(parse_action(&words(&["status", "--dry-run"])).is_err());
        assert!(parse_action(&words(&["start"])).is_err());
    }

    #[test]
    // The expected paths are joined as the code joins them, so these run on
    // every host: a Windows host joins `/Users/ada` and `.secantus` with `\`.
    fn service_args_default_the_store_and_make_paths_absolute() {
        let l = mac();
        let cwd = Path::new("/work");
        let shown = |p: PathBuf| p.to_string_lossy().into_owned();
        assert_eq!(
            service_args(&words(&["--port", "27018"]), cwd, &l),
            ["--port", "27018", "--storage-path", &shown(l.data.clone())]
        );
        assert_eq!(
            service_args(&words(&["--dbpath", "db", "--config=conf/s.toml"]), cwd, &l),
            [
                "--dbpath".to_string(),
                shown(cwd.join("db")),
                format!("--config={}", shown(cwd.join("conf/s.toml")))
            ]
        );
        let abs = if cfg!(windows) {
            r"C:\abs\db"
        } else {
            "/abs/db"
        };
        assert_eq!(
            service_args(&words(&[&format!("--storage-path={abs}")]), cwd, &l),
            [format!("--storage-path={abs}")]
        );
    }

    #[test]
    fn the_plist_runs_the_copied_binary_with_mongods_limits() {
        let l = mac();
        let p = launchd_plist(&l, &words(&["--port", "27018", "--storage-path", "/a&b"]));
        assert!(p.contains("<string>com.secantusdb.secantusd-mdb</string>"));
        assert!(p.contains(&format!(
            "<string>{}</string>\n        <string>--port</string>\n        <string>27018</string>",
            l.binary.display()
        )));
        assert!(p.contains("<string>/a&amp;b</string>"));
        assert!(p.contains("<key>KeepAlive</key>\n    <false/>"));
        assert!(p.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(p.contains("<key>ExitTimeOut</key>\n    <integer>60</integer>"));
        assert_eq!(p.matches("<integer>64000</integer>").count(), 2);
        assert_eq!(
            p.matches(&format!("<string>{}</string>", l.log.display()))
                .count(),
            2
        );
    }

    #[test]
    fn the_unit_quotes_what_systemd_would_split() {
        let l = Layout::new(Manager::Systemd, Path::new("/home/a da"), None, None);
        let u = systemd_unit(
            &l,
            &words(&["--port", "27018", "--storage-path", "/x/100%"]),
        );
        // The binary's path has a space, so it is quoted.
        let binary = systemd_word(&l.binary.to_string_lossy());
        assert!(binary.starts_with('"'), "{binary}");
        assert!(u.contains(&format!(
            "ExecStart={binary} --port 27018 --storage-path /x/100%%\n"
        )));
        assert!(u.contains(&format!("StandardOutput=append:{}\n", l.log.display())));
        assert!(u.contains("LimitNOFILE=64000\n"));
        assert!(u.contains("TimeoutStopSec=90\n"));
        assert!(u.contains("WantedBy=default.target\n"));
        assert!(!u.contains("Restart="));
        assert_eq!(systemd_word("a\"b"), "\"a\\\"b\"");
        assert_eq!(systemd_word("$HOME"), "$$HOME");
    }

    #[test]
    fn install_replaces_and_uninstall_keeps_the_data() {
        let l = mac();
        let args = service_args(&[], Path::new("/w"), &l);
        let steps = install_steps(
            Manager::Launchd,
            &l,
            Path::new("/tmp/secantusd-mdb"),
            &args,
            "501",
        );
        assert!(steps.contains(&Step::MakeDir(l.data.clone())));
        assert!(steps.contains(&Step::CopyBinary {
            from: PathBuf::from("/tmp/secantusd-mdb"),
            to: l.binary.clone()
        }));
        let runs: Vec<String> = steps
            .iter()
            .filter_map(|s| match s {
                Step::Run { argv, .. } => Some(argv.join(" ")),
                _ => None,
            })
            .collect();
        assert_eq!(
            runs,
            [
                "launchctl bootout gui/501/com.secantusdb.secantusd-mdb".to_string(),
                format!(
                    "launchctl bootstrap gui/501 {}",
                    l.service_file.as_ref().unwrap().display()
                ),
            ]
        );
        // The old job is gone before the new one is bootstrapped: a bootstrap
        // of a label still stopping fails with `5: Input/output error`.
        let order: Vec<usize> = [
            |s: &Step| matches!(s, Step::Run { argv, .. } if argv[1] == "bootout"),
            |s: &Step| matches!(s, Step::WaitUnloaded(_)),
            |s: &Step| matches!(s, Step::Write { .. }),
            |s: &Step| matches!(s, Step::Run { argv, .. } if argv[1] == "bootstrap"),
        ]
        .iter()
        .map(|f| steps.iter().position(f).expect("step present"))
        .collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
        assert!(steps.contains(&Step::WaitUnloaded(
            "gui/501/com.secantusdb.secantusd-mdb".to_string()
        )));
        assert!(
            uninstall_steps(Manager::Launchd, &l, "501").contains(&Step::WaitUnloaded(
                "gui/501/com.secantusdb.secantusd-mdb".to_string()
            ))
        );
        // Installing from the installed binary copies nothing.
        let again = install_steps(Manager::Launchd, &l, &l.binary.clone(), &args, "501");
        assert!(!again.iter().any(|s| matches!(s, Step::CopyBinary { .. })));

        let lx = linux();
        let un = uninstall_steps(Manager::Systemd, &lx, "1000");
        assert!(un.contains(&Step::Remove(lx.service_file.clone().unwrap())));
        assert!(un.contains(&Step::Remove(lx.binary.clone())));
        assert!(!un
            .iter()
            .any(|s| matches!(s, Step::Remove(p) if p == &lx.data || p == &lx.log)));
    }

    #[test]
    fn states_and_the_listening_line() {
        let s = parse_launchd_state("\tstate = running\n\tpid = 4242\n");
        assert_eq!(
            s,
            State {
                running: true,
                pid: Some(4242)
            }
        );
        let s = parse_launchd_state("\tstate = not running\n");
        assert_eq!(
            s,
            State {
                running: false,
                pid: None
            }
        );
        // `launchctl print` as macOS 26 writes it: nested blocks carry their
        // own `state = active` after the service's, which must not win.
        let s = parse_launchd_state(
            "gui/501/com.secantusdb.secantusd-mdb = {\n\tactive count = 1\n\
             \tstate = running\n\texit timeout = 60\n\tpid = 14405\n\
             \tendpoints = {\n\t\t\"x\" = {\n\t\t\tstate = active\n\t\t}\n\t}\n\
             \tevent channels = {\n\t\tstate = active\n\t}\n}\n",
        );
        assert_eq!(
            s,
            State {
                running: true,
                pid: Some(14405)
            }
        );
        let s = parse_systemd_state("MainPID=77\nActiveState=active\n");
        assert_eq!(
            s,
            State {
                running: true,
                pid: Some(77)
            }
        );
        let s = parse_systemd_state("MainPID=0\nActiveState=inactive\n");
        assert_eq!(
            s,
            State {
                running: false,
                pid: None
            }
        );
        assert_eq!(
            listening_address("x\nsecantusd-mdb listening on 127.0.0.1:1\ny\nsecantusd-mdb listening on 127.0.0.1:2\n"),
            Some("127.0.0.1:2".to_string())
        );
        assert_eq!(listening_address("nothing"), None);
    }
}
