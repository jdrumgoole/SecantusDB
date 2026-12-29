### `secantusd-pg` has a Windows release target

The Rust PostgreSQL server's release workflow builds
`x86_64-pc-windows-msvc` beside Linux x86_64 and macOS arm64. The next
`secantusd-pg-v*` release attaches
`secantusd-pg-<version>-x86_64-pc-windows-msvc.tar.gz` and a `.zip`, each with
its `.sha256`, and the `win_amd64` PyPI wheel built after it carries
`secantusd-pg.exe`, so `PostgresServer()` starts there. A wheel that bundles
0.1.0-beta.21 or older still has no PostgreSQL server on Windows and says so
by name.

The Windows binary links the C runtime statically, as WiredTiger's MSVC build
does, and needs no Visual C++ redistributable. It is built as the other two
are: link-time optimisation and a profile collected from the binary on the
build machine.

#### Added

- `release-pg-binaries.yml`: the `x86_64-pc-windows-msvc` target, and
  `dry_run` / `source_ref` dispatch inputs, as `release-binaries.yml` has:
  a dry run builds, smokes and keeps the archives on the run and attaches
  nothing to a Release.
- `scripts/build_pg_release.sh` builds on Windows: `+crt-static` on every
  stage, and `scripts/pgo_run_pg_windows.py` for the profiling run, which
  stops the instrumented server with CTRL_BREAK. `kill` from Git Bash is
  `TerminateProcess`, which closes nothing and writes no profile.
- `psycopg-windows.yml` runs `tests/test_rust_pg_binary_smoke.py` and the
  PostgreSQL half of `tests/test_rust_crash_kill_loop.py` weekly. That half
  skipped on Windows until now, for want of a `secantusd-pg.exe` in the lane
  that listed it.

#### Changed

- `scripts/*.sh` check out with LF on every platform (`.gitattributes`): the
  release job runs one with Git Bash on a runner whose checkout is CRLF.
