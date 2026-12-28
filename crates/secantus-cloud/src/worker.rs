//! One worker process and the control socket to it: the contract in
//! `tasks/plan-agent-cloud.md`, one JSON object a line in each direction.

use std::fmt;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};

use crate::limits::{Entry, Limits, Member};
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
        /// Where the volume ends, if this host knows.
        #[serde(skip_serializing_if = "Option::is_none")]
        head: Option<u64>,
    },
    Status,
    Sleep,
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
            WorkerError::Broken(m) => write!(f, "the worker broke the control protocol: {m}"),
        }
    }
}

impl std::error::Error for WorkerError {}

pub struct Worker {
    child: Child,
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    /// Its own directory, which nobody else can read: its socket is there.
    dir: PathBuf,
    /// Its volume, once it has one: all of the store it can reach.
    volume: Option<secantus_volume::Serving>,
    /// Its share of the host, kept until it has gone.
    _member: Member,
}

/// Dropping a worker closes its control socket, on which it closes its store
/// and exits; tokio reaps it.
impl Drop for Worker {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.dir) {
            if e.kind() != io::ErrorKind::NotFound {
                log::error!("cannot remove {}: {e}", self.dir.display());
            }
        }
    }
}

impl Worker {
    pub fn spawn(
        program: &Path,
        dir: PathBuf,
        limits: &Arc<Limits>,
    ) -> Result<Worker, WorkerError> {
        let failed = |e: io::Error| WorkerError::Spawn(format!("{}: {e}", program.display()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(failed)?;
        let made = limits.admit().and_then(|(entry, member)| {
            let (child, control) = Self::spawn_in(program, &dir, entry)?;
            Ok((child, control, member))
        });
        match made {
            Ok((child, control, member)) => {
                let (reader, writer) = control.into_split();
                Ok(Worker {
                    child,
                    reader: BufReader::new(reader),
                    writer,
                    dir,
                    volume: None,
                    _member: member,
                })
            }
            Err(e) => {
                // The error that matters is `e`; an empty directory is not.
                let _ = std::fs::remove_dir(&dir);
                Err(failed(e))
            }
        }
    }

    fn spawn_in(program: &Path, dir: &Path, entry: Entry) -> io::Result<(Child, UnixStream)> {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
        ours.set_nonblocking(true)?;
        let ours = UnixStream::from_std(ours)?;
        let theirs = OwnedFd::from(theirs);
        let fd = theirs.as_raw_fd();
        let mut command = Command::new(program);
        command
            .current_dir(dir)
            .stdin(Stdio::null())
            // Its output is the gateway's log.
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            // A Ctrl-C at the gateway's terminal is the gateway's to act on.
            .process_group(0);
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
        self.dir.join("w.sock")
    }

    /// Let it reach `volume`, and nothing else of the store. Returns the
    /// address of that.
    pub fn serve(&mut self, volumes: &Volumes, volume: &str) -> io::Result<String> {
        let path = self.dir.join("s.sock");
        self.volume = Some(volumes.serve(volume, &path)?);
        Ok(format!("unix://{}", path.display()))
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    /// Ask one thing and wait for the answer to it.
    pub async fn call(
        &mut self,
        request: &Request<'_>,
        within: Duration,
    ) -> Result<Reply, WorkerError> {
        let reply = tokio::time::timeout(within, self.exchange(request))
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

    async fn exchange(&mut self, request: &Request<'_>) -> Result<Reply, WorkerError> {
        let mut line = serde_json::to_string(request)
            .map_err(|e| WorkerError::Broken(format!("a request that is not JSON: {e}")))?;
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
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

    /// Wait until the worker does something unasked: exits, or speaks out of
    /// turn. Safe to abandon.
    pub async fn unasked(&mut self) -> WorkerError {
        match self.reader.fill_buf().await {
            Ok([]) | Err(_) => WorkerError::Died,
            Ok(bytes) => WorkerError::Broken(format!(
                "unasked: {:?}",
                String::from_utf8_lossy(&bytes[..bytes.len().min(200)])
            )),
        }
    }

    /// Its exit status, if it has exited.
    pub fn exited(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    /// Wait for it to exit by itself, then stop waiting and kill it.
    pub async fn wait_or_kill(mut self, within: Duration) -> io::Result<ExitStatus> {
        match tokio::time::timeout(within, self.child.wait()).await {
            Ok(status) => status,
            Err(_) => {
                log::error!(
                    "worker {:?} did not exit within {within:?}; killing it",
                    self.pid()
                );
                self.child.kill().await?;
                self.child.wait().await
            }
        }
    }

    pub async fn kill(mut self) -> io::Result<ExitStatus> {
        self.child.kill().await?;
        self.child.wait().await
    }
}
