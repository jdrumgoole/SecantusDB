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


@pytest.fixture(scope="module")
def w_table(tables: Any) -> Any:
    with tables.connect() as conn:
        conn.autocommit = True
        for sql in W_SETUP:
            conn.execute(sql)
    return tables


@pytest.mark.backlog_fixed("RP-2127")
@pytest.mark.parametrize(
    ("sql", "count", "digest"),
    [
        # Streamed: `external merge  Disk: 3536kB`; begins (0, 54684),
        # (0, 24962), (0, 16646).
        ("select a, b from w order by a", 200000, "64e6b3c539359ae9"),
        # A filter the scan computes keeps the rows materialised:
        # `external merge  Disk: 2360kB`; begins (0, 45773), (0, 74900).
        ("select a, b from w where b % 3 <> 0 order by a", 133334, "d1aaa998a7cada03"),
    ],
)
def test_a_spilled_table_sort_leaves_ties_where_postgres_does(
    w_table: Any, sql: str, count: int, digest: str
) -> None:
    """A single table's unbounded ORDER BY is tuplesort's external sort
    over the Sort's own tuple (the select list and the keys it does not
    name), fed in heap order."""
    assert _digest(w_table, "4MB", sql) == (count, digest)


@pytest.mark.backlog_fixed("RP-2127")
def test_a_spilled_expression_sort_leaves_ties_where_postgres_does(tables: Any) -> None:
    """A join's sort on an expression, computed per joined row under the
    Sort: `external merge  Disk: 17408kB`."""
    sql = "select e.b, e.t from e join f on e.a > f.a order by e.a + 0"
    assert _digest(tables, "4MB", sql) == (146799, "6ea648c31ccd07f7")


@pytest.mark.backlog_fixed("RP-2127")
@pytest.mark.parametrize(
    ("sql", "digest"),
    [
        ("select e.b, e.t from e join f on e.a > f.a order by e.a", "6ea648c31ccd07f7"),
        ("select e.b from e join f on e.a > f.a order by e.a % 5, f.c", "39857da12c1455e4"),
    ],
)
def test_a_cursor_over_a_spilled_join_sort_leaves_ties_where_postgres_does(
    tables: Any, sql: str, digest: str
) -> None:
    """A cursor reads a join's sorted rows materialised; PostgreSQL 15.20's
    cursor plan is the same Sort over a Nested Loop, an external merge."""
    with tables.connect() as conn:
        conn.execute("set work_mem = '4MB'")
        with conn.transaction(), conn.cursor(name="c") as cur:
            cur.itersize = 5000
            cur.execute(sql)
            rows = cur.fetchall()
    got = hashlib.sha256("|".join(map(repr, rows)).encode()).hexdigest()[:16]
    assert (len(rows), got) == (146799, digest)


@pytest.mark.backlog_fixed("RP-2127")
@pytest.mark.parametrize(
    ("sql", "count", "digest"),
    [
        # The key is the computed column (`findTargetlistEntrySQL99`).
        (
            "select e.a + 0, e.b from e join f on e.a > f.a order by e.a + 0",
            146799,
            "dbeb8ef262b769c1",
        ),
        # `Output: b, ((a + 0)), a`, `external merge  Disk: 4320kB`: the key
        # `a` is a column of its own beside the computed one.
        ("select b, a + 0 from w order by a", 200000, "61d0b4163ba47947"),
    ],
)
def test_a_spilled_sort_of_a_computed_column_leaves_ties_where_postgres_does(
    w_table: Any, sql: str, count: int, digest: str
) -> None:
    """A computed select-list column is computed under the Sort
    (`make_sort_input_target`), into its tuple; a key written as it reuses
    it."""
    assert _digest(w_table, "4MB", sql) == (count, digest)


@pytest.mark.backlog_fixed("RP-2128")
def test_a_filtered_side_is_the_nested_loops_outer(tables: Any) -> None:
    """EXPLAIN puts the filtered side outer, as the cost model picks it:
    the Sort lifted off a join of no equality, and a side's expression
    comparison priced in its scan."""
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


@pytest.mark.backlog("RP-2128")
@pytest.mark.parametrize(
    ("sql", "count", "digest"),
    [
        # `e` outer, `f` materialized, as PostgreSQL plans it: the written
        # order puts `f` first.
        ("select f.c, e.b from f join e on e.a > f.a", 146799, "2fa3645670b3119b"),
        # The filtered `f` outer.
        ("select f.c, e.b from e join f on e.a > f.a and f.c % 2 = 0", 73237, "226db4f1fbfd2fd6"),
        # The same join under a Sort: its tied rows in the order the loop
        # gave them.
        (
            "select f.c, e.t from e join f on e.a > f.a and f.c % 2 = 0 order by f.a desc",
            73237,
            "3df42484d5555ae1",
        ),
    ],
)
def test_a_join_of_no_equality_runs_in_the_plans_order(
    tables: Any, sql: str, count: int, digest: str
) -> None:
    """The loop's outer side is the one the plan reads first, not the one
    written first."""
    assert _digest(tables, "4MB", sql) == (count, digest)
