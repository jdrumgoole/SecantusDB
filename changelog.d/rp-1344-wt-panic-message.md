### Rust servers: a WiredTiger panic leaves its cause where it can be read

When WiredTiger panicked, both Rust servers aborted without the message
reaching anyone. The error handler printed it with `eprintln!`, which
itself panics when stderr cannot be written. The error before the panic,
which names the failing file and errno, went through WiredTiger's own
fallback to stderr, after an `application error event handler failed`
line. The handler in `secantus-wt` (linked by `secantusd-pg` and
`secantusd-mdb`) now writes each WiredTiger error to stderr itself,
without panicking, and keeps the last 32. On a panic it appends them, and
the panic, to `secantus-panic.log` in the store's home and syncs the file
before it aborts. A healthy store has no such file.

#### Fixed

- Fixes RP-1344 in part
  (tests/test_rust_pgserver_slice.py::test_a_wiredtiger_panic_names_its_cause,
  and `secantus-wt`'s
  `panic_handler_tests::a_panic_is_written_to_the_home_when_stderr_is_gone`).
  The test harness's `_Server` now keeps the end of the server's output,
  and fails with it when the server died of a crash signal while in use.
  Why concurrent gates' servers panic stays open.
- Every other report `secantus-wt` writes (a connection, session or
  cursor close that failed, a statistics read that failed) no longer
  panics when stderr cannot be written.
