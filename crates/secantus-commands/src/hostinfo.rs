//! What `hostInfo` reports about the machine, read from the operating
//! system: `sysctl` on macOS, `/proc` and `sysconf` on Linux, the Win32
//! system-information calls on Windows (`hostinfo_windows.rs`). A figure a
//! platform cannot give is `None`, and the reply leaves it out.

use bson::Document;

#[derive(Clone)]
pub(crate) struct Host {
    pub hostname: String,
    /// `uname -m`: `arm64` on Apple silicon, `x86_64`, `aarch64` on Linux.
    pub machine: String,
    /// The memory this process may use, in bytes
    /// (`ProcessInfo::getMemSizeBytes`): the machine's (`hw.memsize` on
    /// macOS, `MemTotal` kB times 1024 on Linux), or on Linux the cgroup's
    /// limit when that is lower.
    pub mem_limit_bytes: Option<u64>,
    /// The machine's memory in whole MiB, rounded down (`hostInfo`'s
    /// `memSizeMB`, `ProcessInfo::getSystemMemSizeMB`).
    pub mem_size_mb: Option<i64>,
    /// `mem_limit_bytes` in whole MiB (`memLimitMB`,
    /// `ProcessInfo::getMemSizeMB`).
    pub mem_limit_mb: Option<i64>,
    pub logical_cores: i32,
    pub available_cores: i32,
    pub physical_cores: Option<i32>,
    pub sockets: Option<i32>,
    /// The NUMA nodes, 0 when NUMA is not enabled.
    pub numa_nodes: i32,
    pub os_type: String,
    pub os_name: String,
    pub os_version: String,
    pub extra: Document,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn uname() -> (String, String) {
    // SAFETY: `uname` fills the zeroed struct; each field is NUL-terminated.
    unsafe {
        let mut u: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut u) != 0 {
            return (String::new(), std::env::consts::ARCH.to_string());
        }
        let field = |f: &[libc::c_char]| {
            std::ffi::CStr::from_ptr(f.as_ptr())
                .to_string_lossy()
                .into_owned()
        };
        (field(&u.nodename), field(&u.machine))
    }
}

fn available_cores() -> i32 {
    std::thread::available_parallelism().map_or(1, |n| n.get() as i32)
}

/// Bytes as whole MiB, rounded down.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", windows)),
    allow(dead_code)
)]
fn to_mb(bytes: u64) -> i64 {
    i64::try_from(bytes / (1024 * 1024)).unwrap_or(i64::MAX)
}

/// `/proc/meminfo`'s `MemTotal` line, in bytes (its kB times 1024).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn meminfo_total_bytes(text: &str) -> Option<u64> {
    let line = text.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    kb.checked_mul(1024)
}

/// `buildInfo`'s `macOS` block. Despite where it is reported, it describes
/// the system the server runs on, not the one it was built on (measured on
/// macOS mongod 8.2.11, built with the 14.5 SDK, on macOS 26.6.2).
#[cfg(target_os = "macos")]
pub(crate) fn macos_build_info() -> Document {
    platform::macos_build_info()
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;

    fn sysctl_bytes(name: &str) -> Option<Vec<u8>> {
        let cname = std::ffi::CString::new(name).ok()?;
        let mut len: libc::size_t = 0;
        // SAFETY: a null buffer asks for the length; the second call fills
        // a buffer of that length.
        unsafe {
            if libc::sysctlbyname(
                cname.as_ptr(),
                std::ptr::null_mut(),
                &mut len,
                std::ptr::null_mut(),
                0,
            ) != 0
            {
                return None;
            }
            let mut buf = vec![0u8; len];
            if libc::sysctlbyname(
                cname.as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            ) != 0
            {
                return None;
            }
            buf.truncate(len);
            Some(buf)
        }
    }

    fn sysctl_int(name: &str) -> Option<i64> {
        let b = sysctl_bytes(name)?;
        match b.len() {
            4 => Some(i64::from(i32::from_ne_bytes(b[..4].try_into().ok()?))),
            8 => Some(i64::from_ne_bytes(b[..8].try_into().ok()?)),
            _ => None,
        }
    }

    fn sysctl_string(name: &str) -> Option<String> {
        let b = sysctl_bytes(name)?;
        let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        Some(String::from_utf8_lossy(&b[..end]).into_owned())
    }

    /// See [`super::macos_build_info`].
    pub(super) fn macos_build_info() -> Document {
        let mut out = Document::new();
        for (field, name) in [
            ("osProductVersion", "kern.osproductversion"),
            ("osRelease", "kern.osrelease"),
            ("version", "kern.version"),
        ] {
            if let Some(v) = sysctl_string(name) {
                out.insert(field, v);
            }
        }
        out
    }

    pub(super) fn read() -> Host {
        let (nodename, machine) = uname();
        let bytes = sysctl_int("hw.memsize").and_then(|b| u64::try_from(b).ok());
        let mem = bytes.map(to_mb);
        let logical = sysctl_int("hw.logicalcpu").map_or_else(available_cores, |n| n as i32);
        let mut extra = Document::new();
        if let Some(v) = sysctl_string("kern.version") {
            extra.insert("versionString", v);
        }
        extra.insert("alwaysFullSync", 0_i32);
        extra.insert("nfsAsync", 0_i32);
        if let Some(v) = sysctl_string("hw.model") {
            extra.insert("model", v);
        }
        if let Some(v) = sysctl_string("machdep.cpu.brand_string") {
            extra.insert("cpuString", v);
        }
        if let Some(v) = sysctl_int("hw.pagesize") {
            extra.insert("pageSize", v as i32);
        }
        if let Some(v) = sysctl_string("kern.sched") {
            extra.insert("scheduler", v);
        }
        Host {
            hostname: nodename,
            machine,
            mem_limit_bytes: bytes,
            mem_size_mb: mem,
            mem_limit_mb: mem,
            logical_cores: logical,
            available_cores: available_cores(),
            physical_cores: sysctl_int("hw.physicalcpu").map(|n| n as i32),
            sockets: sysctl_int("hw.packages").map(|n| n as i32),
            numa_nodes: 0,
            os_type: "Darwin".into(),
            os_name: "Mac OS X".into(),
            os_version: sysctl_string("kern.osrelease").unwrap_or_default(),
            extra,
        }
    }
}

#[cfg(target_os = "linux")]
#[path = "hostinfo_linux.rs"]
mod platform;

#[cfg(windows)]
#[path = "hostinfo_windows.rs"]
pub(crate) mod platform;

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod platform {
    use super::*;

    pub(super) fn read() -> Host {
        Host {
            hostname: std::env::var("COMPUTERNAME").unwrap_or_default(),
            machine: std::env::consts::ARCH.into(),
            mem_limit_bytes: None,
            mem_size_mb: None,
            mem_limit_mb: None,
            logical_cores: available_cores(),
            available_cores: available_cores(),
            physical_cores: None,
            sockets: None,
            numa_nodes: 0,
            os_type: std::env::consts::OS.into(),
            os_name: std::env::consts::OS.into(),
            os_version: String::new(),
            extra: Document::new(),
        }
    }
}

impl Host {
    pub(crate) fn read() -> Host {
        let host = platform::read();
        match secantus_core::process_memory::given() {
            Some(bytes) => host.within(bytes),
            None => host,
        }
    }

    /// A process that was given `bytes` of its host's memory
    /// ([`secantus_core::process_memory`]) is limited as one in a cgroup is.
    fn within(mut self, bytes: u64) -> Host {
        self.mem_limit_bytes = Some(self.mem_limit_bytes.map_or(bytes, |b| b.min(bytes)));
        self.mem_limit_mb = self.mem_limit_bytes.map(to_mb);
        self
    }
}

/// The machine's memory in megabytes (`hostInfo`'s `system.memSizeMB`),
/// `None` where it cannot be read.
pub fn mem_size_mb() -> Option<i64> {
    Host::read().mem_size_mb
}

/// The memory this process may use in megabytes (`memLimitMB`), which a
/// cgroup can hold below the machine's; `None` where it cannot be read.
pub fn mem_limit_mb() -> Option<i64> {
    Host::read().mem_limit_mb
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_given_less_than_its_host_has_sizes_itself_by_that() {
        let mut host = platform::read();
        for (has, limit) in [
            (Some(16_758_403_072), 928),
            (Some(512 << 20), 512),
            (None, 928),
        ] {
            host.mem_limit_bytes = has;
            host = host.within(928 << 20);
            assert_eq!(host.mem_limit_mb, Some(limit));
            assert_eq!(host.mem_limit_bytes, Some((limit as u64) << 20));
        }
    }

    /// RM-657: the memory is kept in bytes, so 1% of it is not rounded to
    /// whole MiB first. CI's runner: `MemTotal: 16365628 kB`.
    #[test]
    fn memtotal_is_kept_in_bytes() {
        let text = "MemTotal:       16365628 kB\nMemFree:  1 kB\n";
        let bytes = meminfo_total_bytes(text).unwrap();
        assert_eq!(bytes, 16_758_403_072);
        assert_eq!(to_mb(bytes), 15_982);
        assert_eq!(meminfo_total_bytes("MemFree: 1 kB\n"), None);
    }
}
