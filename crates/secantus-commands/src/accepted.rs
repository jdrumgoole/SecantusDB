//! mongod's pessimistic connectivity check of an accepted connection
//! (RM-690): with `pessimisticConnectivityCheckForAcceptedConnections` on,
//! Linux mongod discards a connection whose client left while it waited to
//! be accepted, before it becomes a session, and counts it in FTDC's
//! `transportLayerStats`. Measured on 8.2.11 (2026-11-30): it is discarded
//! whether or not the client sent bytes first, is not in `totalCreated`,
//! and logs nothing. macOS mongod has the parameter and discards none.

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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::client_left;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::AsFd;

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
