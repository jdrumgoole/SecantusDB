### `hostInfo` on macOS names the kernel's scheduler

On macOS, the Rust MongoDB server's `hostInfo.extra` now ends with
`scheduler`, read from the `kern.sched` sysctl as mongod 8.2.11 reads it
(`edge` on Apple silicon). It was the one field missing there; the Linux
fields were added earlier.

#### Fixed

- `secantus-commands`: `hostInfo.extra` on macOS has `scheduler`. Fixes RM-926
  (tests/backlog/test_rm_040_split.py::test_host_info_extra_fields).
