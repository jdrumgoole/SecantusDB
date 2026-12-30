//! The process's own figures for `serverStatus.mem` and `extra_info`, read
//! from the operating system as mongod reads them: the resident and virtual
//! size in megabytes, and the page faults that needed I/O.
//!
//! Measured against mongod 8.2.11 on macOS (2026-10-15): `mem` is
//! `{bits, resident, virtual, supported}` as int32 megabytes (`ps` agrees
//! with both), and `extra_info` is `{note, page_faults}`, where a freshly
//! started mongod reports 1 -- the faults that read a page in, not every
//! fault. mongod's `secureAlloc*` fields describe its secure allocator,
//! which this server does not have, and are not reported.

use bson::{doc, Bson, Document};

/// Resident and virtual size of this process, in bytes.
#[cfg(target_os = "macos")]
fn memory_bytes() -> Option<(u64, u64)> {
    // <mach/task_info.h>, `#pragma pack(4)`.
    #[repr(C, packed(4))]
    #[derive(Default)]
    struct MachTaskBasicInfo {
        virtual_size: u64,
        resident_size: u64,
        resident_size_max: u64,
        user_time: [i32; 2],
        system_time: [i32; 2],
        policy: i32,
        suspend_count: i32,
    }
    const MACH_TASK_BASIC_INFO: i32 = 20;
    extern "C" {
        static mach_task_self_: u32;
        fn task_info(task: u32, flavor: i32, info: *mut i32, count: *mut u32) -> i32;
    }
    let mut info = MachTaskBasicInfo::default();
    let mut count = (std::mem::size_of::<MachTaskBasicInfo>() / 4) as u32;
    // SAFETY: `info` is the structure the flavour names, and `count` its size
    // in `natural_t` units, as the call requires.
    let rc = unsafe {
        task_info(
            mach_task_self_,
            MACH_TASK_BASIC_INFO,
            &mut info as *mut MachTaskBasicInfo as *mut i32,
            &mut count,
        )
    };
    (rc == 0).then_some((info.resident_size, info.virtual_size))
}

#[cfg(target_os = "linux")]
fn memory_bytes() -> Option<(u64, u64)> {
    // `/proc/self/statm`: total and resident size, in pages.
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let mut fields = statm.split_whitespace().map(|f| f.parse::<u64>().ok());
    let (size, resident) = (fields.next()??, fields.next()??);
    // SAFETY: `sysconf` has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page = u64::try_from(page).ok()?;
    Some((resident * page, size * page))
}

/// mongod 8.2.11 on Windows (`processinfo_windows.cpp`): `resident` is the
/// process's working set (`GetProcessMemoryInfo`), and `virtual` is the
/// user-mode address space this process has reserved or committed
/// (`GlobalMemoryStatusEx`'s `ullTotalVirtual - ullAvailVirtual`, both of
/// which describe the calling process).
#[cfg(windows)]
fn memory_bytes() -> Option<(u64, u64)> {
    let pmc = process_memory()?;
    let mse = crate::hostinfo::platform::memory_status()?;
    Some((
        pmc.WorkingSetSize as u64,
        mse.ullTotalVirtual.saturating_sub(mse.ullAvailVirtual),
    ))
}

#[cfg(windows)]
fn process_memory() -> Option<windows_sys::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS> {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: the zeroed counters are the size the call is told, and the
    // pseudo-handle of the current process needs no closing.
    unsafe {
        let mut pmc: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        (GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, size) != 0).then_some(pmc)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn memory_bytes() -> Option<(u64, u64)> {
    None
}

fn megabytes(bytes: u64) -> Bson {
    let mb = bytes / (1024 * 1024);
    i32::try_from(mb).map_or(Bson::Int64(mb as i64), Bson::Int32)
}

/// `serverStatus.mem`, or `None` where this platform's figures are not read.
pub fn mem() -> Option<Document> {
    let (resident, virtual_size) = memory_bytes()?;
    Some(doc! {
        "bits": (std::mem::size_of::<usize>() * 8) as i32,
        "resident": megabytes(resident),
        "virtual": megabytes(virtual_size),
        "supported": true,
    })
}

/// `serverStatus.extra_info`: the page faults that read a page in
/// (`getrusage`'s `ru_majflt`).
#[cfg(unix)]
pub fn extra_info() -> Option<Document> {
    // SAFETY: `getrusage` fills the zeroed structure it is given.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        (libc::getrusage(libc::RUSAGE_SELF, &mut usage) == 0).then_some(usage)
    }?;
    let faults = usage.ru_majflt as i64;
    Some(doc! {
        "note": "fields vary by platform",
        "page_faults": i32::try_from(faults).map_or(Bson::Int64(faults), Bson::Int32),
    })
}

/// mongod 8.2.11 on Windows: every page fault (`PageFaultCount`, soft
/// ones included), the page file this process uses, and the machine's page
/// file and physical memory, each as an int32 of whole megabytes. Each pair
/// is left out when its call fails, as mongod leaves it out.
#[cfg(windows)]
pub fn extra_info() -> Option<Document> {
    let mut out = doc! { "note": "fields vary by platform" };
    let mb = |bytes: u64| (bytes / 1024 / 1024) as i32;
    if let Some(pmc) = process_memory() {
        out.insert("page_faults", pmc.PageFaultCount as i32);
        out.insert("usagePageFileMB", mb(pmc.PagefileUsage as u64));
    }
    if let Some(mse) = crate::hostinfo::platform::memory_status() {
        out.insert("totalPageFileMB", mb(mse.ullTotalPageFile));
        out.insert("availPageFileMB", mb(mse.ullAvailPageFile));
        out.insert("ramMB", mb(mse.ullTotalPhys));
    }
    Some(out)
}

#[cfg(not(any(unix, windows)))]
pub fn extra_info() -> Option<Document> {
    None
}

/// The filesystem holding `path`, as mongod's `dbStats` reads it through
/// `boost::filesystem::space`: `(used, total)` in bytes, where `total` is
/// the capacity (`f_blocks * f_frsize`) and `used` is the capacity less
/// what an unprivileged writer may still use (`f_bavail * f_frsize`) --
/// so blocks reserved for root count as used, as they do on mongod.
#[cfg(unix)]
pub fn fs_space(path: &str) -> Option<(u64, u64)> {
    let c_path = std::ffi::CString::new(path).ok()?;
    // SAFETY: `statvfs` fills the zeroed structure it is given, and
    // `c_path` is a valid NUL-terminated string for the call's duration.
    let st = unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(c_path.as_ptr(), &mut st) == 0).then_some(st)
    }?;
    let frsize = st.f_frsize as u64;
    let total = (st.f_blocks as u64).saturating_mul(frsize);
    let avail = (st.f_bavail as u64).saturating_mul(frsize);
    Some((total.saturating_sub(avail), total))
}

/// `boost::filesystem::space` on Windows is `GetDiskFreeSpaceExW`: the
/// capacity is the disk's total, and what is available is what the caller
/// may still use (quotas applied), so `used` is the total less that.
#[cfg(windows)]
pub fn fs_space(path: &str) -> Option<(u64, u64)> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: `wide` is NUL-terminated; the three out-pointers are valid.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
    (ok != 0).then(|| (total.saturating_sub(avail), total))
}

#[cfg(not(any(unix, windows)))]
pub fn fs_space(_path: &str) -> Option<(u64, u64)> {
    None
}

/// What a writer may still use of the disk `path` is on.
pub(crate) fn fs_available(path: &std::path::Path) -> Option<u64> {
    fs_space(path.to_str()?).map(|(used, total)| total - used)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn the_process_has_a_resident_size() {
        let m = mem().expect("mem");
        assert!(m.get_i32("resident").unwrap() > 0, "{m}");
        assert!(m.get_i32("virtual").unwrap() >= m.get_i32("resident").unwrap());
        assert_eq!(m.get_i32("bits").unwrap(), 64);
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn extra_info_says_its_fields_vary() {
        let e = extra_info().expect("extra_info");
        assert_eq!(e.get_str("note").unwrap(), "fields vary by platform");
        assert!(e.contains_key("page_faults"));
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn fs_space_reads_the_filesystem() {
        let dir = std::env::temp_dir();
        let (used, total) = fs_space(dir.to_str().unwrap()).expect("statvfs");
        assert!(total > 0);
        assert!(used > 0 && used <= total, "used {used} total {total}");
        assert_eq!(fs_space("/no/such/directory/secantus-rm068"), None);
    }
}
