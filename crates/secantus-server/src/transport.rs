//! The sockets the server listens on and the connections they accept: TCP,
//! and on Unix mongod's Unix domain socket (`<prefix>/mongodb-<port>.sock`,
//! RM-690). A connection is served the same way over either.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, TcpListener, TcpStream};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// mongod's `net.unixDomainSocket` options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnixSocketOptions {
    /// `--unixSocketPrefix`: the directory the socket is made in.
    pub prefix: PathBuf,
    /// `--filePermissions`: the socket file's mode.
    pub permissions: u32,
}

impl Default for UnixSocketOptions {
    fn default() -> Self {
        UnixSocketOptions {
            prefix: PathBuf::from("/tmp"),
            permissions: 0o700,
        }
    }
}

impl UnixSocketOptions {
    /// `makeUnixSockPath`: the socket of the server on `port`.
    pub fn path(&self, port: u16) -> PathBuf {
        self.prefix.join(format!("mongodb-{port}.sock"))
    }
}

/// What `whatsmyuri` and the log call a client of the Unix socket: an
/// unnamed peer, with mongod's default port whatever the server's is
/// (measured 8.2.11, 2026-12-01).
#[cfg(unix)]
const UNIX_PEER: &str = "anonymous unix socket:27017";

/// The Unix socket's file, removed when the server stops, as mongod
/// removes its own. A killed server leaves it, and the next one on the port
/// binds over it.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) struct SocketFile(PathBuf);

impl SocketFile {
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(&self.0) {
            if e.kind() != io::ErrorKind::NotFound {
                eprintln!("cannot remove the socket {}: {e}", self.0.display());
            }
        }
    }
}

pub(crate) enum Listener {
    Tcp(TcpListener),
    #[cfg(unix)]
    Unix(UnixListener),
}

impl Listener {
    pub(crate) fn accept(&self) -> io::Result<Conn> {
        match self {
            Listener::Tcp(l) => l.accept().map(|(s, _)| Conn::Tcp(s)),
            #[cfg(unix)]
            Listener::Unix(l) => l.accept().map(|(s, _)| Conn::Unix(s)),
        }
    }

    /// The TCP listener, the one whose backlog depth can be measured.
    #[cfg(target_os = "linux")]
    pub(crate) fn tcp(&self) -> Option<&TcpListener> {
        match self {
            Listener::Tcp(l) => Some(l),
            Listener::Unix(_) => None,
        }
    }
}

/// Why the Unix socket could not be listened on, and what mongod exits with
/// then (8.2.11 on Linux, measured 2026-12-01): 100 for a path too long for
/// a socket's address, else 48. `bind`'s error holds it.
#[derive(Debug)]
pub struct UnixSocketError {
    path: PathBuf,
    error: io::Error,
}

impl UnixSocketError {
    pub fn exit_code(&self) -> u8 {
        // The standard library checks the length, and says it this way.
        match self.error.kind() {
            io::ErrorKind::InvalidInput => 100,
            _ => 48,
        }
    }

    /// The one `bind` failed with, if it was the socket that failed.
    pub fn of(error: &io::Error) -> Option<&UnixSocketError> {
        error.get_ref()?.downcast_ref()
    }
}

impl std::fmt::Display for UnixSocketError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.error)
    }
}

impl std::error::Error for UnixSocketError {}

/// Listen on the Unix socket of the server on `port`, over any file a
/// killed server left. Call it only once the TCP port is bound: a server
/// that cannot have the port must not remove the socket of the one that
/// does.
#[cfg(unix)]
pub(crate) fn bind_unix(
    options: &UnixSocketOptions,
    port: u16,
) -> io::Result<(Listener, SocketFile)> {
    use std::os::unix::fs::PermissionsExt;
    let path = options.path(port);
    let named = |error: io::Error| {
        let path = path.clone();
        io::Error::new(error.kind(), UnixSocketError { path, error })
    };
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(named(e)),
        _ => {}
    }
    let listener = UnixListener::bind(&path).map_err(named)?;
    // From here an early return removes the file.
    let file = SocketFile(path.clone());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(options.permissions))
        .map_err(named)?;
    listener.set_nonblocking(true).map_err(named)?;
    Ok((Listener::Unix(listener), file))
}

pub(crate) enum Conn {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
}

/// The same call on whichever stream `$self` is.
macro_rules! on_stream {
    ($self:expr, $s:ident => $call:expr) => {
        match $self {
            Conn::Tcp($s) => $call,
            #[cfg(unix)]
            Conn::Unix($s) => $call,
        }
    };
}

impl Conn {
    pub(crate) fn try_clone(&self) -> io::Result<Conn> {
        match self {
            Conn::Tcp(s) => s.try_clone().map(Conn::Tcp),
            #[cfg(unix)]
            Conn::Unix(s) => s.try_clone().map(Conn::Unix),
        }
    }

    pub(crate) fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        on_stream!(self, s => s.shutdown(how))
    }

    pub(crate) fn set_nonblocking(&self, on: bool) -> io::Result<()> {
        on_stream!(self, s => s.set_nonblocking(on))
    }

    pub(crate) fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        on_stream!(self, s => s.set_read_timeout(timeout))
    }

    /// Nagle's algorithm is TCP's alone.
    pub(crate) fn set_nodelay(&self) -> io::Result<()> {
        match self {
            Conn::Tcp(s) => s.set_nodelay(true),
            #[cfg(unix)]
            Conn::Unix(_) => Ok(()),
        }
    }

    /// Read without consuming.
    pub(crate) fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Conn::Tcp(s) => s.peek(buf),
            #[cfg(unix)]
            Conn::Unix(s) => {
                use std::os::fd::AsRawFd;
                // SAFETY: the descriptor is open while `s` is borrowed, and
                // the buffer is valid for its whole length.
                let n = unsafe {
                    libc::recv(
                        s.as_raw_fd(),
                        buf.as_mut_ptr().cast(),
                        buf.len(),
                        libc::MSG_PEEK,
                    )
                };
                usize::try_from(n).map_err(|_| io::Error::last_os_error())
            }
        }
    }

    /// The client's address as mongod names it; `None` once it has gone.
    pub(crate) fn peer(&self) -> Option<String> {
        match self {
            Conn::Tcp(s) => s.peer_addr().ok().map(|a| a.to_string()),
            #[cfg(unix)]
            Conn::Unix(_) => Some(UNIX_PEER.to_string()),
        }
    }

    /// The client's IP address, which a Unix socket's client has not.
    pub(crate) fn peer_ip(&self) -> Option<IpAddr> {
        match self {
            Conn::Tcp(s) => s.peer_addr().ok().map(|a| a.ip()),
            #[cfg(unix)]
            Conn::Unix(_) => None,
        }
    }

    /// Whether the localhost exception can apply: to a loopback address,
    /// and to the Unix socket (measured 8.2.11, 2026-12-01).
    pub(crate) fn is_local(&self) -> bool {
        match self {
            Conn::Tcp(_) => self.peer_ip().is_some_and(|ip| ip.is_loopback()),
            #[cfg(unix)]
            Conn::Unix(_) => true,
        }
    }
}

#[cfg(target_os = "linux")]
impl std::os::fd::AsFd for Conn {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        on_stream!(self, s => s.as_fd())
    }
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        on_stream!(self, s => s.read(buf))
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        on_stream!(self, s => s.write(buf))
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        on_stream!(self, s => s.write_vectored(bufs))
    }

    fn flush(&mut self) -> io::Result<()> {
        on_stream!(self, s => s.flush())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn peeking_a_unix_connection_consumes_nothing() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let mut server = Conn::Unix(server);
        server.set_nonblocking(true).unwrap();
        let mut one = [0u8; 1];
        let empty = server.peek(&mut one).unwrap_err();
        assert_eq!(empty.kind(), io::ErrorKind::WouldBlock);
        client.write_all(b"ab").unwrap();
        assert_eq!(server.peek(&mut one).unwrap(), 1);
        let mut both = [0u8; 2];
        server.read_exact(&mut both).unwrap();
        assert_eq!(&both, b"ab");
        drop(client);
        assert_eq!(server.peek(&mut one).unwrap(), 0);
    }
}

/// What wakes the accept loop from [`wait_for_connection`] before a
/// connection or its deadline does: a socket pair, one end written by
/// `stop`, the other waited on beside the listeners.
pub(crate) struct Waker {
    #[cfg(unix)]
    pair: (UnixStream, UnixStream),
}

impl Waker {
    pub(crate) fn new() -> io::Result<Self> {
        #[cfg(unix)]
        {
            let (rx, tx) = UnixStream::pair()?;
            rx.set_nonblocking(true)?;
            tx.set_nonblocking(true)?;
            Ok(Self { pair: (rx, tx) })
        }
        #[cfg(not(unix))]
        Ok(Self {})
    }

    /// Wake the waiter. Its readable end stays readable, so every later wait
    /// returns at once too: only `stop` wakes it, and nothing waits after.
    pub(crate) fn wake(&self) {
        #[cfg(unix)]
        {
            // A full buffer already wakes the waiter; nothing else can fail
            // on a connected pair this process holds both ends of.
            let _ = (&self.pair.1).write(&[1]);
        }
    }
}

/// Wait until a listener has a connection to accept, the waker is woken, or
/// `timeout` passes, as mongod waits in its listener's accept rather than
/// polling it (RM-960).
#[cfg(unix)]
pub(crate) fn wait_for_connection(listeners: &[Listener], waker: &Waker, timeout: Duration) {
    use std::os::fd::AsRawFd;
    let mut fds: Vec<libc::pollfd> = listeners
        .iter()
        .map(|l| match l {
            Listener::Tcp(l) => l.as_raw_fd(),
            Listener::Unix(l) => l.as_raw_fd(),
        })
        .chain(std::iter::once(waker.pair.0.as_raw_fd()))
        .map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
    // SAFETY: `fds` is a live, correctly sized array of pollfd for the call.
    // An error (EINTR) only ends this wait early; the loop accepts again.
    unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
}

/// Where there is no `poll` over the listeners, a short sleep between
/// accepts.
#[cfg(not(unix))]
pub(crate) fn wait_for_connection(_: &[Listener], _: &Waker, timeout: Duration) {
    std::thread::sleep(timeout.min(Duration::from_millis(5)));
}
