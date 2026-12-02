### Rust MongoDB server: `getLog`'s lines end with a newline

Every string in the `log` array of mongod's `getLog` ends with a newline. The
Rust MongoDB server's now do too, so a client that writes the strings out
one after another gets one log entry per line.

#### Fixed

- **`getLog` returns each line with its newline**, for `global` and
  `startupWarnings` alike, as mongod 8.2.11 does. The lines on standard error
  are unchanged.
  Fixes RM-919 (tests/backlog/test_rm_001_028.py::test_each_get_log_line_ends_with_a_newline).
