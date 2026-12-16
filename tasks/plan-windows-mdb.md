# Plan: the Rust MongoDB server on Windows

Written 2026-12-10 from the weekly CI logs and a read of the tree at
`20ab47c18`. Scope: `secantusd-mdb` and the in-process `_secantus_server`
extension on `x86_64-pc-windows-msvc`.

**Status (2026-12-16): every phase is done, and this plan is a record.** Open
work lives in the backlog (see "Still open", at the end), not here. **The
weekly Windows lane is green** since 2026-12-14 (run 49227818105): every
pytest step reported its summary (9 + 5 skipped, 8 + 1 skipped, 79, 1262 + 5
skipped, 15), the skips being the PG half for want of a `secantusd-pg.exe`
and RM-730's service tests.

| phase | what | done on |
| --- | --- | --- |
| 0.1 | build and test Windows on this box; `crt-static` by default | `win-crash-lock-retry` |
| 0.2 | the per-PR Windows compile gate (Decision 5) | `win-wheel-pgo` |
| 1 | the extension builds on Windows (libc collations) | `rp-windows-locale` |
| 2 | the weekly lane green (the post-kill lock retry) | `win-crash-lock-retry` |
| 3 | crash durability checked on Windows | `win-crash-lock-retry` |
| 4 | compressors; a store between Linux, Windows, macOS and mongod; wire compression | `win-zlib`, `win-portable-store` |
| 5 | `serverStatus` / `dbStats` / `hostInfo`; the MSVC `ENOTSUP`; the clocks | `win-serverstatus-hostinfo`, `win-enotsup` |
| 6 | accepting connections without a 5 ms poll | `win-accept-wait` |
| 7 | the Windows service (RM-730) | `win-service` |
| 8 | PGO on MSVC; the Windows PyPI wheel; RM-013 | `win-wheel-pgo` |
| -- | items it filed: RM-10014 (mongod's compressor options), RM-10021 (mongod's service flags) | `win-mongod-flags` |

Joe settled the last two questions on 2026-12-15 (Decisions 5 and 6): the
compile gate runs on PRs, and the full Windows lane stays weekly.

## Where things stood on 2026-12-10 (measured, not inferred)

The starting point, kept as written. Some of it was corrected by measurement
later: F4's `fs_space` and compression rows (see Phase 5 and "Done on
`win-crash-lock-retry`"), and F6's 55-66 min lane, which took 36 min on
2026-12-14.

Windows runs only on the weekly cron (and on dispatch / release), since
2026-11-11. Its one MongoDB lane, `storage-engine (windows-latest)` in
`test.yml`, has been **red three weeks running**, and the other lanes in those
runs were green:

| run | date | Windows failure |
| --- | --- | --- |
| 47763963117 | 2026-12-07 | **build**: `secantus-pgplan` does not compile (6 errors) |
| 45124225540 | 2026-11-23 | 2 tests in `tests/test_crash_recovery.py` |
| 43817209031 | 2026-11-16 | the same 2 tests |

(2026-11-30 and 2026-11-09 were cancelled.)

### F1. The extension does not build on Windows (since 2026-12-02)

`crates/secantus-pgplan/src/collation.rs:369-412` calls `libc::newlocale`,
`freelocale`, `locale_t`, `LC_COLLATE_MASK` / `LC_CTYPE_MASK` and declares
`strxfrm_l`. These are POSIX APIs and none of them exists in `libc` on Windows.
This came in with RP-1546 / RP-1763 (`e143f41cf`, 2026-12-02) and RP-1436
(`41cb97cbc`).

**Why a PG change breaks the MongoDB lane:** `crates/secantus-server-py` has
`default = ["pgserver"]`, so the `_secantus_server` wheel extension (which
holds both the MongoDB `RustServer` and `PgServer`) links `secantus-pg` ->
`secantus-pgplan`. `CMakeLists.txt:484-491` passes no `--features` flag, which
means the default features are what ship.

Because Windows is cron-only, no PR saw this, and the failure stayed hidden
for five days.

### F2. `test_crash_recovery.py` cannot retry the post-kill lock (a test bug)

`_open_after_crash` (`tests/test_crash_recovery.py:150-179`) waits up to 30s
for Windows to release the killed process's handles, but it only retries when
the error contains `"code: 16"`, WiredTiger's old EBUSY. Since the store took
mongod's own `mongod.lock` (`crates/secantus-storage/src/lockfile.rs:63-68`),
a held lock says `Unable to lock the lock file: ... (Resource temporarily
unavailable)`, mongod 8.2.11's DBPathInUse text. That doesn't match, so the
test re-raises on its FIRST attempt.

The CI traceback confirms it: the failure is a `RuntimeError` raised inside
the loop, not the loop's own "stayed locked for 30s" `AssertionError`.
`LockFileEx` locks are released asynchronously once a process terminates, so
the first reopen can lose that race. A real restart faces the same race; the
test's 30s window was always meant to cover it.

I checked one other hypothesis on this box and ruled it out: a venv
`python.exe` is a launcher that starts the real interpreter as a child.
`Popen.kill()` kills the launcher, but the child goes too (job object), and it
was gone within 1s.

### F3. Durability tests are skipped on Windows, citing POSIX SIGKILL

| file | skip reason |
| --- | --- |
| `tests/test_rust_binary_crash_durability.py:61` | "SIGKILL semantics: POSIX only" |
| `tests/test_rust_crash_kill_loop.py:63` | same |
| `tests/test_rust_oplog_matches_mongod.py:57` | "POSIX only" |

`Popen.kill()` is `TerminateProcess` on Windows, which is the same
uncatchable, no-cleanup kill. `test_crash_recovery.py` already relies on that
(its comment at `:129-135` says so). So the binary's crash durability has
**never been checked on Windows**, the platform with the different lock and
fsync semantics.

### F4. Windows answers differ from mongod's (served, but not mongod's answer)

Every `#[cfg(unix)]` / Linux-or-macOS path in the MongoDB crates has a
Windows fallback that returns nothing or a stand-in:

| site | Windows today | mongod on Windows |
| --- | --- | --- |
| `secantus-commands/src/procstats.rs:61` `memory_bytes` | `None` (serverStatus `mem` empty) | `GetProcessMemoryInfo` |
| `procstats.rs:98` `extra_info` | `None` | `page_faults`, `usagePageFileMB`, ... |
| `procstats.rs:123` `fs_space` | `None` (dbStats `fsUsedSize` / `fsTotalSize` missing) | `GetDiskFreeSpaceEx` via boost |
| `hostinfo.rs:190` | `COMPUTERNAME` + defaults | `os.type: "Windows"`, version, `extra` |
| `secantus-storage/src/lib.rs:1288` `ENOTSUP` | 95 (Linux) | MSVC `ENOTSUP` is 129 |
| `secantus-commands/src/explain/stream.rs:109`, `opdebug.rs:430` | (check) coarse monotonic clock | `QueryPerformanceCounter` |
| block compression (`secantus-wiredtiger-sys/build.rs:92`, `config.rs:506`) | WiredTiger links no compressor; only `none` | snappy / zlib / zstd built in |
| wire compression | (check) | snappy / zlib / zstd |

The last two matter most. Defaulting to `none` changes the on-disk files: a
store written on Windows is uncompressed, and a Linux store copied to Windows
cannot be opened. That cuts against the one-format promise, so it needs
measuring first.

### F5. Accepting connections polls on Windows

`secantus-server/src/transport.rs:357` `wait_for_connection` is
`sleep(min(timeout, 5ms))` on Windows. That gives up to 5ms added latency on
every new connection, plus idle wakeups; on Unix it is a real `poll` on the
listeners plus a self-pipe waker. The `accepted.rs` checks
(`pessimisticConnectivityCheckForAcceptedConnections` and the FTDC backlog
depth) are Linux mongod behaviour. macOS mongod has neither, so Windows not
having them is probably correct. Confirm against mongod on Windows.

### F6. Already in the backlog

- **RM-730**: closed on `win-service` (Phase 7): `service install` makes a
  Service Control Manager service, and the three smoke tests that were
  skipped on Windows run there.
- **R7 tail** (§7.1): done on `win-wheel-pgo`. The Windows release binary
  is built with PGO, as on Linux and macOS (Phase 8).
- **RM-137**: Windows is excluded from the WiredTiger build cache, which is
  why the lane takes 55-66 min and why it left PR / push CI.
- **RM-013**: closed on `win-wheel-pgo`. The 2026-10-08 fix held through
  65 runs of each test on Windows, 40 of them under load (Phase 8).
- **Not shipped**: the PyPI wheels were Linux x86_64 + macOS arm64 only.
  Done on `win-wheel-pgo`: a `win_amd64` pair, with the in-process
  `MongoServer` (Phase 8).

## The plan

Order: get a Windows signal, go green, then widen what green covers, then
match mongod on Windows. Each phase is one batch / PR unless noted.

### Phase 0 -- a Windows signal per change, not per week

The root cause of three red weeks is that Windows is checked weekly.

1. **This box builds Windows.** It is a 16-core Windows 11 machine with Rust
   1.99, VS 2019 and 2022, and libclang under `C:/Users/joe/tools`. It lacks
   `cmake` on PATH (VS ships one; or `winget install Kitware.CMake`). Get
   `./inv rust-build` (or the `storage-engine` steps by hand) and the
   `secantusd-mdb` binary building here first. Then every phase below can be
   iterated locally in minutes, not by a weekly dispatch.
2. **A cheap Windows compile gate on PRs.** Add a `windows-latest` job that
   compiles `secantus-server-py` and `secantusdb` with no PGO and no LTO, so
   that a POSIX-only API anywhere in the extension's dependency tree fails
   the PR that adds it. Measure its time on a dispatch before wiring it in.
   The 55-66 min figure is the PGO + LTO wheel; a dev-profile check should be
   a fraction of that. (Decision for Joe: worth the PR minutes?)
   **Built on `win-wheel-pgo`** as `.github/workflows/windows-compile.yml`
   (`cargo check`, not a build; see "Done on `win-wheel-pgo`" for what it
   covers and what it costs). It runs on every PR that touches what it
   checks (Joe, 2026-12-15; Decision 5).

### Phase 1 -- unbreak the build (F1)

This is a fix in `secantus-pgplan`: **PostgreSQL-server code**. Under the
one-server-per-session rule it belongs to a PG session.

- **Faithful (recommended):** port `pg_locale.c`'s WIN32 branch:
  `_create_locale` / `_free_locale` and `_wcsxfrm_l` / `_wcscoll_l` over
  UTF-16. That is what PostgreSQL itself does for libc collations on
  Windows. File it as an RP item with a Windows-only gap test.
- **Stopgap, if the faithful port will not land before the next cron:** gate
  the libc-collation path with `#[cfg(unix)]`, and on Windows refuse a libc
  collation by name with `0A000` and a backlog item. Do not use a plausible
  stand-in.
- **Not recommended:** building the Windows extension with
  `--no-default-features`, which drops `PgServer` on Windows. It only hides
  the break from the MongoDB lane.

Exit: `storage-engine (windows-latest)` builds on a dispatch. **Done on
`rp-windows-locale`**, the faithful way (Decision 1); the comparator that
no Windows sort key matches stays open as RP-2116.

### Phase 2 -- go green (F2)

`tests/test_crash_recovery.py`: retry on the DBPathInUse text that
`lockfile.rs` now produces. Match its stable prefix `Unable to lock the lock
file:` plus `Another mongod instance is already running`, not a WT code. Keep
the 30s bound and the narrowness: any other open error still fails at once.
Check this box and the next dispatch.

Exit: a whole weekly run green, every test it started accounted for.
**Met 2026-12-14** (run 49227818105).

### Phase 3 -- check durability on Windows (F3)

Replace the "SIGKILL: POSIX only" skips with `Popen.kill()` (=
`TerminateProcess`) and run the three files on Windows:
`test_rust_binary_crash_durability.py`, `test_rust_crash_kill_loop.py`
(MongoDB half) and `test_rust_oplog_matches_mongod.py`. Whatever they find on
Windows is a durability bug and the headline (fsync / `FlushFileBuffers`,
lock release, journal replay). Run the kill loop long on this box.
`oplog_matches_mongod` needs mongod 8.2.11, which is on PATH here.

Exit: the skips are gone, and the files run in the Windows lane. **Done on
`win-crash-lock-retry`**: 6 passed here plus a 50-kill MongoDB loop, and the
step `Crash durability of secantusd-mdb (Windows)` runs them weekly.

### Phase 4 -- the on-disk format on Windows (F4: compression)

1. Measure: does a store `secantusd-mdb` writes on Linux (lz4, the default)
   open on Windows today, and the reverse? Does mongod 8.2.11 on Windows open
   a Windows `secantusd-mdb` store? Probe on this box.
2. Build snappy (already a builtin on every platform per
   `CMakeLists.txt:195`), plus lz4 / zlib / zstd as WiredTiger extensions on
   Windows, so that a Windows store uses the same compressor as everywhere
   else. That is a `cmake/` and `secantus-wiredtiger-sys/build.rs` change in
   the shared storage build; the PG server links it.
3. Wire compression: check what `hello` advertises on Windows against mongod
   on Windows.

Exit: a store moves Linux <-> Windows <-> mongod in each direction, proved by
a test. **Done on `win-portable-store`**: `tests/test_store_portability.py`
and the `store-portability` job (Linux, Windows and macOS, each opening the
other two's stores), and the wire-compression check (see "Done on
`win-portable-store`").

### Phase 5 -- serverStatus / dbStats / hostInfo on Windows (F4, rest)

**Done (RM-10004, `win-serverstatus-hostinfo`):** `hostInfo`, `mem`,
`extra_info` and the `dbStats` disk sizes, read through the calls of
mongod's `processinfo_windows.cpp` (r8.2.11). Every machine-wide figure
equals mongod's on this box. `tests/backlog/test_rm_host_stats_windows.py`
runs in the Windows hand-off step. The MSVC `ENOTSUP` and the clocks
are settled on `win-enotsup` (below). Was open from this phase: the MSVC
`ENOTSUP` (129, not 95) and the monotonic clocks.

As first planned (all done, as above): probe mongod 8.2.11 on this box,
then implement against its answer: `GetProcessMemoryInfo` (`mem`),
`extra_info` (`page_faults`, ...), `GetDiskFreeSpaceExW` (`fsUsedSize` /
`fsTotalSize`), the `hostInfo` Windows
shape, the MSVC `ENOTSUP`, and the monotonic clocks. Each gets a
`tests/mongod_live/` comparison that runs where a Windows mongod exists. One
batch; it is all in `secantus-commands`.

**Measured 2026-12-11** (mongod 8.2.11 and the fast-mode `secantusd-mdb.exe`,
both on this box, Windows 11 build 26300; `serverStatus`, `dbStats` and
`hostInfo` through pymongo, compared by field name and type):

| field | mongod 8.2.11 on Windows | secantusd-mdb on Windows |
| --- | --- | --- |
| `serverStatus.mem` | `bits`, `resident`, `virtual`, `supported`, `secureAllocByteCount`, `secureAllocBytesInPages` | **absent** |
| `serverStatus.extra_info` | `note: "fields vary by platform"`, `page_faults`, `usagePageFileMB`, `totalPageFileMB`, `availPageFileMB`, `ramMB` | **absent** |
| `dbStats` `fsUsedSize` / `fsTotalSize` | doubles | doubles: **already right** (F4's row is stale) |
| `hostInfo.os` | `Windows`, `Microsoft Windows Workstation (build 26300)`, `10.0 (build 26300)` | `windows`, `windows`, `""` |
| `hostInfo.extra` | `pageSize`, `cpuString` | empty |

### Phase 6 -- accepting connections (F5)

**Done (`win-accept-wait`, 2026-12-11):** the accept loop waits in
`WSAPoll` on its listeners and a loopback-pair waker, as Unix waits in
`poll`. A new connection's connect-to-first-reply on this box, 300 trials
each, debug build: p50 5.4 ms -> 0.60 ms, p99 6.0 ms -> 0.79 ms. Idle CPU
over 20 s halved (250 ms -> 125 ms); a graceful stop is unchanged (~0.5 s).
RM-960's regression test now runs on Windows and tells the two apart (5.4
ms against a 5.2 ms budget before; 0.6 ms after). It connects to the IPv4
address, not the advertised `localhost`: Windows tries `::1` first and spends
about 2 s on the refused attempt, mongod 8.2.11 started the same way
included (2028 ms).

Decision, from mongod's source: the pessimistic connectivity check and the
backlog depth are both `#ifdef __linux__` in 8.2.11
(`asio_transport_layer.cpp`, `shouldDiscardSocketDueToLostConnectivity` and
`_trySetListenerSocketBacklogQueueDepth`). Windows mongod has the parameter,
discards nothing and reports depth 0, as macOS does; so does this server,
whose `accepted.rs` is Linux-only. The parameter answers alike on both
(probed on this box).

As first planned (all done, as above): replace the 5ms sleep with a real
wait: `WSAPoll` on the listeners plus a waker (a loopback socket pair, or
`WSAEventSelect` + an event). Measure connect latency before and after on
this box. Probe whether Windows mongod has the pessimistic connectivity
check / backlog depth; if it doesn't, write that down beside `accepted.rs`
as a decision.

### Phase 7 -- Windows service (RM-730)

`secantusd-mdb service install|uninstall|start|stop` through the Service
Control Manager, with the binary answering SCM start / stop through the
same graceful path `CTRL_BREAK` takes. **Done on `win-service`**; the
account question was settled by measurement and Joe (see "Done on
`win-service`").

### Phase 8 -- release and packaging (decisions for Joe)

- **PGO on MSVC** (R7 tail): instrumented MSVC build plus an `llvm-profdata`
  merge in `release-binaries.yml`. **Done on `win-wheel-pgo`.**
- **WiredTiger build cache on Windows** (RM-137). This is what would let
  Windows rejoin push CI for the full lane. **Decided (Joe, 2026-12-15;
  Decision 6): the lane stays weekly**, with the compile gate on PRs.
- **A Windows PyPI wheel** (`cp310-abi3-win_amd64`) so `MongoServer()` runs
  in-process on Windows. It needs Phase 1 (or a decision about `PgServer`)
  and adds a matrix cell to `publish-pypi.yml`. **Done on `win-wheel-pgo`.**
- RM-013 (the `detached_run` race): tooling, whenever convenient. **Closed
  on `win-wheel-pgo`.**

## Decisions (Joe, 2026-12-10)

1. **Phase 1: done in this session** (no PG session was working), on
   branch `rp-windows-locale`. A libc collation opens with
   `_create_locale` as `pg_locale.c` does, and a Windows store imports
   none, as PostgreSQL 15 imports none there. Ordering under one (only a
   store moved from Linux / macOS has any) is **refused with 0A000**
   (Joe, 2026-12-11): PostgreSQL compares with `_wcscoll_l` =
   `CompareStringEx(SORT_STRINGSORT)`, and no Windows sort key agrees with
   it. `_wcsxfrm_l` drops the flag, and `LCMapStringEx` under it still
   differs on 73 BMP characters. The comparator port stays open as
   RP-2116, with a Windows-only gap test measured on PostgreSQL 14 for
   Windows.
2. **A Windows PyPI wheel is wanted** (Phase 8): a `win_amd64` cell in
   `publish-pypi.yml`, carrying `secantusd-mdb.exe`, the in-process
   extension and, once it ships for Windows, `secantusd-pg.exe`.
3. **The Windows service runs per-user for now** (Phase 7), matching the
   launchd LaunchAgent and the systemd user unit. **Superseded 2026-12-14**
   (Joe): an SCM service like `mongod --install`, LocalSystem, needing an
   elevated prompt -- a standard user cannot register any SCM service (see
   "Done on `win-service`").
4. This box gets the MSVC Build Tools (VS 2022, C++ workload), so Windows
   is built and tested locally rather than by weekly dispatch (Phase 0.1).
   The PR compile gate (Phase 0.2) is built on `win-wheel-pgo` (Decision 5).
5. **The Windows compile gate runs on PRs** (Joe, 2026-12-15): on every PR
   that touches `crates/**`, the WiredTiger submodule, `cmake/**` or
   `rust_tasks.py`, and on the push to main that warms its caches. Its
   first, cold run took 20 min beside a ~35 min Tests run. (2026-12-16:
   the vendored compressors `vendor/snappy`, `vendor/zstandard` and
   `vendor/zlib`, which every build compiles, and `.cargo/config.toml`
   joined the paths; the compressors' trees joined the WiredTiger cache
   key.) What the gate does not catch, by design: it runs `cargo check`, so
   nothing links and no test runs. A link-time break (the C-runtime clash
   LNK4098, the `psapi.dll` the release's dependency check refused) still
   shows first in the weekly lane or a release dry run, and a crate test
   that fails on Windows shows nowhere (filed, see "Still open").
6. **The full Windows lane stays weekly** (Joe, 2026-12-15; RM-137). It took
   36 min on 2026-12-14, not the 55-66 min of 2026-11-11, but with the
   compile gate catching build breaks per PR, the weekly cron and dispatch
   cover the rest.

## Found while doing Phase 1 (2026-12-11)

- **A default local Windows build mixes C runtimes.** Without
  `RUSTFLAGS=-Ctarget-feature=+crt-static`, linking WiredTiger warns
  `LNK4098: defaultlib 'LIBCMT' conflicts`: two CRTs and two heaps in one
  process. CI and the release builds set the flag; a local `cargo build`
  does not. Put it in a `.cargo/config.toml`
  `[target.x86_64-pc-windows-msvc] rustflags` so every build is right by
  default (Phase 0). **Done on `win-crash-lock-retry`.**
- **Building on this box** also needs `python scripts/wt_sys_refresh.py`
  (stages WiredTiger for `secantus-wiredtiger-sys`), `cmake` + `ninja`
  (`uv tool install`), `LIBCLANG_PATH=C:/Users/joe/tools/llvm/bin`, and
  the MongoDB binary built from `crates/secantusdb` (package
  `secantus-mdb`). `tests/backlog/conftest.py`'s `RS_BINARY` had no `.exe`
  suffix; it has since (`server_process.executable`), so `SECANTUSDB_BIN`
  is no longer needed.
- **Test harnesses stop servers with `terminate()`**, which on Windows is
  `TerminateProcess`, a hard kill: every "clean" hand-off in a test is a
  crash there (`rust_mongo_server`). This is the F2 / F3 family; a graceful
  stop (`CTRL_BREAK_EVENT`, or the `shutdown` command) belongs in the
  harness. **Done** for every harness the Windows lane runs
  (`win-crash-lock-retry`, `win-portable-store`).
- **`secantusd-pg` replays the oplog when it opens a store `secantusd-mdb`
  shut down cleanly** (`recover_from_oplog ... applied 1`), where
  `secantusd-mdb` reopening the same store replays nothing. Not
  Windows-specific; unexplained. **Not a bug: the stop was a kill**
  (2026-12-16, main at `c422d03c8`, debug builds on this box). The
  harness's `terminate()` was then `TerminateProcess` on Windows (the
  bullet above), so the store had not been closed cleanly, and replaying
  the oplog's tail was crash recovery doing its job. Measured with three
  copies of a store `secantusd-mdb` really closed cleanly (the
  `CTRL_BREAK_EVENT` stop): mongod 8.2.11 logs `No oplog entries to apply
  for recovery. Start point is at the top of the oplog` (id 21549),
  `secantusd-mdb` replays nothing, and so does `secantusd-pg`. When
  `secantusd-mdb` is killed after 10 inserts and an index build,
  `secantusd-pg` replays them (`applied 18, already-present/skipped 1`).

## Done on `win-crash-lock-retry` (2026-12-11)

- **Phase 0, `crt-static`:** `.cargo/config.toml` sets it for
  `x86_64-pc-windows-msvc`, so the wheel's CMake build and the weekly lane
  link one CRT too. Checked: the fast-mode wheel built here has no
  `LNK4098`, and none of its `.pyd` / `.exe` imports a `vcruntime` /
  `api-ms-win-crt` DLL. A RUSTFLAGS in the environment replaces the config
  list (cargo's rule), so a Windows build that sets RUSTFLAGS must carry the
  flag itself. Today only the PGO branches of `CMakeLists.txt` do that, and
  Windows builds without PGO.
- **Phase 2:** `test_crash_recovery.py` retries the DBPathInUse text as
  well as `code: 16`. 4 passed here. Main's version also passed here, twice:
  this box does not lose the lock-release race at this load, so the fix
  rests on the CI traceback. The next weekly or dispatched run is the check.
- **Phase 3:** the three files run on Windows (6 passed, the PG half skipped
  for want of a `secantusd-pg.exe`), plus a 50-kill MongoDB loop here (see
  the PR). `tests/server_process.py` gives them a graceful stop and the
  bounded held-lock retry on restart. The harness-wide graceful stop (the
  "Test harnesses stop servers with `terminate()`" item above) was still open
  then for the other harnesses (`rust_mongo_server`, the smoke tests' own
  copies); done since, in the next bullet.
  The Windows step is `Crash durability of secantusd-mdb (Windows)` in
  `test.yml`'s storage-engine job.
- **Graceful stops in the backlog harness:** `rust_mongo_server`
  (`tests/backlog/conftest.py`) and `test_rm_storage_model.py` stop the
  server with `CTRL_BREAK_EVENT` on Windows. Their `signal.SIGKILL` (which
  Windows lacks) is now `Popen.kill()`. `tests/mongod_reference.py`'s
  reference mongod still stops with `terminate()`, so on Windows it is
  killed; it serves comparisons, not hand-offs, so that is left as is.
- **Orphaned servers on Windows (fixed):** the RM-804 watchdog is POSIX-only,
  on the theory that Windows children "die with the job", but nothing put
  them in one. The first, failing run of `test_rm_storage_model.py` left 8
  `secantusd-mdb.exe` and 8 `mongod.exe` running for most of an hour after
  their pytest workers exited. `tests/conftest.py` now puts every pytest
  process in a kill-on-close Job Object
  (`server_process.kill_children_with_this_process`), pinned by
  `tests/test_server_process_cleanup.py` with a control that shows a child
  otherwise survives.
- **Found, not fixed (Phase 7):** four `secantus-server` unit tests fail on
  Windows on main -- `service::tests::service_args_default_the_store_and_make_paths_absolute`,
  `the_plist_runs_the_copied_binary_with_mongods_limits`,
  `the_unit_quotes_what_systemd_would_split` and
  `install_replaces_and_uninstall_keeps_the_data` -- because the launchd /
  systemd paths are joined with `\` (`/Users/ada\.secantus\data`). No CI lane
  runs that crate's tests on Windows.
- **Found, fixed on `win-portable-store`:** `tests/test_crash_stall_watchdog.py::test_stall_fails_fast_with_stacks`
  failed on Windows (the stall report had no "worker thread stacks:"), with
  main's conftest as with this branch's. No Windows lane ran the file.
- **Phase 4, measured:** F4's compression row is stale. Since 2026-11-19
  every table is snappy (zstd for spill) on every platform, Windows
  included, and both are built there. Only lz4 / zlib are missing on
  Windows, and only stores from before the format change used them, which
  the format number refuses anyway. `tests/backlog/test_rm_storage_model.py`
  (hand-offs both ways with mongod 8.2.11, clean and killed) ran on this
  box against the wheel's binary: **41 failed, 29 passed** before the
  harness fixes, every failure a harness artifact (27 `signal.SIGKILL`; the
  rest "clean" stops that were kills: a lost un-journaled `w:1` write, and
  mongod's `validate` warning "actively in use"), then **70 passed**. It
  now runs on Windows in CI (`Store hand-off with mongod 8.2.11 (Windows)`,
  with mongod.exe 8.2.11 from MongoDB's archive, checksum-pinned and
  cached). Still open for Phase 4 then, done since on `win-portable-store`
  (see "Done on `win-portable-store`"): a store written on Linux opened on
  Windows and the reverse, and the wire-compression check.

## Done on `win-enotsup` (2026-12-14)

- **Phase 5, `ENOTSUP`:** a table type WiredTiger cannot make
  (`type = lsm`, `type=ls`) is refused with mongod's
  `129: Operation not supported - ` on Windows. Before, Windows sent
  Linux's 95 and Rust's Win32 reading of it, `OS Error 95
  (FormatMessageW() returned error 317)`. The text now comes from
  WiredTiger's own `wiredtiger_strerror` on every platform, as mongod's
  does: MSVC's `strerror(129)` alone says "not supported", and WiredTiger
  names `ENOTSUP` itself (`conn/api_strerror.c`). The `autoCompact` busy
  text (`EBUSY`, 16) had the same Win32 misreading and takes the same
  path. RM-796's regression test caught it the first time it ran on
  Windows and now runs in the Windows hand-off step.
- **Phase 5, the clocks:** nothing to change. mongod 8.2.11 on Windows
  writes no `cpuNanos` to the profiler or the slow-query log, and this
  server reads none off Linux (`opdebug.rs`). `coarse_ms`
  (`explain/stream.rs`) reads `Instant`, which is
  `QueryPerformanceCounter` on Windows; it feeds
  `executionTimeMillisEstimate`, an estimate on mongod too, and no probe
  tells the two apart.
- **Phase 4, compressors, measured:** mongod 8.2.11 on Windows makes
  snappy, zlib, zstd and none tables and refuses lz4; this server differs
  only on zlib, which it refused (`22: Invalid argument`). Filed as
  **RM-10013**, and closed on `win-zlib` (below).
- **The Windows lane's pytest steps had no per-test deadline:** the binary
  smoke, storage / Rust-server smoke and concurrency steps ran without
  `pytest-timeout` ("Unknown config option: timeout"), so a hung test would
  have run to the job's timeout unnamed. All three now carry it, on every
  OS in the matrix.
- **Found, fixed on `win-portable-store`:** `secantus-storage`'s integration tests
  `drop_chunk`, `rename_chunk` and `size_storer` did not compile on Windows
  (`std::os::unix`, `ExitStatus::signal`), so `cargo clippy
  --all-targets` / `cargo test` for that crate fail there. No lane builds
  them on Windows.

## Done on `win-zlib` (2026-12-14)

- **Phase 4, compressors (RM-10013):** WiredTiger's zlib extension is built
  in on every platform, Windows included, against mongod's own zlib 1.3.2
  (mongo r8.2.11 `src/third_party/zlib`, vendored as `vendor/zlib`; Joe's
  decision of 2026-12-14, the option that links mongod's copy everywhere
  rather than on Windows alone). All four builds take it: the cargo builds
  (`secantus-compressors`), the wheel (`CMakeLists.txt`'s
  `secantus_zlib`), `rust_tasks.py`'s WiredTiger and the crate packaging.
  `libz-sys` and the system zlib are gone. On this box, the debug binary
  and the fast-mode wheel's `secantusd-mdb.exe` each pass
  `test_rm_windows_zlib.py` (a zlib collection and index made as mongod
  makes them, and handed to mongod and back), the whole of
  `test_rm_index_config_string.py` and `test_rm_storage_model.py`. The
  pre-zlib binary fails all three zlib tests on their assertions. Both
  files run in the Windows hand-off step. lz4 stays off on Windows: mongod
  refuses it there too.
- **Found, filed: RM-10014** (closed on `win-mongod-flags`).
  mongod's `--wiredTigerCollectionBlockCompressor` was refused at start-up
  ("unknown argument"); the server's own `--block-compressor` took
  `lz4|zlib|none`, not mongod's `none|snappy|zlib|zstd`. Not
  Windows-specific.
- **Still open for Phase 4 then, done since on `win-portable-store`:** a
  store written on Linux opened on Windows and the reverse, and the wire
  compression check against Windows mongod.

## Done on `win-service` (2026-12-14)

- **Phase 7, the Windows service (RM-730).** Measured first, in a standard
  (non-elevated) session on this box: the SCM refuses every registration
  -- mongod 8.2.11's own `--install` logs `Error connecting to the Service
  Control Manager` / `Access is denied. (5)`, as does `sc.exe create` --
  and an SCM service under the user's own account needs their password.
  What a standard user can register is a Task Scheduler task with a logon
  trigger for themselves (`Register-ScheduledTask -AtLogOn -User`; the
  `schtasks /sc onlogon` form and an S4U task are refused), whose own End
  is `TerminateProcess`. Asked with those numbers, **Joe chose the SCM
  service, like `mongod --install`** over the per-user logon task.
- **Built:** `service install | uninstall | status` on Windows register,
  remove and report an SCM service `secantusd-mdb`, configured as mongod
  r8.2.11's `ntservice.cpp` configures its own (read from the source): own
  process, `SERVICE_AUTO_START`, `SERVICE_ERROR_NORMAL`, no account (so
  LocalSystem), no failure actions (mongod's are compiled out, as ours are
  absent on the other platforms), `PreshutdownTimeout` 600000 ms. The
  service runs `secantusd-mdb service run --home <home> [options]`, which
  points stdout / stderr at `~/.secantus/secantusd-mdb.log`, sets `HOME`
  and the working directory as the launchd / systemd services have them,
  and answers STOP and PRESHUTDOWN as mongod's handler does (STOP_PENDING,
  30 s wait hint renewed every 15 s, then the server's own close; RUNNING
  once it listens). Uninstall stops it and waits, as `mongod --remove`
  does, and keeps the data. Two departures from mongod, both deliberate:
  the binary is copied to `%ProgramFiles%\SecantusDB\bin` (a LocalSystem
  service running a file in the user's profile hands SYSTEM to anything
  the user runs), and no `ctrlc` handler is installed as a service (it
  answers every console event, LOGOFF of any user included; mongod removes
  its Ctrl handler too). Written on `windows-sys` directly, so the stored
  command line is exactly the one `--dry-run` prints.
- **Checked here** (not elevated): the dry run, `status` (not installed,
  exit 3), `service run` started by hand (refused, 1063), and `install`
  refused with mongod's message, creating nothing. The four
  `secantus-server` service unit tests that failed on Windows now pass (their
  expectations are built with the same path joins), with three new ones
  for the SCM layout, quoting and step order. **Checked on CI only:** the
  real cycle -- install, `sc.exe qc` and the registry agree with mongod's
  configuration, pymongo round-trip, uninstall through STOP leaving
  `mongod.lock` empty -- in `test_windows_service_serves_and_stops_cleanly`,
  which runs where `SECANTUS_TEST_WINDOWS_SERVICE=1` (the Windows lane's
  elevated runner).
- **Filed as RM-10021, closed on `win-mongod-flags`:** mongod's own
  service flags (`--install`, `--serviceName`, `--serviceUser` /
  `--servicePassword`, ...) were refused. PRESHUTDOWN at a real system
  shutdown is not exercised by any test.

## Done on `win-mongod-flags` (2026-12-15)

The two mongod options the plan's work found refused.

- **RM-10014, mongod's WiredTiger compression options.**
  `--wiredTigerCollectionBlockCompressor`, `--wiredTigerJournalCompressor`
  and `--wiredTigerIndexPrefixCompression` are taken as mongod 8.2.11 takes
  them, refused as it refuses them (exit 1 with its message for a bad
  compressor, exit 2 for a bad boolean), and reported by `getCmdLineOpts`
  under mongod's paths. `--block-compressor` takes snappy and zstd too,
  refuses lz4 on Windows (as WiredTiger there has none), and writes `none`
  into the creation string as mongod does. Checked against mongod in
  `tests/backlog/test_rm_collection_block_compressor.py` (12 cases).
- **RM-10021, mongod's Windows service flags.** `--install`, `--reinstall`,
  `--remove`, `--serviceName`, `--serviceDisplayName`,
  `--serviceDescription`, `--serviceUser` and `--servicePassword`, as
  mongod's `ntservice.cpp` (r8.2.11) implements them: the service runs this
  binary with the command line given, minus the service options, plus
  `--service`; it is not started; `--install` needs a log file (exit 2) and
  an absolute store (exit 1, checked first); a refusal from the Service
  Control Manager is exit 20. `--logpath` and `--logappend` came with them,
  since mongod's `--install` needs a log file: an existing log is renamed
  aside with the UTC time unless `--logappend` is given. Two choices are
  this server's: the default service name is `secantusd-mdb`, the one
  `service install` registers, rather than mongod's `MongoDB`, so a
  machine can hold both and `service status` sees either; and with no
  `--dbpath`, `--install` writes the absolute default store into the
  command line, as mongod's default (`\data\db`) is already absolute.
  Compared with mongod in a standard prompt in
  `tests/backlog/test_rm_windows_service_options.py` (5 cases);
  **the install cycle runs on CI only**, on the elevated runner, in
  `tests/test_rust_binary_smoke.py::test_mongods_install_flags_make_a_service`.

## Done on `win-portable-store` (2026-12-15)

- **Phase 4, a store between platforms.** `tests/test_store_portability.py`
  works in two halves, run on different machines. The first writes two
  stores with a manifest of what the server served. One is phase 0b's
  scenario (every collection and index kind, plus a change stream's resume
  token), closed cleanly. The other is a `--standalone` store with 200
  journaled writes, then killed. The second half opens each store written on
  another platform, on a copy. It uses this platform's `secantusd-mdb`, and
  mongod 8.2.11 where the runner has one (Linux and Windows; macOS has none
  in CI). Every document and index walk must read as the writer served it,
  `validate({full: true})` must be clean, the change stream must resume from
  the writer's token, and every acknowledged write must be there once.
  - In CI, `storage-engine` writes the stores on all three platforms in the
    runs that have all three (cron, dispatch) and uploads them with its
    wheel. The new `store-portability` job then opens the other two
    platforms' stores on each platform. `SECANTUS_PORTABLE_EXPECT` names the
    platforms that must have written stores, so a store that never arrived
    fails rather than going unchecked.
  - Checked locally: Windows wrote the stores, then read them back under a
    borrowed label, with both `secantusd-mdb` and mongod.exe 8.2.11. A local
    Linux check was not possible: the newest Linux release (beta.199,
    2026-11-20) refuses the scenario's hashed index, which RM-732 fixed since.
    The cross-platform proof is the dispatch run named in the PR.
- **Phase 4, wire compression, measured** (Windows 11 build 26300,
  2026-12-15). mongod 8.2.11 negotiates a first `hello`'s offer in the
  client's order:
  - `[snappy, zstd, zlib, noop]` gives `[snappy, zstd, zlib]`;
  - `[noop]` gives no `compression` field;
  - `[lz4, zlib]` gives `[zlib]`;
  - a zlib-compressed `ping` is answered zlib-compressed.

  `secantusd-mdb` answered the same on every offer.
  `tests/test_wire_compression_vs_mongod.py` holds the negotiation and a
  round trip under each of snappy, zstd and zlib to the mongod beside it, in
  the Windows hand-off step. It fails without pymongo's compressor extras,
  which shows the test is not vacuous.
- **Found and fixed: RM-10032, RM-10033, RM-10034.** The portability check
  validates every collection a store lists. It found that `validate`
  refused `local.oplog.rs` as NamespaceNotFound on every platform. Two
  neighbouring answers were also wrong: `{background: true}` on an
  unreplicated namespace, and `{metadata: true}`'s reply shape. All three
  now match mongod 8.2.11 (`tests/backlog/test_rm_validate_unreplicated.py`).
- **Fixed from "Found":**
  - **The stall report on Windows** now includes each worker's thread
    stacks. A named event replaces SIGUSR1. The controller finds its workers
    from their dump files, because behind a venv launcher a worker's parent
    is not the controller, and passes its own pid to them through
    `SECANTUS_STALL_CONTROLLER_PID`. A worker whose GIL a wedged C call holds
    does not answer on Windows, and the report shows its empty file.
  - **The `secantus-storage` kill tests** share a helper that uses
    `TerminateProcess` on Windows. `tuple_headers`'
    `a_killed_unlogged_store_recovers_its_headers`, which was `cfg(unix)`, now
    runs there too. All four files pass here. No CI lane builds that crate's
    tests on Windows.
  - **The `procstats` unit tests** were `cfg(unix)` though Windows has had
    the functions since RM-10004. They now run, and pass, on Windows, which
    also clears clippy's Windows-only unused import.
- **Graceful stops:** `test_rm_storage_model.py`'s `_secantus_open` (whether
  a store opens or is refused) stops its server with `CTRL_BREAK_EVENT`. That
  finishes the harnesses the Windows lane runs. The other `terminate()` calls
  are in files that run only on Linux and macOS, where `terminate()` is
  SIGTERM, a graceful stop.
- **For Phase 8 (the Windows wheel), found in the PyPI launcher**
  (`packaging/pypi/secantusdb/_server.py`):
  - `binary_path` looks for `bin/secantusd-mdb` with no `.exe`;
  - `stop()` calls `terminate()`, which on Windows kills the child-process
    server;
  - no release builds the `secantusdb-ext` archive for Windows.
- **Not mine to work:** that `secantusd-pg` replays the oplog when opening a
  store `secantusd-mdb` closed cleanly is PostgreSQL-server behaviour. It is
  left for a PG session (see "Found while doing Phase 1"). (2026-12-16: it
  was a killed store, not a clean one, and there is nothing to work; see
  there.)
- **The cross-platform proof** (dispatch 49477245319, PR #3767): Windows
  opened the Linux and macOS stores under `secantusd-mdb` and mongod 8.2.11
  (9 passed), and Linux opened the others under mongod 8.2.12 (9 passed).
  macOS opened them under `secantusd-mdb` (5 passed); its four mongod cases
  skip, because the runner has no mongod. The first dispatch failed all four
  mongod cases on Windows. The job wrote `/d/mongod-8.2.11` to `GITHUB_PATH`,
  an entry only Git Bash reads. Python's `shutil.which` skipped it and
  found the runner image's own mongod **7.0**, which refused every 8.2 store
  by its featureCompatibilityVersion. The job now writes `D:\mongod-8.2.11`
  and checks that the mongod the tests will find is 8.2. A refusal's
  assertion now carries mongod's own log lines, which is how this was read.
- **Fixed in passing:** RM-355's
  `test_the_first_retryable_write_of_a_session_reads_its_history[insert]`
  failed on the PR. mongod counted 25 interrupt checks, not 27: the journal
  flusher finished the majority wait before the write entered it. The test
  now holds the flusher until each write is parked in that wait, as its
  sibling test already did. It matches mongod's delete under `<db>.$cmd`,
  where mongod lists it.

## Done on `win-wheel-pgo` (2026-12-15)

- **Phase 8, PGO on MSVC.** `release-binaries.yml`'s Windows cell runs the
  same three stages as the other platforms:
  1. An instrumented build, with `+crt-static` kept beside
     `-Cprofile-generate`.
  2. `bench.pgo_workload` against it. The server stops through the
     `shutdown` command, so the profile is written on a clean exit.
  3. A merge with the toolchain's own `llvm-profdata.exe`, from
     `llvm-tools-preview`. The local LLVM 18 cannot read rustc 1.99's LLVM
     23 profiles.

  Measured on this box (15 interleaved rounds, medians, plain against PGO):

  | workload | plain ms | PGO ms | PGO / plain |
  | --- | --- | --- | --- |
  | insert_many (10k docs) | 95.4 | 84.7 | 0.89 |
  | find indexed eq (20 x 500 docs) | 43.3 | 42.3 | 0.98 |
  | find indexed range | 17.9 | 16.6 | 0.93 |
  | aggregate `$group` + `$sort` | 14.0 | 12.2 | 0.87 |
  | update_many (`$inc` on 5k docs) | 81.5 | 69.5 | 0.85 |
  | delete_many (5k docs by range) | 121.9 | 103.4 | 0.85 |

  On the runner the profile is 19.5 MB raw and 1.8 MB merged. Release dry
  run 49468477031 was green on all three platforms.
- **Found and fixed: the next release would have shipped no Windows
  binary.** The dependency check refused `psapi.dll`, which the binary has
  imported since `serverStatus.mem` (RM-10004) used `GetProcessMemoryInfo`.
  It is now allowed: it has been in System32 since NT 4, and since Windows 7
  it is a stub that forwards to kernel32. Dry run 49462589251 failed on it.
- **Phase 8, the Windows wheel.**
  - The release builds the in-process extension on Windows too, as
    `_secantus_server.pyd`. It is load-checked on 3.10 and 3.13, and its
    imports are checked, with `python3.dll` allowed for a `.pyd` alone.
  - `publish-pypi.yml` builds the `win_amd64` pair (`cp310-abi3` and the
    `py3-none` fallback) when the release has the Windows extension, then
    smokes it on a Windows runner before publishing.
  - The wheel carries `secantusd-mdb.exe` and no `secantusd-pg`, which no
    release builds for Windows yet. `PostgresServer()` raises a
    `FileNotFoundError` that names it.
  - A new `source_ref` input lets a dry run build a branch.
  - **The Windows half of `publish-pypi.yml` was run by hand on
    2026-12-15**, before any release reaches it: `build_wheels.py` built the
    `win_amd64` pair from release dry run 49468477031's archives (version
    `0.5.3b199`), and the `smoke win_amd64` job's two steps ran on Windows
    11 in fresh venvs outside the checkout. On CPython 3.12 the abi3 wheel
    served in-process and as a child process, stopped cleanly and reopened,
    held two in-process servers and the lock, and named the missing
    `secantusd-pg`. On free-threaded 3.13t the `py3-none` wheel refused the
    in-process server by name and served as a child process. The job itself
    first runs on Actions with the next `secantusdb-v*` release; nothing was
    published.
- **Fixed in the launcher for Windows** (`packaging/pypi/secantusdb/`):
  - `binary_path` finds `.exe`.
  - A child-process server is started in its own process group and stopped
    with `CTRL_BREAK_EVENT`, a graceful stop: `terminate()` had killed it,
    leaving `mongod.lock` behind. `tests/test_pypi_child_server.py` fails
    against the old launcher ("not a clean shutdown") and passes now.
  - The console scripts run the binary as a child, since Windows has no
    `execv` that keeps the process.
- **Phase 0.2, the compile gate** (`.github/workflows/windows-compile.yml`).
  - It runs `cargo check` over the WT-free workspace and the WT-linked
    crates the MongoDB server ships (`secantus-storage`, the adapter,
    `secantusdb`, all targets), and over `secantus-server-py` with default
    features. WiredTiger is built lean by `invoke rust-wt-build` and cached.
  - Cold on this box (6 jobs, under load): workspace 176 s,
    `secantus-storage` 145 s, adapter 149 s, `secantusdb` 292 s, extension
    128 s.
  - On CI, its first run (PR #3770, run 49486349851) took 20 min cold:
    WiredTiger 1m54s, then the five checks 3m58s, 2m39s, 2m07s, 6m08s and
    2m22s. The PR's Tests workflow takes about 35 min, so the gate, in
    parallel, adds no wall time, and the repository is public, so it costs
    no paid minutes. A push to main touching the same paths runs it too, to
    save the caches PRs restore: a PR cannot use another PR's. Its first
    main run (49497562777) took 13.5 min. A PR that restored those caches
    (#3775, run 49505944350: WiredTiger and cargo both restored) took 15
    min, most of it the check of what the change touched, which there
    was `secantus-server` and everything above it.
  - Run locally on main before #3767, it caught a real break: `secantus-storage`'s
    `drop_chunk.rs` used `std::os::unix::process::ExitStatusExt` (fixed by
    #3767's `self_kill` helper).
- **RM-137, measured.** The weekly Windows lane took 36 min on 2026-12-14
  (run 49227818105), not 55-66 min. The `storage-engine` job still builds
  the wheel with no WiredTiger build cache on any platform. Its cargo cache
  covers the Rust half, and the WiredTiger C build is about 100 s of it.
  Joe took it out of push CI on 2026-11-11, and decided on 2026-12-15 that
  it stays weekly (Decision 6).
- **RM-013 closed.** `test_stop_ends_a_running_command` and
  `test_job_log_tail_captures_child_output` never failed here:
  - 25 runs of both files under `-n 8`;
  - then both files repeated 20 times in each of two concurrent 16-worker
    runs: 1,280 passes, each of the two tests 40 times.

  The 2026-10-08 fix (writes by rename, a damaged exit file read as -1) is
  what changed since the race was seen. A recurrence would carry `status`'s
  stderr in its message.

## Still open (2026-12-16)

Everything this plan found and did not finish, and where it is recorded.
None of it is worked from here.

| item | what | where |
| --- | --- | --- |
| RM-137 | the WiredTiger build cost that keeps the full Windows lane weekly (Decision 6) | `backlog-rust-mongodb.md`, "CI build cost" |
| RP-2116 | ordering under a libc collation on Windows: no sort key matches `CompareStringEx(SORT_STRINGSORT)` (Decision 1) | `backlog-rust-postgres.md` |
| RM-10036 | `explain`'s memory figures differ from those of mongod for Windows | `backlog-rust-mongodb.md`, §7.075 |
| RM-10039 | `$bucketAuto` fills a bucket in another order than mongod for Windows | `backlog-rust-mongodb.md`, §7.075 |
| RM-10041 | no CI lane runs a Rust crate's own tests on Windows | `backlog-rust-mongodb.md`, "Windows coverage left open" |
| RM-10042 | the service's answer to PRESHUTDOWN is untested | `backlog-rust-mongodb.md`, "Windows coverage left open" |

Closed without an item: the `secantusd-pg` oplog replay from "Found while
doing Phase 1" was a killed store, not a clean one (measured 2026-12-16,
there).

And one check no test here can make before it happens: the first
`secantusdb-v*` release after 2026-12-15 is the first time `publish-pypi.yml`
builds and smokes the `win_amd64` wheels on Actions (it was run by hand,
from dry-run archives, on this box). Watch that run.
