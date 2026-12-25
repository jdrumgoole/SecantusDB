"""A Sort, Limit or Aggregate over an array column's comparison is planned
as over any other column's (RP-1815).

`t = '{1,1}'::integer[]` runs per row, by `array_cmp`, which no filter
expresses (RP-733). PostgreSQL plans it as any clause of the column: an index
clause of its B-tree, estimated by `eqsel` / `scalarineqsel` over the
column's statistics. A plain EXPLAIN now lowers a WHERE that lowers whole
with its array comparisons as filters to that filter, so the nodes above the
scan are planned as over a scalar key: the Sort, the Limit's fractional Seq
Scan, the Aggregate with no Subquery Scan under it (`pull_up_simple_subquery`
merged the FROM subquery the residual needed), GROUP BY and DISTINCT's
HashAggregate. The statement still runs as written, and EXPLAIN ANALYZE runs it.

Found with it: under VERBOSE a Bitmap Heap Scan over one Bitmap Index Scan
printed no Output and its quals unqualified, for any column. It prints its
target list, the physical one under an Aggregate unless the scan returns
nothing (`use_physical_tlist` keeps a bitmap scan's empty target), and both
conditions prefixed.

Every plan and row was measured on a private, freshly initdb'd PostgreSQL
15.20 cluster (`--locale=C.UTF-8`) with `_SETUP`'s tables (2026-12-25).
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.conftest import pg_answer
from tests.backlog.test_rp_batch26 import _dsn

_DB = "rp1815_array_cmp_upper"

_SETUP = [
    "create table a (t int[], b int) with (autovacuum_enabled = off)",
    "create index a_t on a(t)",
    "insert into a select array[i%100, 1], i from generate_series(1, 2000) i",
    "analyze a",
    "create table x (t text[], u int[], b int) with (autovacuum_enabled = off)",
    "create index x_t on x(t)",
    "insert into x select array['k'||(i%50), 'z'], array[i%7], i from generate_series(1, 1500) i",
    "analyze x",
    "create table s (t int, b int) with (autovacuum_enabled = off)",
    "create index s_t on s(t)",
    "insert into s select i%100, i from generate_series(1, 2000) i",
    "analyze s",
]

PLANS = [
    (
        "select count(*) from a where t = array[1, 1]",
        [
            "Aggregate  (cost=22.63..22.64 rows=1 width=8)",
            "  ->  Bitmap Heap Scan on a  (cost=4.43..22.58 rows=20 width=0)",
            "        Recheck Cond: (t = '{1,1}'::integer[])",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (t = '{1,1}'::integer[])",
        ],
    ),
    (
        "select b from a where t = array[1, 1] and b < 500 order by b",
        [
            "Sort  (cost=22.68..22.69 rows=5 width=4)",
            "  Sort Key: b",
            "  ->  Bitmap Heap Scan on a  (cost=4.43..22.62 rows=5 width=4)",
            "        Recheck Cond: (t = '{1,1}'::integer[])",
            "        Filter: (b < 500)",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (t = '{1,1}'::integer[])",
        ],
    ),
    (
        "select b from a where t = array[1, 1] order by b",
        [
            "Sort  (cost=23.01..23.06 rows=20 width=4)",
            "  Sort Key: b",
            "  ->  Bitmap Heap Scan on a  (cost=4.43..22.58 rows=20 width=4)",
            "        Recheck Cond: (t = '{1,1}'::integer[])",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (t = '{1,1}'::integer[])",
        ],
    ),
    (
        "select b from a where t = array[1, 1] limit 3",
        [
            "Limit  (cost=0.00..6.30 rows=3 width=4)",
            "  ->  Seq Scan on a  (cost=0.00..42.00 rows=20 width=4)",
            "        Filter: (t = '{1,1}'::integer[])",
        ],
    ),
    (
        "select count(*) from a where t > array[1, 1]",
        [
            "Aggregate  (cost=46.90..46.91 rows=1 width=8)",
            "  ->  Seq Scan on a  (cost=0.00..42.00 rows=1960 width=0)",
            "        Filter: (t > '{1,1}'::integer[])",
        ],
    ),
    (
        "select sum(b) from a where t = array[1, 1] group by b",
        [
            "HashAggregate  (cost=22.68..22.88 rows=20 width=12)",
            "  Group Key: b",
            "  ->  Bitmap Heap Scan on a  (cost=4.43..22.58 rows=20 width=4)",
            "        Recheck Cond: (t = '{1,1}'::integer[])",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (t = '{1,1}'::integer[])",
        ],
    ),
    (
        "select distinct b from a where t = array[1, 1]",
        [
            "HashAggregate  (cost=22.63..22.83 rows=20 width=4)",
            "  Group Key: b",
            "  ->  Bitmap Heap Scan on a  (cost=4.43..22.58 rows=20 width=4)",
            "        Recheck Cond: (t = '{1,1}'::integer[])",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (t = '{1,1}'::integer[])",
        ],
    ),
    (
        "select b + 1 from a where t = array[1, 1]",
        [
            "Bitmap Heap Scan on a  (cost=4.43..22.63 rows=20 width=4)",
            "  Recheck Cond: (t = '{1,1}'::integer[])",
            "  ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "        Index Cond: (t = '{1,1}'::integer[])",
        ],
    ),
    (
        "select b from a where t = array[1, 1] order by t",
        [
            "Bitmap Heap Scan on a  (cost=4.43..22.58 rows=20 width=33)",
            "  Recheck Cond: (t = '{1,1}'::integer[])",
            "  ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "        Index Cond: (t = '{1,1}'::integer[])",
        ],
    ),
    (
        "select b from a where t = array[1, 1] order by t, b",
        [
            "Sort  (cost=23.01..23.06 rows=20 width=33)",
            "  Sort Key: b",
            "  ->  Bitmap Heap Scan on a  (cost=4.43..22.58 rows=20 width=33)",
            "        Recheck Cond: (t = '{1,1}'::integer[])",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (t = '{1,1}'::integer[])",
        ],
    ),
    (
        "select count(*) from a where t <> array[1, 1]",
        [
            "Aggregate  (cost=46.95..46.96 rows=1 width=8)",
            "  ->  Seq Scan on a  (cost=0.00..42.00 rows=1980 width=0)",
            "        Filter: (t <> '{1,1}'::integer[])",
        ],
    ),
    (
        "select b from a where t < array[3, 1] order by b limit 5",
        [
            "Limit  (cost=23.49..23.50 rows=5 width=4)",
            "  ->  Sort  (cost=23.49..23.64 rows=60 width=4)",
            "        Sort Key: b",
            "        ->  Bitmap Heap Scan on a  (cost=4.74..22.49 rows=60 width=4)",
            "              Recheck Cond: (t < '{3,1}'::integer[])",
            "              ->  Bitmap Index Scan on a_t  (cost=0.00..4.73 rows=60 width=0)",
            "                    Index Cond: (t < '{3,1}'::integer[])",
        ],
    ),
    (
        "select b from a where t = array[1, 1] and b < 500 order by b offset 2",
        [
            "Limit  (cost=22.69..22.69 rows=3 width=4)",
            "  ->  Sort  (cost=22.68..22.69 rows=5 width=4)",
            "        Sort Key: b",
            "        ->  Bitmap Heap Scan on a  (cost=4.43..22.62 rows=5 width=4)",
            "              Recheck Cond: (t = '{1,1}'::integer[])",
            "              Filter: (b < 500)",
            "              ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "                    Index Cond: (t = '{1,1}'::integer[])",
        ],
    ),
    (
        "select count(*) from a where t = array[1, 1] or t = array[2, 1]",
        [
            "Aggregate  (cost=26.58..26.59 rows=1 width=8)",
            "  ->  Bitmap Heap Scan on a  (cost=8.88..26.48 rows=40 width=0)",
            "        Recheck Cond: ((t = '{1,1}'::integer[]) OR (t = '{2,1}'::integer[]))",
            "        ->  BitmapOr  (cost=8.88..8.88 rows=40 width=0)",
            "              ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "                    Index Cond: (t = '{1,1}'::integer[])",
            "              ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "                    Index Cond: (t = '{2,1}'::integer[])",
        ],
    ),
    (
        "select b, count(*) from a where t = array[1, 1] group by b order by b",
        [
            "GroupAggregate  (cost=23.01..23.36 rows=20 width=12)",
            "  Group Key: b",
            "  ->  Sort  (cost=23.01..23.06 rows=20 width=4)",
            "        Sort Key: b",
            "        ->  Bitmap Heap Scan on a  (cost=4.43..22.58 rows=20 width=4)",
            "              Recheck Cond: (t = '{1,1}'::integer[])",
            "              ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "                    Index Cond: (t = '{1,1}'::integer[])",
        ],
    ),
    (
        "select count(*) from a where t = array[1, 1] and b + 1 > 5",
        [
            "Aggregate  (cost=22.69..22.70 rows=1 width=8)",
            "  ->  Bitmap Heap Scan on a  (cost=4.43..22.67 rows=7 width=0)",
            "        Recheck Cond: (t = '{1,1}'::integer[])",
            "        Filter: ((b + 1) > 5)",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (t = '{1,1}'::integer[])",
        ],
    ),
    (
        "select b from x where t = array['k1', 'z'] order by b",
        [
            "Sort  (cost=25.38..25.45 rows=30 width=4)",
            "  Sort Key: b",
            "  ->  Bitmap Heap Scan on x  (cost=4.51..24.64 rows=30 width=4)",
            "        Recheck Cond: (t = '{k1,z}'::text[])",
            "        ->  Bitmap Index Scan on x_t  (cost=0.00..4.50 rows=30 width=0)",
            "              Index Cond: (t = '{k1,z}'::text[])",
        ],
    ),
    (
        "select count(*) from x where u = array[3]",
        [
            "Aggregate  (cost=38.28..38.29 rows=1 width=8)",
            "  ->  Seq Scan on x  (cost=0.00..37.75 rows=214 width=0)",
            "        Filter: (u = '{3}'::integer[])",
        ],
    ),
    (
        "select b from x where u = array[3] order by b",
        [
            "Sort  (cost=46.03..46.57 rows=214 width=4)",
            "  Sort Key: b",
            "  ->  Seq Scan on x  (cost=0.00..37.75 rows=214 width=4)",
            "        Filter: (u = '{3}'::integer[])",
        ],
    ),
    (
        "verbose select b from a where t = array[1, 1] order by b",
        [
            "Sort  (cost=23.01..23.06 rows=20 width=4)",
            "  Output: b",
            "  Sort Key: a.b",
            "  ->  Bitmap Heap Scan on public.a  (cost=4.43..22.58 rows=20 width=4)",
            "        Output: b",
            "        Recheck Cond: (a.t = '{1,1}'::integer[])",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (a.t = '{1,1}'::integer[])",
        ],
    ),
    (
        "verbose select count(*) from a where t = array[1, 1]",
        [
            "Aggregate  (cost=22.63..22.64 rows=1 width=8)",
            "  Output: count(*)",
            "  ->  Bitmap Heap Scan on public.a  (cost=4.43..22.58 rows=20 width=0)",
            "        Recheck Cond: (a.t = '{1,1}'::integer[])",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (a.t = '{1,1}'::integer[])",
        ],
    ),
    (
        "verbose select sum(b) from s where t = 1",
        [
            "Aggregate  (cost=13.73..13.74 rows=1 width=8)",
            "  Output: sum(b)",
            "  ->  Bitmap Heap Scan on public.s  (cost=4.43..13.68 rows=20 width=4)",
            "        Output: t, b",
            "        Recheck Cond: (s.t = 1)",
            "        ->  Bitmap Index Scan on s_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (s.t = 1)",
        ],
    ),
    (
        "verbose select count(*) from s where t = 1",
        [
            "Aggregate  (cost=13.73..13.74 rows=1 width=8)",
            "  Output: count(*)",
            "  ->  Bitmap Heap Scan on public.s  (cost=4.43..13.68 rows=20 width=0)",
            "        Recheck Cond: (s.t = 1)",
            "        ->  Bitmap Index Scan on s_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (s.t = 1)",
        ],
    ),
    (
        "verbose select b, count(*) from s where t = 1 group by b",
        [
            "HashAggregate  (cost=13.78..13.98 rows=20 width=12)",
            "  Output: b, count(*)",
            "  Group Key: s.b",
            "  ->  Bitmap Heap Scan on public.s  (cost=4.43..13.68 rows=20 width=4)",
            "        Output: t, b",
            "        Recheck Cond: (s.t = 1)",
            "        ->  Bitmap Index Scan on s_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (s.t = 1)",
        ],
    ),
    (
        "verbose select t, b from s where t = 1 order by b",
        [
            "Sort  (cost=14.11..14.16 rows=20 width=8)",
            "  Output: t, b",
            "  Sort Key: s.b",
            "  ->  Bitmap Heap Scan on public.s  (cost=4.43..13.68 rows=20 width=8)",
            "        Output: t, b",
            "        Recheck Cond: (s.t = 1)",
            "        ->  Bitmap Index Scan on s_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (s.t = 1)",
        ],
    ),
    (
        "verbose select * from s where t < 3 order by b",
        [
            "Sort  (cost=16.26..16.41 rows=60 width=8)",
            "  Output: t, b",
            "  Sort Key: s.b",
            "  ->  Bitmap Heap Scan on public.s  (cost=4.74..14.49 rows=60 width=8)",
            "        Output: t, b",
            "        Recheck Cond: (s.t < 3)",
            "        ->  Bitmap Index Scan on s_t  (cost=0.00..4.73 rows=60 width=0)",
            "              Index Cond: (s.t < 3)",
        ],
    ),
    (
        "verbose select sum(b) from s where t = 1 and b > 5",
        [
            "Aggregate  (cost=13.78..13.79 rows=1 width=8)",
            "  Output: sum(b)",
            "  ->  Bitmap Heap Scan on public.s  (cost=4.43..13.73 rows=20 width=4)",
            "        Output: t, b",
            "        Recheck Cond: (s.t = 1)",
            "        Filter: (s.b > 5)",
            "        ->  Bitmap Index Scan on s_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (s.t = 1)",
        ],
    ),
    (
        "verbose select count(*) from s where t = 1 and b > 5",
        [
            "Aggregate  (cost=13.78..13.79 rows=1 width=8)",
            "  Output: count(*)",
            "  ->  Bitmap Heap Scan on public.s  (cost=4.43..13.73 rows=20 width=0)",
            "        Recheck Cond: (s.t = 1)",
            "        Filter: (s.b > 5)",
            "        ->  Bitmap Index Scan on s_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (s.t = 1)",
        ],
    ),
    (
        "verbose select b from s where t = 1",
        [
            "Bitmap Heap Scan on public.s  (cost=4.43..13.68 rows=20 width=4)",
            "  Output: b",
            "  Recheck Cond: (s.t = 1)",
            "  ->  Bitmap Index Scan on s_t  (cost=0.00..4.43 rows=20 width=0)",
            "        Index Cond: (s.t = 1)",
        ],
    ),
    (
        "verbose select b from s where t = 1 order by b",
        [
            "Sort  (cost=14.11..14.16 rows=20 width=4)",
            "  Output: b",
            "  Sort Key: s.b",
            "  ->  Bitmap Heap Scan on public.s  (cost=4.43..13.68 rows=20 width=4)",
            "        Output: b",
            "        Recheck Cond: (s.t = 1)",
            "        ->  Bitmap Index Scan on s_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (s.t = 1)",
        ],
    ),
    (
        "verbose select b from s where t = 1 order by b limit 30",
        [
            "Limit  (cost=14.11..14.16 rows=20 width=4)",
            "  Output: b",
            "  ->  Sort  (cost=14.11..14.16 rows=20 width=4)",
            "        Output: b",
            "        Sort Key: s.b",
            "        ->  Bitmap Heap Scan on public.s  (cost=4.43..13.68 rows=20 width=4)",
            "              Output: b",
            "              Recheck Cond: (s.t = 1)",
            "              ->  Bitmap Index Scan on s_t  (cost=0.00..4.43 rows=20 width=0)",
            "                    Index Cond: (s.t = 1)",
        ],
    ),
    (
        "verbose select s2.b from s s2 where s2.t = 1 order by s2.b",
        [
            "Sort  (cost=14.11..14.16 rows=20 width=4)",
            "  Output: b",
            "  Sort Key: s2.b",
            "  ->  Bitmap Heap Scan on public.s s2  (cost=4.43..13.68 rows=20 width=4)",
            "        Output: b",
            "        Recheck Cond: (s2.t = 1)",
            "        ->  Bitmap Index Scan on s_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (s2.t = 1)",
        ],
    ),
]

ROWS = [
    ("select count(*), sum(b) from a where t = array[1, 1]", [[20, 19020]]),
    (
        "select b from a where t = array[1, 1] and b < 500 order by b",
        [[1], [101], [201], [301], [401]],
    ),
    ("select b from a where t = array[1, 1] order by b limit 3", [[1], [101], [201]]),
    (
        "select b, count(*) from a where t = array[1, 1] group by b order by b limit 4",
        [[1, 1], [101, 1], [201, 1], [301, 1]],
    ),
    ("select count(*) from a where t > array[98, 1]", [[20]]),
    ("select b from x where u = array[3] order by b limit 3", [[3], [10], [17]]),
]


@pytest.fixture(scope="module")
def conn(rust_pg: object) -> Iterator[psycopg.Connection]:
    dsn = _dsn(rust_pg)
    with psycopg.connect(dsn + " dbname=postgres", autocommit=True) as admin:
        admin.execute(f"drop database if exists {_DB}")
        admin.execute(f"create database {_DB}")
    with psycopg.connect(f"{dsn} dbname={_DB}", autocommit=True) as c:
        for s in _SETUP:
            c.execute(s)
        yield c


@pytest.mark.backlog_fixed("RP-1815")
@pytest.mark.parametrize("query, expected", PLANS)
def test_a_node_over_an_array_comparison_is_planned(
    query: str, expected: list[str], conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's plan, costs included."""
    answer = pg_answer(conn, f"explain {query}")
    assert answer[0] == "ok", answer
    assert [r[0] for r in answer[1]] == expected


@pytest.mark.backlog_fixed("RP-1815")
@pytest.mark.parametrize("query, expected", ROWS)
def test_an_array_comparison_still_runs_per_row(
    query: str, expected: list[list[object]], conn: psycopg.Connection
) -> None:
    """The statement returns PostgreSQL 15.20's rows: EXPLAIN's reading
    of the comparison as a filter does not reach the executor."""
    answer = pg_answer(conn, query)
    assert answer[0] == "ok", answer
    assert [list(r) for r in answer[1]] == expected
