//! One awake database: a server whose files are a volume in object storage,
//! told what to do over a socket by the gateway that started it
//! (`tasks/plan-agent-cloud.md`, "Contract between the gateway and a worker").

mod allocator;
mod control;
#[cfg(target_os = "linux")]
mod copy;
mod files;
#[cfg(target_os = "linux")]
pub mod sandbox;

use std::os::fd::FromRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use secantus_storage::Files;
use secantus_volume::{
    Error, FileStore, ObjectStore, Options, S3Config, S3Store, SocketStore, Volume,
};
use serde::Deserialize;
use serde_json::{json, Value};

pub use allocator::Allocator;
use control::Control;
pub use files::VolumeFiles;

/// The control socket, as the gateway hands it down.
const CONTROL_FD: i32 = 3;

/// The most of a volume that is kept on this machine's disk.
const DISK_CACHE: u64 = 1 << 30;

/// What a server is started with.
pub struct Start {
    /// An empty directory for what is only this process's.
    pub home: PathBuf,
    pub files: Files,
    /// Clients may connect to it already.
    pub listener: UnixListener,
    /// In WiredTiger's syntax.
    pub cache_size: String,
    /// In bytes: what one transaction may take, its share of the cache included.
    pub transaction_memory: u64,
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
        /// The most this process may use, which the gateway sees to.
        memory_mb: u32,
        /// The most one of its files on this machine may hold. The gateway
        /// sees to what they hold together.
        disk_mb: u32,
        /// The volume's last segment, if the gateway knows it.
        #[serde(default)]
        head: Option<u64>,
    },
    Status,
    Sleep,
    /// Make another worker, to run in `dir`, out of this one. With it come the
    /// new worker's control socket and the files it enters its control groups
    /// by.
    Copy {
        dir: PathBuf,
    },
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
    tidying: Tidying,
}

/// Between looks at whether an awake database's segments are to be tidied.
const TIDY_LOOK: Duration = Duration::from_secs(60);
/// Segments written since they last were, for them to be.
const TIDY_EVERY: u64 = 512;

/// Set once the database closes. Locked while its segments are tidied.
struct Tidying(Arc<Mutex<bool>>);

impl Tidying {
    /// A database that never sleeps is not tidied by its close, and one
    /// current byte keeps a segment whose every other byte is old.
    fn begin(volume: &Arc<Volume>) -> std::io::Result<Tidying> {
        let closing = Arc::new(Mutex::new(false));
        let (volume, held) = (Arc::downgrade(volume), closing.clone());
        std::thread::Builder::new()
            .name("volume-tidy".into())
            .stack_size(256 << 10)
            .spawn(move || {
                let mut tidied = 0;
                loop {
                    std::thread::sleep(TIDY_LOOK);
                    let closing = held.lock().unwrap_or_else(|e| e.into_inner());
                    let (false, Some(volume)) = (*closing, volume.upgrade()) else {
                        return;
                    };
                    if volume.stats().segments_written < tidied + TIDY_EVERY {
                        continue;
                    }
                    // A volume that fails says so to the next commit as well.
                    if let Err(e) = volume.rewrite() {
                        eprintln!("tidying the volume: {e}");
                        return;
                    }
                    tidied = volume.stats().segments_written;
                }
            })?;
        Ok(Tidying(closing))
    }

    fn end(self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
    }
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
        let Awake {
            server,
            volume,
            tidying,
        } = self;
        drop(server);
        tidying.end();
        // Nothing else uses the volume now, and nobody waits for it.
        volume.rewrite()?;
        volume.close()
    }
}

/// No 2 MB pages in this process or its copies. The allocator asks for them,
/// and one is cleared, and stays, when its first byte is written: WiredTiger's
/// log buffers alone, of which a commit writes some hundred bytes each, were
/// 32 MB of every database awake.
fn small_pages() {
    #[cfg(target_os = "linux")]
    // SAFETY: changes a setting of this process; the unused arguments are 0,
    // as it asks.
    if unsafe { libc::prctl(libc::PR_SET_THP_DISABLE, 1, 0, 0, 0) } != 0 {
        let e = std::io::Error::last_os_error();
        eprintln!("this worker takes more memory than it could: PR_SET_THP_DISABLE: {e}");
    }
}

/// Serve the gateway until it says to sleep or goes away.
///
/// `prepare` does what a server does once a process, and must leave no thread
/// behind: this process is told which database it is much later, and
/// everything it can do before that is not waited for. `copied` is called in a
/// copy, to forget what may not be the same in two processes.
pub fn run(
    prepare: impl Fn() -> Result<(), String> + Sync,
    copied: impl Fn(),
    start: impl Fn(Start) -> Result<Box<dyn Server>, String>,
) -> ExitCode {
    // SAFETY: the contract gives this process that descriptor, open and its
    // own; `fcntl` says whether it is there.
    let mut control = unsafe {
        if libc::fcntl(CONTROL_FD, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
            eprintln!("this program is started by secantusd-cloud, with a socket as descriptor 3");
            return ExitCode::from(2);
        }
        Control::new(UnixStream::from_raw_fd(CONTROL_FD))
    };
    // The gateway starts it in a directory of its own. Set while the process
    // has one thread.
    match std::env::current_dir() {
        Ok(own) => std::env::set_var("TMPDIR", own),
        Err(e) => {
            eprintln!("its own directory: {e}");
            return ExitCode::FAILURE;
        }
    }
    allocator::give_back_soon();
    small_pages();
    // Everything still works without it, only not as fast.
    //
    // On a thread that ends: what it leaves in its thread-locals, a random
    // generator's state above all, would be the same in every copy.
    std::thread::scope(|s| match s.spawn(&prepare).join() {
        Ok(Ok(())) => {}
        Ok(Err(e)) => eprintln!("preparing: {e}"),
        Err(_) => eprintln!("preparing: it panicked"),
    });
    let mut awake: Option<Awake> = None;
    loop {
        let Some((line, given)) = control.next() else {
            return match awake.map(Awake::sleep) {
                Some(Err(e)) => {
                    eprintln!("closing after the gateway went: {e}");
                    ExitCode::FAILURE
                }
                _ => ExitCode::SUCCESS,
            };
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
                memory_mb,
                disk_mb,
                head,
                ..
            }) => {
                let started = Instant::now();
                let options = Options {
                    cache_dir,
                    cache_bytes: disk_cache(disk_mb),
                    head,
                };
                let most = Most {
                    cache_mb,
                    memory_mb,
                    disk_mb,
                };
                match open(&address, &volume, &options, listen, &most, &start) {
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
            Ok(Request::Copy { .. }) if awake.is_some() => {
                refusal("a worker with a database is not copied", false)
            }
            #[cfg(not(target_os = "linux"))]
            Ok(Request::Copy { .. }) => refusal("workers are copied on Linux only", false),
            #[cfg(target_os = "linux")]
            Ok(Request::Copy { dir }) => match copy::make(&dir, given) {
                Ok(None) => json!({"ok": true}),
                Ok(Some(own)) => {
                    // Its descriptor is `own`'s now, so it is not closed here.
                    std::mem::forget(std::mem::replace(&mut control, Control::new(own)));
                    copied();
                    continue;
                }
                Err(e) => refusal(format!("copying: {e}"), false),
            },
            Ok(Request::Status) => {
                let (cursors, transactions) =
                    awake.as_ref().map_or((0, 0), |a| a.server.open_work());
                json!({
                    "ok": true,
                    "cursors": cursors,
                    "transactions": transactions,
                    "pid": std::process::id(),
                })
            }
            Ok(Request::Sleep) => {
                done = true;
                // Closing takes some memory too, so what a large statement
                // left goes back first.
                #[cfg(target_os = "linux")]
                let _ = secantus_core::process_memory::exhausted();
                match awake.take().map(Awake::sleep) {
                    None => json!({"ok": true}),
                    Some(Ok(head)) => json!({"ok": true, "head": head}),
                    Some(Err(e)) => volume_refusal(&e),
                }
            }
        };
        let ok = reply["ok"] == true;
        if let Err(e) = control.answer(&reply) {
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

/// Leave this process nothing but its database.
#[cfg(target_os = "linux")]
fn confine(address: &str, own: &Path, cache: &Path) -> Result<(), String> {
    if std::env::var_os(UNCONFINED).is_some_and(|v| v == "1") {
        return Ok(());
    }
    let mut dirs = vec![own, cache];
    let store = address.strip_prefix("file://").map(Path::new);
    dirs.extend(store);
    sandbox::enter(&dirs, address.starts_with("s3://")).map_err(|e| {
        format!(
            "this process could not be confined to its own database ({e}). {UNCONFINED}=1 \
             goes on without, which is safe only if every database here is yours"
        )
    })
}

#[cfg(not(target_os = "linux"))]
fn confine(_: &str, _: &Path, _: &Path) -> Result<(), String> {
    match std::env::var_os(UNCONFINED) {
        Some(v) if v == "1" => Ok(()),
        _ => Err(format!(
            "a database's process is confined on Linux only. {UNCONFINED}=1 goes on \
             without, which is safe only if every database here is yours"
        )),
    }
}

/// End this process when the gateway goes. The store went with it, so nothing
/// can be made durable any more, and nothing that was not has been
/// acknowledged. A thread watches, since every other may be waiting on the
/// store.
fn end_with_the_gateway() -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("gateway-watch".into())
        .stack_size(64 << 10)
        .spawn(|| {
            let mut control = libc::pollfd {
                fd: CONTROL_FD,
                events: 0,
                revents: 0,
            };
            // SAFETY: `poll` is given one descriptor it may write to, and
            // `_exit` runs nothing.
            unsafe {
                while libc::poll(&mut control, 1, -1) <= 0 || control.revents & libc::POLLHUP == 0 {
                }
                libc::_exit(1)
            }
        })
        .map(|_| ())
}

/// What an awake database may use of its host.
struct Most {
    cache_mb: u32,
    memory_mb: u32,
    disk_mb: u32,
}

/// What the volume keeps on the host's disk; the rest of `disk_mb` is what one
/// file of the database's own may take.
fn disk_cache(disk_mb: u32) -> u64 {
    DISK_CACHE.min(u64::from(disk_mb) << 19)
}

/// A write past `bytes` of a file fails from here on, which is an error of the
/// statement that made it; unasked, the kernel ends the process as well.
fn limit_files(bytes: u64) -> std::io::Result<()> {
    let limit = libc::rlimit {
        rlim_cur: bytes,
        rlim_max: bytes,
    };
    // SAFETY: both only tell the kernel what to do with this process.
    unsafe {
        if libc::signal(libc::SIGXFSZ, libc::SIG_IGN) == libc::SIG_ERR
            || libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// How much of its memory, in MB, is not for operations to take: what one
/// takes between two looks, and what ending it takes.
#[cfg(target_os = "linux")]
const MEMORY_LEFT: u32 = 96;

/// What the allocators keep for later goes back to the host, and if that is
/// little, so does what is kept of vector indexes.
#[cfg(target_os = "linux")]
fn give_memory_back() {
    give_freed_memory_back();
    if !secantus_core::process_memory::spare(8) {
        secantus_storage::vector_index::give_back();
        give_freed_memory_back();
    }
}

#[cfg(target_os = "linux")]
fn give_freed_memory_back() {
    extern "C" {
        /// mimalloc's, which both workers' programs allocate with.
        fn mi_collect(force: bool);
    }
    // SAFETY: it may be called on any thread at any time.
    unsafe { mi_collect(true) };
}

/// Set to 1, a worker serves without giving up what it does not need.
const UNCONFINED: &str = "SECANTUS_CLOUD_UNCONFINED";

fn open(
    address: &str,
    name: &str,
    options: &Options,
    listen: PathBuf,
    most: &Most,
    start: impl Fn(Start) -> Result<Box<dyn Server>, String>,
) -> Result<Awake, Value> {
    let own = listen.parent().unwrap_or(Path::new("."));
    let home = own.join("home");
    for dir in [&home, &options.cache_dir] {
        std::fs::create_dir_all(dir)
            .map_err(|e| refusal(format!("{}: {e}", dir.display()), false))?;
    }
    let listener = UnixListener::bind(&listen)
        .map_err(|e| refusal(format!("{}: {e}", listen.display()), false))?;
    // Past what is given, the host ends this process, and every connection.
    // One operation is told first, while the rest can still go on.
    #[cfg(target_os = "linux")]
    secantus_core::process_memory::watch(
        u64::from(most.memory_mb.saturating_sub(MEMORY_LEFT)) << 20,
        give_memory_back,
    )
    .map_err(|e| refusal(format!("its own memory: {e}"), false))?;
    // Past its share of the disk the gateway ends it too, so what spills
    // stops short of that.
    #[cfg(target_os = "linux")]
    {
        let dirs = [own.to_owned()];
        let cache = disk_cache(most.disk_mb);
        secantus_core::memlimit::share_disk(u64::from(most.disk_mb) << 20, move || {
            // The volume's cache fills at any time.
            Ok(cache + secantus_volume::disk::used_by(std::process::id(), &dirs)?)
        });
    }
    limit_files((u64::from(most.disk_mb) << 20) - disk_cache(most.disk_mb))
        .map_err(|e| refusal(format!("the size of its files: {e}"), false))?;
    confine(address, own, &options.cache_dir).map_err(|e| refusal(e, false))?;
    if address.starts_with("unix://") {
        end_with_the_gateway().map_err(|e| refusal(format!("a thread: {e}"), false))?;
    }
    let store = store(address).map_err(|e| volume_refusal(&e))?;
    let volume = Arc::new(Volume::open(store, name, options).map_err(|e| volume_refusal(&e))?);
    // Until a client is let in, nothing that is written has been promised to
    // anyone: the first commit that is waits for all of it.
    volume.set_lazy(true);
    let server = start(Start {
        home,
        files: Files(Arc::new(VolumeFiles::new(volume.clone()))),
        listener,
        cache_size: format!("{}M", most.cache_mb),
        // Of what this process may use, less what it uses without one.
        transaction_memory: u64::from(most.memory_mb.saturating_sub(192)) << 20,
    })
    .map_err(|e| refusal(e, false))?;
    volume.set_lazy(false);
    let tidying = Tidying::begin(&volume).map_err(|e| refusal(format!("a thread: {e}"), false))?;
    Ok(Awake {
        server,
        volume,
        tidying,
    })
}
