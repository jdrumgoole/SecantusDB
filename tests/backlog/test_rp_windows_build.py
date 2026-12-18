"""What a Windows build of `secantusd-pg` answered differently, found
running its suites on Windows 11 for the first time (2026-12-18).

Each answer is PostgreSQL's on the platform it runs on, so these run
everywhere; on Linux and macOS they guard against the same mistakes.

- RP-2118: a Windows checkout under `core.autocrlf` gave every embedded
  text file `\\r\\n` line ends, and the built-in catalog facts, split on
  `\\n`, were empty, so a catalog read by an equality was costed as a
  sequential scan (`.gitattributes` now checks the crates out with LF).
- RP-2119: a handshake the server refused reset the connection over the
  client's unread handshake, and Windows discarded the alert with it.
- RP-2120: `ALTER SYSTEM` failed with 58030: after renaming its
  file into place it opened the data directory to sync it, and Windows
  will not open a directory as a file.
- RP-2121: `data_directory`, `config_file`, `hba_file` and
  `ident_file` read `\\\\?\\C:\\...` with backslashes, where PostgreSQL for
  Windows reads `C:/...`.
- RP-2123: libpg_query frees a thread's memory contexts at thread
  exit through a pthread destructor, which a Windows build has not got, so
  every connection that ran a statement left about 23 KB behind.
- RP-2122: `MOVE BACKWARD ALL` stepped back over every row,
  evaluating each, where PostgreSQL rewinds: the parser's `ALL` is C's
  `LONG_MAX`, 32 bits on Windows, and was not taken for `ALL`.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path
from typing import Any

import psycopg
import pytest

#: PostgreSQL 15.19's count of a read of one relation's attributes by
#: `attrelid`: one index scan of `pg_attribute`, no sequential scan
#: (`tests/test_rust_pgserver_slice.py`, RP-909).
SCANS = (
    "SELECT seq_scan, idx_scan FROM pg_catalog.pg_stat_xact_sys_tables "
    "WHERE relname = 'pg_attribute'"
)
READ = "SELECT attname FROM pg_catalog.pg_attribute WHERE attrelid = 2615"


@pytest.mark.backlog_fixed("RP-2118")
def test_a_catalog_read_by_an_equality_is_an_index_scan(rust_pg: Any) -> None:
    with rust_pg.connect() as conn:
        conn.autocommit = False
        conn.execute(READ).fetchall()
        before = conn.execute(SCANS).fetchone()
        conn.execute(READ).fetchall()
        after = conn.execute(SCANS).fetchone()
        conn.rollback()
    assert (after[0] - before[0], after[1] - before[1]) == (0, 1)


@pytest.mark.backlog_fixed("RP-2119")
def test_a_refused_client_certificate_reaches_the_client_as_its_alert(
    tmp_path: Path,
) -> None:
    """PostgreSQL 15.19 refuses a client certificate its CA did not sign in
    the handshake, and libpq reports the alert: `tlsv1 alert unknown ca`
    (`tests/test_rust_pgserver_slice.py::test_client_certificates`). On
    Windows the client saw `SSL SYSCALL error: Software caused connection
    abort` instead."""
    from tests.test_rust_pgserver_slice import _Certificates, _Server, _tls_connect

    certs = _Certificates(tmp_path)
    home = tmp_path / "pgstore"
    home.mkdir()
    with _Server(home, args=(*certs.ca_args, "--tls-client-cert", "verify-ca")) as server:
        for _ in range(5):
            try:
                with _tls_connect(
                    server, sslmode="require", **certs.client("alice", stranger=True)
                ):
                    answer = "connected"
            except psycopg.OperationalError as exc:
                answer = str(exc)
            assert "unknown ca" in answer, answer


@pytest.mark.backlog_fixed("RP-2120")
def test_alter_system_writes_its_file_and_a_reload_reads_it(rust_pg: Any) -> None:
    """PostgreSQL 15.19 writes `postgresql.auto.conf` on every platform, and
    a reload brings the value into a new session."""
    with rust_pg.connect() as conn:
        conn.execute("alter system set work_mem = '5MB'")
        try:
            conn.execute("select pg_reload_conf()")
            with rust_pg.connect() as fresh:
                after = fresh.execute("show work_mem").fetchone()
        finally:
            conn.execute("alter system reset work_mem")
            conn.execute("select pg_reload_conf()")
    assert after == ("5MB",)


@pytest.mark.backlog_fixed("RP-2121")
def test_the_server_names_its_files_as_postgresql_does(rust_pg: Any) -> None:
    """`canonicalize_path`: `/` between the parts on every platform, and on
    Windows a drive first (`C:/Users/joe/tools/pg14/data` on PostgreSQL
    14.24 for Windows, 2026-12-18), never a `\\\\?\\` verbatim path."""
    with rust_pg.connect() as conn:
        data, config, hba, ident = (
            conn.execute(f"select current_setting('{n}')").fetchone()[0]
            for n in ("data_directory", "config_file", "hba_file", "ident_file")
        )
    start = r"[A-Za-z]:/" if sys.platform == "win32" else "/"
    assert re.match(start, data) and "\\" not in data, data
    assert (config, hba, ident) == (
        data + "/postgresql.conf",
        data + "/pg_hba.conf",
        data + "/pg_ident.conf",
    )


@pytest.mark.backlog_fixed("RP-2122")
def test_move_backward_all_rewinds_without_reading_a_row(rust_pg: Any) -> None:
    """PostgreSQL 15.19 turns `MOVE BACKWARD ALL` into a rewind
    (`DoPortalRunFetch`), so a SCROLL cursor's volatile column is not
    computed for the rows it moves back over."""
    with rust_pg.connect() as conn:
        conn.execute("create temp sequence rp_fetch_all_s")
        conn.execute("begin")
        conn.execute(
            "declare c scroll cursor for select nextval('rp_fetch_all_s'), g "
            "from generate_series(1, 4) g"
        )
        conn.execute("fetch 3 from c")
        moved = conn.execute("move backward all in c").statusmessage
        drawn = conn.execute("select currval('rp_fetch_all_s')").fetchone()
        first = conn.execute("fetch 1 from c").fetchall()
        conn.execute("rollback")
    # `DoPortalRunFetch` counts `portalPos` less the row it is on: MOVE 2.
    assert (moved, drawn, first) == ("MOVE 2", (3,), [(4, 1)])


def _memory_kb(pid: int) -> int:
    """The server's memory: private bytes on Windows, RSS elsewhere."""
    if sys.platform == "win32":
        from tests.test_rust_pgserver_slice import _private_kb

        return _private_kb(pid)
    import subprocess

    return int(
        subprocess.run(
            ["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True, check=True
        ).stdout.strip()
    )


@pytest.mark.backlog_fixed("RP-2123")
def test_a_finished_session_leaves_no_memory_behind(rust_pg: Any) -> None:
    """A PostgreSQL backend's memory goes with its process. Here a session
    is a thread, and on Windows libpg_query kept each parsing thread's
    memory contexts, about 23 KB, after it ended: 1,500 sessions of one
    `select 1` grew the server by 34 MB (2026-12-18)."""

    def sessions(n: int) -> None:
        for _ in range(n):
            with rust_pg.connect() as conn:
                conn.pgconn.exec_(b"select 1")

    sessions(300)
    before = _memory_kb(rust_pg.proc.pid)
    sessions(1500)
    grown = _memory_kb(rust_pg.proc.pid) - before
    assert grown < 10 * 1024, f"the server grew {grown} KB over 1,500 finished sessions"
