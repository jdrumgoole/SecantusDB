"""Gap tests of divergences found while working RP-1070 (EXPLAIN of an
expression index's conditions, and the statistics ANALYZE keeps of its
expressions):

- A comparison of an indexed expression written through an alias,
  `lower(x.t) = 'x5'`, is not read through the index, and is unpriced
  (RP-1792).
- A comparison of an indexed expression the index cannot serve, `lower(t)
  like 'x1%'`, is unpriced: PostgreSQL estimates it from the expression's
  statistics (`examine_variable`, RP-1793).
- An index on `coalesce(t, '')`: its statistics' width counts a 4-byte
  header where the value is the column's own datum (RP-1794), and its
  comparisons are unpriced (RP-1795).
- An expression index's `relpages` is not its B-tree's (RP-1796).
- An index keying a column and an expression serves neither here
  (RP-1797).

Measured on a fresh private PostgreSQL 15.20 cluster in C.UTF-8
(2026-12-02), over analysed tables of 2,000 rows `(i, i, 'x'||i)` unless
a test says otherwise.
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


def _answers(dsn: str, index: str, queries: list[str], rows: int = 2000) -> list[list[tuple]]:
    """Each query's rows over a fresh `t(a int, b int, t text)` with the
    index `index` (`{t}` is the table), analysed."""
    t = f"ix_x_{uuid.uuid4().hex[:8]}"
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute(f"create table {t} (a int, b int, t text)")
        try:
            c.execute(index.format(t=t))
            c.execute(f"insert into {t} select i, i, 'x'||i from generate_series(1, {rows}) i")
            c.execute(f"analyze {t}")
            return [c.execute(q.format(t=t)).fetchall() for q in queries]
        finally:
            c.execute(f"drop table {t}")


def _plan(dsn: str, index: str, query: str) -> list[str]:
    [rows] = _answers(dsn, index, [f"explain {query}"])
    return [r[0] for r in rows]


@pytest.mark.backlog("RP-1792")
def test_a_qualified_indexed_expression_reads_its_index(dsn: str) -> None:
    """`lower(x.t) = 'x5'` over an alias is the index's condition on 15.20;
    here it is a Filter on an unpriced Seq Scan."""
    plan = _plan(
        dsn,
        "create index {t}_l on {t}(lower(t))",
        "select * from {t} x where lower(x.t) = 'x5'",
    )
    # 15.20.
    assert plan[0].startswith("Index Scan using ix_x_")
    assert plan[0].endswith(" x  (cost=0.28..8.29 rows=1 width=13)")
    assert plan[1:] == ["  Index Cond: (lower(t) = 'x5'::text)"]


@pytest.mark.backlog("RP-1793")
def test_a_pattern_over_an_indexed_expression_reads_its_statistics(dsn: str) -> None:
    """`lower(t) like 'x1%'` is estimated from the statistics ANALYZE keeps
    of the indexed `lower(t)`: 1,111 rows on 15.20, an unpriced scan here."""
    plan = _plan(
        dsn,
        "create index {t}_l on {t}(lower(t))",
        "select b from {t} where lower(t) like 'x1%'",
    )
    # 15.20, C.UTF-8.
    assert plan[0].endswith("(cost=0.00..41.00 rows=1111 width=4)"), plan


@pytest.mark.backlog_fixed("RP-1794")
def test_a_passed_through_index_expression_keeps_its_width(dsn: str) -> None:
    """`coalesce(t, '')` returns the column's own datum, whose 1-byte
    header the statistics' width counts: 5 on 15.20; it was 8, every
    value measured as computed."""
    [rows] = _answers(
        dsn,
        "create index {t}_c on {t}(coalesce(t, ''))",
        [
            "select attname, avg_width from pg_stats where tablename = "
            "(select indexrelid::regclass::text from pg_index "
            "where indrelid = '{t}'::regclass)"
        ],
    )
    # 15.20.
    assert rows == [("coalesce", 5)]


@pytest.mark.backlog_fixed("RP-1794")
@pytest.mark.parametrize(
    ("key", "width"),
    [("((t::varchar))", 5), ("(nullif(t, 'x'))", 5), ("(lower(t))", 8)],
)
def test_an_index_expression_width_follows_its_datum(dsn: str, key: str, width: int) -> None:
    """A relabelling cast and NULLIF hand the heap's datum through (1-byte
    header); `lower` makes a new value (4-byte header). 15.20."""
    [rows] = _answers(
        dsn,
        "create index {t}_w on {t}" + key,
        [
            "select avg_width from pg_stats where tablename = "
            "(select indexrelid::regclass::text from pg_index "
            "where indrelid = '{t}'::regclass)"
        ],
    )
    assert rows == [(width,)]


@pytest.mark.backlog_fixed("RP-1795")
def test_a_coalesce_index_condition_is_priced(dsn: str) -> None:
    """`coalesce(t, '') = 'x5'` over an index on it is an Index Scan at
    `cost=0.28..8.29` on 15.20; it was unpriced, COALESCE not modelled as
    an expression (RP-1432)."""
    plan = _plan(
        dsn,
        "create index {t}_c on {t}(coalesce(t, ''))",
        "select a from {t} where coalesce(t, '') = 'x5'",
    )
    # 15.20.
    assert plan[0].endswith("(cost=0.28..8.29 rows=1 width=4)"), plan
    assert plan[1:] == ["  Index Cond: (COALESCE(t, ''::text) = 'x5'::text)"]


@pytest.mark.backlog_fixed("RP-1796")
def test_an_expression_index_has_its_pages(dsn: str) -> None:
    """Over 5,000 rows inserted after the indexes were made, `pg_class`
    holds 24 pages for an index on `lower(t)` and 16 for one on `(a * 2)`
    on 15.20 (their B-trees' page splits); here both held 15, every key
    modelled as NULL."""
    [rows] = _answers(
        dsn,
        "create index {t}_l on {t}(lower(t)); create index {t}_e on {t}((a * 2))",
        [
            "select relpages from pg_class where oid in "
            "(select indexrelid from pg_index where indrelid = '{t}'::regclass) "
            "order by relname"
        ],
        rows=5000,
    )
    # 15.20: `_e` then `_l`.
    assert rows == [(16,), (24,)]


@pytest.mark.backlog("RP-1797")
def test_an_index_keying_a_column_and_an_expression_serves_both(dsn: str) -> None:
    """Over an index on `(a, lower(t))`, `a = 5` is an Index Only Scan on
    15.20 (a Seq Scan here) and `lower(t) = 'x50'` a Seq Scan at
    `cost=0.00..41.00` (unpriced here)."""
    index = "create index {t}_m on {t}(a, lower(t))"
    by_column = _plan(dsn, index, "select a from {t} where a = 5")
    by_expression = _plan(dsn, index, "select a from {t} where lower(t) = 'x50'")
    # 15.20.
    assert by_column[0].startswith("Index Only Scan using ")
    assert by_column[0].endswith("(cost=0.28..8.29 rows=1 width=4)")
    assert by_column[1:] == ["  Index Cond: (a = 5)"]
    assert by_expression[0].endswith("(cost=0.00..41.00 rows=1 width=4)"), by_expression
