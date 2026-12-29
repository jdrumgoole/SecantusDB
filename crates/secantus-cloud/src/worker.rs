//! One worker process and the control socket to it: the contract in
//! `tasks/plan-agent-cloud.md`, one JSON object a line in each direction.

use std::fmt;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Interest};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};

use crate::limits::{Entry, Limits, Member};
use crate::process::Process;
use crate::volumes::Volumes;

/// The worker's end of the control socket.
const CONTROL_FD: i32 = 3;

#[derive(Debug, Serialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Request<'a> {
    Open {
        database: &'a str,
        store: &'a str,
        volume: &'a str,
        cache_dir: &'a Path,
        listen: &'a Path,
        cache_mb: u32,
        memory_mb: u32,
        /// The most one local file of its may hold.
        disk_mb: u32,
        /// Where the volume ends, if this host knows.
        #[serde(skip_serializing_if = "Option::is_none")]
        head: Option<u64>,
    },
    Status,
    Sleep,
    /// Descriptors go with it: see [`Worker::copy`].
    Copy {
        dir: &'a Path,
    },
}

/// Every reply's fields together: an op sends its own.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Reply {
    pub ok: bool,
    pub error: Option<String>,
    /// Another host has taken the volume over.
    pub fenced: bool,
    pub ms: Option<f64>,
    pub connections: u64,
    pub cursors: u64,
    pub transactions: u64,
    pub head: Option<u64>,
    pub pid: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerError {
    /// The program could not be started.
    Spawn(String),
    /// The control socket closed: the process is gone or going.
    Died,
    /// It answered `ok: false`.
    Refused { error: String, fenced: bool },
    /// It answered something the contract does not have, or nothing in time.
    Broken(String),
    /// It took more of the host than it may.
    Greedy(String),
}

impl fmt::Display for WorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WorkerError::Spawn(m) => write!(f, "the worker could not be started: {m}"),
            WorkerError::Died => f.write_str("the worker exited"),
            WorkerError::Refused {
                error,
                fenced: false,
            } => write!(f, "the worker said: {error}"),
            WorkerError::Refused {
                error,
                fenced: true,
            } => write!(f, "another host owns the volume: {error}"),
            WorkerError::Greedy(m) => write!(f, "the worker was stopped: {m}"),
            WorkerError::Broken(m) => write!(f, "the worker broke the control protocol: {m}"),
        }
    }
}

impl std::error::Error for WorkerError {}

/// Dropping a worker closes its control socket, on which it closes its store
/// and exits; it is reaped.
pub struct Worker {
    process: Process,
    control: Control,
    /// Its own directory, which nobody else can read: its socket is there.
    dir: Directory,
    /// Its volume, once it has one: all of the store it can reach.
    volume: Option<secantus_volume::Serving>,
    /// Its share of the host, kept until it has gone.
    _member: Member,
}

impl Worker {
    pub fn spawn(
        program: &Path,
        dir: PathBuf,
        limits: &Arc<Limits>,
    ) -> Result<Worker, WorkerError> {
        let failed = |e: io::Error| WorkerError::Spawn(format!("{}: {e}", program.display()));
        let dir = Directory::make(dir).map_err(failed)?;
        let (entry, member) = limits.admit().map_err(failed)?;
        let (process, control) = Self::spawn_in(program, &dir.0, entry).map_err(failed)?;
        Ok(Worker {
            process: Process::Started(process),
            control,
            volume: None,
            dir,
            _member: member,
        })
    }

    /// Make another worker of the same engine out of this one, which has no
    /// database. The new one runs in `dir`, under limits of its own.
    #[cfg(target_os = "linux")]
    pub async fn copy(
        &mut self,
        dir: PathBuf,
        limits: &Arc<Limits>,
        within: Duration,
    ) -> Result<Worker, WorkerError> {
        let failed = |e: io::Error| WorkerError::Spawn(e.to_string());
        let dir = Directory::make(dir).map_err(failed)?;
        let (entry, member) = limits.admit().map_err(failed)?;
        let (mut control, theirs) = Control::pair().map_err(failed)?;
        let mut given = vec![theirs.as_raw_fd()];
        given.extend(entry.groups().iter().map(AsRawFd::as_raw_fd));
        self.control
            .call(&Request::Copy { dir: &dir.0 }, &given, within)
            .await?;
        // So that its end closes when the new worker does.
        drop(theirs);
        // Asked now, before anyone's statements run in it. What made it has
        // answered, so it is this process's child, and stays at least a
        // zombie until it is waited for.
        let pid = control
            .call(&Request::Status, &[], within)
            .await?
            .pid
            .ok_or_else(|| WorkerError::Broken("a worker that does not say its pid".into()))?;
        let process = crate::process::Copied::new(pid).map_err(failed)?;
        Ok(Worker {
            process: Process::Copied(process),
            control,
            volume: None,
            dir,
            _member: member,
        })
    }

    fn spawn_in(program: &Path, dir: &Path, entry: Entry) -> io::Result<(Child, Control)> {
        let (ours, theirs) = Control::pair()?;
        let fd = theirs.as_raw_fd();
        let mut command = Command::new(program);
        command
            .current_dir(dir)
            .stdin(Stdio::null())
            // Its output is the gateway's log.
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            // A Ctrl-C at the gateway's terminal is the gateway's to act on.
            .process_group(0)
            // It hears that the gateway has gone only once it is prepared.
            .kill_on_drop(true);
        // SAFETY: `dup2`, `fcntl` and what `enter` calls are async-signal-safe, and `fd` is open
        // until after the spawn.
        unsafe {
            command.pre_exec(move || {
                // `dup2` onto itself would leave close-on-exec set.
                let r = if fd == CONTROL_FD {
                    libc::fcntl(fd, libc::F_SETFD, 0)
                } else {
                    libc::dup2(fd, CONTROL_FD)
                };
                if r < 0 {
                    return Err(io::Error::last_os_error());
                }
                entry.enter()
            });
        }
        let child = command.spawn()?;
        Ok((child, ours))
    }

    /// Where its database will listen.
    pub fn socket(&self) -> PathBuf {
        self.dir.0.join("w.sock")
    }

    /// Let it reach `volume`, and nothing else of the store. Returns the
    /// address of that.
    pub fn serve(&mut self, volumes: &Volumes, volume: &str) -> io::Result<String> {
        let path = self.dir.0.join("s.sock");
        self.volume = Some(volumes.serve(volume, &path)?);
        Ok(format!("unix://{}", path.display()))
    }

    pub fn pid(&self) -> Option<u32> {
        self.process.id()
    }

    /// Its own directory.
    pub fn dir(&self) -> &Path {
        &self.dir.0
    }

    /// Ask one thing and wait for the answer to it.
    pub async fn call(
        &mut self,
        request: &Request<'_>,
        within: Duration,
    ) -> Result<Reply, WorkerError> {
        self.control.call(request, &[], within).await
    }

    /// Wait until the worker does something unasked: exits, or speaks out of
    /// turn. Safe to abandon.
    pub async fn unasked(&mut self) -> WorkerError {
        match self.control.reader.fill_buf().await {
            Ok([]) | Err(_) => WorkerError::Died,
            Ok(bytes) => WorkerError::Broken(format!(
                "unasked: {:?}",
                String::from_utf8_lossy(&bytes[..bytes.len().min(200)])
            )),
        }
    }

    /// Its exit status, if it has exited.
    pub fn exited(&mut self) -> io::Result<Option<ExitStatus>> {
        self.process.try_wait()
    }

    /// Wait for it to exit by itself, then stop waiting and kill it.
    pub async fn wait_or_kill(mut self, within: Duration) -> io::Result<ExitStatus> {
        match tokio::time::timeout(within, self.process.wait()).await {
            Ok(status) => status,
            Err(_) => {
                log::error!(
                    "worker {:?} did not exit within {within:?}; killing it",
                    self.pid()
                );
                self.kill().await
            }
        }
    }

    /// Kill it, and wait until nothing it asked of the store is on its way.
    pub async fn kill(mut self) -> io::Result<ExitStatus> {
        let status = self.process.kill().await?;
        if let Some(volume) = self.volume.take() {
            tokio::task::spawn_blocking(move || volume.finish()).await?;
        }
        Ok(status)
    }
}

/// A worker's own directory, removed after it.
struct Directory(PathBuf);

impl Directory {
    fn make(dir: PathBuf) -> io::Result<Directory> {
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Directory(dir))
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            if e.kind() != io::ErrorKind::NotFound {
                log::error!("cannot remove {}: {e}", self.0.display());
            }
        }
    }
}

/// The gateway's end of a control socket.
struct Control {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl Control {
    /// This end, and the worker's.
    fn pair() -> io::Result<(Control, OwnedFd)> {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
        ours.set_nonblocking(true)?;
        let (reader, writer) = UnixStream::from_std(ours)?.into_split();
        let ours = Control {
            reader: BufReader::new(reader),
            writer,
        };
        Ok((ours, OwnedFd::from(theirs)))
    }

    async fn call(
        &mut self,
        request: &Request<'_>,
        given: &[RawFd],
        within: Duration,
    ) -> Result<Reply, WorkerError> {
        let reply = tokio::time::timeout(within, self.exchange(request, given))
            .await
            .map_err(|_| {
                WorkerError::Broken(format!("no answer to {request:?} in {within:?}"))
            })??;
        if reply.ok {
            Ok(reply)
        } else {
            Err(WorkerError::Refused {
                error: reply.error.unwrap_or_else(|| "no reason given".into()),
                fenced: reply.fenced,
            })
        }
    }

    async fn exchange(
        &mut self,
        request: &Request<'_>,
        given: &[RawFd],
    ) -> Result<Reply, WorkerError> {
        let mut line = serde_json::to_string(request)
            .map_err(|e| WorkerError::Broken(format!("a request that is not JSON: {e}")))?;
        line.push('\n');
        let mut rest = line.as_bytes();
        if !given.is_empty() {
            let socket = self.writer.as_ref();
            let sent = socket
                .async_io(Interest::WRITABLE, || send(socket, rest, given))
                .await
                .map_err(|e| match e.kind() {
                    io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset => WorkerError::Died,
                    _ => WorkerError::Spawn(format!("asking for a copy: {e}")),
                })?;
            rest = &rest[sent..];
        }
        self.writer
            .write_all(rest)
            .await
            .map_err(|_| WorkerError::Died)?;
        line.clear();
        match self.reader.read_line(&mut line).await {
            Ok(0) => Err(WorkerError::Died),
            Ok(_) => serde_json::from_str(&line)
                .map_err(|e| WorkerError::Broken(format!("{e} in {line:?}"))),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                Err(WorkerError::Broken(e.to_string()))
            }
            Err(_) => Err(WorkerError::Died),
        }
    }
}

/// Send `line`, or the start of it, and `given` with it.
fn send(socket: &UnixStream, line: &[u8], given: &[RawFd]) -> io::Result<usize> {
    let size = std::mem::size_of_val(given);
    let mut iov = libc::iovec {
        iov_base: line.as_ptr().cast_mut().cast(),
        iov_len: line.len(),
    };
    // SAFETY: `message` points at buffers that outlive the call, with their
    // sizes; the one for the descriptors is aligned for a header and has
    // room for one and them, as `CMSG_SPACE` says.
    unsafe {
        let space = libc::CMSG_SPACE(size as u32) as usize;
        let mut beside = vec![0u64; space.div_ceil(8)];
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        message.msg_control = beside.as_mut_ptr().cast();
        message.msg_controllen = space as _;
        let header = libc::CMSG_FIRSTHDR(&message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(size as u32) as _;
        std::ptr::copy_nonoverlapping(given.as_ptr().cast::<u8>(), libc::CMSG_DATA(header), size);
        match libc::sendmsg(socket.as_raw_fd(), &message, libc::MSG_NOSIGNAL) {
            n if n >= 0 => Ok(n as usize),
            _ => Err(io::Error::last_os_error()),
        }
    }
}
