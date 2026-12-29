//! A worker made as a copy of one that is ready. Preparing costs most of a
//! second of processor time and a hundred megabytes; a copy costs about a
//! millisecond, and shares that memory until one of them writes to it.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;

use crate::CONTROL_FD;

/// Make a copy that runs in `dir`, given its control socket and then the
/// files it enters its control groups by. `Some` is returned in the copy, with
/// that socket.
///
/// The copy is its maker's grandchild, and the maker's child ends at once:
/// the gateway asked to adopt orphans (`PR_SET_CHILD_SUBREAPER`), so the copy
/// is the gateway's own to wait for, and does not need its maker again.
pub fn make(dir: &Path, given: Vec<OwnedFd>) -> io::Result<Option<UnixStream>> {
    // Of a process with other threads a copy has one, and whatever the others
    // held locked stays so.
    crate::sandbox::alone().map_err(io::Error::other)?;
    // SAFETY: this process has one thread.
    let between = unsafe { libc::fork() };
    if between > 0 {
        let mut status = 0;
        // SAFETY: waits for the child just made.
        while unsafe { libc::waitpid(between, &mut status, 0) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
        return match libc::WIFEXITED(status).then(|| libc::WEXITSTATUS(status)) {
            Some(0) => Ok(None),
            Some(code) => Err(io::Error::from_raw_os_error(code)),
            None => Err(io::Error::other(format!("the copy ended with {status}"))),
        };
    }
    if between < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: this process has one thread; `_exit` runs nothing of what it
    // shares with its maker.
    unsafe {
        match libc::fork() {
            0 => {}
            made => libc::_exit(if made > 0 {
                0
            } else {
                io::Error::last_os_error().raw_os_error().unwrap_or(1)
            }),
        }
    }
    match settle(dir, given) {
        Ok(control) => Ok(Some(control)),
        Err(e) => {
            // The gateway sees the socket close, and this in its log.
            eprintln!("a new worker, before it was one: {e}");
            // SAFETY: as above.
            unsafe { libc::_exit(1) }
        }
    }
}

/// What a program that is started has done for it.
fn settle(dir: &Path, given: Vec<OwnedFd>) -> io::Result<UnixStream> {
    let checked = |r: libc::c_int| match r {
        -1 => Err(io::Error::last_os_error()),
        r => Ok(r),
    };
    let mut given = given.into_iter();
    let control = given
        .next()
        .ok_or_else(|| io::Error::other("it was given no control socket"))?;
    for group in given {
        std::io::Write::write_all(&mut std::fs::File::from(group), b"0")?;
    }
    // SAFETY: descriptors this process owns. The maker's end of its own
    // control socket goes: it was `CONTROL_FD`, which the caller has given up.
    let control = unsafe {
        checked(libc::setpgid(0, 0))?;
        checked(libc::dup2(control.as_raw_fd(), CONTROL_FD))?;
        checked(libc::fcntl(CONTROL_FD, libc::F_SETFD, libc::FD_CLOEXEC))?;
        <UnixStream as std::os::fd::FromRawFd>::from_raw_fd(CONTROL_FD)
    };
    std::env::set_current_dir(dir)?;
    std::env::set_var("TMPDIR", dir);
    Ok(control)
}
