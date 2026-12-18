"""Every transaction ends once in the cumulative statistics.

PostgreSQL's `AtEOXact_PgStat` runs as each transaction commits or aborts: it
counts the commit or rollback, keeps the rows it wrote, and drops what its
reads of the statistics saw. Here only a COMMIT / ROLLBACK and the end of a
message cycle did that, and the cycle's end did it only for a statement that
found no transaction open. So the transaction a simple query of several
statements, a `DO`, a `CALL`, or any statement in a database with a function
runs in never ended at all (RP-1318, RP-1515); one that a COMMIT had ended was
ended again (RP-1516); and a COPY FROM STDIN's ended before its data came
(RP-1517). Every end now goes through `stat_xact_end`.

Each expected value is PostgreSQL 15.20's (2026-11-30, a private cluster with
autovacuum off), without a function and with one.
"""

from __future__ import annotations

import contextlib
import struct
import time
from collections.abc import Callable
from typing import Any

import psycopg
import pytest

from tests.backlog.conftest import borrowed_socket

Run = Callable[[psycopg.Connection], object]

INS1 = "insert into rp_xs values (1)"
INS2 = "insert into rp_xs values (2)"


def simple(*queries: str) -> Run:
    def run(conn: psycopg.Connection) -> None:
        for q in queries:
            with contextlib.suppress(psycopg.Error):
                conn.execute(q)

    return run


def extended(query: str) -> Run:
    def run(conn: psycopg.Connection) -> None:
        with contextlib.suppress(psycopg.Error):
            conn.execute(query, [1])

    return run


def pipeline(*queries: str) -> Run:
    def run(conn: psycopg.Connection) -> None:
        with contextlib.suppress(psycopg.Error), conn.pipeline():
            for q in queries:
                conn.execute(q)

    return run


def copy_in(data: bytes) -> Run:
    def run(conn: psycopg.Connection) -> None:
        with (
            contextlib.suppress(psycopg.Error),
            conn.cursor() as cur,
            cur.copy("copy rp_xs from stdin") as copy,
        ):
            copy.write(data)

    return run


def fastpath(oid: int, arg: int) -> Run:
    """A FunctionCall message of one int4 argument (`PQfn`, which psycopg has
    no call for), on the connection's own socket."""

    def run(conn: psycopg.Connection) -> None:
        body = struct.pack("!IHHHiiH", oid, 1, 1, 1, 4, arg, 1)
        with borrowed_socket(conn) as sock:
            sock.settimeout(10)
            sock.sendall(b"F" + struct.pack("!I", len(body) + 4) + body)
            got = b""
            while not got.endswith(b"Z\x00\x00\x00\x05I"):
                chunk = sock.recv(4096)
                assert chunk, "the server closed the connection"
                got += chunk
            sock.setblocking(False)

    return run


def counts(server: Any, watch: psycopg.Connection, run: Run) -> tuple[int, ...]:
    """The commits and rollbacks a session in `rp_xs_db` counts, and the
    rows inserted, live and dead, once `run` is all it did. The session has
    ended by then, which flushes every count it held, and `watch` is in
    another database, so reading them counts nothing in this one."""

    def xacts() -> tuple[int, int]:
        deadline = time.monotonic() + 10
        while True:
            row = watch.execute(
                "select count(*) from pg_stat_activity where datname = 'rp_xs_db'"
            ).fetchone()
            if row == (0,):
                break
            assert time.monotonic() < deadline, "a session is still connected"
            time.sleep(0.01)
        row = watch.execute(
            "select pg_stat_get_db_xact_commit(oid), pg_stat_get_db_xact_rollback(oid)"
            " from pg_database where datname = 'rp_xs_db'"
        ).fetchone()
        assert row is not None
        return row[0], row[1]

    def session(what: Run) -> tuple[int, int]:
        before = xacts()
        conn = server.connect(dbname="rp_xs_db")
        try:
            what(conn)
        finally:
            conn.close()
        after = xacts()
        return after[0] - before[0], after[1] - before[1]

    with contextlib.closing(server.connect(dbname="rp_xs_db")) as conn:
        conn.execute("drop table if exists rp_xs")
        conn.execute("create table rp_xs (a int primary key)")
    nothing = session(lambda _: None)
    got = session(run)
    with contextlib.closing(server.connect(dbname="rp_xs_db")) as conn:
        rows = conn.execute(
            "select pg_stat_get_tuples_inserted(c), pg_stat_get_live_tuples(c),"
            " pg_stat_get_dead_tuples(c) from (select 'rp_xs'::regclass::oid) t(c)"
        ).fetchone()
    assert rows is not None
    return (got[0] - nothing[0], got[1] - nothing[1], *rows)


def check(server: Any, run: Run, want: tuple[int, ...]) -> None:
    with server.connect() as watch:
        watch.execute("set stats_fetch_consistency = none")
        watch.execute("drop database if exists rp_xs_db")
        watch.execute("create database rp_xs_db")
        plain = counts(server, watch, run)
        with contextlib.closing(server.connect(dbname="rp_xs_db")) as conn:
            conn.execute("create function rp_xs_f() returns int language sql as 'select 1'")
        with_function = counts(server, watch, run)
        watch.execute("drop database rp_xs_db")
    assert (plain, with_function) == (want, want)


@pytest.mark.backlog_fixed("RP-1515")
@pytest.mark.parametrize(
    ("run", "want"),
    [
        pytest.param(simple(INS1), (1, 0, 1, 1, 0), id="one insert"),
        pytest.param(simple(f"{INS1}; {INS2}"), (1, 0, 2, 2, 0), id="two inserts"),
        pytest.param(simple(f"{INS1}; select 1/0"), (0, 1, 1, 0, 1), id="a failed batch"),
        pytest.param(simple(f"{INS1}; commit; {INS2}"), (2, 0, 2, 2, 0), id="a commit inside"),
        pytest.param(simple(f"{INS1}; rollback; {INS2}"), (1, 1, 2, 1, 1), id="a rollback inside"),
        pytest.param(
            simple(f"begin; {INS1}; commit; select 1/0"), (1, 1, 1, 1, 0), id="failed after a block"
        ),
        pytest.param(simple(f"do $$ begin {INS1}; end $$"), (1, 0, 1, 1, 0), id="do"),
        pytest.param(
            simple(f"do $$ begin {INS1}; raise 'x'; end $$"), (0, 1, 1, 0, 1), id="do raises"
        ),
        pytest.param(
            simple(f"do $$ begin {INS1}; commit; {INS2}; rollback; end $$"),
            (2, 1, 2, 1, 1),
            id="do commits and rolls back",
        ),
    ],
)
def test_a_batchs_transaction_is_counted(rust_pg: Any, run: Run, want: tuple[int, ...]) -> None:
    """Fixed: none of these counted its implicit transaction or its rows."""
    check(rust_pg, run, want)


@pytest.mark.backlog_fixed("RP-1516")
@pytest.mark.parametrize(
    ("run", "want"),
    [
        pytest.param(simple("commit"), (1, 0, 0, 0, 0), id="commit alone"),
        pytest.param(simple("rollback"), (0, 1, 0, 0, 0), id="rollback alone"),
        pytest.param(pipeline("begin", INS1, "commit"), (1, 0, 1, 1, 0), id="pipelined commit"),
        pytest.param(pipeline("begin", INS1, "rollback"), (0, 1, 1, 0, 1), id="pipelined rollback"),
        pytest.param(pipeline(INS1, "select 1/0"), (0, 1, 1, 0, 1), id="failed pipeline"),
        pytest.param(simple(""), (1, 0, 0, 0, 0), id="empty query"),
        pytest.param(simple("select 1; selec 2"), (0, 1, 0, 0, 0), id="syntax error in a batch"),
        pytest.param(extended("selec %s"), (0, 1, 0, 0, 0), id="error at Parse"),
        pytest.param(fastpath(957, -1), (1, 0, 0, 0, 0), id="fastpath lo_creat"),
        pytest.param(fastpath(1, 0), (0, 1, 0, 0, 0), id="fastpath error"),
        pytest.param(
            lambda conn: conn.pgconn.prepare(b"", b"select 1"), (1, 0, 0, 0, 0), id="Parse"
        ),
    ],
)
def test_a_transaction_is_counted_once(rust_pg: Any, run: Run, want: tuple[int, ...]) -> None:
    """Fixed: one a COMMIT or ROLLBACK ended was counted again at the end of
    its message cycle, a group that failed at Describe counted as a commit,
    and one with no statement run in it not at all."""
    check(rust_pg, run, want)


@pytest.mark.backlog_fixed("RP-1517")
@pytest.mark.parametrize(
    ("data", "want"),
    [
        pytest.param(b"1\n2\n", (1, 0, 2, 2, 0), id="loaded"),
        pytest.param(b"1\nx\n", (0, 1, 0, 0, 0), id="refused"),
    ],
)
def test_a_copys_rows_are_counted(rust_pg: Any, data: bytes, want: tuple[int, ...]) -> None:
    """Fixed: the statistics' transaction ended before the rows came."""
    check(rust_pg, copy_in(data), want)
