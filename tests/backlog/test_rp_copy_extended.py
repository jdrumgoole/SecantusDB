"""COPY through the extended protocol, and CopyFail's context (found while
closing RP-268, 2026-12-25).

psycopg sends COPY as a simple Query, so its suite never asked. libpq's
`PQsendQueryParams` and rust-postgres send Parse / Bind / Execute / Sync,
then the data, CopyDone and a second Sync. After CopyDone "the backend
reverts to the command-processing mode it was in before the COPY started"
(protocol-flow, COPY Operations), and the Sync is answered ReadyForQuery.
This server stayed in copy-in mode, where a Sync is ignored, so the
connection's next statement waited for ever.

PostgreSQL's CopyFail error also carries `CONTEXT: COPY <table>, line <n>`,
the line being read when the failure arrived; this server's had none.

Every answer here was measured on PostgreSQL 15.20, both protocols.
"""

from __future__ import annotations

import contextlib
import threading
from typing import Any

import pytest
from psycopg import pq


def _results(pgconn: Any, seconds: float = 20.0) -> list[tuple[str, bytes | None, bytes | None]]:
    """The results of the command sent, up to a COPY's start: `(status,
    SQLSTATE, CONTEXT)` each. A server that never answers fails the test
    instead of hanging it: the wait is cancelled by closing the socket."""
    import socket

    def give_up() -> None:
        with contextlib.suppress(OSError):
            socket.socket(fileno=socket.dup(pgconn.socket)).shutdown(socket.SHUT_RDWR)

    timer = threading.Timer(seconds, give_up)
    timer.start()
    try:
        out = []
        while (r := pgconn.get_result()) is not None:
            out.append(
                (
                    pq.ExecStatus(r.status).name,
                    r.error_field(pq.DiagnosticField.SQLSTATE),
                    r.error_field(pq.DiagnosticField.CONTEXT),
                )
            )
            if r.status in (pq.ExecStatus.COPY_IN, pq.ExecStatus.COPY_OUT):
                break
        return out
    finally:
        timer.cancel()


def _send(pgconn: Any, protocol: str, sql: bytes) -> None:
    if protocol == "simple":
        pgconn.send_query(sql)
    else:
        pgconn.send_query_params(sql, [])


@pytest.mark.backlog_fixed("RP-268")
@pytest.mark.parametrize("block", [False, True], ids=["autocommit", "in a block"])
def test_an_extended_protocol_copy_in_is_answered_at_its_sync(rust_pg: Any, block: bool) -> None:
    """15.20: CommandComplete and ReadyForQuery after the COPY's data, a
    COPY TO STDOUT and a SELECT on the same connection after it, and the
    rows committed with the block."""
    with rust_pg.connect() as setup, rust_pg.connect() as conn:
        setup.execute("drop table if exists rp268_x")
        setup.execute("create table rp268_x (id int primary key, v text)")
        pgconn = conn.pgconn
        if block:
            conn.execute("begin")
        pgconn.send_query_params(b"COPY rp268_x FROM STDIN", [])
        assert _results(pgconn) == [("COPY_IN", None, None)]
        pgconn.put_copy_data(b"1\ta\n2\tb\n")
        pgconn.put_copy_end()
        assert _results(pgconn) == [("COMMAND_OK", None, None)]
        expected = pq.TransactionStatus.INTRANS if block else pq.TransactionStatus.IDLE
        assert pgconn.transaction_status == expected

        pgconn.send_query_params(b"COPY rp268_x TO STDOUT", [])
        assert _results(pgconn) == [("COPY_OUT", None, None)]
        rows = []
        while True:
            n, data = pgconn.get_copy_data(0)
            if n < 0:
                break
            rows.append(bytes(data))
        assert rows == [b"1\ta\n", b"2\tb\n"]
        assert _results(pgconn) == [("COMMAND_OK", None, None)]

        assert conn.execute("select count(*) from rp268_x").fetchall() == [(2,)]
        # Another session sees the rows once the block commits.
        seen = setup.execute("select count(*) from rp268_x").fetchall()
        assert seen == ([(0,)] if block else [(2,)])
        if block:
            conn.execute("commit")
            assert setup.execute("select count(*) from rp268_x").fetchall() == [(2,)]
        setup.execute("drop table rp268_x")


@pytest.mark.backlog_fixed("RP-268")
@pytest.mark.parametrize("block", [False, True], ids=["autocommit", "in a block"])
def test_an_extended_protocol_copy_in_that_fails_is_answered_too(rust_pg: Any, block: bool) -> None:
    """15.20: the bad row's 22P02 with its line and column, nothing loaded,
    and the connection idle (or its block failed) at the Sync."""
    with rust_pg.connect() as setup, rust_pg.connect() as conn:
        setup.execute("drop table if exists rp268_bad")
        setup.execute("create table rp268_bad (id int primary key, v text)")
        pgconn = conn.pgconn
        if block:
            conn.execute("begin")
        pgconn.send_query_params(b"COPY rp268_bad FROM STDIN", [])
        assert _results(pgconn) == [("COPY_IN", None, None)]
        pgconn.put_copy_data(b"1\ta\nx\tb\n")
        pgconn.put_copy_end()
        assert _results(pgconn) == [
            ("FATAL_ERROR", b"22P02", b'COPY rp268_bad, line 2, column id: "x"')
        ]
        expected = pq.TransactionStatus.INERROR if block else pq.TransactionStatus.IDLE
        assert pgconn.transaction_status == expected
        if block:
            conn.execute("rollback")
        assert conn.execute("select count(*) from rp268_bad").fetchall() == [(0,)]
        setup.execute("drop table rp268_bad")


# What the client sent before its CopyFail, and the line PostgreSQL 15.20
# names: the one after the last whole line it read.
COPY_FAIL = [
    ("nothing", [], 1),
    ("one line", [b"1\ta\n"], 2),
    ("a line and a half", [b"1\ta\n2"], 2),
    ("half a line", [b"1\ta"], 1),
    ("two lines", [b"1\ta\n2\tb\n"], 3),
    ("lines split across messages", [b"1\t", b"a\n2\tb\n3"], 3),
    ("the end marker", [b"1\ta\n\\.\n"], 2),
]


@pytest.mark.backlog_fixed("RP-268")
@pytest.mark.parametrize("protocol", ["simple", "extended"])
@pytest.mark.parametrize(
    ("chunks", "line"), [c[1:] for c in COPY_FAIL], ids=[c[0] for c in COPY_FAIL]
)
def test_a_copy_fail_names_the_line_being_read(
    rust_pg: Any, protocol: str, chunks: list[bytes], line: int
) -> None:
    with rust_pg.connect() as conn:
        conn.execute("drop table if exists rp268_fail")
        conn.execute("create table rp268_fail (id int primary key, v text)")
        pgconn = conn.pgconn
        _send(pgconn, protocol, b"COPY rp268_fail FROM STDIN")
        assert _results(pgconn) == [("COPY_IN", None, None)]
        for chunk in chunks:
            pgconn.put_copy_data(chunk)
        pgconn.put_copy_end(b"stop")
        result = pgconn.get_result()
        assert result is not None
        got = (
            result.error_field(pq.DiagnosticField.SQLSTATE),
            result.error_field(pq.DiagnosticField.MESSAGE_PRIMARY),
            result.error_field(pq.DiagnosticField.CONTEXT),
        )
        assert _results(pgconn) == []
        assert got == (
            b"57014",
            b"COPY from stdin failed: stop",
            b"COPY rp268_fail, line %d" % line,
        )
        assert conn.execute("select count(*) from rp268_fail").fetchall() == [(0,)]
        conn.execute("drop table rp268_fail")
