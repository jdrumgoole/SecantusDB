//! What one database may take of the host: memory, and a share of the
//! processor. Each worker runs in a control group of its own, so a database
//! that asks for too much memory is the one stopped (its next connection wakes
//! it again), and however many threads it keeps busy its share of the
//! processor is one database's.
//!
//! Control groups need this program to be given its own: as root, or from
//! systemd with `Delegate=yes`. Without that a worker's memory is still bounded, by
//! `RLIMIT_DATA`, and its processor time is not; the start says so.

use std::ffi::CStr;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const ROOT: &str = "/sys/fs/cgroup";
/// A worker's group is named this and a number.
const NAME: &str = "secantus-db-";
/// Threads: a server keeps one or more a connection.
const MAX_THREADS: u32 = 4096;
/// How much likelier than the gateway a worker is to be stopped when the host
/// itself runs out of memory.
const OOM_SCORE: &CStr = c"800";
/// How many groups this process has named, whichever `Limits` they are for.
static MADE: AtomicU64 = AtomicU64::new(0);

/// A directory in which each worker's group is made, and what is written to
/// that group's files.
struct Parent {
    dir: PathBuf,
    files: Vec<(&'static str, String)>,
}

pub struct Limits {
    memory: u64,
    parents: Vec<Parent>,
    /// Groups whose worker had not quite gone when it was let go.
    left: Mutex<Vec<PathBuf>>,
}

/// One worker's groups, removed after it.
pub struct Member {
    limits: Arc<Limits>,
    dirs: Vec<PathBuf>,
}

impl Drop for Member {
    fn drop(&mut self) {
        let mut left = self.limits.left.lock().unwrap_or_else(|e| e.into_inner());
        left.append(&mut self.dirs);
    }
}

/// What a new process does to itself before it is the worker. Made
/// beforehand: nothing may be allocated between `fork` and `exec`.
pub struct Entry {
    procs: Vec<File>,
    data: Option<u64>,
}

fn told(path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

fn write(path: &Path, text: &str) -> io::Result<()> {
    OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|mut f| io::Write::write_all(&mut f, text.as_bytes()))
        .map_err(|e| told(path, e))
}

fn make(dir: &Path) -> io::Result<()> {
    match fs::create_dir(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(told(dir, e)),
        _ => Ok(()),
    }
}

/// Version 2, the one hierarchy: this program's own group may hold processes
/// or share itself out, not both, so the gateway moves to a leaf of it.
fn unified(
    path: &str,
    memory: u64,
    processors: Option<f64>,
    threads: u32,
) -> io::Result<Vec<Parent>> {
    let dir = Path::new(ROOT).join(path.trim_start_matches('/'));
    let gateway = dir.join("secantus-gateway");
    make(&gateway)?;
    write(&gateway.join("cgroup.procs"), "0")?;
    if let Err(e) = write(&dir.join("cgroup.subtree_control"), "+memory +cpu +pids") {
        // As it was: something else runs in this group, or it is not ours.
        write(&dir.join("cgroup.procs"), "0")?;
        fs::remove_dir(&gateway)?;
        return Err(e);
    }
    // The gateway relays for all of them.
    write(&gateway.join("cpu.weight"), "1000")?;
    let mut files = vec![
        ("memory.max", memory.to_string()),
        ("pids.max", threads.to_string()),
    ];
    if Path::new("/proc/swaps").exists() && dir.join("memory.swap.max").exists() {
        files.push(("memory.swap.max", "0".into()));
    }
    if let Some(n) = processors {
        files.push(("cpu.max", format!("{} 100000", (n * 100_000.0) as u64)));
    }
    Ok(vec![Parent { dir, files }])
}

/// Version 1: a hierarchy for each kind of thing.
fn separate(
    groups: &str,
    memory: u64,
    processors: Option<f64>,
    threads: u32,
) -> io::Result<Vec<Parent>> {
    let mut cpu = vec![("cpu.shares", "1024".to_owned())];
    if let Some(n) = processors {
        cpu.push(("cpu.cfs_quota_us", ((n * 100_000.0) as u64).to_string()));
    }
    let wanted = [
        (
            "memory",
            vec![("memory.limit_in_bytes", memory.to_string())],
        ),
        ("cpu", cpu),
        ("pids", vec![("pids.max", threads.to_string())]),
    ];
    let mut parents = Vec::new();
    for (kind, files) in wanted {
        let path = groups
            .lines()
            .find_map(|l| {
                let mut parts = l.splitn(3, ':').skip(1);
                parts
                    .next()?
                    .split(',')
                    .any(|k| k == kind)
                    .then(|| parts.next())?
            })
            .ok_or_else(|| io::Error::other(format!("no control group for {kind}")))?;
        let dir = Path::new(ROOT)
            .join(kind)
            .join(path.trim_start_matches('/'));
        parents.push(Parent { dir, files });
    }
    Ok(parents)
}

impl Limits {
    /// `memory` in bytes, and at most `processors` of them if given, for each
    /// worker.
    pub fn new(memory: u64, processors: Option<f64>) -> Arc<Limits> {
        let made = fs::read_to_string("/proc/self/cgroup").and_then(|groups| {
            match groups.lines().find_map(|l| l.strip_prefix("0::")) {
                Some(path) if Path::new(ROOT).join("cgroup.controllers").exists() => {
                    unified(path, memory, processors, MAX_THREADS)
                }
                _ => separate(&groups, memory, processors, MAX_THREADS),
            }
        });
        let mut limits = Limits {
            memory,
            parents: made.unwrap_or_else(|e| {
                log::warn!("no control groups: {e}");
                Vec::new()
            }),
            left: Mutex::default(),
        };
        // One made and removed says whether the rest can be.
        limits.take_over();
        match limits.groups() {
            Ok((mut dirs, _)) => {
                let left = limits.left.get_mut().unwrap_or_else(|e| e.into_inner());
                left.append(&mut dirs);
            }
            Err(e) => {
                log::warn!("no control groups: {e}");
                limits.parents.clear();
            }
        }
        limits.sweep();
        if limits.parents.is_empty() {
            log::warn!(
                "a database's memory is bounded, but one can take processor time from the others: \
                 run this as a systemd service with Delegate=yes"
            );
        }
        Arc::new(limits)
    }

    /// Whether each worker has a control group.
    pub fn grouped(&self) -> bool {
        !self.parents.is_empty()
    }

    /// The groups a gateway before this one left, if their workers are gone.
    fn take_over(&mut self) {
        let left = self.left.get_mut().unwrap_or_else(|e| e.into_inner());
        for parent in &self.parents {
            // A directory that cannot be read is found by the group made next.
            for entry in fs::read_dir(&parent.dir).into_iter().flatten().flatten() {
                let name = entry.file_name();
                let Some((pid, n)) = name.to_str().and_then(maker) else {
                    continue;
                };
                // A gateway before this one may have had this one's process
                // id: its groups bear numbers this one has not reached. Read
                // after the group was listed, and a number is taken before
                // its group is made.
                let running = if pid == std::process::id() {
                    n < MADE.load(Ordering::SeqCst)
                } else {
                    another_gateway(pid)
                };
                if !running {
                    left.push(entry.path());
                }
            }
        }
        self.sweep();
    }

    /// Remove the groups of workers that have gone.
    fn sweep(&self) {
        self.left
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|dir| match fs::remove_dir(dir) {
                Ok(()) => false,
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                // Its worker is still going.
                Err(e) if e.raw_os_error() == Some(libc::EBUSY) => true,
                Err(e) => {
                    log::error!("cannot remove {}: {e}", dir.display());
                    false
                }
            });
    }

    /// Groups for one more worker: their directories, and the file in each
    /// that a process enters it by.
    fn groups(&self) -> io::Result<(Vec<PathBuf>, Vec<File>)> {
        let n = MADE.fetch_add(1, Ordering::SeqCst);
        let name = format!("{NAME}{}-{n}", std::process::id());
        let (mut dirs, mut procs) = (Vec::new(), Vec::new());
        let made = self.parents.iter().try_for_each(|parent| {
            let dir = parent.dir.join(&name);
            fs::create_dir(&dir).map_err(|e| told(&dir, e))?;
            dirs.push(dir.clone());
            for (file, value) in &parent.files {
                write(&dir.join(file), value)?;
            }
            let path = dir.join("cgroup.procs");
            procs.push(
                OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .map_err(|e| told(&path, e))?,
            );
            Ok(())
        });
        match made {
            Ok(()) => Ok((dirs, procs)),
            Err(e) => {
                let mut left = self.left.lock().unwrap_or_else(|e| e.into_inner());
                left.append(&mut dirs);
                Err(e)
            }
        }
    }

    /// For one more worker.
    pub fn admit(self: &Arc<Self>) -> io::Result<(Entry, Member)> {
        self.sweep();
        let (dirs, procs) = self.groups()?;
        let entry = Entry {
            // Writable memory it has asked for, touched or not: more than it
            // uses, and by how much differs, so the bound is looser.
            data: procs.is_empty().then_some(self.memory * 2),
            procs,
        };
        let member = Member {
            limits: self.clone(),
            dirs,
        };
        Ok((entry, member))
    }
}

/// The gateway that made a worker's group and the group's number, from its
/// name.
fn maker(group: &str) -> Option<(u32, u64)> {
    let (pid, n) = group.strip_prefix(NAME)?.split_once('-')?;
    Some((pid.parse().ok()?, n.parse().ok()?))
}

/// The gateway's program, as the kernel names a process that runs it.
const GATEWAY: &[u8] = b"secantusd-cloud\n";

/// Whether `pid` is a gateway that runs beside this one, by its program's
/// name: the one it ships with, or this one's if that is another (a test, a
/// copy under its own name). A group it has just made is as empty as one that
/// was left.
fn another_gateway(pid: u32) -> bool {
    let program = |pid: u32| fs::read(format!("/proc/{pid}/comm")).ok();
    program(pid).is_some_and(|p| p == GATEWAY || Some(p) == program(std::process::id()))
}

impl Entry {
    /// The files a worker copied from another enters its groups by: writing
    /// `0` to each. The rest of its limits are those of what it was copied
    /// from.
    pub fn groups(&self) -> &[File] {
        &self.procs
    }

    /// Put the calling process, which has just been forked, under its limits.
    pub fn enter(&self) -> io::Result<()> {
        // SAFETY: system calls on descriptors and memory that outlive them;
        // nothing is allocated.
        unsafe {
            for f in &self.procs {
                if libc::write(f.as_raw_fd(), c"0".as_ptr().cast(), 1) != 1 {
                    return Err(io::Error::last_os_error());
                }
            }
            if let Some(bytes) = self.data {
                let limit = libc::rlimit {
                    rlim_cur: bytes,
                    rlim_max: bytes,
                };
                if libc::setrlimit(libc::RLIMIT_DATA, &limit) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            let fd = libc::open(
                c"/proc/self/oom_score_adj".as_ptr(),
                libc::O_WRONLY | libc::O_CLOEXEC,
            );
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let n = OOM_SCORE.count_bytes();
            let wrote = libc::write(fd, OOM_SCORE.as_ptr().cast(), n);
            let e = io::Error::last_os_error();
            libc::close(fd);
            if wrote != n as isize {
                return Err(e);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::Command;

    fn run(limits: &Arc<Limits>, script: &str) -> (std::process::Output, Member) {
        let (entry, member) = limits.admit().unwrap();
        let mut c = Command::new("python3");
        c.args(["-c", script]);
        // SAFETY: `enter` makes only async-signal-safe calls.
        unsafe { c.pre_exec(move || entry.enter()) };
        (c.output().unwrap(), member)
    }

    const TAKE: &str = "b = bytearray(400 << 20); print(len(b))";

    #[test]
    fn a_process_that_takes_too_much_memory_is_stopped() {
        for limits in [
            Limits::new(128 << 20, Some(1.0)),
            Arc::new(Limits {
                memory: 128 << 20,
                parents: Vec::new(),
                left: Mutex::default(),
            }),
        ] {
            let (out, member) = run(&limits, "print(1)");
            assert!(out.status.success(), "{out:?}");
            let (over, _) = run(&limits, TAKE);
            assert!(!over.status.success(), "{over:?}");
            if limits.grouped() {
                assert_eq!(over.status.signal(), Some(libc::SIGKILL));
            }
            let dirs = member.dirs.clone();
            drop(member);
            limits.sweep();
            assert!(dirs.iter().all(|d| !d.exists()));
        }
    }

    /// Two gateways on one host: the later leaves the groups of the earlier.
    #[test]
    fn a_running_gateway_keeps_its_groups() {
        let mine = fs::read_to_string("/proc/self/comm").unwrap();
        let mut other = Command::new("python3")
            .args([
                "-c",
                "import sys, time; open('/proc/self/comm', 'w').write(sys.argv[1]); \
                 print(flush=True); time.sleep(60)",
                mine.trim_end(),
            ])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = [0; 1];
        std::io::Read::read_exact(other.stdout.as_mut().unwrap(), &mut line).unwrap();
        let group = format!("{NAME}{}-7", other.id());
        assert_eq!(maker(&group), Some((other.id(), 7)));
        let dirs: Vec<_> = Limits::new(128 << 20, None)
            .parents
            .iter()
            .map(|p| p.dir.join(&group))
            .collect();
        dirs.iter().for_each(|d| fs::create_dir(d).unwrap());
        drop(Limits::new(128 << 20, None));
        assert!(dirs.iter().all(|d| d.exists()));
        other.kill().unwrap();
        other.wait().unwrap();
        drop(Limits::new(128 << 20, None));
        assert!(dirs.iter().all(|d| !d.exists()));
    }

    /// A program of another name that makes groups, as this test does, leaves
    /// those of a gateway that is running.
    #[test]
    fn a_running_gateway_is_one_under_any_name_of_this_program() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = dir.path().join("secantusd-cloud");
        fs::copy("/bin/sleep", &gateway).unwrap();
        let mut running = std::process::Command::new(&gateway)
            .arg("60")
            .spawn()
            .unwrap();
        let mut other = std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let seen = (another_gateway(running.id()), another_gateway(other.id()));
        for child in [&mut running, &mut other] {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert_eq!(seen, (true, false));
    }

    /// A gateway that has the process id of one before it takes over that
    /// one's groups, and leaves those it has made itself.
    #[test]
    fn a_group_of_this_process_is_left_alone() {
        let limits = Limits::new(128 << 20, None);
        let mine = std::process::id();
        // The group it tried with is gone. Those of another gateway, which
        // was killed and whose workers are ending, may be left.
        let tried = |dir: &PathBuf| {
            let name = dir.file_name().unwrap().to_str().unwrap();
            maker(name).is_some_and(|(pid, _)| pid == mine)
        };
        assert!(!limits.left.lock().unwrap().iter().any(tried));
        let (_entry, member) = limits.admit().unwrap();
        let before: Vec<_> = limits
            .parents
            .iter()
            .map(|p| p.dir.join(format!("{NAME}{mine}-{}", u64::MAX)))
            .collect();
        before.iter().for_each(|d| fs::create_dir(d).unwrap());
        drop(Limits::new(128 << 20, None));
        assert!(member.dirs.iter().all(|d| d.exists()));
        assert!(before.iter().all(|d| !d.exists()));
        drop(member);
        limits.sweep();
    }
}
