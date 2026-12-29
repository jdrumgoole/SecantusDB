//! A worker's process: started as a program, or copied from one that is
//! ready.

use std::io;
use std::process::ExitStatus;

use tokio::process::Child;

pub enum Process {
    Started(Child),
    #[cfg(target_os = "linux")]
    Copied(Copied),
}

impl Process {
    pub fn id(&self) -> Option<u32> {
        match self {
            Process::Started(child) => child.id(),
            #[cfg(target_os = "linux")]
            Process::Copied(copied) => copied.id(),
        }
    }

    /// Its exit status, if it has exited.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        match self {
            Process::Started(child) => child.try_wait(),
            #[cfg(target_os = "linux")]
            Process::Copied(copied) => copied.try_wait(),
        }
    }

    /// Safe to abandon.
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        match self {
            Process::Started(child) => child.wait().await,
            #[cfg(target_os = "linux")]
            Process::Copied(copied) => copied.wait().await,
        }
    }

    pub async fn kill(&mut self) -> io::Result<ExitStatus> {
        match self {
            Process::Started(child) => child.kill().await?,
            #[cfg(target_os = "linux")]
            Process::Copied(copied) => copied.kill()?,
        }
        self.wait().await
    }
}

#[cfg(target_os = "linux")]
pub use copied::{adopt_orphans, Copied};
#[cfg(target_os = "linux")]
pub use left::end_those_left;

/// The processes a gateway that was killed has left behind.
#[cfg(target_os = "linux")]
mod left {
    use std::ffi::OsStr;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    /// How long the kernel may take to end a killed process.
    const ENDS_WITHIN: Duration = Duration::from_secs(30);

    /// Kill every process that runs one of `programs` in a directory below
    /// `dir`, and wait until it has ended. Returns how many there were.
    ///
    /// They would end by themselves, once they are ready to hear that their
    /// gateway has gone. Until then they write in directories that are to be
    /// removed, and a worker may still be copying itself.
    pub fn end_those_left(dir: &Path, programs: &[&Path]) -> io::Result<usize> {
        // What the kernel says of a directory has no symbolic links.
        let dir = dir.canonicalize()?;
        let programs: Vec<_> = programs.iter().filter_map(|p| p.file_name()).collect();
        let mut ended = 0;
        loop {
            let mut found = false;
            for entry in std::fs::read_dir("/proc")? {
                let entry = entry?;
                let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
                    continue;
                };
                if !is_left(&entry.path(), &dir, &programs) {
                    continue;
                }
                let Some(process) = open(pid)? else {
                    continue;
                };
                // Asked again: from here the number cannot become another's.
                if is_left(&entry.path(), &dir, &programs) {
                    end(&process)?;
                    (found, ended) = (true, ended + 1);
                }
            }
            // One that was killed may have made another before it was.
            if !found {
                return Ok(ended);
            }
        }
    }

    fn is_left(process: &Path, dir: &Path, programs: &[&OsStr]) -> bool {
        // Neither can be read of a process that has ended, or is not ours.
        let link = |name| std::fs::read_link(process.join(name)).ok();
        let below = link("cwd").is_some_and(|cwd| cwd != dir && cwd.starts_with(dir));
        below
            && link("exe").is_some_and(|exe| {
                // What it says of a program that has since been replaced.
                let exe = exe.to_string_lossy();
                let exe = PathBuf::from(exe.strip_suffix(" (deleted)").unwrap_or(&exe));
                exe.file_name().is_some_and(|name| programs.contains(&name))
            })
    }

    /// `None` if it has ended.
    fn open(pid: libc::pid_t) -> io::Result<Option<OwnedFd>> {
        // SAFETY: takes no pointer.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd < 0 {
            return ended(io::Error::last_os_error()).map(|()| None);
        }
        // SAFETY: a new descriptor, which nothing else has.
        Ok(Some(unsafe { OwnedFd::from_raw_fd(fd as i32) }))
    }

    fn end(process: &OwnedFd) -> io::Result<()> {
        let fd = process.as_raw_fd();
        // SAFETY: `fd` is open; the signal carries nothing.
        let sent = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd,
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if sent != 0 {
            return ended(io::Error::last_os_error());
        }
        let until = Instant::now() + ENDS_WITHIN;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let mut exits = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `exits` outlives the call.
            match unsafe { libc::poll(&mut exits, 1, left.as_millis() as i32) } {
                1 => return Ok(()),
                0 => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "a worker of the gateway before this one does not end",
                    ))
                }
                _ => {
                    let e = io::Error::last_os_error();
                    if e.kind() != io::ErrorKind::Interrupted {
                        return Err(e);
                    }
                }
            }
        }
    }

    /// No error if there is no such process any more.
    fn ended(e: io::Error) -> io::Result<()> {
        match e.raw_os_error() {
            Some(libc::ESRCH) => Ok(()),
            _ => Err(e),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::process::{Child, Command};

        fn sleep(dir: &Path) -> Child {
            Command::new("sleep")
                .arg("100")
                .current_dir(dir)
                .spawn()
                .unwrap()
        }

        #[test]
        fn only_the_programs_below_the_directory_end() {
            let home = tempfile::tempdir().unwrap();
            let run = home.path().join("run");
            let (own, beside) = (run.join("p1"), home.path().join("running"));
            std::fs::create_dir_all(&own).unwrap();
            std::fs::create_dir_all(&beside).unwrap();
            let mut left = [sleep(&own), sleep(&own)];
            let mut others = [sleep(&run), sleep(&beside)];
            let program = std::fs::read_link(format!("/proc/{}/exe", left[0].id())).unwrap();

            // Another program in a worker's directory: somebody looking.
            assert_eq!(end_those_left(&run, &[Path::new("/x/worker")]).unwrap(), 0);
            assert!(left.iter_mut().all(|c| c.try_wait().unwrap().is_none()));

            assert_eq!(end_those_left(&run, &[&program]).unwrap(), 2);
            assert!(left.iter_mut().all(|c| c.try_wait().unwrap().is_some()));
            assert!(others.iter_mut().all(|c| c.try_wait().unwrap().is_none()));
            for mut other in others {
                other.kill().unwrap();
                other.wait().unwrap();
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod copied {
    use std::io;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    use tokio::io::unix::AsyncFd;
    use tokio::io::Interest;

    /// Have the copies workers make become this process's children, to wait
    /// for and to stop, once what made them has ended.
    pub fn adopt_orphans() -> io::Result<()> {
        // SAFETY: takes no pointer.
        match unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// A process that is a child of this one without having been started by
    /// it. Until it is waited for here its number is its own.
    pub struct Copied {
        pid: libc::pid_t,
        /// Readable once it has exited. `None` once it has been waited for.
        exits: Option<AsyncFd<OwnedFd>>,
        status: Option<ExitStatus>,
    }

    impl Copied {
        pub fn new(pid: u32) -> io::Result<Copied> {
            let pid = libc::pid_t::try_from(pid)
                .ok()
                .filter(|p| *p > 1)
                .ok_or_else(|| io::Error::other(format!("{pid} is no worker's process")))?;
            // SAFETY: takes no pointer; what it returns is a new descriptor.
            let fd = unsafe {
                let fd = libc::syscall(libc::SYS_pidfd_open, pid, 0);
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }
                OwnedFd::from_raw_fd(fd as i32)
            };
            // SAFETY: an `OwnedFd` stays open, and the same, while it lives.
            let exits = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }?;
            Ok(Copied {
                pid,
                exits: Some(exits),
                status: None,
            })
        }

        pub fn id(&self) -> Option<u32> {
            self.status.is_none().then_some(self.pid as u32)
        }

        pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            if self.status.is_none() {
                self.status = reap(self.pid)?;
                if self.status.is_some() {
                    self.exits = None;
                }
            }
            Ok(self.status)
        }

        pub async fn wait(&mut self) -> io::Result<ExitStatus> {
            loop {
                if let Some(status) = self.try_wait()? {
                    return Ok(status);
                }
                if let Some(exits) = &self.exits {
                    exits.readable().await?.clear_ready();
                }
            }
        }

        pub fn kill(&mut self) -> io::Result<()> {
            if self.try_wait()?.is_some() {
                return Ok(());
            }
            // SAFETY: takes no pointer; it has not been waited for, so the
            // number is still its own.
            match unsafe { libc::kill(self.pid, libc::SIGKILL) } {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        }
    }

    /// Whoever lets go of one that still runs has closed its control socket,
    /// on which it exits; it is waited for all the same.
    impl Drop for Copied {
        fn drop(&mut self) {
            let Some(exits) = self.exits.take() else {
                return;
            };
            let pid = self.pid;
            if matches!(reap(pid), Ok(None)) {
                if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    runtime.spawn(async move {
                        while let (Ok(mut ready), Ok(None)) = (exits.readable().await, reap(pid)) {
                            ready.clear_ready();
                        }
                    });
                }
            }
        }
    }

    fn reap(pid: libc::pid_t) -> io::Result<Option<ExitStatus>> {
        let mut status = 0;
        // SAFETY: `status` outlives the call.
        match unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } {
            0 => Ok(None),
            p if p == pid => Ok(Some(ExitStatus::from_raw(status))),
            _ => Err(io::Error::last_os_error()),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A child nobody else waits for.
        fn child(run: fn()) -> Copied {
            // SAFETY: the copy makes only system calls.
            match unsafe { libc::fork() } {
                0 => {
                    run();
                    unsafe { libc::_exit(7) }
                }
                pid => Copied::new(pid as u32).unwrap(),
            }
        }

        fn sleep() {
            unsafe { libc::sleep(100) };
        }

        fn gone(pid: u32) -> bool {
            // SAFETY: signal 0 only asks.
            unsafe { libc::kill(pid as i32, 0) != 0 }
        }

        #[tokio::test]
        async fn a_copied_process_is_waited_for() {
            let mut ended = child(|| {});
            assert_eq!(ended.wait().await.unwrap().code(), Some(7));
            assert_eq!(ended.wait().await.unwrap().code(), Some(7));
            assert_eq!(ended.id(), None);

            let mut runs = child(sleep);
            assert_eq!(runs.try_wait().unwrap(), None);
            runs.kill().unwrap();
            assert_eq!(runs.wait().await.unwrap().signal(), Some(libc::SIGKILL));

            let mut dropped = child(sleep);
            let pid = dropped.id().unwrap();
            dropped.kill().unwrap();
            drop(dropped);
            for _ in 0..500 {
                if gone(pid) {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("it was left a zombie");
        }
    }
}
