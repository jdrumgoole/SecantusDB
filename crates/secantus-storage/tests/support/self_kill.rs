//! Kill this test process with no destructor, no close and no flush, and
//! check from the parent that a child died that way. Shared by the tests
//! that re-run themselves as a child and kill it mid-store (`#[path]`d in;
//! not a test target of its own).
//!
//! Unix: `kill -9` on ourselves, so the parent sees signal 9. Windows:
//! `TerminateProcess` on ourselves with exit code 9, the same uncatchable,
//! no-cleanup end `Popen.kill()` gives the Python crash tests there; the
//! parent sees exit code 9.

/// Kill this process now; never returns.
pub fn kill_self() -> ! {
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .args(["-9", &std::process::id().to_string()])
            .status();
    }
    #[cfg(windows)]
    {
        extern "system" {
            fn GetCurrentProcess() -> isize;
            fn TerminateProcess(process: isize, exit_code: u32) -> i32;
        }
        // SAFETY: the pseudo-handle of this process; TerminateProcess on it
        // does not return when it succeeds.
        unsafe {
            TerminateProcess(GetCurrentProcess(), 9);
        }
    }
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

/// Whether `status` is that of a child `kill_self` ended.
pub fn was_killed(status: &std::process::ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal() == Some(9)
    }
    #[cfg(windows)]
    {
        status.code() == Some(9)
    }
}
