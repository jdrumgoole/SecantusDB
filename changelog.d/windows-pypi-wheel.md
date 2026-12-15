### `pip install SecantusDB` on Windows

The release now builds the in-process extension for Windows too, and the
PyPI wheels follow: a `cp310-abi3-win_amd64` wheel with `MongoServer()`
running in process, and a `py3-none-win_amd64` fallback for free-threaded
CPython. The Windows wheels carry the MongoDB server only: no
`secantusd-pg` release has a Windows build yet, so there `PostgresServer`
says it has no `secantusd-pg` binary, and the wheel takes one the day a
release has it.

#### Added

- The Windows release binary is built with profile-guided optimisation, as
  the Linux and macOS ones are: an instrumented MSVC build runs the PGO
  workload and its profile is merged with the toolchain's own
  `llvm-profdata`. Measured locally, CRUD and aggregation run 2-15% faster
  than the plain build.
- `windows-compile.yml`: a Windows compile check (`cargo check`, no link)
  of the crates the MongoDB server and the in-process extension are built
  from. A POSIX-only API anywhere in them now fails the PR that adds it,
  rather than the weekly Windows run.
- `release-binaries.yml` builds `_secantus_server.pyd` on Windows (static
  CRT, as the binary), load-checks it on Python 3.10 and 3.13, checks its
  imports (only `python3.dll` beyond the OS DLLs the binary may import) and
  attaches it as `secantusdb-ext-<version>-x86_64-pc-windows-msvc.tar.gz`.
- `release-binaries.yml` dry runs can build a branch (`source_ref`), so a
  change to the release build can be tried before a tag exists for it.
- `publish-pypi.yml` builds the Windows wheels when the release has the
  Windows extension, and smoke-tests them on `windows-latest` in a job of
  its own (`smoke win_amd64`), skipped by name for a release without them.

#### Fixed

- The launcher's child-process `MongoServer(embedded=False).stop()` killed
  the server on Windows (`Popen.terminate()` is `TerminateProcess` there),
  so every stop left the store to crash recovery. It now sends Ctrl+Break to
  the child's own process group, which the server takes as a shutdown
  request (`tests/test_pypi_child_server.py`). The launcher also finds
  `secantusd-mdb.exe`, and the `secantusd-mdb` console script runs the
  server as a child on Windows rather than through `os.execv`, which there
  returns the console to the shell while the server still writes to it.
- The Windows release binary imports `psapi.dll` since `serverStatus`'s
  `mem` learned Windows (`GetProcessMemoryInfo`), and the release's
  dependency check refused it: the next release would have shipped no
  Windows binary. It is an OS DLL on every Windows, and is now allowed.
- `publish-pypi.yml`'s PyPI environment URL named an output the build job
  never set, so it linked to the project page with no version.
- RM-013 is closed: the `detached_run` / ops-board race seen only on
  Windows did not recur in 65 runs of each test there, 40 of them in two
  concurrent 16-worker runs, since its 2026-10-08 fix.
