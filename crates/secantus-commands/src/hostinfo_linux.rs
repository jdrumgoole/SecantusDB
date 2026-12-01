//! `hostInfo` on Linux, as mongod 8.2.11's `ProcessInfo::SystemInfo`
//! (`processinfo_linux.cpp`) collects it: the same files, in the same
//! order, with the same rules for what is left out. The parsers take text,
//! so each is tested without the machine it describes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::OnceLock;

use bson::{doc, Bson, Document};

use super::{available_cores, meminfo_total_bytes, to_mb, uname, Host};

const THP_DIR: &str = "/sys/kernel/mm/transparent_hugepage";

/// `parseLineFromFile`: a file's first line, at most 1,022 bytes of it,
/// without its last byte (the newline). Empty when it cannot be read.
fn first_line(path: &str) -> String {
    use std::io::Read;
    let mut buf = Vec::new();
    if let Ok(f) = std::fs::File::open(path) {
        if f.take(1022).read_to_end(&mut buf).is_err() {
            return String::new();
        }
    }
    line_of(&buf)
}

fn line_of(buf: &[u8]) -> String {
    let end = buf
        .iter()
        .position(|&b| b == b'\n')
        .map_or(buf.len(), |i| i + 1);
    String::from_utf8_lossy(&buf[..end.saturating_sub(1)]).into_owned()
}

/// What mongod takes from `/proc/cpuinfo`. A key every processor repeats
/// keeps its last value.
#[derive(Default, Debug, PartialEq)]
struct CpuInfo {
    model: String,
    mhz: String,
    flags: String,
    /// The arm64 fields, each left out of the reply when empty.
    arm: [(&'static str, String); 5],
    physical_cores: i32,
    sockets: i32,
}

/// `CpuInfoParser`: `^(.*?)\s*:\s*(.*)$` lines, a record ending at an empty
/// line or the end. The physical cores are the distinct `(core id, physical
/// id)` pairs of the records, so an arm64 machine, whose records have
/// neither, has one; its sockets, none listed, are one too.
fn parse_cpuinfo(text: &str) -> CpuInfo {
    let mut info = CpuInfo {
        arm: [
            ("cpuImplementer", String::new()),
            ("cpuArchitecture", String::new()),
            ("cpuVariant", String::new()),
            ("cpuPart", String::new()),
            ("cpuRevision", String::new()),
        ],
        ..CpuInfo::default()
    };
    let mut cores = BTreeSet::new();
    let mut sockets = BTreeSet::new();
    let mut record = (String::new(), String::new());
    let mut unprocessed = false;
    for line in text.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            if unprocessed {
                cores.insert(std::mem::take(&mut record));
                unprocessed = false;
            }
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim_start().to_string();
        match key.trim_end() {
            "model name" => info.model = value,
            "cpu MHz" => info.mhz = value,
            "flags" => info.flags = value,
            "CPU implementer" => info.arm[0].1 = value,
            "CPU architecture" => info.arm[1].1 = value,
            "CPU variant" => info.arm[2].1 = value,
            "CPU part" => info.arm[3].1 = value,
            "CPU revision" => info.arm[4].1 = value,
            "core id" => record.0 = value,
            "physical id" => {
                sockets.insert(value.clone());
                record.1 = value;
            }
            _ => {}
        }
        unprocessed = true;
    }
    info.physical_cores = cores.len() as i32;
    info.sockets = sockets.len().max(1) as i32;
    info
}

/// `/etc/lsb-release`'s `DISTRIB_ID` and `DISTRIB_RELEASE`, quotes and all.
/// Only lines that end in a newline are read, in the first 4,095 bytes.
fn parse_lsb(buf: &[u8]) -> Option<(String, String)> {
    let text = String::from_utf8_lossy(&buf[..buf.len().min(4095)]);
    let (mut name, mut version) = (String::new(), String::new());
    for line in text.split_inclusive('\n').filter(|l| l.ends_with('\n')) {
        match line.trim_end_matches('\n').split_once('=') {
            Some(("DISTRIB_ID", v)) => name = v.to_string(),
            Some(("DISTRIB_RELEASE", v)) => version = v.to_string(),
            _ => {}
        }
    }
    (!name.is_empty() && !version.is_empty()).then_some((name, version))
}

/// `getLinuxDistro`: the LSB file's name and version; without both, the
/// first line of the first release file there is, and the kernel's version.
fn distro() -> (String, String) {
    if Path::new("/etc/lsb-release").exists() {
        match std::fs::read("/etc/lsb-release") {
            Ok(buf) => {
                if let Some(found) = parse_lsb(&buf) {
                    return found;
                }
            }
            Err(_) => return (String::new(), String::new()),
        }
    }
    let release = [
        "/etc/system-release",
        "/etc/redhat-release",
        "/etc/gentoo-release",
        "/etc/novell-release",
        "/etc/SuSE-release",
        "/etc/SUSE-release",
        "/etc/sles-release",
        "/etc/debian_release",
        "/etc/slackware-version",
        "/etc/centos-release",
        "/etc/os-release",
    ]
    .into_iter()
    .find(|p| Path::new(p).exists());
    let name = match release.map(std::fs::read) {
        None => "unknown".to_string(),
        Some(Err(_)) => return (String::new(), String::new()),
        Some(Ok(buf)) => {
            let head = &buf[..buf.len().min(512)];
            let end = head.iter().position(|&b| b == b'\n').unwrap_or(head.len());
            String::from_utf8_lossy(&head[..end]).into_owned()
        }
    };
    let kernel = first_line("/proc/sys/kernel/osrelease");
    (name, format!("Kernel {kernel}"))
}

/// `getMemorySizeLimit`: the cgroup's limit (v2's file, then v1's) when it
/// is a number and below the machine's memory. v2's `max` is not a number.
fn memory_limit(system: u64, limits: [&str; 2]) -> u64 {
    limits
        .iter()
        .find_map(|l| l.parse::<u64>().ok())
        .map_or(system, |l| l.min(system))
}

/// `readTransparentHugePagesParameter`: the mode in brackets, if it is one
/// mongod knows.
fn thp_mode(line: &str) -> Option<&str> {
    let (begin, end) = (line.find('[')?, line.find(']')?);
    let mode = line.get(begin + 1..end)?;
    ["always", "defer", "defer+madvise", "madvise", "never"]
        .contains(&mode)
        .then_some(mode)
}

/// `checkGlibcRseqTunable`: whether `GLIBC_TUNABLES` turns rseq off. mongod
/// reads the one character after `glibc.pthread.rseq=`.
#[cfg(target_env = "gnu")]
fn rseq_disabled(tunables: &str) -> bool {
    const KEY: &str = "glibc.pthread.rseq";
    tunables
        .find(KEY)
        .and_then(|at| tunables.as_bytes().get(at + KEY.len() + 1))
        == Some(&b'0')
}

/// A `/proc/self/mountinfo` line as mongod's `MountRecord` reads it. Its
/// pattern needs at least one optional field (`shared:14`): a private mount
/// has none and does not match. mongod 8.2.11 still adds the record such a
/// line leaves, its numbers uninitialised (a `mountId` that changes with
/// every start, its strings empty); that entry is not reproduced.
fn parse_mount(line: &str) -> Option<((i32, i32), Document)> {
    let t: Vec<&str> = line.split(' ').collect();
    let dash = t.iter().position(|f| *f == "-")?;
    if dash < 7 || t.len() != dash + 4 || t.iter().any(|f| f.is_empty()) {
        return None;
    }
    let fields = &t[6..dash];
    let tagged = |f: &&str| f.len() > 2 && f[1..f.len() - 1].contains(':');
    if !fields.iter().all(tagged) {
        return None;
    }
    let (major, minor) = t[2].split_once(':')?;
    let (major, minor) = (major.parse().ok()?, minor.parse().ok()?);
    let record = doc! {
        "mountId": t[0].parse::<i32>().ok()?,
        "parentId": t[1].parse::<i32>().ok()?,
        "major": major,
        "minor": minor,
        "root": t[3],
        "mountPoint": t[4],
        "options": t[5],
        "fields": fields.join(" "),
        "type": t[dash + 1],
        "source": t[dash + 2],
        "superOpt": t[dash + 3],
    };
    Some(((major, minor), record))
}

/// A `/proc/diskstats` line: its device numbers, and its other columns as
/// strings under mongod's names.
fn parse_disk(line: &str) -> Option<((i32, i32), Document)> {
    const LABELS: [&str; 18] = [
        "deviceName",
        "reads",
        "readsMerged",
        "readsSectors",
        "readsMs",
        "writes",
        "writesMerged",
        "writesSectors",
        "writesMs",
        "ioInProgress",
        "ioMs",
        "ioMsWeighted",
        "discards",
        "discardsMerged",
        "discardsSectors",
        "discardsMs",
        "flushes",
        "flushesMs",
    ];
    let mut columns = line.split_ascii_whitespace();
    let key = (columns.next()?.parse().ok()?, columns.next()?.parse().ok()?);
    let stats = LABELS
        .iter()
        .zip(columns)
        .map(|(label, v)| (label.to_string(), Bson::String(v.to_string())))
        .collect();
    Some((key, stats))
}

/// `appendMountInfo`: one entry for each device either file names, in
/// device order: its first mount, then its disk's counters.
fn mount_info(diskstats: &str, mountinfo: &str) -> Vec<Bson> {
    type Entry = (Option<Document>, Option<Document>);
    let mut devices: BTreeMap<(i32, i32), Entry> = BTreeMap::new();
    for (key, disk) in diskstats.lines().filter_map(parse_disk) {
        devices.entry(key).or_default().1.get_or_insert(disk);
    }
    for (key, mount) in mountinfo.lines().filter_map(parse_mount) {
        devices.entry(key).or_default().0.get_or_insert(mount);
    }
    devices
        .into_values()
        .map(|(mount, disk)| {
            let mut entry = mount.unwrap_or_default();
            entry.extend(disk.unwrap_or_default());
            Bson::Document(entry)
        })
        .collect()
}

/// `countNumaNodes`: 0 unless there is a second node and the process's
/// memory is not interleaved.
fn numa_nodes() -> i32 {
    let node = |i: i32| Path::new(&format!("/sys/devices/system/node/node{i}")).exists();
    if !node(1) || !Path::new("/proc/self/numa_maps").exists() {
        return 0;
    }
    let line = first_line("/proc/self/numa_maps") + " ";
    let policy = line.split_once(' ').map_or("", |(_, rest)| rest);
    let policy: String = policy.chars().take(10).collect();
    if policy.contains("interleave") {
        return 0;
    }
    (2..).find(|&i| !node(i)).unwrap_or(2)
}

fn insert_if_any(out: &mut Document, key: &str, value: String) {
    if !value.is_empty() {
        out.insert(key, value);
    }
}

/// `appendCpuCgrouopV2Info`: the process's own cgroup's CPU settings, each
/// `default` where its file is missing; none of them under cgroup v1.
fn append_cpu_cgroup(extra: &mut Document) {
    let line = first_line("/proc/self/cgroup");
    let Some(path) = line.strip_prefix("0::") else {
        return;
    };
    for (key, file) in [
        ("cpuMax", "cpu.max"),
        ("cpuMaxBurst", "cpu.max.burst"),
        ("cpuUclampMin", "cpu.uclamp.min"),
        ("cpuUclampMax", "cpu.uclamp.max"),
        ("cpuWeight", "cpu.weight"),
    ] {
        let value = first_line(&format!("/sys/fs/cgroup{path}/{file}"));
        let value = if value.is_empty() {
            "default".to_string()
        } else {
            value
        };
        extra.insert(key, value);
    }
}

/// glibc's version, and whether it registers rseq (2.35 and later define
/// `__rseq_size`, which mongod's build checks for). Nothing under musl,
/// which no mongod is built for.
#[cfg(target_env = "gnu")]
fn libc_version() -> String {
    // SAFETY: glibc returns a static NUL-terminated string.
    unsafe { std::ffi::CStr::from_ptr(libc::gnu_get_libc_version()) }
        .to_string_lossy()
        .into_owned()
}

#[cfg(target_env = "gnu")]
fn append_rseq(extra: &mut Document) {
    // SAFETY: a lookup of a NUL-terminated name in the loaded objects.
    let present = unsafe { !libc::dlsym(libc::RTLD_DEFAULT, c"__rseq_size".as_ptr()).is_null() };
    extra.insert("glibc_rseq_present", present);
    if present {
        let tunables = std::env::var("GLIBC_TUNABLES").unwrap_or_default();
        extra.insert("glibc_pthread_rseq_disabled", rseq_disabled(&tunables));
    }
}

fn extra(cpu: &CpuInfo) -> Document {
    // SAFETY: sysconf has no preconditions.
    let conf = |name| unsafe { libc::sysconf(name) };
    let mut out = doc! {"versionString": first_line("/proc/version")};
    #[cfg(target_env = "gnu")]
    out.insert("libcVersion", libc_version());
    insert_if_any(
        &mut out,
        "versionSignature",
        first_line("/proc/version_signature"),
    );
    out.insert("kernelVersion", first_line("/proc/sys/kernel/osrelease"));
    out.insert("cpuString", cpu.model.clone());
    out.insert("cpuFrequencyMHz", cpu.mhz.clone());
    out.insert("cpuFeatures", cpu.flags.clone());
    out.insert("pageSize", conf(libc::_SC_PAGESIZE));
    out.insert("numPages", conf(libc::_SC_PHYS_PAGES) as i32);
    out.insert("maxOpenFiles", conf(libc::_SC_OPEN_MAX) as i32);
    for (key, value) in &cpu.arm {
        insert_if_any(&mut out, key, value.clone());
    }
    append_cpu_cgroup(&mut out);
    for (key, file) in [("thp_enabled", "enabled"), ("thp_defrag", "defrag")] {
        if let Some(mode) = thp_mode(&first_line(&format!("{THP_DIR}/{file}"))) {
            out.insert(key, mode);
        }
    }
    insert_if_any(
        &mut out,
        "thp_max_ptes_none",
        first_line(&format!("{THP_DIR}/khugepaged/max_ptes_none")),
    );
    insert_if_any(
        &mut out,
        "overcommit_memory",
        first_line("/proc/sys/vm/overcommit_memory"),
    );
    #[cfg(target_env = "gnu")]
    append_rseq(&mut out);
    let read = |p| {
        std::fs::read(p).map_or_else(
            |_| String::new(),
            |b| String::from_utf8_lossy(&b).into_owned(),
        )
    };
    out.insert(
        "mountInfo",
        mount_info(&read("/proc/diskstats"), &read("/proc/self/mountinfo")),
    );
    out
}

fn collect() -> Host {
    let (nodename, machine) = uname();
    let cpuinfo = std::fs::read("/proc/cpuinfo").unwrap_or_default();
    let cpu = parse_cpuinfo(&String::from_utf8_lossy(&cpuinfo));
    let (os_name, os_version) = distro();
    // SAFETY: sysconf has no preconditions.
    let online = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    let bytes = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|t| meminfo_total_bytes(&t));
    let limit = bytes.map(|b| {
        let v2 = first_line("/sys/fs/cgroup/memory.max");
        let v1 = first_line("/sys/fs/cgroup/memory/memory.limit_in_bytes");
        memory_limit(b, [&v2, &v1])
    });
    Host {
        hostname: nodename,
        machine,
        mem_limit_bytes: limit,
        mem_size_mb: bytes.map(to_mb),
        mem_limit_mb: limit.map(to_mb),
        logical_cores: if online > 0 {
            online as i32
        } else {
            available_cores()
        },
        available_cores: available_cores(),
        physical_cores: Some(cpu.physical_cores),
        sockets: Some(cpu.sockets),
        numa_nodes: numa_nodes(),
        os_type: "Linux".into(),
        os_name,
        os_version,
        extra: extra(&cpu),
    }
}

/// Collected once, as mongod's static `SystemInfo` is: the disk counters
/// and the memory limit are those of the first read. The cores this process
/// may run on are asked each time, as mongod asks `sched_getaffinity`.
pub(super) fn read() -> Host {
    static HOST: OnceLock<Host> = OnceLock::new();
    Host {
        available_cores: available_cores(),
        ..HOST.get_or_init(collect).clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_read_without_its_last_byte() {
        assert_eq!(line_of(b"max\nmore\n"), "max");
        assert_eq!(line_of(b""), "");
        assert_eq!(line_of(b"\n"), "");
    }

    #[test]
    fn the_lsb_file_names_the_distribution() {
        let ubuntu = b"DISTRIB_ID=Ubuntu\nDISTRIB_RELEASE=24.04\nDISTRIB_CODENAME=noble\n";
        assert_eq!(parse_lsb(ubuntu), Some(("Ubuntu".into(), "24.04".into())));
        assert_eq!(parse_lsb(b"DISTRIB_ID=Ubuntu\n"), None);
        // The last line has no newline, so it is not read.
        assert_eq!(parse_lsb(b"DISTRIB_ID=X\nDISTRIB_RELEASE=1"), None);
        assert_eq!(parse_lsb(b""), None);
    }

    #[test]
    fn the_memory_limit_is_the_cgroups_when_lower() {
        assert_eq!(memory_limit(8 << 30, ["1073741824", ""]), 1 << 30);
        assert_eq!(memory_limit(8 << 30, ["max", ""]), 8 << 30);
        assert_eq!(memory_limit(8 << 30, ["", "9223372036854771712"]), 8 << 30);
        assert_eq!(memory_limit(8 << 30, ["", "536870912"]), 512 << 20);
    }

    #[test]
    fn cores_are_distinct_pairs_and_arm64_has_one() {
        let x86 = "processor\t: 0\nmodel name\t: A: B\nphysical id\t: 0\ncore id\t: 0\n\n\
                   processor\t: 1\nphysical id\t: 1\ncore id\t: 0\nflags\t\t: fpu vme\n\n";
        let x86 = parse_cpuinfo(x86);
        assert_eq!((x86.physical_cores, x86.sockets), (2, 2));
        assert_eq!(
            (x86.model.as_str(), x86.flags.as_str()),
            ("A: B", "fpu vme")
        );
        let arm = "processor\t: 0\nCPU implementer\t: 0x41\nCPU part\t: 0xd0c\n\n\
                   processor\t: 1\nCPU implementer\t: 0x41\nCPU part\t: 0xd0c\n";
        let arm = parse_cpuinfo(arm);
        assert_eq!((arm.physical_cores, arm.sockets), (1, 1));
        assert_eq!(arm.arm[0], ("cpuImplementer", "0x41".to_string()));
        assert_eq!(arm.arm[2].1, "");
    }

    #[test]
    fn only_a_known_huge_page_mode_is_reported() {
        assert_eq!(thp_mode("always [madvise] never"), Some("madvise"));
        assert_eq!(
            thp_mode("always defer [defer+madvise]"),
            Some("defer+madvise")
        );
        assert_eq!(thp_mode("[other] never"), None);
        assert_eq!(thp_mode("] ["), None);
        assert_eq!(thp_mode(""), None);
    }

    #[cfg(target_env = "gnu")]
    #[test]
    fn the_rseq_tunable_is_one_character() {
        assert!(rseq_disabled("glibc.pthread.rseq=0"));
        assert!(rseq_disabled("a.b=1:glibc.pthread.rseq=0:c=2"));
        assert!(!rseq_disabled("glibc.pthread.rseq=1"));
        assert!(!rseq_disabled("glibc.pthread.rseq"));
        assert!(!rseq_disabled(""));
    }

    #[test]
    fn mounts_and_disks_share_a_device_entry() {
        let mounts = "36 35 98:0 /a /b rw,noatime master:1 shared:2 - ext3 /dev/root rw\n\
                      37 35 98:0 / /second rw shared:3 - ext3 /dev/root rw\n\
                      38 35 0:5 / /private rw - tmpfs none rw\n";
        let disks = "  98       0 sda 1 2 3\n   1       0 ram0 4\n";
        let got = mount_info(disks, mounts);
        // Device order; a device's first mount only; no private mount.
        assert_eq!(got.len(), 2);
        assert_eq!(
            got[0],
            Bson::Document(doc! {"deviceName": "ram0", "reads": "4"})
        );
        let disk = got[1].as_document().unwrap();
        assert_eq!(disk.get_str("mountPoint").unwrap(), "/b");
        assert_eq!(disk.get_str("fields").unwrap(), "master:1 shared:2");
        assert_eq!(disk.get_str("readsSectors").unwrap(), "3");
        assert!(!disk.contains_key("readsMs"));
    }
}
