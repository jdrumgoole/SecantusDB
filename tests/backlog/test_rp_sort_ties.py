"""Where a sort past `work_mem` leaves its tied rows (RP-1227, RP-2127,
RP-2128).

PostgreSQL 15's tuplesort writes runs to tape once `work_mem` is spent,
each run quicksorted, and merges them with a heap that compares the sort
keys alone, so which of two tied rows comes first depends on where each
run ended and on the heap's shape. Each answer below was measured on a
private PostgreSQL 15.20 cluster (`initdb --locale=C`, these tables,
analysed), as a SHA-256 of the whole row sequence (`repr` of each row,
joined by `|`, its first 16 hex digits): every row in its place.
"""

from __future__ import annotations

import hashlib
from collections.abc import Iterator
from typing import Any

import pytest

SETUP = [
    "create table e (a int, b int, t text)",
    "insert into e select g % 37, g, repeat('x', g % 200) from generate_series(1, 3000) g",
    "create table f (a int, c int)",
    "insert into f select g % 13, g from generate_series(1, 60) g",
    "analyze e",
    "analyze f",
]

W_SETUP = [
    "create table w (a int, b int)",
    "insert into w select g % 7, g from generate_series(1, 200000) g",
    "analyze w",
]


@pytest.fixture(scope="module")
def tables(rust_pg: Any) -> Iterator[Any]:
    with rust_pg.connect() as conn:
        conn.autocommit = True
        for sql in SETUP:
            conn.execute(sql)
    yield rust_pg


def _digest(server: Any, work_mem: str, sql: str) -> tuple[int, str]:
    with server.connect() as conn:
        conn.autocommit = True
        conn.execute(f"set work_mem = '{work_mem}'")
        rows = conn.execute(sql).fetchall()
    return len(rows), hashlib.sha256("|".join(map(repr, rows)).encode()).hexdigest()[:16]


@pytest.mark.backlog_fixed("RP-1227")
@pytest.mark.parametrize(
    ("work_mem", "sql", "count", "digest"),
    [
        # 64 kB: some 160 runs on six tapes, merged in more than one pass.
        (
            "64kB",
            "select e.a, e.b, f.c from e join f on e.a > f.a order by e.a",
            146799,
            "db3c2bbdf75319ff",
        ),
        (
            "4MB",
            "select e.a, e.b, f.c from e join f on e.a > f.a order by e.a",
            146799,
            "f2d2ef9802f0c7f4",
        ),
        # Text of every length up to 199 bytes: the tuples' varlena sizes.
        (
            "1MB",
            "select e.t, e.b, f.c from e join f on e.a > f.a order by e.a",
            146799,
            "e77ac58919a40a13",
        ),
        # A key the select list does not name, carried as a junk column.
        (
            "256kB",
            "select e.b, f.c from e join f on e.a > f.a order by f.a",
            146799,
            "daaf917dc6e106ae",
        ),
    ],
)
def test_a_spilled_join_sort_leaves_ties_where_postgres_does(
    tables: Any, work_mem: str, sql: str, count: int, digest: str
) -> None:
    """A streamed join select's ORDER BY with no LIMIT is tuplesort's
    external sort (`external merge` on PostgreSQL at each `work_mem`)."""
    assert _digest(tables, work_mem, sql) == (count, digest)


@pytest.mark.backlog("RP-2127")
@pytest.mark.parametrize(
    ("setup", "sql", "count", "digest"),
    [
        # `external merge  Disk: 3536kB`; begins (0, 54684), (0, 24962).
        (W_SETUP, "select a, b from w order by a", 200000, "64e6b3c539359ae9"),
        # An expression key: `external merge  Disk: 17408kB`.
        (
            [],
            "select e.b, e.t from e join f on e.a > f.a order by e.a + 0",
            146799,
            "6ea648c31ccd07f7",
        ),
    ],
)
def test_a_spilled_sort_leaves_ties_where_postgres_does(
    tables: Any, setup: list[str], sql: str, count: int, digest: str
) -> None:
    with tables.connect() as conn:
        conn.autocommit = True
        for s in setup:
            conn.execute(s)
    assert _digest(tables, "4MB", sql) == (count, digest)


@pytest.mark.backlog("RP-2128")
def test_a_filtered_side_is_the_nested_loops_outer(tables: Any) -> None:
    with tables.connect() as conn:
        conn.autocommit = True
        plan = [
            r[0]
            for r in conn.execute(
                "explain (costs off) select f.c, e.t from e join f"
                " on e.a > f.a and f.c % 2 = 0 order by f.a desc"
            ).fetchall()
        ]
    assert plan == [
        "Sort",
        "  Sort Key: f.a DESC",
        "  ->  Nested Loop",
        "        Join Filter: (e.a > f.a)",
        "        ->  Seq Scan on f",
        "              Filter: ((c % 2) = 0)",
        "        ->  Seq Scan on e",
    ]
