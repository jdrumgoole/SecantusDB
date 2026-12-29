"""One statement of the Rust PG server reads every table at one moment.

PostgreSQL takes one snapshot per statement (READ COMMITTED) or per
transaction (REPEATABLE READ), and each table the statement names is read
with it, whatever other sessions commit meanwhile. This server read a
statement's tables one after another outside a transaction, and ran a
sub-select while planning at an earlier moment than the statement around it,
so `NOT EXISTS`, `NOT IN` and the views over them returned rows that were
never without a match.

A writer commits a parent and its child together, and moves an amount
between two tables in one transaction, while a reader asks for what no
snapshot holds.
"""

from __future__ import annotations

import threading
import time
from collections.abc import Callable, Iterator
from pathlib import Path

import pytest

from tests.test_rust_pgserver_slice import BINARY, _Server

pytestmark = pytest.mark.skipif(not BINARY.exists(), reason="secantusd-pg not built")

_ORPHANS = "SELECT count(*) FROM p WHERE NOT EXISTS (SELECT 1 FROM c WHERE c.p = p.id)"

#: Each statement answers 0 in every snapshot.
STATEMENTS = {
    "not exists": _ORPHANS,
    "not in": "SELECT count(*) FROM p WHERE id NOT IN (SELECT p FROM c)",
    "left join": "SELECT count(*) FROM p LEFT JOIN c ON c.p = p.id WHERE c.id IS NULL",
    "view": "SELECT count(*) FROM orphans",
    "two sub-selects": "SELECT (SELECT sum(v) FROM a) + (SELECT sum(v) FROM b) - 20000",
    "union": "SELECT sum(v) - 20000 FROM (SELECT v FROM a UNION ALL SELECT v FROM b) x",
    "partitions": "SELECT sum(v) - 20000 FROM parted",
}


@pytest.fixture
def busy(tmp_path: Path) -> Iterator[tuple[_Server, Callable[[], int]]]:
    """A server a writer commits to throughout, and how often it has."""
    stop = threading.Event()
    failed: list[Exception] = []
    moves = [0]
    with _Server(tmp_path) as server:
        with server.connect() as conn:
            for statement in (
                "CREATE TABLE a (id int PRIMARY KEY, v int)",
                "CREATE TABLE b (id int PRIMARY KEY, v int)",
                "INSERT INTO a SELECT i, 100 FROM generate_series(1, 100) i",
                "INSERT INTO b SELECT i, 100 FROM generate_series(1, 100) i",
                "CREATE TABLE p (id int PRIMARY KEY)",
                "CREATE TABLE c (id int PRIMARY KEY, p int)",
                "CREATE VIEW orphans AS SELECT p.id FROM p"
                " WHERE NOT EXISTS (SELECT 1 FROM c WHERE c.p = p.id)",
                "CREATE TABLE parted (id int, v int, k int) PARTITION BY LIST (k)",
                "CREATE TABLE parted1 PARTITION OF parted FOR VALUES IN (1)",
                "CREATE TABLE parted2 PARTITION OF parted FOR VALUES IN (2)",
                "INSERT INTO parted SELECT i, 100, 1 + i % 2 FROM generate_series(1, 200) i",
            ):
                conn.execute(statement)

        def write() -> None:
            try:
                with server.connect(autocommit=False) as conn:
                    while not stop.is_set():
                        moves[0] += 1
                        n = moves[0]
                        row = n % 100 + 1
                        conn.execute("UPDATE a SET v = v - 1 WHERE id = %s", (row,))
                        conn.execute("UPDATE b SET v = v + 1 WHERE id = %s", (101 - row,))
                        conn.execute("UPDATE parted SET v = v - 1 WHERE id = %s", (row * 2,))
                        conn.execute("UPDATE parted SET v = v + 1 WHERE id = %s", (row * 2 - 1,))
                        conn.execute("INSERT INTO p VALUES (%s)", (n,))
                        conn.execute("INSERT INTO c VALUES (%s, %s)", (n, n))
                        conn.commit()
            except Exception as e:
                failed.append(e)

        writer = threading.Thread(target=write)
        writer.start()
        try:
            yield server, lambda: moves[0]
        finally:
            stop.set()
            writer.join(timeout=60)
        assert not writer.is_alive()
        assert not failed, failed


def _torn(ask: Callable[[], int], seconds: float = 2.0) -> tuple[int, int]:
    """How many of the answers were not 0, and how many were asked for."""
    until = time.monotonic() + seconds
    wrong = asked = 0
    while time.monotonic() < until or asked < 20:
        asked += 1
        wrong += ask() != 0
    return wrong, asked


def test_a_statement_reads_its_tables_at_one_moment(
    busy: tuple[_Server, Callable[[], int]],
) -> None:
    """Each statement alone, outside a transaction block."""
    server, moves = busy
    wrong = {}
    before = moves()
    with server.connect() as conn:
        for name, statement in STATEMENTS.items():

            def ask(statement: str = statement) -> int:
                row = conn.execute(statement).fetchone()
                assert row is not None
                return row[0]

            wrong[name] = _torn(ask)[0]
    assert moves() - before > 20, "the writer did not commit during the reads"
    assert wrong == dict.fromkeys(STATEMENTS, 0)


@pytest.mark.parametrize("level", ["READ COMMITTED", "REPEATABLE READ"])
def test_a_statement_in_a_block_reads_its_tables_at_one_moment(
    busy: tuple[_Server, Callable[[], int]], level: str
) -> None:
    server, _ = busy
    with server.connect() as conn:

        def ask() -> int:
            conn.execute(f"BEGIN ISOLATION LEVEL {level}")
            row = conn.execute(_ORPHANS).fetchone()
            conn.execute("COMMIT")
            assert row is not None
            return row[0]

        assert _torn(ask)[0] == 0


def test_a_prepared_statement_and_its_rows_read_at_one_moment(
    busy: tuple[_Server, Callable[[], int]],
) -> None:
    """Over the extended protocol, with a parameter; the count and the rows."""
    server, _ = busy
    with server.connect() as conn:

        def count() -> int:
            row = conn.execute(_ORPHANS + " AND p.id > %s", (0,)).fetchone()
            assert row is not None
            return row[0]

        def rows() -> int:
            return len(conn.execute("SELECT id FROM orphans WHERE id > %s", (0,)).fetchall())

        assert _torn(count)[0] == 0
        assert _torn(rows)[0] == 0
