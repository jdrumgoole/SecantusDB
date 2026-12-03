"""Gap tests of EXPLAIN over a GROUP BY of an indexed table, measured
while working RP-1503 (a GROUP BY's HashAggregate over an indexed table
was never priced).

Measured on a fresh private PostgreSQL 15.20 cluster in C.UTF-8
(2026-12-03), full EXPLAIN with costs, over analysed tables:

- A filtered GROUP BY drew its scan as the index the storage reads by,
  where PostgreSQL's cheapest path is the Seq Scan (RP-1825, fixed).
- The HashAggregate over an indexed table is priced against the
  GroupAggregate over each index scan in the keys' order (RP-1503,
  fixed; the regression tests below).
- A key beside the whole primary key is kept (RP-1826), a GroupAggregate
  over an ordered index range is drawn as a HashAggregate (RP-1827), and
  a GROUP BY whose first key alone leads an index is not priced
  (RP-1828).
"""

from __future__ import annotations

import uuid
from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


def _explain(dsn: str, setup: list[str], query: str) -> list[str]:
    """`query`'s EXPLAIN over a table built by `setup`, then ANALYZE;
    `{g}` in the query and `{t}` in the setup are its name, shown as `g`."""
    name = f"g_{uuid.uuid4().hex[:8]}"
    with psycopg.connect(dsn, autocommit=True) as c:
        try:
            for stmt in setup:
                c.execute(stmt.format(t=name))
            c.execute(f"analyze {name}")
            lines = [r[0] for r in c.execute(f"explain {query.format(g=name)}").fetchall()]
        finally:
            c.execute(f"drop table if exists {name}")
    return [line.replace(name, "g") for line in lines]


_INDEXED_A = [
    "create table {t} (a int, b int)",
    "create index {t}_a on {t}(a)",
    "insert into {t} select i, i%50 from generate_series(1, 2000) i",
]


def _indexed_b(rows: str) -> list[str]:
    return [
        "create table {t} (a int, b int)",
        "create index {t}_b on {t}(b)",
        f"insert into {{t}} select {rows} from generate_series(1, 2000) i",
    ]


@pytest.mark.backlog_fixed("RP-1825")
def test_a_filtered_group_by_reads_the_cheapest_path(dsn: str) -> None:
    """The scan under the HashAggregate was drawn as an Index Scan of
    `g_a`, the storage's choice, where three quarters of the table pass
    the WHERE and the Seq Scan is PostgreSQL's cheapest path."""
    plan = _explain(dsn, _INDEXED_A, "select b, count(*) from {g} where a < 1500 group by b")
    # 15.20.
    assert plan == [
        "HashAggregate  (cost=41.50..42.00 rows=50 width=12)",
        "  Group Key: b",
        "  ->  Seq Scan on g  (cost=0.00..34.00 rows=1499 width=4)",
        "        Filter: (a < 1500)",
    ]


@pytest.mark.backlog_fixed("RP-1503")
def test_a_group_by_over_a_selective_index_scan_is_priced(dsn: str) -> None:
    """A HashAggregate over the Index Scan its WHERE picks was unpriced."""
    plan = _explain(dsn, _INDEXED_A, "select b, count(*) from {g} where a < 20 group by b")
    # 15.20.
    assert plan == [
        "HashAggregate  (cost=8.70..8.86 rows=16 width=12)",
        "  Group Key: b",
        "  ->  Index Scan using g_a on g  (cost=0.28..8.61 rows=19 width=4)",
        "        Index Cond: (a < 20)",
    ]


@pytest.mark.backlog_fixed("RP-1503")
def test_an_expression_key_over_an_indexed_table_is_priced(dsn: str) -> None:
    """An expression key over a table with an index was unpriced: no
    column index can give its order."""
    plan = _explain(dsn, _INDEXED_A, "select b + 1, count(*) from {g} group by b + 1")
    # 15.20.
    assert plan == [
        "HashAggregate  (cost=44.00..44.62 rows=50 width=12)",
        "  Group Key: (b + 1)",
        "  ->  Seq Scan on g  (cost=0.00..34.00 rows=2000 width=4)",
    ]


@pytest.mark.backlog_fixed("RP-1503")
def test_a_group_by_of_a_correlated_indexed_key_is_priced(dsn: str) -> None:
    """The keys' own index, in the heap's order, offers a GroupAggregate
    with no Sort; the HashAggregate still wins and was unpriced."""
    plan = _explain(dsn, _indexed_b("i, i/100"), "select b, count(*) from {g} group by b")
    # 15.20.
    assert plan == [
        "HashAggregate  (cost=39.00..39.21 rows=21 width=12)",
        "  Group Key: b",
        "  ->  Seq Scan on g  (cost=0.00..29.00 rows=2000 width=4)",
    ]


@pytest.mark.backlog("RP-1826")
def test_a_key_beside_the_primary_key_is_dropped(dsn: str) -> None:
    """`remove_useless_groupby_columns`: the primary key alone groups."""
    plan = _explain(
        dsn,
        [
            "create table {t} (a int primary key, b int)",
            "insert into {t} select i, i%40 from generate_series(1, 1000) i",
        ],
        "select b, a, count(*) from {g} group by b, a",
    )
    # 15.20.
    assert plan == [
        "HashAggregate  (cost=20.00..30.00 rows=1000 width=16)",
        "  Group Key: a",
        "  ->  Seq Scan on g  (cost=0.00..15.00 rows=1000 width=8)",
    ]


@pytest.mark.backlog("RP-1827")
def test_a_group_by_over_an_ordered_range_is_a_groupaggregate(dsn: str) -> None:
    """The index scan the WHERE reads is in the keys' order: a
    GroupAggregate straight over it beats the HashAggregate."""
    plan = _explain(
        dsn, _indexed_b("i, i/2"), "select b, count(*) from {g} where b < 100 group by b"
    )
    # 15.20.
    assert plan == [
        "GroupAggregate  (cost=0.28..15.09 rows=202 width=12)",
        "  Group Key: b",
        "  ->  Index Only Scan using g_b on g  (cost=0.28..12.00 rows=213 width=4)",
        "        Index Cond: (b < 100)",
    ]


@pytest.mark.backlog("RP-1828")
def test_a_group_by_led_by_an_index_alone_is_priced(dsn: str) -> None:
    """An index on the first key alone offers an Incremental Sort, which
    loses; the HashAggregate is priced."""
    plan = _explain(dsn, _indexed_b("i%30, i%50"), "select b, a, count(*) from {g} group by b, a")
    # 15.20.
    assert plan == [
        "HashAggregate  (cost=44.00..46.00 rows=200 width=16)",
        "  Group Key: b, a",
        "  ->  Seq Scan on g  (cost=0.00..29.00 rows=2000 width=8)",
    ]
