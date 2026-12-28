//! One awake database: a server whose files are a volume in object storage,
//! told what to do over a socket by the gateway that started it
//! (`tasks/plan-agent-cloud.md`, "Contract between the gateway and a worker").

mod files;

use std::io::{BufRead, BufReader, Write};
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use secantus_storage::Files;
use secantus_volume::{
    Error, FileStore, ObjectStore, Options, S3Config, S3Store, SocketStore, Volume,
};
use serde::Deserialize;
use serde_json::{json, Value};

pub use files::VolumeFiles;

/// The control socket, as the gateway hands it down.
const CONTROL_FD: i32 = 3;

/// The part of the cache a volume keeps on this machine's disk.
const DISK_CACHE: u64 = 1 << 30;

/// What a server is started with.
pub struct Start {
    /// An empty directory for what is only this process's.
    pub home: PathBuf,
    pub files: Files,
    pub listen: PathBuf,
    /// In WiredTiger's syntax.
    pub cache_size: String,
}

/// A server that is running. Dropping it stops it and closes its store.
pub trait Server {
    /// Open cursors and open transactions, which sleep would lose.
    fn open_work(&self) -> (u64, u64);
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Request {
    Open {
        #[allow(dead_code)]
        database: String,
        store: String,
        volume: String,
        cache_dir: PathBuf,
        listen: PathBuf,
        cache_mb: u32,
        /// The volume's last segment, if the gateway knows it.
        #[serde(default)]
        head: Option<u64>,
    },
    Status,
    Sleep,
}

/// An object store from its address: `unix:///a/socket` the gateway serves
/// this one volume on, `file:///a/directory`, or `s3://bucket/prefix`.
fn store(address: &str) -> Result<Arc<dyn ObjectStore>, Error> {
    Ok(match address.split_once("://") {
        Some(("unix", path)) => Arc::new(SocketStore::new(path)),
        Some(("file", path)) => Arc::new(FileStore::new(path)?),
        _ => Arc::new(S3Store::new(S3Config::from_url(address)?)?),
    })
}

struct Awake {
    server: Box<dyn Server>,
    volume: Arc<Volume>,
}

fn refusal(error: impl ToString, fenced: bool) -> Value {
    json!({"ok": false, "error": error.to_string(), "fenced": fenced})
}

fn volume_refusal(e: &Error) -> Value {
    refusal(e, matches!(e, Error::Fenced { .. }))
}

impl Awake {
    /// Close the store, then the volume: every write of the first is in the
    /// second, and durable, once this has answered.
    fn sleep(self) -> Result<u64, Error> {
        let Awake { server, volume } = self;
        drop(server);
        volume.close()
    }
}

/// Serve the gateway until it says to sleep or goes away.
pub fn run(start: impl Fn(Start) -> Result<Box<dyn Server>, String>) -> ExitCode {
    // SAFETY: the contract gives this process that descriptor, open and its
    // own; `fcntl` says whether it is there.
    let control = unsafe {
        if libc::fcntl(CONTROL_FD, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
            eprintln!("this program is started by secantusd-cloud, with a socket as descriptor 3");
            return ExitCode::from(2);
        }
        UnixStream::from_raw_fd(CONTROL_FD)
    };
    let mut replies = match control.try_clone() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("the control socket: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut awake: Option<Awake> = None;
    let mut lines = BufReader::new(control).lines();
    loop {
        let line = match lines.next() {
            Some(Ok(line)) => line,
            // The gateway is gone, and with it every client.
            Some(Err(_)) | None => {
                return match awake.map(Awake::sleep) {
                    Some(Err(e)) => {
                        eprintln!("closing after the gateway went: {e}");
                        ExitCode::FAILURE
                    }
                    _ => ExitCode::SUCCESS,
                }
            }
        };
        let mut done = false;
        let reply = match serde_json::from_str::<Request>(&line) {
            Err(e) => refusal(format!("not a request: {e}"), false),
            Ok(Request::Open { .. }) if awake.is_some() => refusal("already open", false),
            Ok(Request::Open {
                store: address,
                volume,
                cache_dir,
                listen,
                cache_mb,
                head,
                ..
            }) => {
                let started = Instant::now();
                let options = Options {
                    cache_dir,
                    cache_bytes: DISK_CACHE,
                    head,
                };
                match open(&address, &volume, &options, listen, cache_mb, &start) {
                    Ok(a) => {
                        awake = Some(a);
                        json!({"ok": true, "ms": started.elapsed().as_secs_f64() * 1000.0})
                    }
                    Err(refused) => {
                        done = true;
                        refused
                    }
                }
            }
            Ok(Request::Status) => {
                let (cursors, transactions) =
                    awake.as_ref().map_or((0, 0), |a| a.server.open_work());
                json!({"ok": true, "cursors": cursors, "transactions": transactions})
            }
            Ok(Request::Sleep) => {
                done = true;
                match awake.take().map(Awake::sleep) {
                    None => json!({"ok": true}),
                    Some(Ok(head)) => json!({"ok": true, "head": head}),
                    Some(Err(e)) => volume_refusal(&e),
                }
            }
        };
        let ok = reply["ok"] == true;
        if let Err(e) = replies.write_all(format!("{reply}\n").as_bytes()) {
            eprintln!("answering the gateway: {e}");
        }
        if done {
            return if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
    }
}

fn open(
    address: &str,
    name: &str,
    options: &Options,
    listen: PathBuf,
    cache_mb: u32,
    start: impl Fn(Start) -> Result<Box<dyn Server>, String>,
) -> Result<Awake, Value> {
    let store = store(address).map_err(|e| volume_refusal(&e))?;
    let volume = Arc::new(Volume::open(store, name, options).map_err(|e| volume_refusal(&e))?);
    // Until a client is let in, nothing that is written has been promised to
    // anyone: the first commit that is waits for all of it.
    volume.set_lazy(true);
    let home = Path::new(&listen).with_file_name("home");
    std::fs::create_dir_all(&home)
        .map_err(|e| refusal(format!("{}: {e}", home.display()), false))?;
    let server = start(Start {
        home,
        files: Files(Arc::new(VolumeFiles(volume.clone()))),
        listen,
        cache_size: format!("{cache_mb}M"),
    })
    .map_err(|e| refusal(e, false))?;
    volume.set_lazy(false);
    Ok(Awake { server, volume })
}
