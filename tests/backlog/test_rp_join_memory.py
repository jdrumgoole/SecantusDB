"""Gap tests of RP-1227: a join holds every joined row in memory before the
aggregate (or the client) sees the first.

PostgreSQL 15.20 (a private cluster) runs `select count(*) from e join f
on e.a > f.a` over `e` (2,000 rows) and `f` (100) as an Aggregate over a
Nested Loop with a Join Filter, `f` under a Materialize: it holds the 100
inner rows and none of the 194,950 joined ones, and answers in 15 ms. Every
aggregate below is the same plan with a different Aggregate on top (a
HashAggregate for the GROUP BY), which holds its transition states and no
input row.

`secantusd-pg` (debug, tree 02293a75, 2026-11-28) answered the same count,
but its RSS rose 227 MB while it did, about 1.1 KB per joined row. The join
itself streamed (`stream_join.rs`); the ungrouped aggregate over it folded
its rows a 16 MB chunk at a time, counting each row's ENCODED size (about
60 bytes) while it held the decoded one (about 700), so 194,950 rows never
filled a chunk and were all held. It now counts what a row holds in memory
(`doc_mem_bytes`); the shapes still open are each their own test below.

The server's peak RSS is sampled with `ps` (Linux and macOS) while the
statement runs, on a server of the test's own: a freed heap is reused, not
returned, so a server that ran one join reads near zero for the next. The
bound, 64 MB, is under a third of what the join held and far above a
streamed join's (its right side plus a batch).
"""

from __future__ import annotations

import subprocess
import threading
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

SETUP = [
    "create table e (a int, b text)",
    "insert into e select g, 'v' || (g % 10) from generate_series(1, 2000) g",
    "create table f (a int, b text)",
    "insert into f select g, 'v' || (g % 10) from generate_series(1, 100) g",
    "create table g2 (a int, b text)",
    "insert into g2 select g, 'v' || (g % 10) from generate_series(1, 2000) g",
    "analyze e",
    "analyze f",
    "analyze g2",
]

BOUND_MB = 64


@pytest.fixture
def own_pg(tmp_path: Path) -> Iterator[Any]:
    """A `secantusd-pg` of this test's own, its tables made."""
    from tests.test_rust_pgserver_slice import _Server

    with _Server(tmp_path / "rust-pg") as server:
        with psycopg.connect(_dsn(server) + " dbname=postgres", autocommit=True) as c:
            for s in SETUP:
                c.execute(s)
        yield server


def _rss_mb(pid: int) -> int:
    out = subprocess.run(["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True)
    return int(out.stdout.strip() or 0) // 1024


def _rows_and_rise(server: Any, query: str) -> tuple[list[tuple[Any, ...]], int, int]:
    """`query`'s rows, the server's RSS before it, and its peak rise while
    it ran."""
    pid = server.proc.pid
    with psycopg.connect(_dsn(server) + " dbname=postgres", autocommit=True) as c:
        before = _rss_mb(pid)
        peak = [before]
        done = threading.Event()

        def sample() -> None:
            while not done.is_set():
                peak[0] = max(peak[0], _rss_mb(pid))
                done.wait(0.05)

        t = threading.Thread(target=sample, daemon=True)
        t.start()
        try:
            rows = c.execute(query).fetchall()
        finally:
            done.set()
            t.join()
        peak[0] = max(peak[0], _rss_mb(pid))
    return rows, before, peak[0] - before


def _assert_bounded(before: int, rise: int, what: str) -> None:
    assert rise < BOUND_MB, (
        f"the server's RSS rose {rise} MB ({before} -> {before + rise} MB) {what}; "
        "PostgreSQL holds only the inner side and the aggregate's states"
    )


@pytest.mark.backlog_fixed("RP-1227")
def test_an_inequality_join_does_not_hold_its_rows(own_pg: Any) -> None:
    """`count(*)` over the 194,950 rows of `e.a > f.a` held them all
    (+227 MB): its chunk was counted by the rows' encoded size."""
    rows, before, rise = _rows_and_rise(own_pg, "select count(*) from e join f on e.a > f.a")
    assert rows == [(194950,)]
    _assert_bounded(before, rise, "counting 194,950 joined rows")


@pytest.mark.backlog_fixed("RP-1227")
def test_an_aggregate_over_an_equality_join_does_not_hold_its_rows(own_pg: Any) -> None:
    """`count(*), sum(e.a)` over the 200,000 rows of `e.b = f.b` (a column
    sum, whose chunks' partials combine exactly) held them too."""
    rows, before, rise = _rows_and_rise(
        own_pg,
        "select count(*), sum(e.a), max(f.b) from e join g2 f on e.b = f.b where e.a <= 1000",
    )
    assert rows == [(200000, 100100000, "v9")]
    _assert_bounded(before, rise, "summing 200,000 joined rows")


@pytest.mark.backlog("RP-1227")
def test_a_sum_of_an_expression_over_a_join_does_not_hold_its_rows(own_pg: Any) -> None:
    """`sum(e.a + f.a)` is not one of the aggregates the bounded path
    combines (an expression's sum is left whole), so the join's 200,000
    rows are built whole first (+178 MB, 2026-11-28)."""
    rows, before, rise = _rows_and_rise(
        own_pg,
        "select count(*), sum(e.a + f.a) from e join g2 f on e.b = f.b where e.a <= 1000",
    )
    assert rows == [(200000, 300200000)]
    _assert_bounded(before, rise, "summing an expression over 200,000 joined rows")


@pytest.mark.backlog("RP-1227")
def test_a_grouped_aggregate_over_a_join_does_not_hold_its_rows(own_pg: Any) -> None:
    """A GROUP BY over the join holds its input whole up to 64 MB ENCODED
    before it sorts (`grouped_in_bounded_memory_from`), which is about
    fifteen times that decoded (+200 MB for ten groups, 2026-11-28)."""
    rows, before, rise = _rows_and_rise(
        own_pg, "select e.b, count(*) from e join f on e.a > f.a group by e.b"
    )
    assert sorted(rows) == [
        ("v0", 19540),
        ("v1", 19450),
        ("v2", 19460),
        ("v3", 19470),
        ("v4", 19480),
        ("v5", 19490),
        ("v6", 19500),
        ("v7", 19510),
        ("v8", 19520),
        ("v9", 19530),
    ]
    _assert_bounded(before, rise, "grouping 194,950 joined rows into ten groups")


@pytest.mark.backlog("RP-1227")
def test_an_aggregate_over_a_subquery_of_a_join_does_not_hold_its_rows(own_pg: Any) -> None:
    """A join under a FROM-subquery is not the aggregate's own join source
    (`join_aggregate_source` takes a bare `JoinRows`), so the subquery's
    rows are built whole (+150 MB, 2026-11-28)."""
    rows, before, rise = _rows_and_rise(
        own_pg, "select sum(x) from (select e.a + f.a as x from e join f on e.a > f.a) s"
    )
    assert rows == [(209689950,)]
    _assert_bounded(before, rise, "summing a subquery's 194,950 joined rows")
