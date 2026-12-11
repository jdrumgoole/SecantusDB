### Windows: `hostInfo`, `serverStatus` memory and `dbStats` disk sizes as mongod reports them

On Windows, `serverStatus` had no `mem` or `extra_info`, `dbStats`
reported its filesystem sizes as zero, and `hostInfo` named the OS
`windows` / `windows` with no version, no memory size and no core
topology. Each is now read through the same Win32 calls mongod 8.2.11 makes
in `processinfo_windows.cpp`. On the same machine, every figure the
machine decides is mongod's to the byte.

#### Fixed

- `hostInfo` on Windows: `os` is `Windows`,
  `Microsoft Windows Workstation (build N)` (or `Server`) and
  `10.0 (build N)`, read with `RtlGetVersion`, which sees the real version
  that mongod's manifested `GetVersionEx` sees. `system` gains `memSizeMB`
  / `memLimitMB` (a process-isolated container's job limit, as mongod
  reads it), `numPhysicalCores`, `numCpuSockets` and NUMA from
  `GetLogicalProcessorInformation`, and the DNS host name in its own case
  rather than `COMPUTERNAME`'s upper case. `extra` holds `pageSize` and
  `cpuString`.
- `serverStatus.mem` on Windows: `resident` is the working set and
  `virtual` the process's address space in use, as mongod reads them.
  `extra_info`: `page_faults`, `usagePageFileMB`, `totalPageFileMB`,
  `availPageFileMB` and `ramMB`.
- `dbStats` `fsUsedSize` / `fsTotalSize` on Windows come from
  `GetDiskFreeSpaceExW`, which is what boost's `space` calls for mongod.
- Fixes RM-10004 (found and fixed in this change), pinned by
  `tests/backlog/test_rm_host_stats_windows.py` (three tests against the
  mongod 8.2.11 on the same machine; on other platforms they report
  `ELSEWHERE`).
