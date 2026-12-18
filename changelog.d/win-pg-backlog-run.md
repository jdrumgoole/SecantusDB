### The PostgreSQL backlog's regression tests run on Windows against PostgreSQL 15

Every regression test the Rust PostgreSQL server's backlog keeps, about
8,600 of them, ran on Windows against PostgreSQL 15.20's own Windows build
for the first time. Three of the failures were the server's or its storage's,
and the rest were the tests' own.

`byteacmp`, `bitcmp` and `btnamecmp` now answer on Windows what PostgreSQL's
Windows build answers. Their result is the C library's `memcmp` or
`strncmp`, which is the byte difference with glibc and macOS's libc and
-1 / 1 with MSVC's.

A server in the test suite's fast storage mode no longer keeps every table
it drops. A dropped table waits for a checkpoint, and that mode took none, so
a module's server held 9,600 to 17,600 dropped tables and needed 20 to 30
seconds to close them on Windows.

#### Fixed

- `secantus-pgplan` (`cmpfn.rs`): on Windows a byte comparison answers -1 /
  0 / 1, as MSVC's `memcmp` does: `byteacmp('\x05', '\x01ff')` is 1 there and
  4 on Linux, each as that platform's PostgreSQL 15.20 answers (RP-015,
  `tests/backlog/test_rust_postgres_gaps.py::test_builtin_coverage_fixed[byte-compare]`).
- `secantus-storage`: the checkpoint thread runs in fast test mode
  (`durable=false`), checkpointing only while a dropped table waits for one,
  so the drop-pending reaper releases it. A store that drops nothing still
  takes no checkpoint while it runs. The thread's 250 ms tick is now a
  `park_timeout` that `close` unparks, so a close no longer waits out the
  tick. `secantusd-mdb` links this crate too. Pinned by
  `crates/secantus-storage/tests/drop_chunk.rs::a_fast_mode_store_releases_the_tables_it_drops`.
- `tools/backlog.py verify`: on Windows the open items' node ids passed the
  32,767-character command-line limit (`WinError 206`); a command line that
  long now goes to pytest through an argument file.
- `tests/backlog/test_rp_catalog_latency.py`: timed with
  `time.perf_counter()`. Before Python 3.13, `time.monotonic()` on Windows
  ticks every 15.6 ms, so the file timed the clock and failed on a ratio of
  two ticks.
- `tests/backlog/test_rp_join_memory.py`: on Windows the RSS sampler ran
  `ps`, got no reading and counted it as 0 MB, so RP-1227's gap tests passed
  without measuring anything. They now read the working set and Windows' peak
  working set, and fail as on Linux. A zero reading from `ps` now fails the
  test.
- `tests/backlog/test_rp_found_2026_10_20.py`: PostgreSQL 15's client tools
  are found as `pg_dump.exe` on Windows; RP-071's `pg_dump` comparison and
  client-tools test now run there, and pass.
