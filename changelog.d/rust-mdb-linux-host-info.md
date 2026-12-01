### The Rust MongoDB server reads a Linux host as mongod does

On Linux, `hostInfo` now describes the machine the way mongod 8.2.11 does. Its
`extra` section was empty; it now carries the kernel, glibc, processor, cgroup
CPU, transparent huge page, rseq and mount details, with mongod's names, types
and order. The `os` section names the distribution and its version (`Ubuntu`,
`24.04`) rather than its full title and the kernel's release.

The server also respects a container's memory limit. `memLimitMB` is the
cgroup's limit when that is below the machine's memory, and the spill cache and
the query statistics store, sized as a share of memory, are sized from it. They
were sized from the host's memory, however small the container.

#### Fixed

- `secantus-commands`: `hostInfo.extra` on Linux has mongod's fields and
  values, except the one entry mongod adds to `mountInfo` with uninitialised
  numbers (left out by decision). RM-926 in part
  (`tests/backlog/test_rm_926_host_info_linux.py::test_extra_is_mongods`);
  macOS's `scheduler` is still missing.
- `secantus-commands`: `hostInfo.os` is read from `/etc/lsb-release`, then
  mongod's list of release files. Fixes RM-945
  (`tests/backlog/test_rm_926_host_info_linux.py::test_the_os_is_named_from_the_lsb_file`).
- `secantus-commands`, `secantus-storage-adapter`: a cgroup (v2 or v1) memory
  limit is respected. Fixes RM-946
  (`tests/backlog/test_rm_926_host_info_linux.py::test_the_memory_limit_is_mongods`,
  and the unit test `the_memory_limit_is_the_cgroups_when_lower`).
- `secantus-commands`: NUMA nodes are counted on Linux, and on arm64 Linux
  `numPhysicalCores` and `numCpuSockets` are reported, by mongod's rules.
- `secantus-compressors`, `CMakeLists.txt`: the vendored snappy compiles on
  Linux arm64 with GCC's default flags, by enabling the CRC32 instructions its
  configuration uses (RM-921).
