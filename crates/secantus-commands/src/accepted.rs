//! What Linux mongod asks the kernel about its listener and the connections
//! it accepts (RM-690).
//!
//! The pessimistic connectivity check: with `pessimisticConnectivityCheckForAcceptedConnections` on,
//! Linux mongod discards a connection whose client left while it waited to
//! be accepted, before it becomes a session, and counts it in FTDC's
//! `transportLayerStats`. Measured on 8.2.11 (2026-11-30): it is discarded
//! whether or not the client sent bytes first, is not in `totalCreated`,
//! and logs nothing. macOS mongod has the parameter and discards none.
//!
//! The backlog depth: FTDC says how many connections were queued on the
//! listener when mongod last started an accept, the one that accept then
//! took included. It is measured once per accept, after
//! `asioTransportLayerHangBeforeAcceptCallback`, so connections that arrive
//! while an accept is already waiting do not move it, and a drained listener
//! says 0. Measured on 8.2.11 (2026-11-30) by handing eight connections
//! between that failpoint and `asioTransportLayerHangDuringAcceptCallback`.
//! macOS mongod always says 0.

/// The parameter that turns the check on (off by default).
pub const PARAMETER: &str = "pessimisticConnectivityCheckForAcceptedConnections";

/// Whether the peer of the connected socket `fd` has closed its end. Unlike
/// reading for end-of-file, this sees it behind bytes not yet read.
#[cfg(target_os = "linux")]
pub fn client_left(fd: std::os::fd::BorrowedFd<'_>) -> bool {
    use std::os::fd::AsRawFd;
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLRDHUP,
        revents: 0,
    };
    // SAFETY: `poll` is one valid `pollfd`, its descriptor borrowed for the
    // whole call, and a timeout of 0 returns at once.
    let ready = unsafe { libc::poll(&mut poll, 1, 0) };
    ready > 0 && poll.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR) != 0
}

/// How many connections wait to be accepted on the listening TCP socket
/// `fd`: for a listener, the kernel's `tcpi_unacked` is its accept queue.
#[cfg(target_os = "linux")]
pub fn backlog_depth(fd: std::os::fd::BorrowedFd<'_>) -> std::io::Result<i32> {
    use std::os::fd::AsRawFd;
    // SAFETY: `tcp_info` is plain integers, for which zero is valid.
    let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::tcp_info>() as libc::socklen_t;
    // SAFETY: the descriptor is borrowed for the whole call, and `len` is
    // the size of `info`, which the kernel writes no further than.
    let rc = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            std::ptr::from_mut(&mut info).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(i32::try_from(info.tcpi_unacked).unwrap_or(i32::MAX))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{backlog_depth, client_left};
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::AsFd;

    #[test]
    fn the_backlog_depth_counts_the_connections_not_yet_accepted() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        assert_eq!(backlog_depth(listener.as_fd()).unwrap(), 0);
        let _clients: Vec<_> = (0..3).map(|_| TcpStream::connect(addr).unwrap()).collect();
        for left in (0..3).rev() {
            assert_eq!(backlog_depth(listener.as_fd()).unwrap(), left + 1);
            listener.accept().unwrap();
            assert_eq!(backlog_depth(listener.as_fd()).unwrap(), left);
        }
    }

    #[test]
    fn a_client_that_left_is_seen_behind_its_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        for sent in [&b""[..], b"hello"] {
            let mut client = TcpStream::connect(addr).unwrap();
            client.write_all(sent).unwrap();
            let (accepted, _) = listener.accept().unwrap();
            assert!(!client_left(accepted.as_fd()));
            drop(client);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !client_left(accepted.as_fd()) {
                assert!(std::time::Instant::now() < deadline, "sent {sent:?}");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }
}
