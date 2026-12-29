//! What is left of the process once it holds a tenant's data.
//!
//! A tenant's statements run here, so this process is treated as one its
//! tenant may come to control. Before the store is opened it gives up, for
//! good: the superuser's powers if it was started with them, every file but its
//! own directory and cache, every network, starting any process, and the kernel
//! interfaces a server has no use for.

use std::collections::BTreeMap;
use std::path::Path;

use landlock::{
    Access, AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
    RulesetCreatedAttr, ABI,
};
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule,
};

/// Files a server reads that hold nothing of anybody's: the clock's zones,
/// the processors, its own memory's size.
const READABLE: &[&str] = &[
    "/etc/localtime",
    "/usr/share/zoneinfo",
    "/proc/self",
    "/proc/meminfo",
    "/proc/cpuinfo",
    "/proc/stat",
    "/proc/loadavg",
    "/proc/sys/kernel",
    "/sys/devices/system/cpu",
    "/dev/urandom",
    "/dev/null",
];

/// Refused outright: other processes, other programs, the kernel's own
/// machinery, and io_uring, which would do any of it past this filter.
const REFUSED: &[libc::c_long] = &[
    libc::SYS_execve,
    libc::SYS_execveat,
    libc::SYS_ptrace,
    libc::SYS_process_vm_readv,
    libc::SYS_process_vm_writev,
    libc::SYS_pidfd_getfd,
    libc::SYS_pidfd_open,
    libc::SYS_mount,
    libc::SYS_umount2,
    libc::SYS_pivot_root,
    libc::SYS_chroot,
    libc::SYS_setns,
    libc::SYS_unshare,
    libc::SYS_bpf,
    libc::SYS_perf_event_open,
    libc::SYS_userfaultfd,
    libc::SYS_keyctl,
    libc::SYS_add_key,
    libc::SYS_request_key,
    libc::SYS_init_module,
    libc::SYS_finit_module,
    libc::SYS_delete_module,
    libc::SYS_kexec_load,
    libc::SYS_open_by_handle_at,
    libc::SYS_io_uring_setup,
    libc::SYS_io_uring_enter,
    libc::SYS_io_uring_register,
];

/// Give up everything but reading and writing beneath `own`. `network` leaves
/// the network, for a worker that talks to the object store itself.
///
/// It is refused while the process has another thread, since the files are
/// given up by the thread that asks and those it starts, and by no other.
pub fn enter(own: &[&Path], network: bool) -> Result<(), String> {
    alone()?;
    powers().map_err(|e| format!("capabilities: {e}"))?;
    files(own).map_err(|e| format!("landlock: {e}"))?;
    calls(network).map_err(|e| format!("seccomp: {e}"))
}

/// Whether this is the only thread, given a moment for those of a server that
/// was just closed to end.
pub(crate) fn alone() -> Result<(), String> {
    let mut names = Vec::new();
    for _ in 0..100 {
        names.clear();
        let tasks =
            std::fs::read_dir("/proc/self/task").map_err(|e| format!("its threads: {e}"))?;
        for task in tasks.flatten() {
            // One that ended since the listing has no name.
            if let Ok(name) = std::fs::read_to_string(task.path().join("comm")) {
                names.push(name.trim().to_string());
            }
        }
        if names.len() <= 1 {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    Err(format!("it has other threads: {}", names.join(", ")))
}

/// Give up every capability, and any way to be given one again. The gateway
/// may run as root, for the control groups; a tenant's process is then root by
/// name and may do what any user may.
fn powers() -> std::io::Result<()> {
    #[repr(C)]
    struct Header {
        version: u32,
        pid: libc::c_int,
    }
    /// `_LINUX_CAPABILITY_VERSION_3`, whose sets are two words each.
    const VERSION: u32 = 0x2008_0522;
    let checked = |r: libc::c_long| match r {
        -1 => Err(std::io::Error::last_os_error()),
        r => Ok(r),
    };
    // SAFETY: plain calls on this thread, the only one. `capset` reads a
    // header and two times three words (effective, permitted, inheritable).
    unsafe {
        for capability in 0..64 {
            // Until the first number this kernel does not know.
            match libc::prctl(libc::PR_CAPBSET_READ, capability, 0, 0, 0) {
                0 => {}
                1 => {
                    let dropped = libc::prctl(libc::PR_CAPBSET_DROP, capability, 0, 0, 0);
                    let e = std::io::Error::last_os_error();
                    // An ordinary user's process may not, and has none.
                    if dropped < 0 && e.raw_os_error() != Some(libc::EPERM) {
                        return Err(e);
                    }
                }
                _ => break,
            }
        }
        let (header, none) = (
            Header {
                version: VERSION,
                pid: 0,
            },
            [0u32; 6],
        );
        checked(libc::syscall(libc::SYS_capset, &header, none.as_ptr()))?;
        checked(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0).into())?;
    }
    Ok(())
}

fn files(own: &[&Path]) -> Result<(), Box<dyn std::error::Error>> {
    let abi = ABI::V3;
    let mut rules = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(abi))?
        .create()?;
    for dir in own {
        rules = rules.add_rule(PathBeneath::new(PathFd::new(dir)?, AccessFs::from_all(abi)))?;
    }
    for path in READABLE {
        // One that is not on this machine cannot be read anyway.
        let Ok(fd) = PathFd::new(path) else { continue };
        let read = if Path::new(path).is_dir() {
            AccessFs::ReadFile | AccessFs::ReadDir
        } else {
            AccessFs::ReadFile.into()
        };
        rules = rules.add_rule(PathBeneath::new(fd, read))?;
    }
    rules.restrict_self()?;
    Ok(())
}

fn calls(network: bool) -> Result<(), Box<dyn std::error::Error>> {
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> =
        REFUSED.iter().map(|call| (*call, Vec::new())).collect();
    if !network {
        // Any socket but a Unix one.
        rules.insert(
            libc::SYS_socket,
            vec![SeccompRule::new(vec![SeccompCondition::new(
                0,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::Ne,
                libc::AF_UNIX as u64,
            )?])?],
        );
    }
    // Signals to anyone but itself: `abort` is one to itself.
    let other = SeccompRule::new(vec![SeccompCondition::new(
        0,
        SeccompCmpArgLen::Dword,
        SeccompCmpOp::Ne,
        std::process::id() as u64,
    )?])?;
    for call in [libc::SYS_kill, libc::SYS_tgkill] {
        rules.insert(call, vec![other.clone()]);
    }
    rules.insert(libc::SYS_tkill, Vec::new());
    // Another process, which would outlive the database. A thread is made by
    // the same call.
    #[cfg(target_arch = "x86_64")]
    for call in [libc::SYS_fork, libc::SYS_vfork] {
        rules.insert(call, Vec::new());
    }
    rules.insert(
        libc::SYS_clone,
        vec![SeccompRule::new(vec![SeccompCondition::new(
            0,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::MaskedEq(libc::CLONE_THREAD as u64),
            0,
        )?])?],
    );
    refuse(rules, libc::EPERM)?;
    // What this one is asked for cannot be seen by a filter. The C library
    // uses the other where the system does not have it.
    refuse([(libc::SYS_clone3, Vec::new())].into(), libc::ENOSYS)
}

fn refuse(
    calls: BTreeMap<i64, Vec<SeccompRule>>,
    with: libc::c_int,
) -> Result<(), Box<dyn std::error::Error>> {
    let filter = SeccompFilter::new(
        calls,
        SeccompAction::Allow,
        SeccompAction::Errno(with as u32),
        std::env::consts::ARCH.try_into()?,
    )?;
    let program: BpfProgram = filter.try_into()?;
    // Every thread, those already started included.
    seccompiler::apply_filter_all_threads(&program)?;
    Ok(())
}
