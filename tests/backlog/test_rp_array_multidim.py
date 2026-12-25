"""A multi-dimensional array constant is folded and priced (RP-1817).

`ARRAY[[1, 1], [2, 2]]` of constants is one array constant, folded by
`eval_const_expressions` (`ExecEvalArrayExpr`) and printed as `array_out`
writes it, `'{{1,1},{2,2}}'::integer[]`, where its inner arrays alone were
folded (`ARRAY['{1,1}'::integer[], ...]`). Compared with a column, its
statistics key orders it as `array_cmp` does: the elements in row-major
order, then their counts, then the dimensions. `eqsel` and `scalarineqsel`
then estimate it over the column's statistics, where it was unpriced,
written as `ARRAY[...]` or as a literal.

Every plan and row was measured on a private, freshly initdb'd PostgreSQL
15.20 cluster (`--locale=C.UTF-8`) with `_SETUP`'s tables (2026-12-25).
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.conftest import pg_answer
from tests.backlog.test_rp_batch26 import _dsn

_DB = "rp1817_array_multidim"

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
        "select b from a where t = array[[1, 1]]",
        [
            "Index Scan using a_t on a  (cost=0.28..8.29 rows=1 width=4)",
            "  Index Cond: (t = '{{1,1}}'::integer[])",
        ],
    ),
    (
        "select b from a where t = '{{1,1}}'",
        [
            "Index Scan using a_t on a  (cost=0.28..8.29 rows=1 width=4)",
            "  Index Cond: (t = '{{1,1}}'::integer[])",
        ],
    ),
    (
        "select b from a where t = array[[1, 1], [2, 2]]",
        [
            "Index Scan using a_t on a  (cost=0.28..8.29 rows=1 width=4)",
            "  Index Cond: (t = '{{1,1},{2,2}}'::integer[])",
        ],
    ),
    (
        "select b from a where t = '{{1,1}}'::int[]",
        [
            "Index Scan using a_t on a  (cost=0.28..8.29 rows=1 width=4)",
            "  Index Cond: (t = '{{1,1}}'::integer[])",
        ],
    ),
    (
        "select b from a where t < array[[1, 1]]",
        [
            "Bitmap Heap Scan on a  (cost=4.59..22.09 rows=40 width=4)",
            "  Recheck Cond: (t < '{{1,1}}'::integer[])",
            "  ->  Bitmap Index Scan on a_t  (cost=0.00..4.58 rows=40 width=0)",
            "        Index Cond: (t < '{{1,1}}'::integer[])",
        ],
    ),
    (
        "select b from a where t = array[array[1, 1]]",
        [
            "Index Scan using a_t on a  (cost=0.28..8.29 rows=1 width=4)",
            "  Index Cond: (t = '{{1,1}}'::integer[])",
        ],
    ),
    (
        "verbose select array[[1, 1], [2, 2]]",
        ["Result  (cost=0.00..0.01 rows=1 width=32)", "  Output: '{{1,1},{2,2}}'::integer[]"],
    ),
    (
        "select b from a where t = array[[1, 1]] order by b",
        [
            "Sort  (cost=8.30..8.31 rows=1 width=4)",
            "  Sort Key: b",
            "  ->  Index Scan using a_t on a  (cost=0.28..8.29 rows=1 width=4)",
            "        Index Cond: (t = '{{1,1}}'::integer[])",
        ],
    ),
    (
        "select b from x where t = array[['k1', 'z']]",
        [
            "Index Scan using x_t on x  (cost=0.28..8.29 rows=1 width=4)",
            "  Index Cond: (t = '{{k1,z}}'::text[])",
        ],
    ),
    (
        "select b from a where t = array[[[1, 1]]]",
        [
            "Index Scan using a_t on a  (cost=0.28..8.29 rows=1 width=4)",
            "  Index Cond: (t = '{{{1,1}}}'::integer[])",
        ],
    ),
    (
        "select b from a where t = array[[1, null]]",
        [
            "Index Scan using a_t on a  (cost=0.28..8.29 rows=1 width=4)",
            "  Index Cond: (t = '{{1,NULL}}'::integer[])",
        ],
    ),
    (
        "select b from a where t <> array[[1, 1]]",
        [
            "Seq Scan on a  (cost=0.00..42.00 rows=2000 width=4)",
            "  Filter: (t <> '{{1,1}}'::integer[])",
        ],
    ),
    (
        "select b from a where t > array[[98, 1]]",
        [
            "Bitmap Heap Scan on a  (cost=4.43..22.58 rows=20 width=4)",
            "  Recheck Cond: (t > '{{98,1}}'::integer[])",
            "  ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "        Index Cond: (t > '{{98,1}}'::integer[])",
        ],
    ),
    (
        "select b from a where t > '{{1,1},{1,1}}'",
        [
            "Seq Scan on a  (cost=0.00..42.00 rows=1960 width=4)",
            "  Filter: (t > '{{1,1},{1,1}}'::integer[])",
        ],
    ),
    (
        "select b from a where t in (array[[1, 1]], array[2, 1])",
        [
            "Bitmap Heap Scan on a  (cost=8.72..26.92 rows=20 width=4)",
            "  Recheck Cond: ((t = '{{1,1}}'::integer[]) OR (t = '{2,1}'::integer[]))",
            "  ->  BitmapOr  (cost=8.72..8.72 rows=20 width=0)",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.29 rows=1 width=0)",
            "              Index Cond: (t = '{{1,1}}'::integer[])",
            "        ->  Bitmap Index Scan on a_t  (cost=0.00..4.43 rows=20 width=0)",
            "              Index Cond: (t = '{2,1}'::integer[])",
        ],
    ),
    (
        "select b from a where t = array[[1, 1]]::int[]",
        [
            "Index Scan using a_t on a  (cost=0.28..8.29 rows=1 width=4)",
            "  Index Cond: (t = '{{1,1}}'::integer[])",
        ],
    ),
    (
        "select b from a where t = array[[1, 2+3]]",
        [
            "Index Scan using a_t on a  (cost=0.28..8.29 rows=1 width=4)",
            "  Index Cond: (t = '{{1,5}}'::integer[])",
        ],
    ),
]

ROWS = [
    ("select array[[1, 1], [2, 2]], array[array[1, 2]]", [[[[1, 1], [2, 2]], [[1, 2]]]]),
    ("select count(*) from a where t = array[[1, 1]]", [[0]]),
    ("select count(*) from a where t > array[[98, 1]]", [[20]]),
    ("select count(*) from a where t < array[[2, 1]]", [[60]]),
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


@pytest.mark.backlog_fixed("RP-1817")
@pytest.mark.parametrize("query, expected", PLANS)
def test_a_multidimensional_array_constant_is_planned(
    query: str, expected: list[str], conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's plan, costs included."""
    answer = pg_answer(conn, f"explain {query}")
    assert answer[0] == "ok", answer
    assert [r[0] for r in answer[1]] == expected


@pytest.mark.backlog_fixed("RP-1817")
@pytest.mark.parametrize("query, expected", ROWS)
def test_a_multidimensional_array_constant_returns_postgresqls_rows(
    query: str, expected: list[list[object]], conn: psycopg.Connection
) -> None:
    """PostgreSQL 15.20's rows: the constant's value, and the comparisons."""
    answer = pg_answer(conn, query)
    assert answer[0] == "ok", answer
    assert [list(r) for r in answer[1]] == expected
