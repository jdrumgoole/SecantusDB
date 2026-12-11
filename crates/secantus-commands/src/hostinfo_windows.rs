//! `hostInfo` on Windows, read as mongod 8.2.11 reads it
//! (`src/mongo/util/processinfo_windows.cpp`,
//! `ProcessInfo::SystemInfo::collectSystemInfo`): `GetNativeSystemInfo` for
//! the cores and the page size, `GetLogicalProcessorInformation` for the
//! physical cores, packages and NUMA nodes, `GlobalMemoryStatusEx` for the
//! memory (or the job's memory limit, in a process-isolated container), the
//! registry's `ProcessorNameString` for `extra.cpuString`, and the OS
//! version for `os`.

use super::*;
use bson::doc;
use windows_sys::Win32::System::JobObjects::{
    JobObjectExtendedLimitInformation, QueryInformationJobObject,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_JOB_MEMORY,
};
use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
use windows_sys::Win32::System::SystemInformation::{
    GetLogicalProcessorInformation, GetNativeSystemInfo, GlobalMemoryStatusEx, RelationNumaNode,
    RelationProcessorCore, RelationProcessorPackage, MEMORYSTATUSEX, OSVERSIONINFOEXW, SYSTEM_INFO,
    SYSTEM_LOGICAL_PROCESSOR_INFORMATION,
};

const PROCESSOR_ARCHITECTURE_INTEL: u16 = 0;
const PROCESSOR_ARCHITECTURE_IA64: u16 = 6;
const PROCESSOR_ARCHITECTURE_AMD64: u16 = 9;
const VER_NT_WORKSTATION: u8 = 1;

#[link(name = "ntdll")]
extern "system" {
    /// `GetVersionEx` answers as the calling executable's manifest allows:
    /// mongod.exe declares Windows 10 support and so reads the real version;
    /// an executable without that manifest is told 6.2 (build 9200).
    /// `RtlGetVersion` reads the real version whatever the manifest, which
    /// is what mongod's manifested call sees.
    fn RtlGetVersion(info: *mut OSVERSIONINFOEXW) -> i32;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `getCpuString`: `HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\0`'s
/// `ProcessorNameString`, empty when it cannot be read.
fn cpu_string() -> String {
    let key = wide(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0");
    let value = wide("ProcessorNameString");
    // mongod reads into a 128-WCHAR buffer.
    let mut buf = [0u16; 128];
    let mut size = std::mem::size_of_val(&buf) as u32;
    // SAFETY: `buf` and `size` describe a writable buffer of `size` bytes;
    // the key and value names are NUL-terminated.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if status != 0 {
        return String::new();
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// `getProcessorInfo`: the records of `GetLogicalProcessorInformation`,
/// counted by relationship: (physical cores, NUMA nodes, packages).
fn processor_info() -> (i32, i32, i32) {
    let mut len: u32 = 0;
    // SAFETY: a null buffer asks for the length.
    unsafe { GetLogicalProcessorInformation(std::ptr::null_mut(), &mut len) };
    let each = std::mem::size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>();
    let mut records: Vec<SYSTEM_LOGICAL_PROCESSOR_INFORMATION> =
        Vec::with_capacity((len as usize).div_ceil(each));
    // SAFETY: the buffer holds at least `len` bytes; the call writes
    // `len` bytes of whole records and says how many.
    let ok = unsafe { GetLogicalProcessorInformation(records.as_mut_ptr(), &mut len) };
    if ok == 0 {
        return (0, 0, 0);
    }
    // SAFETY: the call initialised `len / each` records.
    unsafe { records.set_len(len as usize / each) };
    let (mut cores, mut numa, mut packages) = (0, 0, 0);
    for r in &records {
        match r.Relationship {
            x if x == RelationProcessorCore => cores += 1,
            x if x == RelationNumaNode => numa += 1,
            x if x == RelationProcessorPackage => packages += 1,
            _ => {}
        }
    }
    (cores, numa, packages)
}

/// `GlobalMemoryStatusEx`, or `None` when it fails.
pub(crate) fn memory_status() -> Option<MEMORYSTATUSEX> {
    // SAFETY: a zeroed MEMORYSTATUSEX with its length set is what the call
    // expects to fill.
    unsafe {
        let mut mse: MEMORYSTATUSEX = std::mem::zeroed();
        mse.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        (GlobalMemoryStatusEx(&mut mse) != 0).then_some(mse)
    }
}

/// A process-isolated container's job memory limit, as mongod reads it.
fn job_memory_limit() -> Option<u64> {
    // SAFETY: a null job handle queries the job of the calling process; the
    // zeroed structure is the size the call is told.
    let info = unsafe {
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        let ok = QueryInformationJobObject(
            std::ptr::null_mut(),
            JobObjectExtendedLimitInformation,
            (&mut info as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            std::ptr::null_mut(),
        );
        (ok != 0).then_some(info)
    }?;
    (info.BasicLimitInformation.LimitFlags & JOB_OBJECT_LIMIT_JOB_MEMORY != 0
        && info.JobMemoryLimit != 0)
        .then_some(info.JobMemoryLimit as u64)
}

/// `(os.name, os.version)`, as mongod words them.
fn os_name_and_version() -> (String, String) {
    // SAFETY: a zeroed OSVERSIONINFOEXW with its size set is what the call
    // fills; RtlGetVersion returns STATUS_SUCCESS (0) when it did.
    let osvi = unsafe {
        let mut osvi: OSVERSIONINFOEXW = std::mem::zeroed();
        osvi.dwOSVersionInfoSize = std::mem::size_of::<OSVERSIONINFOEXW>() as u32;
        (RtlGetVersion(&mut osvi) == 0).then_some(osvi)
    };
    let Some(osvi) = osvi else {
        return ("Microsoft Windows (unknown build)".into(), String::new());
    };
    let mut version = format!("{}.{}", osvi.dwMajorVersion, osvi.dwMinorVersion);
    if osvi.wServicePackMajor != 0 {
        version.push_str(&format!(" SP{}", osvi.wServicePackMajor));
    }
    version.push_str(&format!(" (build {})", osvi.dwBuildNumber));
    let kind = if osvi.wProductType == VER_NT_WORKSTATION {
        "Workstation"
    } else {
        "Server"
    };
    let name = format!("Microsoft Windows {kind} (build {})", osvi.dwBuildNumber);
    (name, version)
}

/// The machine's name as `gethostname` gives it (mongod's `getHostName`):
/// the DNS host name, in its own case, not `COMPUTERNAME`'s upper case.
fn host_name() -> String {
    use windows_sys::Win32::System::SystemInformation::{
        ComputerNameDnsHostname, GetComputerNameExW,
    };
    let mut len: u32 = 0;
    // SAFETY: a null buffer asks for the length, in WCHARs with the NUL.
    unsafe { GetComputerNameExW(ComputerNameDnsHostname, std::ptr::null_mut(), &mut len) };
    let mut buf = vec![0u16; len as usize];
    // SAFETY: `buf` holds `len` WCHARs.
    let ok = unsafe { GetComputerNameExW(ComputerNameDnsHostname, buf.as_mut_ptr(), &mut len) };
    if ok == 0 {
        return std::env::var("COMPUTERNAME").unwrap_or_default();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

pub(super) fn read() -> Host {
    // SAFETY: GetNativeSystemInfo fills the zeroed structure it is given.
    let sys: SYSTEM_INFO = unsafe {
        let mut sys: SYSTEM_INFO = std::mem::zeroed();
        GetNativeSystemInfo(&mut sys);
        sys
    };
    // SAFETY: the processor architecture is the first member of the union's
    // struct arm, which GetNativeSystemInfo always fills.
    let arch = unsafe { sys.Anonymous.Anonymous.wProcessorArchitecture };
    let (physical, numa, packages) = processor_info();
    let mut extra = doc! { "pageSize": i64::from(sys.dwPageSize) };
    let cpu = cpu_string();
    if !cpu.is_empty() {
        extra.insert("cpuString", cpu);
    }
    let mem_size = memory_status().map(|m| m.ullTotalPhys);
    let mem_limit = mem_size.map(|size| job_memory_limit().unwrap_or(size));
    let (os_name, os_version) = os_name_and_version();
    Host {
        hostname: host_name(),
        machine: match arch {
            PROCESSOR_ARCHITECTURE_AMD64 => "x86_64",
            PROCESSOR_ARCHITECTURE_INTEL => "x86",
            PROCESSOR_ARCHITECTURE_IA64 => "ia64",
            _ => "unknown",
        }
        .into(),
        mem_limit_bytes: mem_limit,
        mem_size_mb: mem_size.map(to_mb),
        mem_limit_mb: mem_limit.map(to_mb),
        logical_cores: sys.dwNumberOfProcessors as i32,
        available_cores: available_cores(),
        physical_cores: Some(physical),
        sockets: Some(packages),
        // mongod's `hasNuma` is more than one node; one node is no NUMA.
        numa_nodes: if numa > 1 { numa } else { 0 },
        os_type: "Windows".into(),
        os_name,
        os_version,
        extra,
    }
}
