//! The control socket: a JSON object a line each way, and descriptors with a
//! request that needs them.

use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;

/// Descriptors one message can carry: more than any request has.
const MOST: usize = 16;

pub struct Control {
    socket: UnixStream,
    read: Vec<u8>,
    given: Vec<OwnedFd>,
}

impl Control {
    pub fn new(socket: UnixStream) -> Control {
        Control {
            socket,
            read: Vec::new(),
            given: Vec::new(),
        }
    }

    /// The next request and what came with it. `None` when the gateway is
    /// gone, and with it every client.
    pub fn next(&mut self) -> Option<(String, Vec<OwnedFd>)> {
        loop {
            if let Some(end) = self.read.iter().position(|b| *b == b'\n') {
                let line = String::from_utf8_lossy(&self.read[..end]).into_owned();
                self.read.drain(..=end);
                return Some((line, std::mem::take(&mut self.given)));
            }
            match self.receive() {
                Ok(0) => return None,
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    eprintln!("the control socket: {e}");
                    return None;
                }
            }
        }
    }

    pub fn answer(&mut self, reply: &serde_json::Value) -> io::Result<()> {
        self.socket.write_all(format!("{reply}\n").as_bytes())
    }

    fn receive(&mut self) -> io::Result<usize> {
        let mut bytes = [0u8; 8192];
        // Of `u64`, for `cmsghdr`'s alignment.
        let mut beside = [0u64; 4 + MOST];
        let mut iov = libc::iovec {
            iov_base: bytes.as_mut_ptr().cast(),
            iov_len: bytes.len(),
        };
        // SAFETY: `message` points at buffers that outlive the call, with
        // their sizes; the headers are walked as the kernel wrote them; and
        // each descriptor in them is new and this process's own.
        unsafe {
            let mut message: libc::msghdr = std::mem::zeroed();
            message.msg_iov = &mut iov;
            message.msg_iovlen = 1;
            message.msg_control = beside.as_mut_ptr().cast();
            message.msg_controllen = std::mem::size_of_val(&beside) as _;
            #[cfg(target_os = "linux")]
            let flags = libc::MSG_CMSG_CLOEXEC;
            #[cfg(not(target_os = "linux"))]
            let flags = 0;
            let n = libc::recvmsg(self.socket.as_raw_fd(), &mut message, flags);
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut header = libc::CMSG_FIRSTHDR(&message);
            while !header.is_null() {
                if (*header).cmsg_level == libc::SOL_SOCKET
                    && (*header).cmsg_type == libc::SCM_RIGHTS
                {
                    let data = libc::CMSG_DATA(header).cast::<libc::c_int>();
                    let size = (*header).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                    for i in 0..size / std::mem::size_of::<libc::c_int>() {
                        self.given
                            .push(OwnedFd::from_raw_fd(data.add(i).read_unaligned()));
                    }
                }
                header = libc::CMSG_NXTHDR(&message, header);
            }
            if message.msg_flags & libc::MSG_CTRUNC != 0 {
                return Err(io::Error::other("a request came with too many descriptors"));
            }
            self.read.extend_from_slice(&bytes[..n as usize]);
            Ok(n as usize)
        }
    }
}
