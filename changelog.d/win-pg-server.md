### The PostgreSQL server on Windows: its catalogs, its TLS refusals and its test suite

`secantusd-pg` had never had its test suites run on Windows. CI's Windows lane
skips the PostgreSQL half for want of a binary. Running them on Windows 11
found five server faults and several harness gaps. All five server faults
show only in a Windows build. After the fixes, the CI server shard's suites pass on
Windows: 959 tests, 9 skipped by POSIX-only setups or a missing
`secantusd-mdb`. So do the oracle shard's: the 836-case differential suite
against PostgreSQL 14.24 for Windows, every corpus, and the built-in function
coverage.

#### Fixed

- **A Windows build's built-in catalog facts were empty.** A checkout under
  `core.autocrlf`, Git for Windows' default, ends every line of the text
  files the crates embed with `\r\n`. These include the PostgreSQL 15
  catalog dump, the descriptions and the text-search dictionaries.
  `system_catalogs::dumped` looks for each catalog's `\relation` line ending
  in `\n` and found none, so the server knew no operator, type or function.
  A catalog read by an equality (`pg_attribute WHERE attrelid = 2615`) was
  then costed and counted as a sequential scan where PostgreSQL counts an
  index scan. `.gitattributes` now checks out `crates/` (and
  `tests/data/english_stems.txt`, which `secantus-pgplan` embeds) with LF on
  every platform, as the repository stores them.
- **On Windows a refused TLS handshake lost its alert.** A client certificate
  the CA did not sign, or one that was revoked or expired, reached psycopg as
  `SSL SYSCALL error: Software caused connection abort`, not as
  `unknown ca` / `certificate revoked` / `certificate expired`. The server
  closed the socket while the client's own handshake was still unread. That
  resets the connection, and Windows discards the data the client has not
  read yet, alert included. The server now ends its sending side and reads
  what the client still sends, for up to two seconds, before closing
  (`secantus-pgwire`, `negotiate_tls`).
- **On Windows `ALTER SYSTEM` failed** with 58030 `could not write file
  ... Access is denied`. After renaming `postgresql.auto.conf` into place,
  the server opened the data directory as a file to sync it, and Windows
  refuses that. PostgreSQL's `fsync_fname_ext` ignores that very error on
  Windows, where NTFS journals the rename itself. So no directory is synced
  there now, as the storage crate's `sync_dir` already did not.
- **On Windows the file settings named their files in Windows' verbatim
  form**: `data_directory`, `config_file`, `hba_file` and `ident_file` read
  `\\?\C:\Users\...\postgresql.conf`. PostgreSQL for Windows reads
  `C:/Users/.../postgresql.conf` (`canonicalize_path`). Those settings,
  `pg_file_settings`' source file, `pg_config`'s `BINDIR` and the
  configuration-file errors now give that form.
- **On Windows `MOVE BACKWARD ALL` read every row back.** PostgreSQL rewinds
  instead, so a SCROLL cursor's `nextval` column is not computed again for
  the rows it moves back over. The parser writes `ALL` as C's `LONG_MAX`,
  which is 32 bits on Windows, and the executor took it for a count of
  2147483647. The planner now reads that value as `ALL`, as PostgreSQL for
  Windows does (there `FETCH 2147483647` is `FETCH ALL` too).

#### Changed (tooling and tests)

- `./inv rust-pgserver-build` and `rust-pgserver-test` link the WiredTiger
  `_build_wiredtiger` keeps current, as `rust-binary-build` does. Before,
  they took the first WiredTiger `_find_wt_build` found. On a box that ever
  built a wheel, that was its `build/cp312-*/wt-build`. On this one it was a
  September build without snappy, and every server refused to start.
- `tests/server_pipes.py`'s `crash_report` reports a crash on Windows too.
  A crash there is an NTSTATUS exit code, not a signal: a WiredTiger panic's
  `abort()` ends the process with `STATUS_STACK_BUFFER_OVERRUN`
  (`0xC0000409`). Before, a server that died in use on Windows was not
  reported at all. `test_a_wiredtiger_panic_names_its_cause` expects that
  name, and either path separator, on Windows.
- `tests/test_rust_pg_bpchar_key.py` stops its server cleanly on Windows
  (CTRL_BREAK, as the slice harness does). `terminate()` is TerminateProcess
  there, a crash that loses the unsynced commits its restart tests read back.
- `test_a_limit_over_a_join_with_a_joined_right_side_stops_early` reads a
  Windows server's resident memory from its working set, not with `ps`.
- Two backlog tests wrote a raw message on a psycopg connection's socket
  through `os.dup(conn.fileno())`, which Windows refuses: a socket there is
  not a C runtime descriptor. They borrow the socket instead
  (`tests/backlog/conftest.py`'s `borrowed_socket`).
- Two `tests/backlog/` scenarios assert `data_directory like '/%'`. On
  Windows they take PostgreSQL for Windows' answer, false, since its data
  directory starts with a drive. `test_a_store_s_pg_hba_conf_decides_logins`
  joins with `/`, as PostgreSQL does, not `os.path.join`.
- The corpus harness (`tools/probes/pg_differential.py`) and the built-in
  coverage test read their files as UTF-8. On Windows the default is the
  locale's code page, which garbled every non-ASCII statement.

Fixes, each pinned by a test in `tests/backlog/test_rp_windows_build.py`:
RP-2118 (`test_a_catalog_read_by_an_equality_is_an_index_scan`), RP-2119
(`test_a_refused_client_certificate_reaches_the_client_as_its_alert`),
RP-2120 (`test_alter_system_writes_its_file_and_a_reload_reads_it`),
RP-2121 (`test_the_server_names_its_files_as_postgresql_does`) and RP-2122
(`test_move_backward_all_rewinds_without_reading_a_row`).
This change touches `secantus-pgwire` and `secantus-pgplan`, which only the
PostgreSQL server links.
The `.gitattributes` rule covers every crate, the MongoDB server's included.
