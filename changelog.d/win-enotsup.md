### On Windows, a table WiredTiger cannot make is refused with mongod's ENOTSUP

When an index or collection asked for a table type WiredTiger cannot make
(`type = lsm`), the Rust MongoDB server refused it on Windows with Linux's
errno and a Win32 reading of it: `95: OS Error 95 (FormatMessageW()
returned error 317)`. mongod 8.2.11 on Windows says `129: Operation not
supported`, the C runtime's `ENOTSUP` in WiredTiger's own words. The server
now takes the number from the platform and the text from WiredTiger's
`wiredtiger_strerror`, as mongod does, on every platform.

#### Fixed

- On Windows, the refusal of a table type WiredTiger cannot make quotes
  `129: Operation not supported`, as mongod 8.2.11 on Windows does.
  Pinned by RM-796's regression test, which now runs on Windows
  (tests/backlog/test_rm_index_config_string.py::test_a_table_that_cannot_be_made_fails_the_build_as_mongod_fails_it).
- `autoCompact`'s "busy" text on Windows is the C runtime's `EBUSY`, not
  the unrelated Win32 error 16.
- The Windows CI lane's smoke and concurrency steps have a per-test
  deadline (`pytest-timeout`), so a hung test is named rather than left
  to the job's timeout.
