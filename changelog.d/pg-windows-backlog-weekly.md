### The PostgreSQL backlog's tests run weekly on Windows

The regression tests the Rust PostgreSQL server's fixed backlog items became,
and the open items' gap tests, ran in CI on Linux only. They now also run
every week on Windows, against the `secantusd-pg.exe` built there and
PostgreSQL 15.20's own Windows build as the reference. Where PostgreSQL
answers from the C library (the sign of a byte comparison, the order of a
libc collation), the Windows build is what the Windows server is held to.

#### Added

- `psycopg-windows.yml`: the `backlog_fixed` tests of `tests/backlog/`, then
  `tools/backlog.py verify` for the open PostgreSQL items, after the psycopg
  gauge and the slice suites.
- `.github/actions/pg15-windows`: PostgreSQL 15.20's Windows binaries,
  checksum-pinned and cached, in `D:/pg15`.

#### Changed

- `psycopg-windows.yml` builds its storage wheel as `test.yml`'s Windows cell
  and the release workflows do, with no PGO or LTO. That wheel supplies
  WiredTiger, the `secantus` package and `secantusd-mdb` to the steps after
  it, and its full build was 80 of the job's 105 minutes.
