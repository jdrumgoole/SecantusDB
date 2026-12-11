### Windows: one C runtime in every build, and the crash tests run there

The weekly Windows lane had failed since mid-November in
`test_crash_recovery.py`, and the binary's crash-durability tests had never
run on Windows at all. Both now run there, and every Windows build links one
C runtime, not two.

#### Fixed

- **One C runtime on Windows.** A new `.cargo/config.toml` sets
  `+crt-static` for `x86_64-pc-windows-msvc`. WiredTiger's `wiredtiger.lib`
  is built against the static C runtime, and Rust's MSVC target defaults to
  the dynamic one. Only the release workflows set the flag, so the wheel's
  extension (and the weekly `storage-engine` lane that tests it) carried two
  C runtimes and two heaps in one process (`LNK4098: defaultlib 'LIBCMT'
  conflicts`). The wheel's `_secantus_server.pyd`, `_secantus_storage.pyd`
  and `secantusd-mdb.exe` now import no dynamic CRT DLL.
- `tests/test_crash_recovery.py`: the reopen after a kill retried only on
  WiredTiger's `code: 16`. Since the store took `mongod.lock`, a lock still
  held says mongod 8.2.11's DBPathInUse text, and Windows releases a killed
  process's `LockFileEx` lock asynchronously. The first reopen could lose
  that race and failed at once. It now retries that text too, for the same
  bounded 30 s, and any other open error still fails at once.

#### Changed

- `test_rust_binary_crash_durability.py`, `test_rust_crash_kill_loop.py` and
  `test_rust_oplog_matches_mongod.py` no longer skip on Windows: there
  `Popen.kill()` is `TerminateProcess`, the same no-handler, no-flush kill
  as SIGKILL. They run in the Windows `storage-engine` lane against the
  wheel's `secantusd-mdb.exe`. A new `tests/server_process.py` gives them a
  graceful stop (`CTRL_BREAK_EVENT` on Windows, where `terminate()` is a
  hard kill) that fails loudly if the server will not go. It also gives
  them the same narrow, bounded retry of a restart that finds the store's
  lock still held.
